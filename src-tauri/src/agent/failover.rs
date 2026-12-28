// SPDX-License-Identifier: Apache-2.0
//! Per-turn model-route failover.
//!
//! The selected endpoint remains the user's preference. A plan is a snapshot
//! for one agent run; advancing it never mutates `Settings::default_endpoint`.

use crate::config::settings::ApiStyle;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const DEFAULT_ENDPOINT_COOLDOWN: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct RouteCandidate {
    pub endpoint_name: String,
    pub model_id: String,
    pub base_url: String,
    /// Opaque reference resolved lazily by the process-wide credential broker.
    pub credential_ref: Option<String>,
    /// Compatibility seam for headless/tests whose caller already owns a
    /// secret. Desktop route plans never put persisted credentials here.
    pub legacy_inline_api_key: Option<String>,
    pub supports_vision: bool,
    pub api_style: ApiStyle,
}

impl RouteCandidate {
    /// M86 预过滤：这个候选现在就有可用凭据吗？
    ///
    /// ChatGPT 走订阅登录，不需要 API key；其余端点必须有非空的 inline key
    /// 或 credential ref。过去没有凭据的端点会被"选中"，然后在传输层变成
    /// `AUTH_MISSING`——于是失败说明只写得出真正尝试过的环节，被门禁预先
    /// 过滤掉的端点反而看不见。现在它是一步**记录在案**的预过滤。
    /// The single credential/window/quota filter used by admission and failover.
    pub(crate) fn unavailable_cause(&self, config: &crate::config::settings::Settings, now: i64, ignore_windows: bool) -> Option<super::usage_windows::WaitCause> {
        use super::usage_windows::{WaitCause, WaitCauseKind};
        let label = endpoint_label(&self.endpoint_name);
        if !self.has_usable_credential() {
            return Some(WaitCause::new(label, WaitCauseKind::MissingCredential, None));
        }
        // Both restrictions may apply: this candidate is only usable after BOTH recover.
        let window = super::usage_windows::effective_rule(config, &self.endpoint_name, &self.model_id)
            .map(|rule| rule.evaluate(now)).filter(|status| !status.available && !ignore_windows);
        let quota = if config.endpoint_is_subscription(&self.endpoint_name) {
            let ledger = super::quota_cap::shared_quota_ledger();
            ledger.subscription_exhaustion(&self.endpoint_name, &self.base_url, now)
        } else { None };
        let spend = config.endpoint_daily_spend_cap(&self.endpoint_name)
            .and_then(|cap| super::quota_cap::daily_spend::cap_wait_cause(&cap, &self.endpoint_name, now));
        // M274/R3: the OpenAI API route is billed in USD, so it carries its own
        // dollar ceiling. Reaching it makes this endpoint yield to the next
        // candidate exactly like the CNY cap does.
        let usd_spend = config
            .endpoint_openai_api_cap(&self.endpoint_name)
            .and_then(|cap| super::openai_api::cap_wait_cause(&cap, &self.endpoint_name, now));
        let restriction = match (window, quota) {
            // M267/R5：阻断时也要说清窗口、用量和上限，而不只是“已达上限”。
            (Some(window), Some(quota)) => Some(WaitCause::new(
                format!(
                    "{label} 不在允许使用时段且本{}已用 {}%（上限 {}%）",
                    quota.window_label(),
                    quota.used_percent,
                    quota.cap_percent
                ),
                WaitCauseKind::QuotaCap,
                window.next_transition_ms.zip(quota.resets_at_ms).map(|(a, b)| a.max(b)),
            )),
            (Some(window), None) => Some(WaitCause::new(label, WaitCauseKind::UsageWindow, window.next_transition_ms)),
            (None, Some(quota)) => Some(WaitCause::new(
                format!(
                    "{label} 本{}已用 {}%（上限 {}%）",
                    quota.window_label(),
                    quota.used_percent,
                    quota.cap_percent
                ),
                WaitCauseKind::QuotaCap,
                quota.resets_at_ms,
            )),
            (None, None) => None,
        };
        match (restriction, spend.or(usd_spend)) {
            (Some(restriction), Some(mut spend)) => {
                spend.label = format!("{}；{}", restriction.sentence(), spend.label);
                spend.until_ms = restriction.until_ms.zip(spend.until_ms).map(|(a, b)| a.max(b));
                Some(spend)
            }
            (restriction, spend) => restriction.or(spend),
        }
    }

    pub fn has_usable_credential(&self) -> bool {
        matches!(self.api_style, ApiStyle::Chatgpt)
            || self.legacy_inline_api_key.as_ref().is_some_and(|key| !key.trim().is_empty())
            || self.credential_ref.as_deref().is_some_and(|reference| !reference.trim().is_empty())
    }
}

impl std::fmt::Debug for RouteCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RouteCandidate")
            .field("endpoint_name", &self.endpoint_name)
            .field("model_id", &self.model_id)
            .field("base_url", &self.base_url)
            .field("credential_ref", &self.credential_ref)
            .field(
                "legacy_inline_api_key",
                &self.legacy_inline_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field("supports_vision", &self.supports_vision)
            .field("api_style", &self.api_style)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct RouteCandidatePlan {
    candidates: Vec<RouteCandidate>,
    sticky: bool,
    initial_selection: InitialRouteSelection,
    /// CF-QUOTA: endpoints this plan must not start on because they have reached
    /// their configured share of the current metering window, paired with the
    /// plain-language reason the session shows. A skip is a *preference* change,
    /// not a health failure: it never marks the endpoint unavailable, so the
    /// next turn (whose plan is rebuilt) brings it straight back once the window
    /// resets.
    quota_skips: Vec<(String, String)>,
    /// M152：达到"留余量"上限、但没有可用备选时保留首选端点，这里存要给
    /// 会话看的原因。它不改变当前路由，只负责把软偏好被放弃的理由说清楚。
    quota_keep_notice: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InitialRouteSelection {
    Preferred,
    HealthAware,
}

impl RouteCandidatePlan {
    /// Prefer the user's selected primary at the start of every new turn.
    /// Fallbacks are still available after a replay-safe failure.
    pub fn new(primary: RouteCandidate) -> Self {
        Self {
            candidates: vec![primary],
            sticky: false,
            initial_selection: InitialRouteSelection::Preferred,
            quota_skips: Vec::new(),
            quota_keep_notice: None,
        }
    }

    /// Let automatic routing skip a primary that is still in the short
    /// endpoint-unavailable cooldown window.
    pub fn new_automatic(primary: RouteCandidate) -> Self {
        Self {
            candidates: vec![primary],
            sticky: false,
            initial_selection: InitialRouteSelection::HealthAware,
            quota_skips: Vec::new(),
            quota_keep_notice: None,
        }
    }

    /// CF-QUOTA: record that `endpoint` has reached its configured share of the
    /// current window and must hand the turn to the next usable candidate. The
    /// `notice` is the exact sentence the session shows.
    pub fn skip_for_quota(&mut self, endpoint: &str, notice: String) {
        if self.quota_skips.iter().all(|(name, _)| name != endpoint) {
            self.quota_skips.push((endpoint.to_string(), notice));
        }
    }

    /// Whether `endpoint` was skipped because it reached its window cap.
    pub fn quota_notice(&self, endpoint: &str) -> Option<&str> {
        self.quota_skips
            .iter()
            .find(|(name, _)| name == endpoint)
            .map(|(_, notice)| notice.as_str())
    }

    /// M152/R1：记录"留余量"没能生效的原因。软偏好被放弃时首选端点留在原位，
    /// 这句原因照原样出现在会话里，用户不必猜为什么还在用 GPT。
    pub fn keep_capped_primary(&mut self, notice: String) {
        self.quota_keep_notice = Some(notice);
    }

    pub fn quota_keep_notice(&self) -> Option<&str> {
        self.quota_keep_notice.as_deref()
    }

    pub fn push_fallback(&mut self, candidate: RouteCandidate) {
        if self
            .candidates
            .iter()
            .all(|existing| existing.endpoint_name != candidate.endpoint_name || existing.model_id != candidate.model_id)
        {
            self.candidates.push(candidate);
        }
    }

    pub(crate) fn keep_current_when_available(&mut self) {
        self.sticky = true;
    }

    pub fn candidates(&self) -> &[RouteCandidate] {
        &self.candidates
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderFailureClass {
    /// U25: the request never reached a verdict — the network path itself
    /// (DNS, TCP connect, TLS, read timeout, reset) or an anonymous gateway
    /// error answered instead. Nothing here says the request was wrong, so the
    /// objective waits this out instead of concluding that the task cannot be
    /// done. Measured on 2026-10-08: DeepSeek's transport failed for ~3 minutes
    /// and recovered on its own, while two sessions had already been declared
    /// failed after ~60 seconds.
    TransportUnreachable,
    /// The endpoint *answered*, and the answer was a refusal: the model does not
    /// exist, is deprecated, or the service says it is switched off. Waiting
    /// never changes that from this machine, so this keeps the short path.
    EndpointUnavailable,
    RateLimited,
    AuthExpired,
    CredentialUnavailable,
    QuotaExceeded,
    ContextOverflow,
    VisionUnsupported,
    FieldUnsupported,
    Fatal,
}

impl ProviderFailureClass {
    pub fn permits_endpoint_failover(self) -> bool {
        matches!(
            self,
            Self::TransportUnreachable
                | Self::EndpointUnavailable
                | Self::RateLimited
                | Self::CredentialUnavailable
                | Self::QuotaExceeded
        )
    }
}

/// Classify only failures that are safe to replay on a different endpoint
/// before any streamed output/tool side effect exists.
pub fn classify_provider_failure(message: &str) -> ProviderFailureClass {
    if let Some(rest) = message.strip_prefix("首选端点失败：") {
        if let Some((primary, _)) = rest.split_once('\n') {
            return classify_provider_failure(primary);
        }
    }
    let lower = message.to_ascii_lowercase();
    // M279: a local daily cap (CNY or USD) refused this request before it was
    // sent. It is a retryable budget condition, not a provider verdict.
    if lower.contains("daily_budget_exhausted") {
        return ProviderFailureClass::RateLimited;
    }
    if let Some((_, payload)) = message.split_once(ModelUnavailable::MARKER) {
        if serde_json::Deserializer::from_str(payload).into_iter::<serde_json::Value>().next()
            .and_then(|value| value.ok()).is_some_and(|value| value["transient_endpoints"].as_array().is_some_and(|endpoints| !endpoints.is_empty())) {
            return ProviderFailureClass::TransportUnreachable;
        }
    }
    if codefactory_agent_loop::context::is_context_overflow(message) {
        return ProviderFailureClass::ContextOverflow;
    }
    if codefactory_agent_loop::protocol::is_vision_rejection(message) {
        return ProviderFailureClass::VisionUnsupported;
    }
    if lower.contains("http 400")
        || lower.contains("bad request")
        || lower.contains("unsupported field")
        || lower.contains("max_tokens")
        || lower.contains("max_completion_tokens")
    {
        return ProviderFailureClass::FieldUnsupported;
    }
    if lower.contains("auth_expired")
        || lower.contains("invalid_grant")
        || lower.contains("refresh_token")
        || lower.contains("http 401")
        || lower.contains("401 unauthorized")
    {
        return ProviderFailureClass::AuthExpired;
    }
    if lower.contains("credential_access_required")
        || lower.contains("credential_unavailable")
        || lower.contains("auth_missing")
        || lower.contains("http 403")
        || lower.contains("403 forbidden")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
    {
        return ProviderFailureClass::CredentialUnavailable;
    }
    if lower.contains("http 402")
        || lower.contains("402 payment required")
        || lower.contains("insufficient balance")
        || lower.contains("insufficient_balance")
        || lower.contains("insufficient_quota")
        || lower.contains("quota exceeded") {
        return ProviderFailureClass::QuotaExceeded;
    }
    if lower.contains("http 429")
        || lower.contains("429 too many requests")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
    {
        return ProviderFailureClass::RateLimited;
    }
    // U25 — the endpoint answered, and the answer was a refusal. The model is
    // gone (404 "model not found"), deprecated, or the service says an explicit
    // circuit is open. No amount of waiting from this machine changes any of
    // these, so they keep converging on the short path instead of holding the
    // user in "等待中".
    if lower.contains("model not found")
        || lower.contains("model_not_found")
        || lower.contains("model does not exist")
        || lower.contains("no such model")
        || lower.contains("does not support the model")
        || lower.contains("model has been deprecated")
        || lower.contains("model is deprecated")
        || lower.contains("deprecated")
        || lower.contains("model unavailable")
        || lower.contains("model is unavailable")
        || lower.contains("model_unavailable")
        || (lower.contains("model")
            && (lower.contains("is unavailable")
                || lower.contains("not available")
                || lower.contains("no longer available")))
        || lower.contains("biscuit_baker_service_me_circuit_open")
        || lower.contains("circuit_open")
    {
        return ProviderFailureClass::EndpointUnavailable;
    }
    // U25 — nothing answered: the transport itself failed. A bare 502/503/504
    // (no explicit body saying what is unavailable) lands here too, because a
    // gateway with nothing useful to say is a transport condition as far as this
    // machine can tell.
    if lower.contains("http 408")
        || lower.contains("http 409")
        || lower.contains("http 425")
        || lower.contains("http 500")
        || lower.contains("http 502")
        || lower.contains("http 503")
        || lower.contains("http 504")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("connection closed before message completed")
        || lower.contains("broken pipe")
        || lower.contains("unexpected eof")
        || lower.contains("error sending request")
        || lower.contains("error decoding response body")
        || lower.contains("dns error")
        || lower.contains("dns failure")
        || lower.contains("failed to lookup address")
        || lower.contains("no address found")
        || lower.contains("name or service not known")
        || lower.contains("network is unreachable")
        || lower.contains("network unreachable")
        || lower.contains("tls handshake")
        || lower.contains("tlsv1")
        || lower.contains("certificate verify failed")
        || lower.contains("ssl error")
    {
        return ProviderFailureClass::TransportUnreachable;
    }
    // U25: an explicit overload statement ("our servers are overloaded", "try
    // again later", an upstream 529) is checked *after* the transport signals,
    // because the provider SDK's matcher also fires on a bare "503 Service
    // Unavailable" with no body — and a gateway saying nothing is a transport
    // condition, not a statement about the task. This keeps its short path.
    if codefactory_agent_loop::context::is_provider_overloaded(message) {
        return ProviderFailureClass::EndpointUnavailable;
    }
    ProviderFailureClass::Fatal
}

#[derive(Debug)]
struct EndpointHealthInner {
    cooldown: Duration,
    unavailable_since: Mutex<HashMap<String, Instant>>,
}

#[derive(Clone, Debug)]
pub struct EndpointHealthRegistry {
    inner: Arc<EndpointHealthInner>,
}

impl EndpointHealthRegistry {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            inner: Arc::new(EndpointHealthInner {
                cooldown,
                unavailable_since: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn is_available(&self, endpoint_name: &str) -> bool {
        self.cooldown_remaining(endpoint_name).is_none()
    }

    /// M234：距离这个端点冷却结束还有多久。`None` 表示它现在就能用。
    ///
    /// 准入把冷却当成一条"时间会治好它"的原因，就必须知道**什么时候**治好，
    /// 否则只能静默跳过——那正是 M234 的故障：ChatGPT 只因一次可解析失败进入
    /// 120 秒冷却，会话却被挂到 DeepSeek 次日 0 点的预算重置上。
    pub fn cooldown_remaining(&self, endpoint_name: &str) -> Option<Duration> {
        let mut states = self
            .inner
            .unavailable_since
            .lock()
            .expect("endpoint health mutex poisoned");
        match states.get(endpoint_name).copied() {
            Some(since) => {
                let remaining = self.inner.cooldown.saturating_sub(since.elapsed());
                if remaining.is_zero() {
                    states.remove(endpoint_name);
                    None
                } else {
                    Some(remaining)
                }
            }
            None => None,
        }
    }

    pub fn mark_unavailable(&self, endpoint_name: &str) {
        self.inner
            .unavailable_since
            .lock()
            .expect("endpoint health mutex poisoned")
            .insert(endpoint_name.to_string(), Instant::now());
    }

    pub fn mark_success(&self, endpoint_name: &str) {
        self.inner
            .unavailable_since
            .lock()
            .expect("endpoint health mutex poisoned")
            .remove(endpoint_name);
    }
}

static SHARED_ENDPOINT_HEALTH: OnceLock<EndpointHealthRegistry> = OnceLock::new();

pub fn shared_endpoint_health() -> &'static EndpointHealthRegistry {
    SHARED_ENDPOINT_HEALTH.get_or_init(|| EndpointHealthRegistry::new(DEFAULT_ENDPOINT_COOLDOWN))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteChangeKind {
    /// The previous endpoint failed and a later candidate took over.
    Unavailable,
    /// CF-QUOTA: the previous endpoint reached its configured share of the
    /// current metering window and handed the turn over to leave the user room.
    QuotaCap,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteChange {
    pub from_endpoint: String,
    pub from_model: String,
    pub to_endpoint: String,
    pub to_model: String,
    pub reason: String,
    pub kind: RouteChangeKind,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RouteAttemptSnapshot {
    pub endpoint: String,
    pub model: String,
    pub status: String,
    pub failure_code: Option<String>,
    /// M210/R3：服务方返回的 HTTP 状态码（`PROVIDER_FATAL` 时必填，能解析就填）。
    pub provider_status: Option<i64>,
    /// M210/R3：脱敏后的服务方错误摘要（不含密钥）。
    pub failure_summary: Option<String>,
}

/// M210/R3：从失败原因里取服务方的 HTTP 状态码。
pub(crate) fn provider_status(reason: &str) -> Option<i64> {
    for marker in ["http ", "HTTP ", "status ", "Status ", "status_code=", "code="] {
        if let Some(rest) = reason.split(marker).nth(1) {
            let digits: String = rest.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(status) = digits.parse::<i64>() {
                if (100..=599).contains(&status) { return Some(status); }
            }
        }
    }
    None
}

/// M210/R3：脱敏的服务方错误摘要——保留「谁说了什么」，抹掉密钥类令牌。
pub(crate) fn failure_summary(reason: &str) -> Option<String> {
    let trimmed = reason.trim();
    if trimmed.is_empty() { return None; }
    let mut redacted = String::new();
    for token in trimmed.split_whitespace() {
        if token.len() > 8
            && (token.starts_with("sk-")
                || token.starts_with("Bearer")
                || token.to_ascii_lowercase().contains("api_key")
                || token.to_ascii_lowercase().contains("apikey"))
        {
            redacted.push_str("[redacted] ");
        } else {
            redacted.push_str(token);
            redacted.push(' ');
        }
    }
    let summary = redacted.trim();
    let capped: String = summary.chars().take(240).collect();
    (!capped.is_empty()).then_some(capped)
}

impl RouteChange {
    pub fn notice(&self) -> String {
        // A quota handover already carries its own plain-language sentence
        // ("GPT 本五小时窗口已用 80%，为给你留余量已切到 DeepSeek，约 18:20 恢复。"),
        // so it is shown verbatim instead of the generic "temporarily
        // unavailable" line, which would misdescribe a deliberate handover.
        if self.kind == RouteChangeKind::QuotaCap {
            return self.reason.clone();
        }
        format!(
            "{} / {} 暂时不可用，已自动切换到 {} / {}，任务继续执行。",
            endpoint_label(&self.from_endpoint),
            self.from_model,
            endpoint_label(&self.to_endpoint),
            self.to_model,
        )
    }
}

pub(crate) fn endpoint_label(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "chatgpt" => "ChatGPT".into(),
        "deepseek" => "DeepSeek".into(),
        "openrouter" => "OpenRouter".into(),
        _ => name.to_string(),
    }
}

#[derive(Debug)]
struct ActiveRouteInner {
    candidates: Vec<RouteCandidate>,
    current_index: usize,
    sticky: bool,
    failed_indices: HashSet<usize>,
    failures: Vec<(String, String, String)>,
    initial_route_change: Option<RouteChange>,
    usage_skips: Vec<RouteAttemptSnapshot>,
    usage_settings: Option<Arc<tokio::sync::RwLock<crate::config::settings::Settings>>>,
    overload_streak: usize,
}

#[derive(Clone, Debug)]
pub struct ActiveRouteState {
    inner: Arc<Mutex<ActiveRouteInner>>,
    health: EndpointHealthRegistry,
}

/// M123: a preflight result, never a provider request failure.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ModelUnavailable {
    pub resume_at_ms: Option<i64>,
    pub notice: String,
}

impl ModelUnavailable {
    const MARKER: &'static str = "MODEL_UNAVAILABLE:";

    pub fn from_decision(decision: super::usage_windows::AvailabilityDecision) -> Self {
        let reasons = decision.causes.iter().map(|cause| cause.sentence()).collect::<Vec<_>>().join("；")
            .replace("已达订阅用量上限", "订阅额度已达上限（订阅用量上限）");
        Self {
            resume_at_ms: decision.earliest_ms.map(|at| at.saturating_add(250)),
            notice: match decision.earliest_ms.and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis) {
                Some(at) => format!("当前没有可用模型：{reasons}；预计 {} 恢复。本轮已结束。", at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M %Z")),
                None => format!("当前没有可用模型：{reasons}；没有可确认的恢复时间。本轮已结束。"),
            },
        }
    }

    pub fn encode(&self) -> String {
        format!("{}{}", Self::MARKER, serde_json::to_string(self).expect("availability serializes"))
    }

    pub fn parse(text: &str) -> Option<Self> {
        let (_, payload) = text.split_once(Self::MARKER)?;
        serde_json::Deserializer::from_str(payload).into_iter::<Self>().next()?.ok()
    }

    pub fn decision(&self, current: &super::objective::ObjectiveSnapshot, root: &str) -> anyhow::Result<super::objective::DecisionEnvelope> {
        use super::objective::{DecisionRouter, RouteSignal, RecoveryDomain, DecisionType, ObjectiveStatus};
        let mut decision = DecisionRouter::route(current, RouteSignal::CapabilityRestored {
            domain: RecoveryDomain::Chat,
            reason: "no_model_available".into(),
            next_observation_at: self.resume_at_ms.unwrap_or_default(),
            resume_cursor: Some(root.into()),
        })?;
        decision.failure_signature = None;
        decision.status = ObjectiveStatus::Failed;
        decision.decision_type = DecisionType::FailedInternal;
        decision.remediation_id = None;
        decision.next_observation_at = None;
        decision.recovery_owner = None;
        decision.next_action_authorized = false;
        Ok(decision)
    }
}

// BillingHold embeds the endpoint name in a local budget refusal. Only
// interpret a number in a status position, never inside an ID or a reset time.
fn is_payment_failure(lower: &str) -> bool {
    let reason = lower.trim_start();
    if reason.starts_with("daily_budget_exhausted:") || reason.starts_with("subscription_quota_cap:") {
        return false;
    }
    let status = ["http ", "chatgpt 后端请求失败（", "后端请求失败（"]
        .into_iter()
        .find_map(|prefix| reason.strip_prefix(prefix))
        .unwrap_or(reason)
        .trim_start();
    status.strip_prefix("402").is_some_and(|rest| {
        rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with([':', '：', '）'])
    }) || reason.contains("insufficient_balance") || reason.contains("insufficient balance")
}

/// Older versions persisted prose mixed with raw provider diagnostics. Only
/// carry recognizable reasons forward; never show the raw response body.
pub(crate) fn plain_model_wait(notice: &str) -> String {
    if let Some(plain) = notice.strip_prefix("m329:") { return plain.to_owned(); }
    let parts = notice.trim_start_matches("当前没有可用模型：").split(['；', '。']);
    let mut summaries = Vec::new();
    for part in parts {
        let lower = part.to_ascii_lowercase();
        let label = [("chatgpt", "ChatGPT"), ("deepseek", "DeepSeek"), ("openrouter", "OpenRouter"), ("openai", "OpenAI")]
            .into_iter().find(|(key, _)| lower.trim_start().starts_with(key)).map(|(_, label)| label);
        if let Some(label) = label {
            let detail = lower.trim_start()[label.len()..].trim_start_matches([' ', ':', '：']);
            // exhausted_error stored attempts as "label / model：reason"
            // or "label / model（reason）". Model IDs may contain '/' or ':'.
            let detail = detail.strip_prefix("/ ")
                .and_then(|attempt| attempt.split_once(['：', '（']))
                .map_or(detail, |(_, reason)| reason);
            let reason = if lower.contains("余额不足") || is_payment_failure(detail) {
                "余额不足，充值后自动继续"
            } else if lower.contains("今日预算") || lower.contains("daily_budget_exhausted") {
                "今日预算已用完，可在设置中提高上限"
            } else if lower.contains("上限") || lower.contains("subscription_quota_cap") {
                "订阅用量已达上限，可在设置中调整上限"
            } else if lower.contains("未配置") || lower.contains("credential") || lower.contains("auth_missing") {
                "缺少可用凭据，配置后自动继续"
            } else if lower.contains("时段") {
                "不在允许使用时段"
            } else {
                "暂时无法连接"
            };
            summaries.push(format!("{label} {reason}"));
        }
    }
    summaries.dedup();
    if summaries.is_empty() { "当前没有可用模型；可检查模型设置".into() } else { summaries.join("；") }
}

impl ActiveRouteState {
    pub fn from_plan(plan: RouteCandidatePlan) -> Self {
        Self::from_plan_with_health(plan, shared_endpoint_health().clone())
    }

    pub fn from_plan_with_health(plan: RouteCandidatePlan, health: EndpointHealthRegistry) -> Self {
        assert!(
            !plan.candidates.is_empty(),
            "route candidate plan must contain a primary"
        );
        let preferred_index = match plan.initial_selection {
            InitialRouteSelection::Preferred => 0,
            InitialRouteSelection::HealthAware => plan
                .candidates
                .iter()
                .position(|candidate| health.is_available(&candidate.endpoint_name))
                .unwrap_or(0),
        };
        // CF-QUOTA: an endpoint that has reached its window cap hands the turn
        // to the next usable candidate — whichever selection mode put it first.
        // This is a preference change, not a health failure: the endpoint stays
        // healthy, so the very next turn (rebuilt from a fresh ledger read)
        // returns to it as soon as the window resets.
        let quota_notice = plan
            .quota_notice(&plan.candidates[preferred_index].endpoint_name)
            .map(str::to_string);
        let keep_notice = plan.quota_keep_notice.clone();
        let current_index = if quota_notice.is_some() {
            let quota_skips = &plan.quota_skips;
            plan.candidates
                .iter()
                .enumerate()
                .skip(preferred_index + 1)
                .find(|(_, candidate)| {
                    health.is_available(&candidate.endpoint_name)
                        // M152/R2：留余量的落点必须真的能用。没有凭据的端点在这里
                        // 就被排除，否则它只会在传输层变成 AUTH_MISSING，连败几次
                        // 之后把整轮任务结束掉。
                        && candidate.has_usable_credential()
                        && quota_skips
                            .iter()
                            .all(|(name, _)| name != &candidate.endpoint_name)
                })
                .map(|(index, _)| index)
                .unwrap_or(preferred_index)
        } else {
            preferred_index
        };
        let initial_route_change = if current_index > 0 {
            Some(RouteChange {
                from_endpoint: plan.candidates[0].endpoint_name.clone(),
                from_model: plan.candidates[0].model_id.clone(),
                to_endpoint: plan.candidates[current_index].endpoint_name.clone(),
                to_model: plan.candidates[current_index].model_id.clone(),
                reason: quota_notice
                    .clone()
                    .unwrap_or_else(|| "端点处于临时冷却期".into()),
                kind: if quota_notice.is_some() {
                    RouteChangeKind::QuotaCap
                } else {
                    RouteChangeKind::Unavailable
                },
            })
        } else {
            // M152/R1：没有可用的留余量落点时留在首选端点上，但要说明原因。
            keep_notice
                .filter(|_| preferred_index == 0)
                .map(|notice| RouteChange {
                    from_endpoint: plan.candidates[0].endpoint_name.clone(),
                    from_model: plan.candidates[0].model_id.clone(),
                    to_endpoint: plan.candidates[0].endpoint_name.clone(),
                    to_model: plan.candidates[0].model_id.clone(),
                    reason: notice,
                    kind: RouteChangeKind::QuotaCap,
                })
        };
        Self {
            inner: Arc::new(Mutex::new(ActiveRouteInner {
                candidates: plan.candidates,
                sticky: plan.sticky,
                current_index,
                failed_indices: HashSet::new(),
                failures: Vec::new(),
                initial_route_change,
                usage_skips: Vec::new(),
                usage_settings: None,
                overload_streak: 0,
            })),
            health,
        }
    }

    pub fn attach_usage_settings(&self, settings: Arc<tokio::sync::RwLock<crate::config::settings::Settings>>) {
        self.inner.lock().expect("active route mutex poisoned").usage_settings = Some(settings);
    }

    /// M279 / R2: the live settings handle, so the transport can read the
    /// per-endpoint daily caps at the moment it is about to send.
    pub(crate) fn usage_settings(
        &self,
    ) -> Option<Arc<tokio::sync::RwLock<crate::config::settings::Settings>>> {
        self.inner
            .lock()
            .expect("active route mutex poisoned")
            .usage_settings
            .clone()
    }

    /// Called before every POST, including retries; waits are not failures.
    pub async fn admit_usage_window(&self, cancel: Option<&AtomicBool>, ignore_windows: bool, events: Option<&dyn crate::agent::events::EventSink>) -> Result<Option<RouteChange>, String> {
        self.admit_availability(cancel, ignore_windows, events, false).await
    }

    pub(crate) async fn admit_model_availability(&self, cancel: Option<&AtomicBool>, ignore_windows: bool, events: Option<&dyn crate::agent::events::EventSink>) -> Result<Option<RouteChange>, String> {
        self.admit_availability(cancel, ignore_windows, events, true).await
    }

    async fn admit_availability(&self, cancel: Option<&AtomicBool>, ignore_windows: bool, events: Option<&dyn crate::agent::events::EventSink>, durable_wait: bool) -> Result<Option<RouteChange>, String> {
        let settings = self.inner.lock().expect("active route mutex poisoned").usage_settings.clone();
        let Some(settings) = settings else { return Ok(None); };
        let mut wait_notified = false;
        loop {
            if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst)) { return Err("cancelled".into()); }
            let config = settings.read().await.clone();
            super::daily_spend_live::refresh(&config, false).await;
            let now = super::usage_windows::now_ms();
            if !durable_wait && config.model_usage_windows.is_empty() && config.endpoint_usage_windows.is_empty()
                && !self.inner.lock().expect("active route mutex poisoned").candidates.iter().any(|route| config.endpoint_is_subscription(&route.endpoint_name) || config.endpoint_daily_spend_cap(&route.endpoint_name).is_some() || config.endpoint_is_usd_billed(&route.endpoint_name)) { return Ok(None); }
            let delay = {
            let mut inner = self.inner.lock().expect("active route mutex poisoned");
            let from = inner.candidates[inner.current_index].clone();
            let mut next_available = None;
            let mut skipped = Vec::new();
            // CF-WINDOW-R4/R5：换模型和等待都要如实说出原因，所以分开记两类。
            let mut window_blocked: Vec<String> = Vec::new();
            let mut quota_blocked: Vec<String> = Vec::new();
            // M212：按端点的每日人民币预算用完了，和订阅额度一样是"会自己好"
            // 的等待理由，但原因文案不同（明天 0 点重置）。
            let mut spend_blocked: Vec<String> = Vec::new();
            // M234：仅仅因为上一轮的瞬时失败还在冷却、本轮没被尝试的端点。
            // 它既不是"这一轮失败了"，也不能静默消失——它是这条等待真正的起因。
            let mut transient_blocked: Vec<String> = Vec::new();
            // M86：等待说明要列出**全部**原因（时段、额度、缺凭据）与最早可用时间。
            let mut causes: Vec<super::usage_windows::WaitCause> = Vec::new();
            let first = inner.sticky.then_some(inner.current_index);
            let indices = first.into_iter().chain((0..inner.candidates.len()).filter(|index| Some(*index) != first));
            let selected = indices.into_iter().find_map(|index| {
                let route = &inner.candidates[index];
                let label = endpoint_label(&route.endpoint_name);
                if inner.failed_indices.contains(&index) { return None; }
                // M234：冷却中的端点是一条**会被时间治好**的原因，不是"没有这条路"。
                // 静默跳过会让整条等待退化成别的端点的额度/预算重置时间。
                if let Some(remaining) = self.health.cooldown_remaining(&route.endpoint_name) {
                    use super::usage_windows::WaitCauseKind;
                    let until = now.saturating_add(remaining.as_millis() as i64);
                    skipped.push(RouteAttemptSnapshot {
                        endpoint: route.endpoint_name.clone(),
                        model: route.model_id.clone(),
                        status: "skipped".into(),
                        failure_code: Some(format!("endpoint_cooldown:{}", serde_json::json!({"until_ms": until}))),
                        ..Default::default()
                    });
                    causes.push(super::usage_windows::WaitCause::new(
                        label,
                        WaitCauseKind::Transient,
                        Some(until),
                    ));
                    if !transient_blocked.contains(&route.endpoint_name) {
                        transient_blocked.push(route.endpoint_name.clone());
                    }
                    return None;
                }
                let window_cause = route.unavailable_cause(&config, now, ignore_windows);
                let blocking: Vec<super::usage_windows::WaitCause> = window_cause.into_iter().collect();
                if !blocking.is_empty() {
                    use super::usage_windows::WaitCauseKind;
                    for cause in blocking {
                        let code = match cause.kind {
                            WaitCauseKind::MissingCredential => "route_prefilter:missing_credential".to_string(),
                            WaitCauseKind::UsageWindow => {
                                window_blocked.push(route.model_id.clone());
                                format!("outside_usage_window:{}", serde_json::json!({"rule":super::usage_windows::effective_rule(&config, &route.endpoint_name, &route.model_id),"next_available_ms":cause.until_ms}))
                            }
                            WaitCauseKind::QuotaCap => {
                                // M267/R5：写明是哪个窗口、多少用量、上限多少、什么时候重置，
                                // 不要只留一句“已达订阅用量上限”——那样用户无法判断该等到何时。
                                let ledger = super::quota_cap::shared_quota_ledger();
                                let breach = ledger.subscription_exhaustion(&route.endpoint_name, &route.base_url, now);
                                let reset = cause
                                    .until_ms
                                    .and_then(chrono::DateTime::from_timestamp_millis)
                                    .map(|at| {
                                        format!(
                                            "，{} 重置",
                                            at.with_timezone(&chrono_tz::Asia::Shanghai)
                                                .format("%m-%d %H:%M")
                                        )
                                    })
                                    .unwrap_or_default();
                                quota_blocked.push(match breach {
                                    Some(breach) => format!(
                                        "{} 本{}已用 {}%（上限 {}%）{reset}",
                                        route.model_id,
                                        breach.window_label(),
                                        breach.used_percent,
                                        breach.cap_percent
                                    ),
                                    None => format!("{} 已达订阅用量上限{reset}", route.model_id),
                                });
                                format!("subscription_quota_cap:{}", serde_json::json!({
                                    "resets_at_ms":cause.until_ms,
                                    "window":breach.map(|b| b.window.label()),
                                    "used_percent":breach.map(|b| b.used_percent),
                                    "cap_percent":breach.map(|b| b.cap_percent),
                                    "source":breach.map(|b| b.source.label()),
                                }))
                            }
                            WaitCauseKind::Transient => unreachable!("transient causes are added only after route exhaustion"),
                            WaitCauseKind::MonthlySpendCap => {
                                quota_blocked.push(cause.sentence());
                                format!("monthly_spend_cap:{}", serde_json::json!({"resets_at_ms":cause.until_ms}))
                            }
                            WaitCauseKind::DailySpendCap => {
                                spend_blocked.push(super::quota_cap::daily_spend::display_name(&route.endpoint_name));
                                let spend = config.endpoint_daily_spend_cap(&route.endpoint_name).unwrap_or_default();
                                let status = super::quota_cap::daily_spend::status_for(&route.endpoint_name, &spend, now);
                                format!("daily_spend_cap:{}", serde_json::json!({"spent":status.spent_cny,"cap":status.cap_cny,"resets_at_ms":cause.until_ms}))
                            }
                        };
                        if let Some(next) = cause.until_ms { next_available = Some(next_available.map_or(next, |old: i64| old.min(next))); }
                        skipped.push(RouteAttemptSnapshot { endpoint: route.endpoint_name.clone(), model: route.model_id.clone(), status: "skipped".into(), failure_code: Some(code), ..Default::default() });
                        causes.push(cause);
                    }
                    return None;
                }
                Some(index)
            });
            for skip in skipped {
                if !inner.usage_skips.iter().any(|old| old == &skip) { inner.usage_skips.push(skip); }
            }
            let blocked_causes = |window_blocked: &[String], quota_blocked: &[String], spend_blocked: &[String], next_available: Option<i64>| {
                let resume = next_available
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|at| at.with_timezone(&chrono_tz::Asia::Shanghai).format("%m-%d %H:%M").to_string());
                let mut causes: Vec<String> = Vec::new();
                if !window_blocked.is_empty() {
                    causes.push(format!(
                        "{} 不在允许使用时段{}",
                        window_blocked.join("、"),
                        resume.as_deref().map(|clock| format!("，{clock} 起可用")).unwrap_or_default()
                    ));
                }
                if !quota_blocked.is_empty() {
                    causes.push(quota_blocked.join("；"));
                }
                if !spend_blocked.is_empty() {
                    causes.push(format!(
                        "{} 今日预算已用完{}",
                        spend_blocked.join("、"),
                        resume.as_deref().map(|clock| format!("，{clock} 后继续")).unwrap_or_default()
                    ));
                }
                causes
            };
            if let Some(index) = selected {
                inner.current_index = index;
                let to = inner.candidates[index].clone();
                return Ok((from.endpoint_name != to.endpoint_name || from.model_id != to.model_id).then(|| RouteChange {
                    from_endpoint: from.endpoint_name.clone(), from_model: from.model_id,
                    to_endpoint: to.endpoint_name.clone(), to_model: to.model_id.clone(),
                    reason: format!(
                        "已切到 {}{}",
                        to.model_id,
                        blocked_causes(&window_blocked, &quota_blocked, &spend_blocked, next_available)
                            .first()
                            .map(|cause| format!("：{cause}"))
                            .unwrap_or_default()
                    ),
                    kind: RouteChangeKind::QuotaCap,
                }));
            }
            // CF-WINDOW-R5 / M86：判定"该等"还是"该报错"。时间会让时段到点、
            // 让额度重置；缺凭据不会自己好，所以它只作为原因出现，不构成等待。
            if durable_wait && !inner.failures.is_empty() {
                let reason = inner.failures.last().map(|(_, _, reason)| reason.clone()).unwrap_or_default();
                drop(inner);
                return Err(self.exhausted_error(&reason));
            }
            let decision = super::usage_windows::availability_decision(causes);
            if durable_wait && !decision.causes.is_empty() {
                let transient_until = decision.causes.iter().filter(|cause| cause.kind == super::usage_windows::WaitCauseKind::Transient).filter_map(|cause| cause.until_ms).max();
                let restricted_at = decision.causes.iter().filter(|cause| cause.kind != super::usage_windows::WaitCauseKind::Transient).filter_map(|cause| cause.until_ms).min();
                let unavailable = ModelUnavailable::from_decision(decision);
                if !transient_blocked.is_empty() {
                    let mut payload = serde_json::to_value(&unavailable).expect("availability serializes");
                    // Only this local admission branch owns the health registry deadline.
                    payload["notice"] = serde_json::json!(format!("m329:{}", unavailable.notice));
                    payload["transient_endpoints"] = serde_json::json!(transient_blocked);
                    payload["restriction_resume_at_ms"] = serde_json::json!(restricted_at);
                    payload["transient_not_before_ms"] = serde_json::json!(transient_until);
                    return Err(format!("{}{}", ModelUnavailable::MARKER, payload));
                }
                return Err(unavailable.encode());
            }
            if !decision.causes.is_empty() && decision.causes.iter().all(|cause| cause.kind == super::usage_windows::WaitCauseKind::MissingCredential) {
                // 例如全部候选都没配凭据：等也不会变好，交给原有的传输层错误
                // 与失败说明，不在这里空转。
                return Ok(None);
            }
            if !wait_notified {
                if let Some(events) = events {
                    let mut origins: Vec<&str> = Vec::new();
                    if !window_blocked.is_empty() { origins.push("outside_usage_window"); }
                    if !quota_blocked.is_empty() { origins.push("subscription_quota_cap"); }
                    if !spend_blocked.is_empty() { origins.push("daily_spend_cap"); }
                    if decision.causes.iter().any(|cause| cause.kind == super::usage_windows::WaitCauseKind::MissingCredential) { origins.push("missing_credential"); }
                    // 会话里显示的就是 reason：全部原因 + 最早可用时间 + 这不
                    // 是技术失败。label 是短标签，界面用 reason 那一行。
                    let _ = &from;
                    events.emit(crate::openrouter::types::StreamEvent::TransportRetry { label: "模型使用时段等待".into(), attempt: 0, max_attempts: 0, delay_ms: 1000, reason: format!("{}（来源：{}）", decision.notice, origins.join(" + ")) });
                }
                wait_notified = true;
            }
            decision.earliest_ms.map(|next| (next - now).clamp(1, 1000) as u64).unwrap_or(1000)
            };
            drop(config);
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }

    pub fn current(&self) -> RouteCandidate {
        let inner = self.inner.lock().expect("active route mutex poisoned");
        inner.candidates[inner.current_index].clone()
    }

    /// Secret-free, immutable route identity used by the provider write-ahead
    /// ledger. Credential refs, inline API keys, and base URLs are excluded.
    pub fn candidate_identity_snapshot(&self) -> Vec<(String, String)> {
        let inner = self.inner.lock().expect("active route mutex poisoned");
        inner
            .candidates
            .iter()
            .map(|candidate| (candidate.endpoint_name.clone(), candidate.model_id.clone()))
            .collect()
    }

    /// U30: is there a *different* endpoint this run could move to right now?
    ///
    /// Deliberately the same predicate [`Self::advance_after_failure`] uses —
    /// forward-only, not already failed, and not inside the endpoint cooldown —
    /// so "a fallback is available" can never disagree with what advancing
    /// would actually do. A `fixed` plan holds exactly the model the user
    /// pinned, so this is `false` there and a pinned model is never swapped out.
    fn candidate_available(&self, inner: &ActiveRouteInner, index: usize) -> bool {
        let route = &inner.candidates[index];
        if inner.failed_indices.contains(&index) || !self.health.is_available(&route.endpoint_name)
            || !route.has_usable_credential() { return false; }
        let Some(settings) = &inner.usage_settings else { return true; };
        // Fail closed while settings are being edited; admission rechecks before POST.
        let Ok(config) = settings.try_read() else { return false; };
        route.unavailable_cause(&config, super::usage_windows::now_ms(), false).is_none()
    }

    pub fn has_available_fallback(&self) -> bool {
        let inner = self.inner.lock().expect("active route mutex poisoned");
        ((inner.current_index + 1)..inner.candidates.len())
            .any(|index| self.candidate_available(&inner, index))
    }

    /// Count only consecutive overloads on the current route, across complete calls.
    pub fn is_overload(reason: &str) -> bool {
        let lower = reason.to_ascii_lowercase();
        !super::model_transport::is_quota_exhausted(reason)
            && !lower.contains("circuit_open")
            && (lower.contains("overloaded") || lower.contains("http 529")
                || lower.contains("http 503"))
    }

    pub fn overload_switch_due(&self, reason: &str) -> bool {
        let mut inner = self.inner.lock().expect("active route mutex poisoned");
        if Self::is_overload(reason) {
            inner.overload_streak = inner.overload_streak.saturating_add(1);
            inner.overload_streak >= 2
        } else {
            inner.overload_streak = 0;
            true
        }
    }

    pub fn take_initial_route_change(&self) -> Option<RouteChange> {
        self.inner
            .lock()
            .expect("active route mutex poisoned")
            .initial_route_change
            .take()
    }

    pub fn advance_after_failure(&self, reason: &str) -> Option<RouteChange> {
        let mut inner = self.inner.lock().expect("active route mutex poisoned");
        let from_index = inner.current_index;
        let from = inner.candidates[from_index].clone();
        inner.failed_indices.insert(from_index);
        inner.failures.push((
            from.endpoint_name.clone(),
            from.model_id.clone(),
            reason.to_string(),
        ));
        // U30: every class that permits endpoint failover — unreachable, model
        // gone, sign-in expired, rate limited, quota used up — also puts this
        // endpoint into the cooldown, so the task does not keep hammering a
        // preferred endpoint whose quota is spent before it resets.
        if classify_provider_failure(reason).permits_endpoint_failover() {
            self.health.mark_unavailable(&from.endpoint_name);
        }

        let next_index = ((from_index + 1)..inner.candidates.len())
            .find(|index| self.candidate_available(&inner, *index))?;
        inner.overload_streak = 0;
        let to = inner.candidates[next_index].clone();
        inner.current_index = next_index;
        Some(RouteChange {
            from_endpoint: from.endpoint_name,
            from_model: from.model_id,
            to_endpoint: to.endpoint_name,
            to_model: to.model_id,
            reason: reason.to_string(),
            kind: RouteChangeKind::Unavailable,
        })
    }

    pub(super) fn subscription_cooldown(&self) -> Option<Duration> {
        let inner = self.inner.lock().expect("active route mutex poisoned");
        let route = &inner.candidates[inner.current_index];
        if inner.candidates.len() != 1 || route.api_style != ApiStyle::Chatgpt
            || inner.failed_indices.contains(&inner.current_index) { return None; }
        self.health.cooldown_remaining(&route.endpoint_name)
    }

    pub fn record_current_failure(&self, reason: &str) {
        // A recoverable saturation is not an exhausted candidate. The durable
        // provider episode already owns the retry time; keep preflight eligible.
        if Self::is_overload(reason) { return; }
        let mut inner = self.inner.lock().expect("active route mutex poisoned");
        let current_index = inner.current_index;
        let current = inner.candidates[current_index].clone();
        inner.failed_indices.insert(current_index);
        if inner
            .failures
            .last()
            .is_none_or(|(endpoint, _, _)| endpoint != &current.endpoint_name)
        {
            inner.failures.push((
                current.endpoint_name.clone(),
                current.model_id,
                reason.to_string(),
            ));
        }
        if classify_provider_failure(reason).permits_endpoint_failover() {
            self.health.mark_unavailable(&current.endpoint_name);
        }
    }

    pub fn mark_current_success(&self) {
        self.inner.lock().expect("active route mutex poisoned").overload_streak = 0;
        let current = self.current();
        self.health.mark_success(&current.endpoint_name);
    }

    pub fn attempt_snapshots(&self, succeeded: bool) -> Vec<RouteAttemptSnapshot> {
        let inner = self.inner.lock().expect("active route mutex poisoned");
        let mut attempts = inner
            .failures
            .iter()
            .map(|(endpoint, model, reason)| RouteAttemptSnapshot {
                endpoint: endpoint.clone(),
                model: model.clone(),
                status: "failed".into(),
                failure_code: Some(failure_code(reason).into()),
                // M210/R3：致命错误必须留下服务方状态码与脱敏摘要。
                provider_status: provider_status(reason),
                failure_summary: failure_summary(reason),
            })
            .collect::<Vec<_>>();
        attempts.extend(inner.usage_skips.clone());
        if succeeded {
            let current = &inner.candidates[inner.current_index];
            attempts.push(RouteAttemptSnapshot {
                endpoint: current.endpoint_name.clone(),
                model: current.model_id.clone(),
                status: "succeeded".into(),
                failure_code: None,
                provider_status: None,
                failure_summary: None,
            });
        }
        attempts
    }

    pub fn primary_failure_reason(&self) -> Option<String> {
        self.inner.lock().expect("active route mutex poisoned")
            .failures.first().map(|(_, _, reason)| reason.clone())
    }

    pub(crate) fn model_wait_error(&self, final_reason: &str) -> String {
        use super::usage_windows::WaitCauseKind;
        let inner = self.inner.lock().expect("active route mutex poisoned");
        let config = inner.usage_settings.as_ref().and_then(|s| s.try_read().ok());
        let defaults = crate::config::settings::Settings::default();
        let config = config.as_deref().unwrap_or(&defaults);
        let now = super::usage_windows::now_ms();
        let mut details = Vec::new();
        let mut reset = None;
        let mut seen = std::collections::HashSet::new();
        for (index, route) in inner.candidates.iter().enumerate() {
            if !seen.insert(&route.endpoint_name) { continue; }
            let label = endpoint_label(&route.endpoint_name);
            let failure = inner.failures.iter().rev().find(|(endpoint, model, _)| endpoint == &route.endpoint_name && model == &route.model_id)
                .map(|(_, _, reason)| reason.as_str()).unwrap_or(if index == inner.current_index { final_reason } else { "" });
            let normalized = failure.to_ascii_lowercase();
            let (reason, at) = if is_payment_failure(&normalized) {
                ("余额不足，充值后自动继续", None)
            } else if normalized.contains("daily_budget_exhausted") {
                ("今日预算已用完，可在设置中提高上限", failure_reset_ms(failure, "daily_budget_exhausted:").or_else(|| super::quota_cap::daily_spend::next_reset_ms(now)))
            } else if normalized.contains("subscription_quota_cap") {
                ("订阅用量已达上限，可在设置中调整上限", failure_reset_ms(failure, "subscription_quota_cap:"))
            } else if let Some(cause) = route.unavailable_cause(config, now, false) {
                let reason = match cause.kind {
                    WaitCauseKind::DailySpendCap => "今日预算已用完，可在设置中提高上限",
                    WaitCauseKind::MonthlySpendCap => "本月预算已用完，可在设置中提高上限",
                    WaitCauseKind::QuotaCap => "订阅用量已达上限，可在设置中调整上限",
                    WaitCauseKind::MissingCredential => "缺少可用凭据，配置后自动继续",
                    WaitCauseKind::UsageWindow => "不在允许使用时段",
                    WaitCauseKind::Transient => "暂时无法连接",
                };
                (reason, cause.until_ms)
            } else if normalized.contains("credential") || normalized.contains("auth_missing") {
                ("缺少可用凭据，配置后自动继续", None)
            } else {
                ("暂时无法连接", None)
            };
            if let Some(at) = at.filter(|at| *at > now) { reset = Some(reset.map_or(at, |old: i64| old.min(at))); }
            details.push(format!("{label} {reason}"));
        }
        // The marker identifies a notice constructed only from fixed copy and configured labels.
        let wait = ModelUnavailable { resume_at_ms: reset.map(|at| at.saturating_add(250)), notice: format!("m329:当前没有可用模型：{}", details.join("；")) };
        let current = &inner.candidates[inner.current_index];
        if final_reason.starts_with(TRANSIENT_IO)
            && current.unavailable_cause(config, now, false).is_none()
        {
            let mut payload = serde_json::to_value(&wait).expect("availability serializes");
            payload["transient_endpoints"] = serde_json::json!([current.endpoint_name]);
            payload["transient_not_before_ms"] = serde_json::json!(wait.resume_at_ms);
            return format!("{}{}", ModelUnavailable::MARKER, payload);
        }
        wait.encode()
    }

    pub fn exhausted_error(&self, final_reason: &str) -> String {
        // Re-evaluate live restrictions: headers can update quota in the middle
        // of a turn, before any admission skip was recorded.
        {
            let inner = self.inner.lock().expect("active route mutex poisoned");
            let config = inner.usage_settings.as_ref().and_then(|settings| settings.try_read().ok());
            let default_config = crate::config::settings::Settings::default();
            let config = config.as_deref().unwrap_or(&default_config);
            let now = super::usage_windows::now_ms();
            let mut transient = Vec::new();
            let causes: Vec<_> = inner.candidates.iter().filter_map(|route| {
                if let Some(cause) = route.unavailable_cause(config, now, false) { return Some(cause); }
                let reason = inner.failures.iter().rev().find(|(endpoint, model, _)| endpoint == &route.endpoint_name && model == &route.model_id)
                    .map(|(_, _, reason)| reason.as_str())
                    .or_else(|| (route.endpoint_name == inner.candidates[inner.current_index].endpoint_name).then_some(final_reason));
                if reason.is_some_and(is_transient_failure) {
                    if !transient.contains(&route.endpoint_name) { transient.push(route.endpoint_name.clone()); }
                    return Some(super::usage_windows::WaitCause::new(endpoint_label(&route.endpoint_name), super::usage_windows::WaitCauseKind::Transient, Some(now + 60_000)));
                }
                None
            }).collect();
            if !causes.is_empty() {
                let mut unavailable = ModelUnavailable::from_decision(super::usage_windows::availability_decision(causes));
                let missing_only = inner.candidates.iter().all(|route|
                    route.unavailable_cause(config, now, false)
                        .is_some_and(|cause| cause.kind == super::usage_windows::WaitCauseKind::MissingCredential));
                if missing_only {
                    unavailable.resume_at_ms = Some(now.saturating_add(30 * 60_000));
                    unavailable.notice = "当前没有可用模型：未配置。请配置可用端点；系统自动重试/自愈：30 分钟后重新检查配置。".into();
                } else if unavailable.resume_at_ms.is_none() {
                    unavailable.resume_at_ms = Some(now.saturating_add(60_000));
                }
                if !transient.is_empty() {
                    unavailable.notice.push_str("目标与失败证据已保留；系统将按退避策略重新观测可用路由。");
                    let attempts = inner.candidates.iter().filter_map(|candidate| {
                        if let Some(skip) = inner.usage_skips.iter().find(|skip| skip.endpoint == candidate.endpoint_name && skip.failure_code.as_deref().is_some_and(|code| code.starts_with("outside_usage_window:"))) {
                            return Some(format!("{} / {} 不在允许使用时段，等待可用", endpoint_label(&skip.endpoint), skip.model));
                        }
                        inner.failures.iter().find(|(endpoint, model, _)| endpoint == &candidate.endpoint_name && model == &candidate.model_id)
                            .map(|(_, _, reason)| format!("{} / {}：{}", endpoint_label(&candidate.endpoint_name), candidate.model_id, failure_summary(reason).unwrap_or_default()))
                    }).collect::<Vec<_>>();
                    if !attempts.is_empty() { unavailable.notice.push_str(&format!("；{}", attempts.join("；"))); }
                    let current = &inner.candidates[inner.current_index];
                    unavailable.notice.push_str(&format!("；{} / {}：{}", endpoint_label(&current.endpoint_name), current.model_id, failure_summary(final_reason).unwrap_or_default()));
                    let mut payload = serde_json::to_value(&unavailable).expect("availability serializes");
                    payload["transient_endpoints"] = serde_json::json!(transient);
                    payload["restriction_resume_at_ms"] = serde_json::json!(inner.candidates.iter()
                        .filter_map(|route| route.unavailable_cause(config, now, false))
                        .filter_map(|cause| cause.until_ms).min().map(|at| at + 250));
                    return format!("{}{}", ModelUnavailable::MARKER, payload);
                }
                return unavailable.encode();
            }
        }
        let mut inner = self.inner.lock().expect("active route mutex poisoned");
        let current = inner.candidates[inner.current_index].clone();
        if inner
            .failures
            .last()
            .is_none_or(|(endpoint, _, _)| endpoint != &current.endpoint_name)
        {
            inner.failures.push((
                current.endpoint_name,
                current.model_id,
                final_reason.to_string(),
            ));
        }
        let now = super::usage_windows::now_ms();
        let categorized = inner.candidates.iter().filter_map(|candidate| {
            inner.failures.iter().find(|(endpoint, model, _)|
                endpoint == &candidate.endpoint_name && model == &candidate.model_id)
                .and_then(|(_, _, reason)| failure_wait_summary(reason, now))
                .map(|(summary, resume)| (endpoint_label(&candidate.endpoint_name), summary, resume))
        }).collect::<Vec<_>>();
        if categorized.len() == inner.candidates.len() && !categorized.is_empty() {
            let resume_at_ms = categorized.iter().map(|(_, _, resume)| *resume).min();
            let details = categorized.iter().map(|(endpoint, summary, _)| format!("{endpoint}：{summary}")).collect::<Vec<_>>().join("；");
            return ModelUnavailable {
                resume_at_ms,
                notice: format!("当前没有可用模型：{details}。可充值或配置可用端点；有明确恢复时间的额度将在重置后自动继续，其他端点由系统自动重试/自愈进行低频检查。"),
            }.encode();
        }
        let primary = inner.failures.first().map(|(_, _, reason)| concise_reason(reason))
            .unwrap_or_else(|| concise_reason(final_reason));
        // M210/R2：所有候选都只给出致命错误时，没有「到点就好」的原因，但这仍然
        // 是「没有可用模型」，不是「需要用户换个做法」。用 5 分钟窗口继续，并把
        // 服务方原因（脱敏）写进那句人话里。
        let all_fatal = !inner.failures.is_empty()
            && inner.failures.iter().all(|(_, _, reason)| failure_code(reason) == "PROVIDER_FATAL");
        let attempts = inner.candidates.iter().filter_map(|candidate| {
            let label = format!("{} / {}", endpoint_label(&candidate.endpoint_name), candidate.model_id);
            if let Some((_, _, reason)) = inner.failures.iter().find(|(endpoint, model, _)|
                endpoint == &candidate.endpoint_name && model == &candidate.model_id) {
                return Some(format!("{label}（{}）", concise_reason(reason)));
            }
            inner.usage_skips.iter().find(|skip| skip.endpoint == candidate.endpoint_name
                && skip.model == candidate.model_id).map(|skip| {
                let next = skip.failure_code.as_deref()
                    .and_then(|code| code.strip_prefix("outside_usage_window:"))
                    .and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok())
                    .and_then(|data| data["next_available_ms"].as_i64())
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|at| at.with_timezone(&chrono_tz::Asia::Shanghai).format("%m-%d %H:%M").to_string());
                format!("{label}（不在允许使用时段，已跳过{}）",
                    next.map(|clock| format!("，{clock} 起可用")).unwrap_or_default())
            })
        }).collect::<Vec<_>>().join("；");
        if all_fatal {
            let detail = if attempts.is_empty() { primary.clone() } else { attempts.clone() };
            let at = super::usage_windows::now_ms().saturating_add(super::usage_windows::model_wait::FATAL_RETRY_MS);
            return ModelUnavailable {
                resume_at_ms: Some(at),
                notice: format!(
                    "当前没有可用模型：{detail}。系统自动重试/自愈：5 分钟后重新检查凭据、使用时段和用户额度硬上限，继续原任务。"
                ),
            }
            .encode();
        }
        format!(
            "首选端点失败：{primary}\n所有可用模型端点均不可用：{attempts}。目标与失败证据已保留；系统将按退避策略重新观测可用路由。"
        )
    }
}

pub(super) const TRANSIENT_IO: &str = "CF_TRANSIENT_IO:";

pub(crate) fn is_transient_failure(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    classify_provider_failure(reason) == ProviderFailureClass::TransportUnreachable
        || lower.contains("transport_")
        || (500..=599).any(|status| lower.contains(&format!("http {status}")))
}

fn failure_reset_ms(reason: &str, marker: &str) -> Option<i64> {
    let lower = reason.to_ascii_lowercase();
    let start = lower.find(marker)?;
    let payload = &reason[start + marker.len()..];
    serde_json::Deserializer::from_str(payload)
        .into_iter::<serde_json::Value>()
        .next()
        .and_then(Result::ok)
        .and_then(|value| value["resets_at_ms"].as_i64())
}

fn failure_wait_summary(reason: &str, now: i64) -> Option<(String, i64)> {
    let lower = reason.to_ascii_lowercase();
    let long_probe = now.saturating_add(30 * 60_000);
    if lower.contains("http 402")
        || lower.contains("402 payment required")
        || lower.contains("insufficient balance")
        || lower.contains("insufficient_balance")
    {
        return Some(("余额不足（需要充值）".into(), long_probe));
    }
    if lower.contains("daily_budget_exhausted") {
        let reset = failure_reset_ms(reason, "daily_budget_exhausted:").unwrap_or(long_probe);
        let clock = chrono::DateTime::from_timestamp_millis(reset)
            .map(|at| at.with_timezone(&chrono_tz::Asia::Shanghai).format("%m-%d %H:%M").to_string());
        return Some((format!("今日预算已用完{}", clock.map(|at| format!("，{at} 重置")).unwrap_or_default()), reset));
    }
    if lower.contains("credential_unavailable")
        || lower.contains("credential_access_required")
        || lower.contains("auth_missing")
    {
        return Some(("未配置".into(), long_probe));
    }
    if lower.contains("subscription_quota_cap") {
        let reset = failure_reset_ms(reason, "subscription_quota_cap:").unwrap_or(long_probe);
        let clock = chrono::DateTime::from_timestamp_millis(reset)
            .map(|at| at.with_timezone(&chrono_tz::Asia::Shanghai).format("%m-%d %H:%M").to_string());
        return Some((format!("订阅额度已达上限（订阅用量上限）{}", clock.map(|at| format!("，{at} 重置")).unwrap_or_default()), reset));
    }
    None
}

fn concise_reason(reason: &str) -> String {
    reason
        .lines()
        .next()
        .unwrap_or(reason)
        .chars()
        .take(160)
        .collect()
}

fn failure_code(reason: &str) -> &'static str {
    match classify_provider_failure(reason) {
        ProviderFailureClass::TransportUnreachable => "TRANSPORT_UNREACHABLE",
        ProviderFailureClass::EndpointUnavailable => "ENDPOINT_UNAVAILABLE",
        ProviderFailureClass::RateLimited => "RATE_LIMITED",
        ProviderFailureClass::AuthExpired => "AUTH_EXPIRED",
        ProviderFailureClass::CredentialUnavailable => "CREDENTIAL_UNAVAILABLE",
        ProviderFailureClass::QuotaExceeded => "QUOTA_EXCEEDED",
        ProviderFailureClass::ContextOverflow => "CONTEXT_OVERFLOW",
        ProviderFailureClass::VisionUnsupported => "IMAGE_INPUT_UNSUPPORTED",
        ProviderFailureClass::FieldUnsupported => "FIELD_UNSUPPORTED",
        ProviderFailureClass::Fatal => "PROVIDER_FATAL",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings::ApiStyle;
    use std::time::Duration;

    #[tokio::test]
    async fn usage_windows_same_endpoint_models_route_independently_and_audit_skip() {
        let mut plan = RouteCandidatePlan::new(route("synthetic", "pro"));
        plan.push_fallback(route("synthetic", "flash"));
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut settings = crate::config::settings::Settings::default();
        let blocked = super::super::usage_windows::UsageWindow {
            mode: "custom".into(), timezone: Some("UTC".into()), weekdays: vec![], periods: vec![],
            exclude_holidays: false, invert: false, calendar: Default::default(),
        };
        settings.model_usage_windows.insert(super::super::usage_windows::model_key("synthetic", "pro"), blocked);
        let live = Arc::new(tokio::sync::RwLock::new(settings));
        state.attach_usage_settings(live.clone());
        let change = state.admit_usage_window(None, false, None).await.unwrap().unwrap();
        assert_eq!(change.to_model, "flash");
        assert_eq!(state.current().model_id, "flash");
        assert!(state.attempt_snapshots(true).iter().any(|attempt| attempt.status == "skipped" && attempt.model == "pro" && attempt.failure_code.as_deref().unwrap().starts_with("outside_usage_window:")));
        live.write().await.model_usage_windows.get_mut(&super::super::usage_windows::model_key("synthetic", "pro")).unwrap().mode = "anytime".into();
        state.admit_usage_window(None, false, None).await.unwrap();
        assert_eq!(state.current().model_id, "pro", "restored preference on next request");
    }

    #[tokio::test]
    async fn usage_windows_wait_observes_live_config_without_health_failure() {
        let state = ActiveRouteState::from_plan_with_health(RouteCandidatePlan::new(route("synthetic", "pro")), EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut settings = crate::config::settings::Settings::default();
        let key = super::super::usage_windows::model_key("synthetic", "pro");
        let mut blocked = super::super::usage_windows::presets().remove("deepseek_off_peak").unwrap();
        blocked.mode = "custom".into(); blocked.weekdays.clear(); blocked.invert = false;
        settings.model_usage_windows.insert(key.clone(), blocked);
        let live = Arc::new(tokio::sync::RwLock::new(settings));
        state.attach_usage_settings(live.clone());
        let cloned = state.clone();
        let waiter = tokio::spawn(async move { cloned.admit_usage_window(None, false, None).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished(), "blocked request must wait");
        live.write().await.model_usage_windows.get_mut(&key).unwrap().mode = "anytime".into();
        assert!(tokio::time::timeout(Duration::from_secs(3), waiter).await.unwrap().unwrap().is_ok());
        assert!(state.health.is_available("synthetic"));
        assert!(state.inner.lock().unwrap().failed_indices.is_empty());
    }

    /// CF-WINDOW-R4：一轮进行中跨过时段边界。时钟注入到北京时间 08:59 的
    /// 官方闲时，请求直接放行；把时钟推过 09:00 边界后，**下一次**请求才换
    /// 模型（已发出的请求不中途掐断），会话与端点保持不变，换模型的原因写进
    /// 记录。
    #[tokio::test]
    async fn a_request_that_crosses_the_off_peak_boundary_switches_model_and_audits_why() {
        let _serial = crate::agent::usage_windows::clock_test_lock();
        let clock = |at: &str| {
            chrono::DateTime::parse_from_rfc3339(&format!("2026-10-13T{at}:00+08:00"))
                .unwrap()
                .timestamp_millis()
        };
        let mut plan = RouteCandidatePlan::new(route("deepseek", "deepseek-v4-pro"));
        plan.push_fallback(route("deepseek", "deepseek-flash"));
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut settings = crate::config::settings::Settings::default();
        let pro = crate::agent::usage_windows::model_key("deepseek", "deepseek-v4-pro");
        settings.model_usage_windows.insert(pro.clone(), crate::agent::usage_windows::presets().remove("deepseek_off_peak").unwrap());
        // 同一端点、同一供应商下的另一个模型任何时候都可用。
        settings.model_usage_windows.insert(
            crate::agent::usage_windows::model_key("deepseek", "deepseek-flash"),
            crate::agent::usage_windows::UsageWindow { mode: "anytime".into(), timezone: None, weekdays: vec![], periods: vec![], exclude_holidays: false, invert: false, calendar: Default::default() },
        );
        let live = Arc::new(tokio::sync::RwLock::new(settings));
        state.attach_usage_settings(live.clone());

        crate::agent::usage_windows::set_clock_override_ms(Some(clock("08:59")));
        assert!(state.admit_usage_window(None, false, None).await.unwrap().is_none(), "官方闲时不该换模型");
        assert_eq!(state.current().model_id, "deepseek-v4-pro");

        crate::agent::usage_windows::set_clock_override_ms(Some(clock("09:00")));
        let change = state.admit_usage_window(None, false, None).await.unwrap().expect("跨过边界后必须换模型");
        assert_eq!(change.from_model, "deepseek-v4-pro");
        assert_eq!(change.to_model, "deepseek-flash");
        assert_eq!(state.current().endpoint_name, "deepseek", "只换模型，不换会话/端点");
        assert!(change.reason.contains("deepseek-v4-pro") && change.reason.contains("deepseek-flash"), "{}", change.reason);

        let journal = state.attempt_snapshots(false);
        let skip = journal
            .iter()
            .find(|attempt| attempt.model == "deepseek-v4-pro" && attempt.status == "skipped")
            .expect("被时段挡下的模型必须有记录");
        let code = skip.failure_code.clone().unwrap_or_default();
        assert!(code.starts_with("outside_usage_window:"), "{code}");
        assert!(code.contains("next_available_ms") && code.contains("\"mode\":\"official_off_peak\""), "记录要带上所用规则与下一个可用时间：{code}");
        crate::agent::usage_windows::set_clock_override_ms(None);
    }

    /// CF-WINDOW-R5：所有候选模型都不在允许时段时进入等待，由注入时钟推进到
    /// 边界后自动继续；等待既不消耗技术恢复次数，也不是"恢复耗尽"。
    #[tokio::test]
    async fn a_blocked_fleet_waits_for_the_boundary_and_resumes_without_burning_recovery() {
        let _serial = crate::agent::usage_windows::clock_test_lock();
        let clock = |at: &str| {
            chrono::DateTime::parse_from_rfc3339(&format!("2026-10-13T{at}:00+08:00"))
                .unwrap()
                .timestamp_millis()
        };
        let state = ActiveRouteState::from_plan_with_health(RouteCandidatePlan::new(route("deepseek", "deepseek-v4-pro")), EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut settings = crate::config::settings::Settings::default();
        settings.model_usage_windows.insert(
            crate::agent::usage_windows::model_key("deepseek", "deepseek-v4-pro"),
            crate::agent::usage_windows::presets().remove("deepseek_off_peak").unwrap(),
        );
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(settings)));

        crate::agent::usage_windows::set_clock_override_ms(Some(clock("17:59")));
        let waiter = {
            let cloned = state.clone();
            tokio::spawn(async move { cloned.admit_usage_window(None, false, None).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "高峰时段必须等待，而不是失败");

        crate::agent::usage_windows::set_clock_override_ms(Some(clock("18:00")));
        let resumed = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("到 18:00 必须自动继续")
            .unwrap()
            .expect("等待不是错误");
        assert!(resumed.is_none(), "到点后同一个模型即可继续，不需要换模型");

        // 等待不是技术失败：健康状态不变、失败索引为空、记录里没有 failed。
        assert!(state.health.is_available("deepseek"));
        assert!(state.inner.lock().unwrap().failed_indices.is_empty());
        assert!(state.attempt_snapshots(false).iter().all(|attempt| attempt.status != "failed"), "等待不得写入技术失败");
        assert_eq!(
            crate::agent::usage_windows::wait_notice(&endpoint_label("deepseek"), Some(clock("18:00"))),
            "等 DeepSeek 闲时（10-13 18:00 开始）后继续；可在设置里放开时段，或换一个模型"
        );
        crate::agent::usage_windows::set_clock_override_ms(None);
    }

    /// CF-WINDOW-R2 / Compatibility Harness：没有配置任何时段时，准入是一次
    /// 纯直通——不看时钟、不换模型、不写记录。升级后未配置的用户行为与现在一致。
    #[tokio::test]
    async fn an_unconfigured_route_is_admitted_unchanged() {
        let _serial = crate::agent::usage_windows::clock_test_lock();
        // 把时钟顶到高峰时刻：如果未配置也会被拦，这条就会红。
        crate::agent::usage_windows::set_clock_override_ms(Some(
            chrono::DateTime::parse_from_rfc3339("2026-10-13T10:00:00+08:00").unwrap().timestamp_millis(),
        ));
        let state = ActiveRouteState::from_plan_with_health(RouteCandidatePlan::new(route("deepseek", "deepseek-v4-pro")), EndpointHealthRegistry::new(Duration::from_secs(120)));
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(crate::config::settings::Settings::default())));
        assert!(state.admit_usage_window(None, false, None).await.unwrap().is_none(), "未配置时段不得改变选路");
        assert_eq!(state.current().model_id, "deepseek-v4-pro");
        assert!(state.attempt_snapshots(false).is_empty(), "未配置时段不得写任何记录");
        assert!(state.inner.lock().unwrap().failed_indices.is_empty());
        crate::agent::usage_windows::set_clock_override_ms(None);
    }

    /// M86（真实场景 2026-10-14 11:08–11:17）：额度上限预过滤 + 时段跳过 +
    /// 无凭据三者同时发生。按 CF-WINDOW-R5 / CF-QUOTA 这必须是"可理解的等待"，
    /// 不是 failed / technical_recovery_exhausted；说明里要列出**全部**原因和
    /// 最早可用时间。
    #[test]
    fn quota_cap_plus_peak_plus_missing_credential_is_a_wait_not_a_failure() {
        let at = |stamp: &str| chrono::DateTime::parse_from_rfc3339(stamp).unwrap().timestamp_millis();
        let reset = at("2026-10-14T14:05:00+08:00");
        let resume = at("2026-10-14T12:00:00+08:00");
        let decision = crate::agent::usage_windows::availability_decision(vec![
            crate::agent::usage_windows::WaitCause::new("ChatGPT", crate::agent::usage_windows::WaitCauseKind::QuotaCap, Some(reset)),
            crate::agent::usage_windows::WaitCause::new("DeepSeek", crate::agent::usage_windows::WaitCauseKind::UsageWindow, Some(resume)),
            crate::agent::usage_windows::WaitCause::new("OpenRouter", crate::agent::usage_windows::WaitCauseKind::MissingCredential, None),
        ]);
        assert!(decision.waitable, "时间会让额度重置、让时段到点，所以这是等待而不是失败");
        assert_eq!(decision.earliest_ms, Some(resume), "最早可用时间取两个恢复时间里较早的那个");
        assert_eq!(decision.causes.len(), 3, "三条原因都要在案");
        for expected in [
            "ChatGPT", "已达订阅用量上限", "14:05",
            "DeepSeek", "高峰时段", "12:00",
            "OpenRouter", "尚未配置凭据",
            "不计入技术恢复次数",
        ] {
            assert!(decision.notice.contains(expected), "等待说明缺少「{expected}」：{}", decision.notice);
        }
    }

    /// M86：被预过滤掉的候选（额度超额、时段高峰、无凭据）过去不进任何记录，
    /// 失败说明于是只剩链上真正尝试过的那一条。现在预过滤本身就是记录在案的
    /// 一步，并且三者都不可用时是等待。
    #[tokio::test]
    async fn a_fleet_blocked_by_window_and_a_credential_less_endpoint_waits_and_records_every_prefilter_step() {
        let _serial = crate::agent::usage_windows::clock_test_lock();
        let clock = |at: &str| {
            chrono::DateTime::parse_from_rfc3339(&format!("2026-10-13T{at}:00+08:00"))
                .unwrap()
                .timestamp_millis()
        };
        let mut plan = RouteCandidatePlan::new(route("deepseek", "deepseek-v4-pro"));
        plan.push_fallback(RouteCandidate {
            endpoint_name: "openrouter".into(),
            model_id: "synthetic-model".into(),
            base_url: "https://openrouter.example".into(),
            credential_ref: None,
            legacy_inline_api_key: None,
            supports_vision: true,
            api_style: ApiStyle::Openai,
        });
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut settings = crate::config::settings::Settings::default();
        settings.model_usage_windows.insert(
            crate::agent::usage_windows::model_key("deepseek", "deepseek-v4-pro"),
            crate::agent::usage_windows::presets().remove("deepseek_off_peak").unwrap(),
        );
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(settings)));

        crate::agent::usage_windows::set_clock_override_ms(Some(clock("10:00")));
        let waiter = {
            let cloned = state.clone();
            tokio::spawn(async move { cloned.admit_usage_window(None, false, None).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished(), "时段高峰 + 无凭据同时存在时，任务必须等待而不是失败");

        crate::agent::usage_windows::set_clock_override_ms(Some(clock("12:00")));
        let resumed = tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("到 12:00 必须自动继续")
            .unwrap()
            .expect("等待不是错误");
        assert!(resumed.is_none(), "同一个模型到点即可继续");

        // 等待不是技术失败：健康不变、没有失败索引、记录里没有 failed。
        assert!(state.health.is_available("deepseek"));
        assert!(state.inner.lock().unwrap().failed_indices.is_empty(), "等待不得消耗技术恢复次数");
        let journal = state.attempt_snapshots(false);
        assert!(journal.iter().all(|attempt| attempt.status != "failed"), "等待不得写入技术失败");
        // M86：两步预过滤都要写进路由记录。
        assert!(
            journal.iter().any(|attempt| attempt.model == "deepseek-v4-pro" && attempt.failure_code.as_deref().unwrap_or_default().starts_with("outside_usage_window:")),
            "时段跳过必须有记录：{journal:?}"
        );
        assert!(
            journal.iter().any(|attempt| attempt.model == "synthetic-model" && attempt.failure_code.as_deref() == Some("route_prefilter:missing_credential")),
            "无凭据的候选作为预过滤的一步必须有记录：{journal:?}"
        );
        crate::agent::usage_windows::set_clock_override_ms(None);
    }

    /// M86 的反面：如果所有候选都只是"没配凭据"，等多久都不会变好——这时
    /// 不该空转等待，而是照原来的路径报出可执行的错误。
    #[tokio::test]
    async fn a_fleet_with_no_credential_at_all_is_not_waited_on() {
        let mut plan = RouteCandidatePlan::new(RouteCandidate {
            endpoint_name: "openrouter".into(),
            model_id: "synthetic-model".into(),
            base_url: "https://openrouter.example".into(),
            credential_ref: None,
            legacy_inline_api_key: None,
            supports_vision: true,
            api_style: ApiStyle::Openai,
        });
        let mut unconfigured = route("deepseek", "deepseek-v4-pro");
        unconfigured.credential_ref = None;
        unconfigured.legacy_inline_api_key = None;
        plan.push_fallback(unconfigured);
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut settings = crate::config::settings::Settings::default();
        // 让准入循环真的跑起来（配了时段就不再是纯直通），但这条时段不属于任何候选。
        settings.model_usage_windows.insert(
            crate::agent::usage_windows::model_key("elsewhere", "other-model"),
            crate::agent::usage_windows::presets().remove("deepseek_off_peak").unwrap(),
        );
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(settings)));
        let admitted = tokio::time::timeout(Duration::from_millis(500), state.admit_usage_window(None, false, None))
            .await
            .expect("没有可等待的原因时不得空转")
            .unwrap();
        assert!(admitted.is_none(), "缺凭据需要用户动作，不能靠等");
        assert!(state.inner.lock().unwrap().failed_indices.is_empty(), "预过滤不是技术失败");
    }

    #[tokio::test]
    async fn m220_exhausted_retry_includes_transient_and_daily_budget() {
        use super::super::quota_cap::{EndpointQuota, UsageSource, WindowUsage, shared_quota_ledger, daily_spend};
        let _serial = super::super::usage_windows::clock_test_lock();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-03T23:08:00+08:00").unwrap().timestamp_millis();
        super::super::usage_windows::set_clock_override_ms(Some(now));
        let mut gpt = route("m220-gpt", "gpt");
        gpt.api_style = ApiStyle::Chatgpt;
        let mut config = crate::config::settings::Settings::default();
        config.endpoints.insert(gpt.endpoint_name.clone(), crate::config::settings::Endpoint {
            base_url: gpt.base_url.clone(), key_ref: None, api_style: ApiStyle::Chatgpt,
            custom_models: vec![], active_model: None,
        });
        shared_quota_ledger().record_server_usage(&gpt.base_url, EndpointQuota {
            source: UsageSource::ServerReported,
            provider_allows_usage: false,
            five_hour: WindowUsage { used_ratio: 1.0, resets_at_ms: Some(now + 6_180_000) },
            weekly: WindowUsage::empty(), observed_at_ms: now,
        });
        let mut plan = RouteCandidatePlan::new(gpt.clone());
        plan.push_fallback(route("deepseek-m220", "pro"));
        let mut missing = route("openrouter", "synthetic");
        missing.credential_ref = None;
        missing.legacy_inline_api_key = None;
        plan.push_fallback(missing);
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        let settings = Arc::new(tokio::sync::RwLock::new(config));
        state.attach_usage_settings(settings.clone());
        state.inner.lock().unwrap().current_index = 1;
        state.record_current_failure("HTTP error: error decoding response body");
        let blocked = state.admit_model_availability(None, false, None).await.unwrap_err();
        let admitted_wait = ModelUnavailable::parse(&blocked).unwrap();
        assert!(admitted_wait.resume_at_ms.unwrap() <= now + 120_000, "failed routes must remain recovery candidates: {admitted_wait:?}");
        let error = state.exhausted_error("HTTP error: error decoding response body");
        let wait = ModelUnavailable::parse(&error).expect("transient exhaustion is a model wait");
        assert!(wait.resume_at_ms.unwrap() <= now + 120_000, "{wait:?}");
        assert!(wait.notice.contains("deepseek-m220") && wait.notice.contains("连接出错"), "{}", wait.notice);
        daily_spend::ledger().record_estimated("deepseek-m220", 20.0, now);
        let error = state.exhausted_error("HTTP error: error decoding response body");
        let wait = ModelUnavailable::parse(&error).unwrap();
        assert_eq!(wait.resume_at_ms, Some(daily_spend::next_reset_ms(now).unwrap() + 250));
        assert!(wait.notice.contains("今日预算已用完") && wait.notice.contains("订阅用量上限"), "{}", wait.notice);
        // No spend remains on the next day, but DeepSeek is outside its permitted window.
        let next_day = chrono::DateTime::parse_from_rfc3339("2026-11-04T17:59:00+08:00").unwrap().timestamp_millis();
        super::super::usage_windows::set_clock_override_ms(Some(next_day));
        settings.write().await.model_usage_windows.insert(super::super::usage_windows::model_key("deepseek-m220", "pro"), super::super::usage_windows::presets().remove("deepseek_off_peak").unwrap());
        shared_quota_ledger().record_server_usage(&gpt.base_url, EndpointQuota {
            source: UsageSource::ServerReported,
            provider_allows_usage: false,
            five_hour: WindowUsage { used_ratio: 1.0, resets_at_ms: Some(next_day + 3_600_000) },
            weekly: WindowUsage::empty(), observed_at_ms: next_day,
        });
        let wait = ModelUnavailable::parse(&state.exhausted_error("HTTP 503")).unwrap();
        assert_eq!(wait.resume_at_ms, Some(next_day + 60_000 + 250));
        assert!(wait.notice.contains("高峰时段"));
        shared_quota_ledger().clear(&gpt.base_url);
        super::super::usage_windows::set_clock_override_ms(None);
    }

    /// M234/T1+T2：上一轮 ChatGPT 只出了一次可解析失败（`error decoding response
    /// body`）被置入冷却；下一轮准入必须把「冷却中的端点」当作一条瞬时原因，
    /// 唤醒按退避重试（1 分钟后），而不是挂到 DeepSeek 的次日预算重置上。
    #[tokio::test]
    async fn m234_transient_cooldown_wakes_on_backoff_not_on_another_endpoints_reset() {
        use super::super::quota_cap::daily_spend;
        let _serial = super::super::usage_windows::clock_test_lock();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-04T21:53:26+08:00").unwrap().timestamp_millis();
        super::super::usage_windows::set_clock_override_ms(Some(now));
        let mut gpt = route("chatgpt", "gpt-5.1");
        gpt.api_style = ApiStyle::Chatgpt;
        let mut plan = RouteCandidatePlan::new(gpt.clone());
        plan.push_fallback(route("deepseek-m234", "deepseek-v4-pro"));
        let mut missing = route("openrouter", "synthetic");
        missing.credential_ref = None;
        missing.legacy_inline_api_key = None;
        plan.push_fallback(missing);
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        // 21:52:21 那一轮的唯一一次瞬时失败留下的冷却。
        health.mark_unavailable("chatgpt");
        let state = ActiveRouteState::from_plan_with_health(plan, health);
        let mut settings = crate::config::settings::Settings::default();
        settings.endpoints.insert("chatgpt".into(), crate::config::settings::Endpoint {
            base_url: gpt.base_url.clone(), key_ref: None, api_style: ApiStyle::Chatgpt,
            custom_models: vec![], active_model: None,
        });
        daily_spend::ledger().record_estimated("deepseek-m234", 20.0, now);
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(settings)));
        let error = state.admit_model_availability(None, false, None).await.unwrap_err();
        let wait = ModelUnavailable::parse(&error).expect("cooldown skip must still be a model wait");
        let resume = wait.resume_at_ms.expect("a transient retry is always scheduled");
        assert!(resume >= now, "wake must be in the future: {wait:?}");
        assert!(resume <= now + 121_000, "first transient retry is bounded by the 1-minute backoff: {wait:?}");
        assert!(
            wait.notice.contains("ChatGPT") && wait.notice.contains("重试"),
            "the wait reason must name the endpoint that actually failed: {}",
            wait.notice
        );
        // R2：不得拿别的端点的预算/额度重置时间当唤醒理由。
        let deepseek_reset = daily_spend::next_reset_ms(now).unwrap();
        assert!(resume < deepseek_reset, "must not park until another endpoint's daily reset: {} vs {deepseek_reset}", resume);
        // R5 的接线：这条等待必须带上瞬时端点，才能进入 M220 的持久退避与 12 次上限。
        let payload: serde_json::Value = serde_json::from_str(error.split_once(ModelUnavailable::MARKER).unwrap().1).unwrap();
        assert_eq!(payload["transient_endpoints"], serde_json::json!(["chatgpt"]));
        assert_eq!(payload["restriction_resume_at_ms"], serde_json::json!(deepseek_reset));
        // R3：冷却跳过必须留下可查的路由记录，且记录里带冷却结束时间。
        let snapshot = state.attempt_snapshots(false).into_iter()
            .find(|attempt| attempt.endpoint == "chatgpt")
            .expect("a cooldown skip must be an auditable route attempt");
        assert_eq!(snapshot.status, "skipped");
        let code = snapshot.failure_code.expect("cooldown skip carries a code");
        let json: serde_json::Value = serde_json::from_str(code.strip_prefix("endpoint_cooldown:").expect("namespaced code")).unwrap();
        let cooldown_until = json["until_ms"].as_i64().expect("cooldown end is recorded");
        assert!((now..=now + 120_000).contains(&cooldown_until), "cooldown end must be the real one: {cooldown_until}");
        assert_eq!(payload["transient_not_before_ms"].as_i64(), Some(cooldown_until), "the cooldown end is the floor for the retry");
        super::super::usage_windows::set_clock_override_ms(None);
    }

    /// M234/T2 的另一半：冷却结束后，紧接着的下一轮准入确实重新尝试该端点。
    #[tokio::test]
    async fn m234_next_round_retries_the_cooled_endpoint_once_it_expires() {
        use super::super::quota_cap::daily_spend;
        let _serial = super::super::usage_windows::clock_test_lock();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-04T21:53:26+08:00").unwrap().timestamp_millis();
        super::super::usage_windows::set_clock_override_ms(Some(now));
        let health = EndpointHealthRegistry::new(Duration::from_millis(80));
        health.mark_unavailable("chatgpt");
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.1"));
        plan.push_fallback(route("deepseek-m234b", "deepseek-v4-pro"));
        let state = ActiveRouteState::from_plan_with_health(plan, health);
        let mut settings = crate::config::settings::Settings::default();
        settings.endpoints.insert("chatgpt".into(), crate::config::settings::Endpoint {
            base_url: "https://chatgpt.example".into(), key_ref: None, api_style: ApiStyle::Chatgpt,
            custom_models: vec![], active_model: None,
        });
        daily_spend::ledger().record_estimated("deepseek-m234b", 20.0, now);
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(settings)));
        assert!(state.admit_model_availability(None, false, None).await.is_err(), "still cooling");
        tokio::time::sleep(Duration::from_millis(120)).await;
        state.admit_model_availability(None, false, None).await.expect("cooldown over");
        assert_eq!(state.current().endpoint_name, "chatgpt", "the transient endpoint must be retried first, not parked behind the other endpoint");
        super::super::usage_windows::set_clock_override_ms(None);
    }

    #[tokio::test]
    async fn m123_missing_credentials_end_without_request_even_without_windows() {
        let mut candidate = route("openrouter", "synthetic");
        candidate.credential_ref = None;
        candidate.legacy_inline_api_key = None;
        let state = ActiveRouteState::from_plan_with_health(RouteCandidatePlan::new(candidate), EndpointHealthRegistry::new(Duration::from_secs(120)));
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(Default::default())));
        let error = state.admit_model_availability(None, false, None).await.unwrap_err();
        let unavailable = ModelUnavailable::parse(&error).unwrap();
        assert_eq!(unavailable.resume_at_ms, None);
        assert!(unavailable.notice.contains("凭据"));
        assert!(state.inner.lock().unwrap().failed_indices.is_empty());
    }

    #[tokio::test]
    async fn m123_waits_durably_then_admits_restored_route() {
        let state = ActiveRouteState::from_plan_with_health(RouteCandidatePlan::new(route("synthetic", "pro")), EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut settings = crate::config::settings::Settings::default();
        let key = super::super::usage_windows::model_key("synthetic", "pro");
        let mut blocked = super::super::usage_windows::presets().remove("deepseek_off_peak").unwrap();
        blocked.mode = "custom".into();
        blocked.weekdays.clear();
        blocked.periods = vec![];
        blocked.invert = false;
        settings.model_usage_windows.insert(key.clone(), blocked);
        let live = Arc::new(tokio::sync::RwLock::new(settings));
        state.attach_usage_settings(live.clone());
        let result = tokio::time::timeout(Duration::from_millis(100), state.admit_model_availability(None, false, None)).await.expect("must release runner, not sleep");
        let unavailable = ModelUnavailable::parse(&result.unwrap_err()).unwrap();
        assert!(unavailable.notice.contains("没有可用模型"));
        live.write().await.model_usage_windows.get_mut(&key).unwrap().mode = "anytime".into();
        assert!(state.admit_model_availability(None, false, None).await.unwrap().is_none());
        assert!(state.inner.lock().unwrap().failures.is_empty());
    }

    #[test]
    fn m123_earliest_recovery_across_window_quota_and_credentials() {
        use super::super::usage_windows::{WaitCause, WaitCauseKind, availability_decision};
        for (window, quota) in [(1800000000000, 1800001140000), (1900000000000, 1800000000000)] {
            let decision = availability_decision(vec![
                WaitCause::new("DeepSeek", WaitCauseKind::UsageWindow, Some(window)),
                WaitCause::new("ChatGPT", WaitCauseKind::QuotaCap, Some(quota)),
                WaitCause::new("OpenRouter", WaitCauseKind::MissingCredential, None),
            ]);
            let unavailable = ModelUnavailable::from_decision(decision);
            assert_eq!(unavailable.resume_at_ms, Some(window.min(quota) + 250));
            assert!(unavailable.notice.contains("DeepSeek") && unavailable.notice.contains("ChatGPT") && unavailable.notice.contains("OpenRouter"));
            assert_eq!(ModelUnavailable::parse(&unavailable.encode()).unwrap().resume_at_ms, unavailable.resume_at_ms);
        }
    }

    #[tokio::test]
    async fn m123_boundary_wake_and_mixed_available_route() {
        let _serial = super::super::usage_windows::clock_test_lock();
        let clock = |time: &str| chrono::DateTime::parse_from_rfc3339(&format!("2026-10-13T{time}:00+08:00")).unwrap().timestamp_millis();
        let mut plan = RouteCandidatePlan::new(route("deepseek", "pro"));
        let mut missing = route("openrouter", "synthetic");
        missing.credential_ref = None;
        missing.legacy_inline_api_key = None;
        plan.push_fallback(missing);
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut settings = crate::config::settings::Settings::default();
        settings.model_usage_windows.insert(super::super::usage_windows::model_key("deepseek", "pro"), super::super::usage_windows::presets().remove("deepseek_off_peak").unwrap());
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(settings)));
        super::super::usage_windows::set_clock_override_ms(Some(clock("17:59")));
        let error = state.admit_model_availability(None, false, None).await.unwrap_err();
        assert_eq!(ModelUnavailable::parse(&error).unwrap().resume_at_ms, Some(clock("18:00") + 250));
        super::super::usage_windows::set_clock_override_ms(Some(clock("18:00")));
        assert!(state.admit_model_availability(None, false, None).await.unwrap().is_none());
        assert_eq!(state.current().endpoint_name, "deepseek");
        super::super::usage_windows::set_clock_override_ms(Some(clock("17:59")));
        state.inner.lock().unwrap().candidates.push(route("available", "fallback"));
        let change = state.admit_model_availability(None, false, None).await.unwrap().unwrap();
        assert_eq!(change.to_endpoint, "available");
        assert!(state.inner.lock().unwrap().failed_indices.is_empty());
        super::super::usage_windows::set_clock_override_ms(None);
    }

    #[tokio::test]
    async fn m178_midturn_exhaustion_uses_live_availability() {
        let _serial = super::super::usage_windows::clock_test_lock();
        let clock = |hour| chrono::DateTime::parse_from_rfc3339(&format!("2026-10-13T{hour}:00:00+08:00")).unwrap().timestamp_millis();
        super::super::usage_windows::set_clock_override_ms(Some(clock("17")));
        let mut primary = route("m178-gpt", "gpt");
        primary.api_style = ApiStyle::Chatgpt;
        let mut plan = RouteCandidatePlan::new(primary.clone());
        plan.push_fallback(route("deepseek", "pro"));
        let mut missing = route("openrouter", "synthetic");
        missing.credential_ref = None;
        missing.legacy_inline_api_key = None;
        plan.push_fallback(missing);
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut config = crate::config::settings::Settings::default();
        config.endpoints.insert(primary.endpoint_name.clone(), crate::config::settings::Endpoint {
            base_url: primary.base_url.clone(), key_ref: None, api_style: ApiStyle::Chatgpt,
            custom_models: vec![], active_model: None,
        });
        config.model_usage_windows.insert(super::super::usage_windows::model_key("deepseek", "pro"), super::super::usage_windows::presets().remove("deepseek_off_peak").unwrap());
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(config)));
        // The quota arrives after the turn's initial admission, as with real response headers.
        let ledger = super::super::quota_cap::shared_quota_ledger();
        ledger.record_server_usage(&primary.base_url, super::super::quota_cap::EndpointQuota {
            source: super::super::quota_cap::UsageSource::ServerReported,
            provider_allows_usage: false,
            five_hour: super::super::quota_cap::WindowUsage { used_ratio: 1.0, resets_at_ms: Some(clock("23")) },
            weekly: super::super::quota_cap::WindowUsage::empty(), observed_at_ms: clock("17"),
        });
        assert!(state.advance_after_failure("HTTP 429 quota exhausted").is_none());
        let error = state.exhausted_error("HTTP 429 quota exhausted");
        let parsed = ModelUnavailable::parse(&error);
        ledger.clear(&primary.base_url);
        super::super::usage_windows::set_clock_override_ms(None);
        let unavailable = parsed.expect("midturn exhaustion must report the available recovery estimate");
        assert_eq!(unavailable.resume_at_ms, Some(clock("18") + 250));
        for label in ["DeepSeek", "凭据", "上限", "本轮已结束"] {
            assert!(unavailable.notice.contains(label), "{}", unavailable.notice);
        }
        assert!(!unavailable.notice.contains("AUTH_MISSING"));
        assert!(!unavailable.notice.contains("自动继续"));
        assert_eq!(state.current().endpoint_name, "m178-gpt");
    }

    #[test]
    fn m178_route_construction_has_no_unreviewed_entry() {
        fn scan(root: &std::path::Path, base: &std::path::Path) {
            for entry in std::fs::read_dir(root).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() { scan(&path, base); continue; }
                if path.extension().and_then(|x| x.to_str()) != Some("rs") { continue; }
                let relative = path.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                let text = std::fs::read_to_string(&path).unwrap();
                let production = text.split("#[cfg(test)]").next().unwrap();
                for line in production.lines().filter(|line| !line.trim_start().starts_with("//")) {
                    if line.contains("push_fallback(") && !line.contains("pub fn") {
                        assert_eq!(relative, "commands/chat.rs", "unreviewed fallback: {relative}");
                    }
                    if line.contains("RouteCandidate {") && !line.contains("impl ") && !line.contains("struct ") && !line.contains("->") {
                        assert!(["commands/chat.rs", "vision/mod.rs", "agent/mod.rs"].contains(&relative.as_str()), "unreviewed route literal: {relative}");
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        scan(&root, &root);
        let route = RouteCandidate { credential_ref: Some("  ".into()), legacy_inline_api_key: None, ..route("synthetic", "model") };
        assert!(!route.has_usable_credential());
        assert!(route.unavailable_cause(&Default::default(), 0, true).is_some(), "ignore_windows must not bypass credentials");
    }

    fn route(name: &str, model: &str) -> RouteCandidate {
        RouteCandidate {
            endpoint_name: name.into(),
            model_id: model.into(),
            base_url: format!("https://{name}.example"),
            credential_ref: Some(format!("{name}-key-ref")),
            legacy_inline_api_key: Some(format!("super-secret-inline-{name}")),
            supports_vision: true,
            api_style: ApiStyle::Openai,
        }
    }

    #[test]
    fn quota_reset_digits_are_not_payment_status() {
        let state = ActiveRouteState::from_plan_with_health(
            RouteCandidatePlan::new(route("chatgpt", "synthetic")),
            EndpointHealthRegistry::new(std::time::Duration::from_secs(60)),
        );
        // Keep the exact digit sequence that broke a real scheduled wake,
        // but make the deadline future independent of when the test runs.
        let reset = (chrono::Utc::now().timestamp_millis() / 1_000_000 + 2) * 1_000_000 + 402_227;
        for (marker, expected) in [
            ("subscription_quota_cap", "订阅用量"),
            ("daily_budget_exhausted", "今日预算"),
        ] {
            let reason = format!("{marker}:{}", serde_json::json!({"resets_at_ms": reset}));
            let wait = ModelUnavailable::parse(&state.model_wait_error(&reason)).unwrap();
            assert_eq!(wait.resume_at_ms, Some(reset + 250), "{marker}");
            assert!(wait.notice.contains(expected));
            assert!(plain_model_wait(&format!("ChatGPT {reason}")).contains(expected));
        }
        for reason in ["HTTP 402 Payment Required", "402", "402: Payment Required",
            "ChatGPT 后端请求失败（402 Payment Required）：error", "insufficient_balance"] {
            let wait = ModelUnavailable::parse(&state.model_wait_error(reason)).unwrap();
            assert!(wait.resume_at_ms.is_none());
            assert!(wait.notice.contains("余额不足"));
        }
    }

    #[test]
    fn endpoint_and_request_ids_are_not_payment_status() {
        let state = ActiveRouteState::from_plan_with_health(
            RouteCandidatePlan::new(route("req-402", "synthetic")),
            EndpointHealthRegistry::new(std::time::Duration::from_secs(60)),
        );
        // BillingHold includes the configured endpoint name in its refusal.
        let reason = "DAILY_BUDGET_EXHAUSTED: req-402 今日预算已用尽";
        let wait = ModelUnavailable::parse(&state.model_wait_error(reason)).unwrap();
        assert!(wait.resume_at_ms.is_some());
        assert!(wait.notice.contains("今日预算"));
        assert!(plain_model_wait(&format!("ChatGPT {reason}")).contains("今日预算"));
        for reason in ["HTTP 503: req-402", "HTTP 429: request id 402", "402-req"] {
            let wait = ModelUnavailable::parse(&state.model_wait_error(reason)).unwrap();
            assert!(!wait.notice.contains("余额不足"), "{reason}");
            assert!(!plain_model_wait(&format!("ChatGPT {reason}")).contains("余额不足"));
        }
        for reason in ["ChatGPT 402", "DeepSeek：HTTP 402 Payment Required", "ChatGPT 后端请求失败（402）"] {
            assert!(plain_model_wait(reason).contains("余额不足"), "{reason}");
        }
    }

    #[test]
    fn legacy_attempts_distinguish_http_payment_from_model_and_request_ids() {
        let mut plan = RouteCandidatePlan::new(route("openrouter", "vendor/model:free"));
        plan.push_fallback(route("deepseek", "model-402"));
        let state = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(60)),
        );
        state.advance_after_failure("HTTP 402 Payment Required: no credits").unwrap();
        let encoded = state.exhausted_error("HTTP 503 Service Unavailable: req-402");
        let wait = ModelUnavailable::parse(&encoded).unwrap();
        assert!(wait.notice.contains("OpenRouter / vendor/model:free：HTTP 402"));
        let plain = plain_model_wait(&wait.notice);
        assert!(plain.contains("OpenRouter 余额不足"), "{plain}");
        assert!(!plain.contains("DeepSeek 余额不足"), "{plain}");
        assert!(!plain.contains("no credits"));
        assert!(plain_model_wait("DeepSeek / v4（HTTP 402 Payment Required）").contains("余额不足"));
        assert!(!plain_model_wait("DeepSeek / 402：HTTP 503: req-402").contains("余额不足"));
    }

    /// M274/R3/R4/R7: once the OpenAI API USD budget is gone this candidate
    /// yields with a stated reason, and the next candidate is unaffected — so a
    /// single exhausted route never blocks the turn.
    #[test]
    fn openai_api_usd_cap_yields_to_the_next_candidate() {
        let mut config = crate::config::settings::Settings::default();
        config.openai_api_daily_cap.enabled = true;
        let now = crate::agent::usage_windows::now_ms();
        let api = route("openai-m274-yield", "gpt-5");
        let backup = route("deepseek-m274-yield", "deepseek-chat");
        assert!(api.unavailable_cause(&config, now, true).is_none());
        // Spend past the $3/day default.
        crate::agent::openai_api::ledger().record_estimated("openai-m274-yield", 5.0, now);
        let cause = api.unavailable_cause(&config, now, true).expect("usd cap reached");
        assert_eq!(cause.kind, super::super::usage_windows::WaitCauseKind::DailySpendCap);
        assert!(cause.sentence().contains("OpenAI API"));
        // The other route still runs, and the money cap is not bypassed by
        // ignore_windows.
        assert!(backup.unavailable_cause(&config, now, true).is_none());
        assert!(api.unavailable_cause(&config, now, true).is_some());
    }

    #[test]
    fn classifies_failover_safe_and_actionable_provider_failures() {
        assert_eq!(
            classify_provider_failure(
                r#"HTTP 503 Service Unavailable: {"code":"biscuit_baker_service_me_circuit_open"}"#
            ),
            ProviderFailureClass::EndpointUnavailable
        );
        assert_eq!(
            classify_provider_failure("HTTP 429 Too Many Requests"),
            ProviderFailureClass::RateLimited
        );
        assert_eq!(
            classify_provider_failure("HTTP 402 Payment Required: Insufficient Balance"),
            ProviderFailureClass::QuotaExceeded
        );
        assert_eq!(
            classify_provider_failure("HTTP 401 Unauthorized"),
            ProviderFailureClass::AuthExpired
        );
        assert_eq!(
            classify_provider_failure("HTTP 403 Forbidden"),
            ProviderFailureClass::CredentialUnavailable
        );
        assert_eq!(
            classify_provider_failure("HTTP 400 Bad Request: max_tokens is unsupported"),
            ProviderFailureClass::FieldUnsupported
        );
        for transient in [
            "Our servers are currently overloaded. Please try again later.",
            "upstream 529 overloaded",
        ] {
            assert_eq!(
                classify_provider_failure(transient),
                ProviderFailureClass::EndpointUnavailable,
                "zero-output transient overload must enter the safe recovery policy"
            );
        }
    }

    /// U25. The classification table that decides whether an outage is waited
    /// out or taken as a verdict.
    ///
    /// `error sending request` is the exact text DeepSeek produced on
    /// 2026-10-08 for ~3 minutes, and it was classified as if the endpoint had
    /// refused: the objective gave up in about a minute while the network was
    /// already recovering on its own.
    #[test]
    fn transient_transport_failures_are_separated_from_explicit_refusals() {
        for transport in [
            "HTTP error: error sending request for url (https://api.deepseek.com/chat/completions)",
            "connection refused",
            "dns error: failed to lookup address information",
            "operation timed out",
            "connection reset by peer",
            "HTTP 502 Bad Gateway",
            "HTTP 503 Service Unavailable",
            "HTTP 504 Gateway Timeout",
            "tls handshake failure",
        ] {
            assert_eq!(
                classify_provider_failure(transport),
                ProviderFailureClass::TransportUnreachable,
                "{transport} is a network condition, not a verdict about the task"
            );
        }

        for refusal in [
            r#"HTTP 404 Not Found: {"error":{"message":"model not found"}}"#,
            r#"HTTP 503 Service Unavailable: {"code":"biscuit_baker_service_me_circuit_open"}"#,
            "The model gpt-4o has been deprecated and is unavailable",
        ] {
            assert_eq!(
                classify_provider_failure(refusal),
                ProviderFailureClass::EndpointUnavailable,
                "{refusal} is the endpoint explicitly refusing"
            );
        }

        // Both are still routable: the difference is how long the objective
        // waits, not whether another route may be tried.
        assert!(ProviderFailureClass::TransportUnreachable.permits_endpoint_failover());
        assert!(ProviderFailureClass::EndpointUnavailable.permits_endpoint_failover());
        assert_ne!(
            ProviderFailureClass::TransportUnreachable,
            ProviderFailureClass::EndpointUnavailable
        );
    }

    /// U25 requirement 3. A user who pinned one model must never be moved off it
    /// silently; automatic routing may use a second route it was given.
    #[test]
    fn an_outage_switches_routes_only_when_the_policy_offered_another_one() {
        let outage = "HTTP error: error sending request for url (https://api.deepseek.com/chat/completions)";

        // `fixed`: the plan holds exactly the model the user chose.
        let pinned = ActiveRouteState::from_plan_with_health(
            RouteCandidatePlan::new(route("deepseek", "deepseek-v4-pro")),
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        assert!(
            pinned.advance_after_failure(outage).is_none(),
            "a pinned model must not be swapped out silently"
        );
        assert_eq!(pinned.current().model_id, "deepseek-v4-pro");

        // `auto` / `prefer`: a usable candidate route exists, so it is used.
        let mut plan = RouteCandidatePlan::new_automatic(route("deepseek", "deepseek-v4-pro"));
        plan.push_fallback(route("chatgpt", "gpt-5.5"));
        let automatic = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        let change = automatic
            .advance_after_failure(outage)
            .expect("a usable candidate route exists");
        assert_eq!(change.to_endpoint, "chatgpt");
        assert_eq!(automatic.current().endpoint_name, "chatgpt");
    }

    #[test]
    fn endpoint_health_registries_are_isolated_between_tests() {
        let first = EndpointHealthRegistry::new(Duration::from_secs(120));
        let second = EndpointHealthRegistry::new(Duration::from_secs(120));

        first.mark_unavailable("shared-provider-name");

        assert!(!first.is_available("shared-provider-name"));
        assert!(second.is_available("shared-provider-name"));
    }

    #[test]
    fn route_candidate_debug_redacts_credentials() {
        let candidate = route("deepseek", "deepseek-v4-pro");
        let rendered = format!("{candidate:?}");
        assert!(!rendered.contains("super-secret-inline"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn active_route_skips_a_cooled_down_primary_and_stays_on_fallback() {
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        health.mark_unavailable("chatgpt");
        let mut plan = RouteCandidatePlan::new_automatic(route("chatgpt", "gpt-5.5"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));

        let state = ActiveRouteState::from_plan_with_health(plan, health);

        assert_eq!(state.current().endpoint_name, "deepseek");
        assert_eq!(state.current().endpoint_name, "deepseek");
    }

    #[test]
    fn preferred_route_still_starts_with_the_users_selected_primary() {
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        health.mark_unavailable("chatgpt");
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.5"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));

        let state = ActiveRouteState::from_plan_with_health(plan, health);

        assert_eq!(state.current().endpoint_name, "chatgpt");
        assert!(state.take_initial_route_change().is_none());
    }

    #[test]
    fn advancing_is_monotonic_and_success_clears_the_active_breaker() {
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.5"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
        let state = ActiveRouteState::from_plan_with_health(plan, health.clone());

        let change = state
            .advance_after_failure("HTTP 503 Service Unavailable")
            .expect("fallback exists");
        assert_eq!(change.from_endpoint, "chatgpt");
        assert_eq!(change.to_endpoint, "deepseek");
        assert_eq!(state.current().endpoint_name, "deepseek");
        assert!(health.is_available("deepseek"));

        health.mark_unavailable("deepseek");
        assert!(!health.is_available("deepseek"));
        state.mark_current_success();
        assert!(health.is_available("deepseek"));
    }

    #[test]
    fn visits_three_routes_once_without_returning_to_a_failed_endpoint() {
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        let mut plan = RouteCandidatePlan::new(route("a", "model-a"));
        plan.push_fallback(route("b", "model-b"));
        plan.push_fallback(route("c", "model-c"));
        let state = ActiveRouteState::from_plan_with_health(plan, health);

        assert_eq!(state.current().endpoint_name, "a");
        assert_eq!(
            state
                .advance_after_failure("HTTP 503")
                .expect("b is available")
                .to_endpoint,
            "b"
        );
        assert_eq!(
            state
                .advance_after_failure("HTTP 503")
                .expect("c is available")
                .to_endpoint,
            "c"
        );
        assert_eq!(state.current().endpoint_name, "c");
        assert!(state.advance_after_failure("HTTP 503").is_none());
        assert_eq!(state.current().endpoint_name, "c");
    }

    #[test]
    fn m301_provider_exhaustion_uses_category_wording_and_cadence() {
        let _serial = super::super::usage_windows::clock_test_lock();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-27T12:47:00+08:00").unwrap().timestamp_millis();
        super::super::usage_windows::set_clock_override_ms(Some(now));

        let cases = [
            (
                "HTTP 402 Payment Required: Insufficient Balance",
                "余额不足（需要充值）",
                now + 30 * 60_000,
            ),
            (
                &format!("DAILY_BUDGET_EXHAUSTED:{{\"resets_at_ms\":{}}}", now + 11 * 60_000),
                "今日预算已用完",
                now + 11 * 60_000,
            ),
            (
                "CREDENTIAL_UNAVAILABLE: endpoint has no credential",
                "未配置",
                now + 30 * 60_000,
            ),
        ];

        for (reason, wording, expected_resume) in cases {
            let state = ActiveRouteState::from_plan_with_health(
                RouteCandidatePlan::new(route("deepseek", "synthetic")),
                EndpointHealthRegistry::new(Duration::from_secs(120)),
            );
            let unavailable = ModelUnavailable::parse(&state.exhausted_error(reason))
                .unwrap_or_else(|| panic!("{reason} must produce a durable model wait"));
            assert!(unavailable.notice.contains(wording), "{}", unavailable.notice);
            assert!(!unavailable.notice.contains("连接出错"), "{}", unavailable.notice);
            assert_eq!(unavailable.resume_at_ms, Some(expected_resume), "{reason}");
        }
        super::super::usage_windows::set_clock_override_ms(None);
    }

    #[test]
    fn m301_subscription_quota_waits_until_its_reset() {
        use super::super::quota_cap::{EndpointQuota, UsageSource, WindowUsage, shared_quota_ledger};
        let _serial = super::super::usage_windows::clock_test_lock();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-27T12:47:00+08:00").unwrap().timestamp_millis();
        let reset = now + 73 * 60_000;
        super::super::usage_windows::set_clock_override_ms(Some(now));
        let mut candidate = route("chatgpt", "gpt-synthetic");
        candidate.api_style = ApiStyle::Chatgpt;
        let state = ActiveRouteState::from_plan_with_health(
            RouteCandidatePlan::new(candidate.clone()),
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        let mut settings = crate::config::settings::Settings::default();
        settings.endpoints.insert(candidate.endpoint_name.clone(), crate::config::settings::Endpoint {
            base_url: candidate.base_url.clone(), key_ref: None, api_style: ApiStyle::Chatgpt,
            custom_models: vec![], active_model: None,
        });
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(settings)));
        shared_quota_ledger().record_server_usage(&candidate.base_url, EndpointQuota {
            source: UsageSource::ServerReported,
            provider_allows_usage: false,
            five_hour: WindowUsage { used_ratio: 1.0, resets_at_ms: Some(reset) },
            weekly: WindowUsage::empty(), observed_at_ms: now,
        });
        let unavailable = ModelUnavailable::parse(&state.exhausted_error("subscription_quota_cap"))
            .expect("subscription exhaustion must produce a durable model wait");
        assert!(unavailable.notice.contains("订阅额度已达上限"), "{}", unavailable.notice);
        assert_eq!(unavailable.resume_at_ms, Some(reset + 250));
        shared_quota_ledger().clear(&candidate.base_url);
        super::super::usage_windows::set_clock_override_ms(None);
    }

    #[test]
    fn m301_network_timeout_keeps_fast_connection_retry() {
        let _serial = super::super::usage_windows::clock_test_lock();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-27T12:47:00+08:00").unwrap().timestamp_millis();
        super::super::usage_windows::set_clock_override_ms(Some(now));
        let state = ActiveRouteState::from_plan_with_health(
            RouteCandidatePlan::new(route("deepseek", "synthetic")),
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        let unavailable = ModelUnavailable::parse(&state.exhausted_error("transport timeout while connecting"))
            .expect("network timeout must produce a durable model wait");
        assert!(unavailable.notice.contains("连接出错"), "{}", unavailable.notice);
        assert!(unavailable.resume_at_ms.is_some_and(|at| at <= now + 2 * 60_000));
        super::super::usage_windows::set_clock_override_ms(None);
    }

    #[test]
    fn m301_live_shape_has_one_plain_language_summary_without_internal_codes() {
        let _serial = super::super::usage_windows::clock_test_lock();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-27T12:47:00+08:00").unwrap().timestamp_millis();
        super::super::usage_windows::set_clock_override_ms(Some(now));
        let mut plan = RouteCandidatePlan::new(route("deepseek", "deepseek-v4"));
        plan.push_fallback(route("openai", "gpt-synthetic"));
        plan.push_fallback(route("openrouter", "router-synthetic"));
        plan.push_fallback(route("chatgpt", "codex-synthetic"));
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        {
            let mut inner = state.inner.lock().unwrap();
            inner.failures = vec![
                ("deepseek".into(), "deepseek-v4".into(), "HTTP 402: Insufficient Balance".into()),
                ("openai".into(), "gpt-synthetic".into(), format!("DAILY_BUDGET_EXHAUSTED:{{\"resets_at_ms\":{}}}", now + 20 * 60_000)),
                ("openrouter".into(), "router-synthetic".into(), "CREDENTIAL_UNAVAILABLE".into()),
                ("chatgpt".into(), "codex-synthetic".into(), format!("subscription_quota_cap:{{\"resets_at_ms\":{}}}", now + 60 * 60_000)),
            ];
            inner.current_index = 3;
        }
        let unavailable = ModelUnavailable::parse(&state.exhausted_error("subscription_quota_cap"))
            .expect("live exhaustion shape must produce one durable wait");
        for wording in ["余额不足（需要充值）", "今日预算已用完", "未配置", "订阅额度已达上限", "充值或配置可用端点"] {
            assert!(unavailable.notice.contains(wording), "missing {wording}: {}", unavailable.notice);
        }
        for internal in ["QUOTA_EXCEEDED", "DAILY_BUDGET_EXHAUSTED", "CREDENTIAL_UNAVAILABLE", "subscription_quota_cap", "resets_at_ms"] {
            assert!(!unavailable.notice.contains(internal), "leaked {internal}: {}", unavailable.notice);
        }
        assert!(!unavailable.notice.contains("连接出错"), "{}", unavailable.notice);
        super::super::usage_windows::set_clock_override_ms(None);
    }

    #[test]
    fn exhausted_routes_leave_recovery_owned_by_the_system() {
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.5"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
        let state = ActiveRouteState::from_plan_with_health(plan, health);

        state
            .advance_after_failure("HTTP 503 Service Unavailable")
            .expect("fallback exists");
        let message = state.exhausted_error("HTTP 429 Too Many Requests");

        assert!(message.contains("目标与失败证据已保留"), "got: {message}");
        assert!(
            message.contains("系统将按退避策略重新观测可用路由"),
            "got: {message}"
        );
        let wait = ModelUnavailable::parse(&message).expect("M220 transient exhaustion must schedule automatic recovery");
        assert!(wait.resume_at_ms.is_some());
        assert!(wait.notice.contains("连接出错"));
        for forbidden_user_handoff in ["点击重试", "回复继续", "回到对话"]
        {
            assert!(
                !message.contains(forbidden_user_handoff),
                "route exhaustion must not hand technical recovery to the user: {message}"
            );
        }
    }

    #[test]
    fn mixed_exhaustion_keeps_primary_transport_cause_and_window_skip() {
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-synthetic"));
        plan.push_fallback(route("deepseek", "deepseek-synthetic"));
        plan.push_fallback(route("openrouter", "router-synthetic"));
        let state = ActiveRouteState::from_plan_with_health(
            plan, EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        state.advance_after_failure("error sending request: connection refused");
        {
            let mut inner = state.inner.lock().unwrap();
            inner.usage_skips.push(RouteAttemptSnapshot {
                endpoint: "deepseek".into(), model: "deepseek-synthetic".into(),
                status: "skipped".into(),
                failure_code: Some("outside_usage_window:{\"next_available_ms\":1791950400000}".into()),
                ..Default::default()
            });
            inner.current_index = 2;
        }
        let message = state.exhausted_error("AUTH_MISSING: openrouter 尚未配置凭据");
        assert!(message.contains("DeepSeek"), "{message}");
        assert!(message.contains("允许使用时段"), "{message}");
        assert!(message.contains("可用"), "{message}");
        assert!(message.find("ChatGPT").unwrap() < message.find("DeepSeek").unwrap());
        assert!(message.find("DeepSeek").unwrap() < message.find("OpenRouter").unwrap());
        assert_eq!(classify_provider_failure(&message), ProviderFailureClass::TransportUnreachable);
    }

    #[test]
    fn route_attempt_snapshot_records_failed_and_effective_routes_without_secrets() {
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.5"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
        let state = ActiveRouteState::from_plan_with_health(plan, health);

        state
            .advance_after_failure("HTTP 503 Service Unavailable")
            .expect("fallback exists");
        let attempts = state.attempt_snapshots(true);

        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].endpoint, "chatgpt");
        assert_eq!(attempts[0].status, "failed");
        assert_eq!(
            attempts[0].failure_code.as_deref(),
            Some("TRANSPORT_UNREACHABLE")
        );
        assert_eq!(attempts[1].endpoint, "deepseek");
        assert_eq!(attempts[1].status, "succeeded");
        assert!(attempts
            .iter()
            .all(|attempt| !format!("{attempt:?}").contains("deepseek-key")));
    }

    #[test]
    fn cooled_primary_records_an_initial_route_change_notice() {
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        health.mark_unavailable("chatgpt");
        let mut plan = RouteCandidatePlan::new_automatic(route("chatgpt", "gpt-5.5"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
        let state = ActiveRouteState::from_plan_with_health(plan, health);

        let change = state
            .take_initial_route_change()
            .expect("cooldown skip is user-visible");
        assert_eq!(change.from_endpoint, "chatgpt");
        assert_eq!(change.to_endpoint, "deepseek");
        assert!(change.notice().contains("已自动切换到"));
        assert!(state.take_initial_route_change().is_none());
    }

    // ── U30 (2026-10-09) ───────────────────────────────────────────────────
    // Prefer mode: when the preferred endpoint is unavailable the same task
    // continues on the next one. Production session dd3779b3 showed six
    // chatgpt attempts, zero deepseek/openrouter attempts and a lost task.

    /// CF-PFB-R1. Every unavailability kind the spec lists still leaves the
    /// same turn a route out, in the user's order.
    #[test]
    fn every_unavailability_kind_still_offers_the_next_endpoint() {
        let cases = [
            (
                "cannot connect",
                "HTTP error: error sending request for url (https://chatgpt.com/backend-api/codex/responses)",
            ),
            ("timeout", "HTTP error: operation timed out"),
            ("502", "HTTP 502 Bad Gateway"),
            ("503", "HTTP 503 Service Unavailable"),
            ("504", "HTTP 504 Gateway Timeout"),
            ("sign-in expired", "HTTP 401 Unauthorized: auth_expired"),
            ("rate limited", "HTTP 429 Too Many Requests: rate limit"),
            ("quota used up", "insufficient_quota: quota exceeded"),
        ];
        for (label, reason) in cases {
            let health = EndpointHealthRegistry::new(Duration::from_secs(120));
            let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-6-luna"));
            plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
            plan.push_fallback(route("openrouter", "gpt-6-luna"));
            let state = ActiveRouteState::from_plan_with_health(plan, health);

            assert!(
                state.has_available_fallback(),
                "{label}: prefer mode must offer the next endpoint"
            );
            let change = state
                .advance_after_failure(reason)
                .unwrap_or_else(|| panic!("{label}: the task must continue on deepseek"));
            assert_eq!(change.from_endpoint, "chatgpt", "{label}");
            assert_eq!(change.to_endpoint, "deepseek", "{label}");
            assert_eq!(state.current().model_id, "deepseek-v4-pro", "{label}");
        }
    }

    /// CF-PFB-R2 + R3. Fall back only while something is actually available,
    /// and do not keep hitting an endpoint whose quota is spent.
    #[test]
    fn a_cooled_down_endpoint_is_not_offered_again_within_its_window() {
        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-6-luna"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
        plan.push_fallback(route("openrouter", "gpt-6-luna"));
        let state = ActiveRouteState::from_plan_with_health(plan.clone(), health.clone());

        state
            .advance_after_failure("insufficient_quota: quota exceeded")
            .expect("deepseek takes over");
        assert!(
            !health.is_available("chatgpt"),
            "a spent quota must cool the endpoint down instead of retrying it"
        );
        assert!(
            state.has_available_fallback(),
            "openrouter is still available"
        );
        state
            .advance_after_failure("HTTP 503 Service Unavailable")
            .expect("openrouter takes over");
        assert!(
            !state.has_available_fallback(),
            "every endpoint was tried and cooled down"
        );
        assert!(
            state.advance_after_failure("HTTP 503 Service Unavailable").is_none(),
            "an exhausted fleet waits for recovery instead of looping"
        );

        // R3: the user's preferred endpoint is tried again on a new turn, and
        // is usable again once its window has passed.
        let cooled = ActiveRouteState::from_plan_with_health(plan, health);
        assert_eq!(
            cooled.current().endpoint_name,
            "chatgpt",
            "a new turn goes back to the preferred endpoint"
        );
        let recovered = ActiveRouteState::from_plan_with_health(
            {
                let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-6-luna"));
                plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
                plan
            },
            EndpointHealthRegistry::new(Duration::from_secs(0)),
        );
        assert!(recovered.has_available_fallback());
    }

    #[tokio::test]
    async fn m125_overloaded_route_remains_eligible_for_scheduled_retry() {
        let state = ActiveRouteState::from_plan_with_health(
            RouteCandidatePlan::new(route("pinned", "pro")),
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(Default::default())));
        state.record_current_failure("HTTP 529 overloaded");
        assert!(state.inner.lock().unwrap().failed_indices.is_empty(), "M125: overload waiting is not an exhausted route");
        assert!(state.admit_model_availability(None, false, None).await.unwrap().is_none());
        assert_eq!(state.current().endpoint_name, "pinned");
    }

    #[tokio::test]
    async fn m125_unconfigured_fallback_is_not_available() {
        let mut plan = RouteCandidatePlan::new(route("primary", "pro"));
        let mut missing = route("backup", "pro");
        missing.credential_ref = None;
        missing.legacy_inline_api_key = None;
        plan.push_fallback(missing);
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(Default::default())));
        assert!(!state.has_available_fallback(), "M125: credentials are required for a usable fallback");
    }

    /// M152/R1：留余量是软偏好。备选端点没有凭据就不算"可用备选"，被跳过的
    /// 首选端点必须原地留下，而不是把这一轮交给一个注定 AUTH_MISSING 的路由。
    #[test]
    fn m152_capped_primary_stays_when_the_fallback_has_no_credential() {
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.5"));
        let mut fallback = route("openrouter", "gpt-5.5");
        fallback.credential_ref = None;
        fallback.legacy_inline_api_key = None;
        plan.push_fallback(fallback);
        plan.skip_for_quota(
            "chatgpt",
            "GPT 本周窗口已用 80%，为给你留余量已切到 OpenRouter，约 18:20 恢复。".into(),
        );
        let state = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        assert_eq!(
            state.current().endpoint_name, "chatgpt",
            "M152: 缺凭据的备选不能被当成留余量的落点"
        );
        assert!(state.take_initial_route_change().is_none());
    }

    /// M164/R1/R5：用户上限是硬门禁，无备选也不得继续请求 GPT。
    #[tokio::test]
    async fn m164_reserve_capped_primary_waits_when_every_alternative_is_blocked() {
        m249_reserve_cap_assertions(|| {}).await;
    }

    // R1: deterministically interleave another test's clock write between the
    // quota observation and admission, retaining the original field assertion.
    #[tokio::test]
    async fn m249_parallel_clock_change_preserves_reserve_cap_resume() {
        let _serial = super::super::usage_windows::clock_test_lock();
        struct ResetClock;
        impl Drop for ResetClock {
            fn drop(&mut self) {
                super::super::usage_windows::set_clock_override_ms(None);
            }
        }
        let _reset = ResetClock;
        m249_reserve_cap_assertions(|| {
            std::thread::spawn(|| {
                super::super::usage_windows::set_clock_override_ms(Some(4_000_000_000_000));
            }).join().unwrap();
        }).await;
    }

    async fn m249_reserve_cap_assertions(interleave: impl FnOnce()) {
        let mut primary = route("chatgpt", "gpt-5.5");
        primary.base_url = "https://m152-primary.example".into();
        let mut fallback = route("chatgpt-backup", "gpt-5.5");
        fallback.base_url = "https://m152-backup.example".into();

        let mut settings = crate::config::settings::Settings::default();
        for (name, url) in [
            ("chatgpt", primary.base_url.clone()),
            ("chatgpt-backup", fallback.base_url.clone()),
        ] {
            settings.endpoints.insert(
                name.into(),
                crate::config::settings::Endpoint {
                    base_url: url,
                    key_ref: Some(format!("{name}-key-ref")),
                    api_style: crate::config::settings::ApiStyle::Chatgpt,
                    custom_models: vec![],
                    active_model: None,
                },
            );
        }

        let ledger = crate::agent::quota_cap::shared_quota_ledger();
        let now = crate::agent::usage_windows::now_ms();
        let quota = |ratio: f64| crate::agent::quota_cap::EndpointQuota {
            source: crate::agent::quota_cap::UsageSource::ServerReported,
            provider_allows_usage: false,
            five_hour: crate::agent::quota_cap::WindowUsage {
                used_ratio: ratio,
                resets_at_ms: Some(now + 1_800_000),
            },
            weekly: crate::agent::quota_cap::WindowUsage {
                used_ratio: 0.1,
                resets_at_ms: Some(now + 86_400_000),
            },
            observed_at_ms: now,
        };
        ledger.record_server_usage(&primary.base_url, quota(1.0));
        ledger.record_server_usage(&fallback.base_url, quota(1.0));
        interleave();

        let mut plan = RouteCandidatePlan::new(primary.clone());
        plan.push_fallback(fallback.clone());
        plan.skip_for_quota(
            "chatgpt",
            "GPT 本五小时窗口已用 85%，为给你留余量已切到 ChatGPT，约 18:20 恢复。".into(),
        );
        let state = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(settings)));

        let error = state.admit_model_availability(None, false, None).await.unwrap_err();
        let unavailable = ModelUnavailable::parse(&error).unwrap();
        assert_eq!(unavailable.resume_at_ms, Some(now + 1_800_000 + 250));
        assert!(!unavailable.notice.contains("继续使用"));
        assert!(state.inner.lock().unwrap().failures.is_empty());

        ledger.clear(&primary.base_url);
        ledger.clear(&fallback.base_url);
    }

    #[test]
    fn subscription_admission_ignores_local_limits_and_estimates() {
        use super::super::quota_cap::{shared_quota_ledger, EndpointQuota, TokenUsage, UsageSource, WindowUsage};
        use crate::config::settings::{Endpoint, QuotaCapConfig, Settings};

        let mut gpt = route("subscription-only", "gpt");
        gpt.base_url = "https://subscription-only.example".into();
        gpt.api_style = ApiStyle::Chatgpt;
        let mut config = Settings::default();
        config.endpoints.insert(gpt.endpoint_name.clone(), Endpoint {
            base_url: gpt.base_url.clone(), key_ref: None, api_style: ApiStyle::Chatgpt,
            custom_models: vec![], active_model: None,
        });
        config.subscription_quota_caps.insert(gpt.endpoint_name.clone(),
            QuotaCapConfig { five_hour_percent: 10, weekly_percent: 80 });
        let ledger = shared_quota_ledger();
        let now = 1_800_000_000_000;
        let usage = TokenUsage { input_tokens: 400_000_000, ..Default::default() };
        ledger.record_local_usage(&gpt.base_url, usage, now);
        assert!(gpt.unavailable_cause(&config, now, false).is_none(), "estimates cannot reject a subscription");
        let report = |used_ratio, observed_at_ms| EndpointQuota {
            source: UsageSource::LiveQuery,
            provider_allows_usage: false,
            five_hour: WindowUsage::empty(),
            weekly: WindowUsage { used_ratio, resets_at_ms: Some(now + 10000) },
            observed_at_ms,
        };
        ledger.record_server_usage(&gpt.base_url, report(0.81, now));
        ledger.record_local_usage(&gpt.base_url, usage, now + 1);
        assert!(gpt.unavailable_cause(&config, now + 2, false).is_none(), "an estimate must not inflate a service reading");
        ledger.record_server_usage(&gpt.endpoint_name, report(1.0, now + 3));
        assert!(gpt.unavailable_cause(&config, now + 4, true).is_some(), "service exhaustion must bind even when bypassing schedules");
        ledger.record_server_usage(&gpt.base_url, report(0.999, now + 5));
        assert!(gpt.unavailable_cause(&config, now + 6, false).is_none(), "rounding and an older alias must not block");
        let mut limits = serde_json::json!({
            "allowed": true,
            "limit_reached": false,
            "primary_window": {"used_percent": 100, "limit_window_seconds": 604800, "reset_after_seconds": 10}
        });
        let live = |limits: &serde_json::Value, at| {
            super::super::quota_live::parse_usage(&serde_json::json!({"rate_limit": limits}), at).unwrap()
        };
        let permitted = live(&limits, now + 7);
        ledger.record_server_usage(&gpt.base_url, permitted);
        assert_eq!(permitted.weekly.used_percent(now + 7), 100, "retain the provider percentage");
        assert!(gpt.unavailable_cause(&config, now + 8, false).is_none(), "explicit provider permission takes precedence over 100%");
        limits["limit_reached"] = true.into();
        ledger.record_server_usage(&gpt.base_url, live(&limits, now + 9));
        assert!(gpt.unavailable_cause(&config, now + 10, false).is_some(), "do not infer access from a conflicting or paid allowance");
        limits["allowed"] = false.into();
        ledger.record_server_usage(&gpt.base_url, live(&limits, now + 11));
        assert!(gpt.unavailable_cause(&config, now + 12, false).is_some(), "real service denial must bind");
        ledger.record_server_usage(&gpt.base_url, report(1.0, now + 13));
        assert!(gpt.unavailable_cause(&config, now + 10000, false).is_none(), "an expired window is not exhausted");
        ledger.clear(&gpt.endpoint_name);
        ledger.clear(&gpt.base_url);
    }

    #[tokio::test]
    async fn m164_hard_cap_matrix_and_deepseek_boundary() {
        let _serial = super::super::usage_windows::clock_test_lock();
        let clock = |time: &str| chrono::DateTime::parse_from_rfc3339(&format!("2026-10-13T{time}:00+08:00")).unwrap().timestamp_millis();
        let now = clock("10:00");
        super::super::usage_windows::set_clock_override_ms(Some(now));
        let mut gpt = route("m164-gpt", "gpt");
        gpt.base_url = "https://m164.synthetic.example".into();
        gpt.api_style = ApiStyle::Chatgpt;
        let mut plan = RouteCandidatePlan::new(gpt.clone());
        plan.push_fallback(route("deepseek", "pro"));
        let mut missing = route("openrouter", "synthetic");
        missing.credential_ref = None;
        missing.legacy_inline_api_key = None;
        plan.push_fallback(missing);
        let state = ActiveRouteState::from_plan_with_health(plan, EndpointHealthRegistry::new(Duration::from_secs(120)));
        let mut config = crate::config::settings::Settings::default();
        config.endpoints.insert("m164-gpt".into(), crate::config::settings::Endpoint {
            base_url: gpt.base_url.clone(), key_ref: None, api_style: ApiStyle::Chatgpt,
            custom_models: vec![], active_model: None,
        });
        config.model_usage_windows.insert(super::super::usage_windows::model_key("deepseek", "pro"), super::super::usage_windows::presets().remove("deepseek_off_peak").unwrap());
        state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(config)));
        let ledger = super::super::quota_cap::shared_quota_ledger();
        for (five, week, blocked) in [
            (0.81, 0.1, false), (0.80, 0.1, false), (0.79, 0.1, false),
            (0.21, 0.83, false), (0.37, 0.23, false), (0.999, 0.999, false),
            (1.0, 0.1, true), (0.21, 1.0, true),
        ] {
            ledger.record_server_usage(&gpt.base_url, super::super::quota_cap::EndpointQuota {
                source: super::super::quota_cap::UsageSource::ServerReported,
                provider_allows_usage: false,
                five_hour: super::super::quota_cap::WindowUsage { used_ratio: five, resets_at_ms: Some(clock("14:00")) },
                weekly: super::super::quota_cap::WindowUsage { used_ratio: week, resets_at_ms: Some(clock("16:00")) }, observed_at_ms: now,
            });
            let result = state.admit_model_availability(None, false, None).await;
            if blocked {
                let unavailable = ModelUnavailable::parse(&result.unwrap_err()).unwrap();
                assert_eq!(unavailable.resume_at_ms, Some(clock("12:00") + 250));
                assert!(!unavailable.notice.contains("已切到 OpenRouter"));
            } else {
                result.unwrap();
                assert_eq!(state.current().endpoint_name, "m164-gpt");
            }
        }
        ledger.record_server_usage(&gpt.base_url, super::super::quota_cap::EndpointQuota {
            source: super::super::quota_cap::UsageSource::ServerReported,
            provider_allows_usage: false,
            five_hour: super::super::quota_cap::WindowUsage { used_ratio: 1.0, resets_at_ms: Some(clock("14:00")) },
            weekly: super::super::quota_cap::WindowUsage::empty(), observed_at_ms: now,
        });
        // 忽略时段只放行 DeepSeek，绝不能放行已达硬上限的 GPT。
        state.admit_model_availability(None, true, None).await.unwrap();
        assert_eq!(state.current().endpoint_name, "deepseek");
        super::super::usage_windows::set_clock_override_ms(Some(clock("12:00")));
        state.admit_model_availability(None, false, None).await.unwrap();
        assert_eq!(state.current().endpoint_name, "deepseek");
        assert!(state.inner.lock().unwrap().failures.is_empty());
        assert!(state.attempt_snapshots(false).iter().all(|attempt| attempt.status != "failed"));
        ledger.clear(&gpt.base_url);
        super::super::usage_windows::set_clock_override_ms(None);
    }

    /// CF-PFB-R6. Fixed mode is a pin: one candidate, no fallback, ever.
    #[test]
    fn a_pinned_plan_never_offers_a_fallback() {
        let state = ActiveRouteState::from_plan_with_health(
            RouteCandidatePlan::new(route("deepseek", "deepseek-v4-pro")),
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );

        assert!(!state.has_available_fallback());
        assert!(state
            .advance_after_failure("HTTP 503 Service Unavailable")
            .is_none());
        assert_eq!(state.current().endpoint_name, "deepseek");
    }

    /// CF-QUOTA-R3. A subscription endpoint that reached its window cap hands
    /// the turn to the next candidate, and the session is told why in plain
    /// language.
    #[test]
    fn quota_capped_primary_hands_the_turn_to_the_next_candidate() {
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.5"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
        plan.skip_for_quota(
            "chatgpt",
            "GPT 本五小时窗口已用 80%，为给你留余量已切到 DeepSeek，约 18:20 恢复。".into(),
        );

        let health = EndpointHealthRegistry::new(Duration::from_secs(120));
        let state = ActiveRouteState::from_plan_with_health(plan, health.clone());
        assert_eq!(state.current().endpoint_name, "deepseek");

        let change = state
            .take_initial_route_change()
            .expect("handover is announced");
        assert_eq!(change.kind, RouteChangeKind::QuotaCap);
        assert_eq!(
            change.notice(),
            "GPT 本五小时窗口已用 80%，为给你留余量已切到 DeepSeek，约 18:20 恢复。"
        );
        // A quota handover is a preference change, not a health failure: the
        // endpoint stays healthy and the next turn returns to it.
        assert!(health.is_available("chatgpt"));
    }

    /// CF-QUOTA-R5. With nowhere to hand over to, the plan keeps the capped
    /// endpoint so the caller can report the honest reason instead of the
    /// constructor silently inventing an endpoint.
    #[test]
    fn quota_capped_primary_without_an_alternative_stays_put() {
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.5"));
        plan.skip_for_quota("chatgpt", "GPT 本五小时窗口已用 80%。".into());
        let state = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        assert_eq!(state.current().endpoint_name, "chatgpt");
        assert!(state.take_initial_route_change().is_none());
    }

    /// CF-QUOTA-R3. A handover never lands on another endpoint that is itself
    /// over its cap.
    #[test]
    fn a_quota_handover_never_lands_on_another_capped_endpoint() {
        let mut plan = RouteCandidatePlan::new(route("chatgpt", "gpt-5.5"));
        plan.push_fallback(route("chatgpt-alt", "gpt-5.5"));
        plan.push_fallback(route("deepseek", "deepseek-v4-pro"));
        plan.skip_for_quota("chatgpt", "GPT 本五小时窗口已用 80%。".into());
        plan.skip_for_quota("chatgpt-alt", "GPT 本每周窗口已用 80%。".into());
        let state = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        assert_eq!(state.current().endpoint_name, "deepseek");
    }
}

/// M210：没有可用模型时的现场（v1.91.65 10-30 08:44）。
#[cfg(test)]
mod m210_tests {
    use super::*;
    use crate::config::settings::ApiStyle;
    use std::time::Duration;

    fn route(endpoint: &str, model: &str) -> RouteCandidate {
        RouteCandidate {
            endpoint_name: endpoint.into(),
            model_id: model.into(),
            base_url: "https://synthetic.invalid".into(),
            credential_ref: Some(format!("{endpoint}-key-ref")),
            legacy_inline_api_key: None,
            supports_vision: false,
            api_style: ApiStyle::Openai,
        }
    }

    fn state_with(failures: Vec<(&str, &str, &str)>) -> ActiveRouteState {
        let mut plan = RouteCandidatePlan::new(route("deepseek", "deepseek-v4-pro"));
        plan.push_fallback(route("chatgpt", "gpt-5.5"));
        let state = ActiveRouteState::from_plan_with_health(
            plan,
            EndpointHealthRegistry::new(Duration::from_secs(120)),
        );
        {
            let mut inner = state.inner.lock().unwrap();
            for (endpoint, model, reason) in failures {
                inner.failures.push((endpoint.to_string(), model.to_string(), reason.to_string()));
            }
        }
        state
    }

    /// M210/R3：`PROVIDER_FATAL` 必须持久化服务方状态码与脱敏摘要。
    #[test]
    fn m210_fatal_attempt_persists_provider_status_and_summary() {
        let state = state_with(vec![(
            "deepseek",
            "deepseek-v4-pro",
            "provider returned an unexpected error: HTTP 422 upstream rejected api_key=sk-live-abc123456789",
        )]);
        let attempts = state.attempt_snapshots(false);
        let deepseek = attempts.iter().find(|a| a.endpoint == "deepseek").expect("failed route must be journaled");
        assert_eq!(deepseek.failure_code.as_deref(), Some("PROVIDER_FATAL"));
        assert_eq!(deepseek.provider_status, Some(422));
        let summary = deepseek.failure_summary.as_deref().expect("fatal needs a provider summary");
        assert!(summary.contains("upstream"), "{summary}");
        assert!(summary.contains("[redacted]"), "{summary}");
        assert!(!summary.contains("sk-live-abc123456789"), "summary must not leak keys: {summary}");
    }

    /// M210/R2：全为致命错误时仍然是没有可用模型，并说出供应商与服务方原因。
    #[test]
    fn m210_fatal_only_notice_names_provider_reason() {
        let state = state_with(vec![
            ("deepseek", "deepseek-v4-pro", "provider returned an unexpected error: HTTP 422 upstream returned 422"),
            ("chatgpt", "gpt-5.5", "provider returned an unexpected error: HTTP 422 upstream rejected request"),
        ]);
        let message = state.exhausted_error("no_model_available");
        let unavailable = ModelUnavailable::parse(&message).expect("fatal-only must still be a model wait, not a retry loop");
        let resume = unavailable.resume_at_ms.expect("fatal-only waits on a 5 minute window");
        assert!(resume > crate::agent::usage_windows::now_ms(), "resume must be in the future");
        assert!(unavailable.notice.contains("当前没有可用模型"), "{}", unavailable.notice);
        assert!(unavailable.notice.contains("5 分钟"), "{}", unavailable.notice);
        assert!(
            unavailable.notice.contains("PROVIDER_FATAL") || unavailable.notice.contains("upstream"),
            "the notice must name the provider reason: {}",
            unavailable.notice
        );
    }
}
