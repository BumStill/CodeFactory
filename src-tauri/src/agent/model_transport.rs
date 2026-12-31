// SPDX-License-Identifier: Apache-2.0
//! Desktop model transport (keystone slice 4.5a).
//!
//! The OpenAI-family transport — `call_openai_transport` (dispatch +
//! required→auto fallback), `call_chatgpt_model` (ChatGPT Responses SSE), and
//! `call_openai_model` (OpenAI-compatible chat SSE) — extracted verbatim out of
//! `AgentLoop` into `DesktopModelTransport`. This is a PURE mechanical move
//! (zero behaviour change): inherent methods, NOT the agent-loop `ModelTransport`
//! trait yet (that is slice 4.5b). The reactive retries (context-overflow,
//! vision-strip) stay in the loop wrapping the call; the `max_tokens →
//! max_completion_tokens` adaptation moves with `call_openai_model` (it is
//! internal to it).
//!
//! The struct owns only the transport's slice of `AgentLoop` state — no
//! `AppHandle` (#166), no `db`/`settings` (DB-pure since 4.4d; `reasoning_effort`
//! is a pre-resolved `&str` param). `cancel` is the SAME `Arc<AtomicBool>` the
//! loop holds (cloned, not fresh), so mid-stream and post-stream cancellation
//! observe identical state. Shared helpers live in the parent `agent` module and
//! are reached via `super::` (this is a child module, so it sees them).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use codefactory_agent_core::{provider_rejects_required_tool_choice, sanitize_completion_summary};
use reqwest::Client;
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use codefactory_agent_loop::transport::{
    EffectiveRoute, ModelResponse, ModelTransport, RoundOptions, RouteChange as LoopRouteChange,
    TransportError,
};

use super::events::EventSink;
use super::failover::{classify_provider_failure, ActiveRouteState, ProviderFailureClass, RouteCandidate};
use super::provider_recovery::{
    OverloadBudgetDecision, ProviderAttemptSpec, ProviderEpisodeSpec, ProviderMutation,
    ProviderOwnerPermit, ProviderRecoveryStore,
};
use super::{openai_tool_controls, validate_openai_sse_completion, StreamPoll};
use crate::config::settings::ApiStyle;
use crate::errors::Result;
use crate::openrouter::types::{
    ArgumentDelta, ChatMessage, ChatRequest, FunctionCall, StreamChunk, StreamEvent, StreamOptions, ToolCall,
    ToolDefinition, Usage,
};

/// The transport's slice of `AgentLoop` state. Built once per run by
/// `AgentLoop::model_transport` (clones only Arc/Client handles + small
/// Strings). Owns no `AppHandle` and no `db`/`settings`.
/// M279 / R2: what the request path needs to reserve before sending.
#[derive(Debug, Clone)]
pub(super) struct BillingAdmission {
    pub(super) endpoint: String,
    pub(super) model: String,
    pub(super) cny: Option<(crate::agent::quota_cap::daily_spend::PriceTable, f64)>,
    pub(super) usd_cap: Option<crate::agent::openai_api::UsdDailyCap>,
}

/// M279 / R2: an in-flight hold. It is released on drop when the request ends
/// without a settlement (error, cancel, early return), so a failed call cannot
/// keep headroom locked forever. The persisted usage event remains the single
/// place that adds actual spend; this guard only owns the hold.
struct BillingHold {
    cny: Option<u64>,
    usd: Option<u64>,
    usd_monthly: Option<u64>,
}

impl BillingHold {
    fn reserve(
        admission: &BillingAdmission,
        body: &serde_json::Value,
        max_output_tokens: Option<u32>,
    ) -> Result<Self> {
        // Conservative prompt estimate: one token per three bytes of the
        // serialized request, and at least one token.
        let bytes = serde_json::to_string(body).map(|body| body.len()).unwrap_or(0);
        let input_tokens = (bytes / 3).max(1) as i64;
        let output_tokens = max_output_tokens.unwrap_or(8192) as i64;
        let now = chrono::Utc::now().timestamp_millis();
        let mut hold = Self { cny: None, usd: None, usd_monthly: None };
        if let Some((prices, cap)) = &admission.cny {
            let amount = prices.estimate_cny(input_tokens, 0, output_tokens);
            match crate::agent::quota_cap::daily_spend::ledger().try_reserve(
                &admission.endpoint,
                amount,
                *cap,
                now,
            ) {
                Some(token) => hold.cny = Some(token),
                None => return Err(daily_budget_exhausted(&admission.endpoint)),
            }
        }
        if let Some(cap) = admission.usd_cap {
            let amount = crate::agent::openai_api::estimate_cost_usd(
                &admission.model,
                input_tokens,
                0,
                output_tokens,
            );
            hold.usd_monthly = crate::agent::openai_api::monthly_ledger().try_reserve(
                &admission.endpoint, amount, cap.monthly_cap_usd, now,
            );
            if hold.usd_monthly.is_none() {
                return Err(crate::errors::AppError::Other(
                    "DAILY_BUDGET_EXHAUSTED: OpenAI API 本月预算不足（含在途请求预留），系统自动重试/自愈。".into(),
                ));
            }
            if cap.is_enforcing() {
                hold.usd = crate::agent::openai_api::ledger().try_reserve(
                    &admission.endpoint, amount, cap.daily_cap_usd, now,
                );
                if hold.usd.is_none() {
                    return Err(daily_budget_exhausted(&admission.endpoint));
                }
            }
        }
        Ok(hold)
    }

    fn release(&mut self) {
        if let Some(token) = self.cny.take() {
            crate::agent::quota_cap::daily_spend::ledger().release_reservation(token);
        }
        if let Some(token) = self.usd_monthly.take() {
            crate::agent::openai_api::monthly_ledger().release_reservation(token);
        }
        if let Some(token) = self.usd.take() {
            crate::agent::openai_api::ledger().release_reservation(token);
        }
    }
}

impl Drop for BillingHold {
    fn drop(&mut self) {
        self.release();
    }
}

fn daily_budget_exhausted(endpoint: &str) -> crate::errors::AppError {
    crate::errors::AppError::Other(format!(
        "DAILY_BUDGET_EXHAUSTED: {} 今日预算已用尽（含在途请求预留），系统自动重试/自愈，额度恢复后自动继续。",
        crate::agent::failover::endpoint_label(endpoint)
    ))
}

pub(super) struct DesktopModelTransport {
    pub(super) http: Client,
    pub(super) events: Arc<dyn EventSink>,
    pub(super) model_id: String,
    pub(super) session_id: String,
    pub(super) base_url: String,
    pub(super) api_key: String,
    pub(super) api_style: ApiStyle,
    pub(super) cancel: Option<Arc<AtomicBool>>,
    /// Internal sidecars such as session-title generation need a strict output
    /// ceiling. `None` preserves the interactive transport's existing limits.
    pub(super) max_output_tokens: Option<u32>,
    /// M279 / R2: budget admission for this route, if a CNY or USD daily cap applies.
    pub(super) billing: Option<BillingAdmission>,
    /// Metadata sidecars must not pay for provider reasoning. A thinking route
    /// spends the whole output ceiling on hidden reasoning and returns an empty
    /// `content`, which is exactly how every session title generated through a
    /// DeepSeek thinking route was rejected. When set, the DeepSeek thinking
    /// patch is omitted so the request answers directly instead of thinking.
    pub(super) thinking_disabled: bool,
    /// Only a live user turn may consume a local login-save reply.
    pub(super) interactive_save: bool,
    /// The routed transport owns the retry budget for this request.
    pub(super) single_http_attempt: bool,
    /// Metadata prompts must not be echoed from transient Provider bodies into
    /// logs or retry events. Interactive requests retain their diagnostics.
    pub(super) retry_response_body: crate::http_util::RetryResponseBody,
    /// Present only for Objective-bound interactive/recovery work. It owns the
    /// exact write-ahead provider attempt and fences every POST/output/commit.
    pub(super) provider_attempt: Option<ProviderAttemptRuntime>,
    /// U33 / CF-PFB-R11. Set the moment this round's wire carries a tool call,
    /// even if the stream then breaks before the response is committed. The
    /// OpenAI-compatible parser only assembles `tool_calls` into the final
    /// response, so a truncated stream would otherwise look like plain text and
    /// be re-sent elsewhere after a side effect may already have got going.
    pub(super) round_side_effect_started: Arc<AtomicBool>,
}

pub(super) struct RoutedDesktopModelTransport {
    pub(super) http: Client,
    pub(super) events: Arc<dyn EventSink>,
    pub(super) session_id: String,
    pub(super) route_state: ActiveRouteState,
    pub(super) cancel: Option<Arc<AtomicBool>>,
    pub(super) turn_uncommitted_output: Arc<AtomicBool>,
    pub(super) turn_uncommitted_side_effect: Arc<AtomicBool>,
    pub(super) db: SqlitePool,
    pub(super) root_turn_id: Option<String>,
    pub(super) mutation_permit: Option<codefactory_agent_loop::tool::MutationPermit>,
    pub(super) context_authorization: Option<super::context_recovery::ContextRecoveryAuthorization>,
    pub(super) anonymous: bool,
    /// Foreground/recovered chat must never silently fall back to unreceipted
    /// provider I/O. Legacy task/subagent surfaces remain optional until their
    /// scheduler owner is represented by the unified mutation permit.
    pub(super) durable_provider_required: bool,
}

#[derive(Clone)]
pub(super) struct ProviderAttemptRuntime {
    store: ProviderRecoveryStore,
    permit: ProviderOwnerPermit,
    attempt_id: String,
    post_admitted: Arc<AtomicBool>,
}

/// Failure code recorded for a deterministic client-side rejection
/// (`type: invalid_request_error`, a required replay field missing, …).
///
/// INFORMATIONAL ONLY. It is what production triage reads to tell "the provider
/// rejected our bytes" apart from "the transport dropped" — it does not change
/// the durable replay decision: replay-safety is still decided by the no-effect
/// proof in `provider_recovery::record_failure`, because the state machine has
/// no "certain, no side effect, but must not be replayed" terminal state yet.
/// Making these failures stop consuming recovery budget requires adding that
/// state first (tracked as a follow-up on the PR).
pub const DETERMINISTIC_REJECTION_CODE: &str = "provider_request_deterministic_rejected";

/// A durable round asked for `tool_choice: required`, the provider refused it,
/// and the retry without it is a different request that needs its own attempt.
/// Only `RoutedDesktopModelTransport::complete` opens attempts, so the inner
/// transport reports this and the loop performs the downgrade.
const REQUIRED_TOOL_CHOICE_NEEDS_NEW_ATTEMPT: &str =
    "PROVIDER_REQUIRED_TOOL_CHOICE_NEEDS_NEW_ATTEMPT";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProviderFailureAction {
    RetrySafe,
    DurableWaiting,
}

fn same_recovery_action(
    name: &str,
    previous: &serde_json::Value,
    next: &serde_json::Value,
    latest: bool,
) -> bool {
    match name {
        "browser_session" => crate::tools::browser_session::same_recovery_action(previous, next, latest),
        "bash" => super::tool_backend::same_bash_write(name, previous, next),
        _ => false,
    }
}

// CF-DOT-027E. Stream the first answer normally. A recovery attempt is
// provisional until its prefix and the entire batch of tools are validated.
struct ResumeEvents {
    delegate: Arc<dyn EventSink>,
    visible: Arc<std::sync::Mutex<String>>,
    recovering: bool,
    // No wake text is visible until the response is accepted. Do not count
    // hidden fragments as a prefix that a retry must reproduce.
    defer_wake_text: bool,
}

impl EventSink for ResumeEvents {
    fn emit(&self, event: StreamEvent) {
        match &event {
            StreamEvent::TextDelta { content } => {
                if self.recovering || self.defer_wake_text { return; }
                self.visible.lock().unwrap().push_str(content);
            }
            StreamEvent::ToolCallStart { .. } | StreamEvent::ToolCallArgsDelta { .. }
                | StreamEvent::ToolCallEnd { .. } if self.recovering => return,
            _ => {}
        }
        self.delegate.emit(event);
    }

    fn usage_recorded(&self, session_id: &str) {
        self.delegate.usage_recorded(session_id);
    }
}

// Gate retries using structured codes only. Never propagate the provider's
// free-form error payload into the transcript or an automatic retry notice.
pub(super) fn stream_error(event: &serde_json::Value) -> crate::errors::AppError {
    let error = event.pointer("/response/error").or_else(|| event.get("error")).unwrap_or(event);
    let code = error["code"].as_str().or_else(|| error["type"].as_str()).unwrap_or("");
    let message = match code {
        "invalid_api_key" | "authentication_error" | "permission_error" | "unauthorized"
            | "permission_denied" | "access_denied" | "401" | "403" =>
            "MODEL_OUTPUT_REJECTED: authentication",
        "model_not_found" | "unsupported_model" | "model_not_supported" | "unknown_model" =>
            "MODEL_OUTPUT_REJECTED: model_not_found",
        "invalid_request_error" | "bad_request" | "insufficient_quota"
            | "content_filter" | "billing_error" | "400" | "402" | "404" =>
            "MODEL_OUTPUT_REJECTED: request",
        _ => "MODEL_OUTPUT_PROVIDER_ERROR: 模型服务在回复过程中返回错误",
    };
    crate::errors::AppError::Other(message.into())
}

fn resumable_failure(error: &TransportError) -> Option<&'static str> {
    let message = error.message();
    if error.forbids_replay() { return None; }
    if message.starts_with("MODEL_OUTPUT_EMPTY:") { return Some("MODEL_OUTPUT_EMPTY"); }
    if message.starts_with("MODEL_OUTPUT_TRUNCATED:") { return Some("MODEL_OUTPUT_TRUNCATED"); }
    if message.starts_with("MODEL_OUTPUT_PROVIDER_ERROR:") { return Some("MODEL_OUTPUT_PROVIDER_ERROR"); }
    if message.starts_with("MODEL_OUTPUT_INCOMPLETE: OpenAI Responses stream ended")
        || message.starts_with("OpenAI-compatible stream ended")
        || message.starts_with("OpenAI-compatible stream contained")
        || message.starts_with("Anthropic stream ended without message_stop")
        || message.starts_with("provider_stream_interrupted_no_side_effect:")
        || (message.contains("HTTP 429") && matches!(classify_provider_failure(message), ProviderFailureClass::RateLimited))
        || matches!(classify_provider_failure(message), ProviderFailureClass::TransportUnreachable)
    {
        return Some("MODEL_OUTPUT_STREAM");
    }
    None
}

struct TrackingEventSink {
    delegate: Arc<dyn EventSink>,
    output_started: Arc<AtomicBool>,
    /// U33 / CF-PFB-R10. Whether THIS round put a tool call (or its result) on
    /// the wire. Plain text on the wire is re-sendable: replaying it costs one
    /// extra paid call and nothing else. A tool call is not — it may already
    /// have started something outside the conversation — so only this flag,
    /// never `output_started`, is allowed to keep the cautious path (R11).
    round_side_effect_started: Arc<AtomicBool>,
    turn_uncommitted_output: Arc<AtomicBool>,
    turn_uncommitted_side_effect: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl EventSink for TrackingEventSink {
    fn emit(&self, event: StreamEvent) {
        if matches!(
            event,
            StreamEvent::TextDelta { .. }
                | StreamEvent::ToolCallStart { .. }
                | StreamEvent::ToolResult { .. }
        ) {
            self.output_started.store(true, Ordering::SeqCst);
            self.turn_uncommitted_output.store(true, Ordering::SeqCst);
            if matches!(
                event,
                StreamEvent::ToolCallStart { .. } | StreamEvent::ToolResult { .. }
            ) {
                self.round_side_effect_started.store(true, Ordering::SeqCst);
                self.turn_uncommitted_side_effect.store(true, Ordering::SeqCst);
            }
        }
        self.delegate.emit(event);
    }

    fn usage_recorded(&self, session_id: &str) {
        self.delegate.usage_recorded(session_id);
    }
}

fn effective_route(route: &RouteCandidate) -> EffectiveRoute {
    EffectiveRoute {
        endpoint_name: route.endpoint_name.clone(),
        model_id: route.model_id.clone(),
        base_url: route.base_url.clone(),
        is_chatgpt: matches!(route.api_style, ApiStyle::Chatgpt),
    }
}

/// The ChatGPT subscription Codex backend rejects `max_output_tokens` on the
/// Responses route even though the public Responses API accepts that field.
/// Keep the local metadata marker on the transport, but do not put its output
/// ceiling on this wire contract. Metadata generation remains bounded by its
/// deadline, short-title prompt, and strict local output validation.
fn chatgpt_wire_output_ceiling(_local_ceiling: Option<u32>) -> Option<u32> {
    None
}

fn build_openai_responses_input(messages: &[ChatMessage]) -> (String, Vec<serde_json::Value>) {
    let mut instructions = String::new();
    let mut input = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "system" => instructions = super::AgentLoop::content_to_text(&message.content),
            "tool" => input.push(serde_json::json!({
                "type": "function_call_output",
                "call_id": message.tool_call_id.clone().unwrap_or_default(),
                "output": super::AgentLoop::content_to_text(&message.content),
            })),
            "assistant" => {
                let text = super::AgentLoop::content_to_text(&message.content);
                if !text.is_empty() {
                    input.push(serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}],
                    }));
                }
                if let Some(tool_calls) = &message.tool_calls {
                    for call in tool_calls {
                        input.push(serde_json::json!({
                            "type": "function_call",
                            "call_id": call.id,
                            "name": call.function.name,
                            "arguments": call.function.arguments,
                        }));
                    }
                }
            }
            _ => input.push(serde_json::json!({
                "type": "message",
                "role": "user",
                "content": super::AgentLoop::content_to_chatgpt_user_parts(&message.content),
            })),
        }
    }
    (instructions, input)
}

fn build_chatgpt_responses_body(
    model_id: &str,
    instructions: String,
    input: Vec<serde_json::Value>,
    tools: Vec<serde_json::Value>,
    require_tool: bool,
    reasoning_effort: &str,
    local_output_ceiling: Option<u32>,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": model_id,
        "instructions": instructions,
        "input": input,
        "tool_choice": if tools.is_empty() {
            "none"
        } else if require_tool {
            "required"
        } else {
            "auto"
        },
        "parallel_tool_calls": false,
        "store": false,
        "stream": true,
        "reasoning": { "effort": reasoning_effort, "summary": "auto" },
    });
    if let Some(ceiling) = chatgpt_wire_output_ceiling(local_output_ceiling) {
        body["max_output_tokens"] = serde_json::json!(ceiling);
    }
    if !tools.is_empty() {
        body["tools"] = serde_json::Value::Array(tools);
    }
    body
}

fn responses_arguments(item: &serde_json::Value, missing: &str) -> Result<String> {
    match item.get("arguments") {
        Some(serde_json::Value::String(text)) => Ok(text.clone()),
        Some(object @ serde_json::Value::Object(_)) => Ok(object.to_string()),
        None => Ok(missing.into()),
        _ => Err(crate::errors::AppError::Other(
            "MODEL_OUTPUT_STREAM: expected a function arguments object or JSON text".into(),
        )),
    }
}

fn parse_openai_responses_sse(
    payload: &str,
    tool_started: &AtomicBool,
) -> Result<(String, Vec<ToolCall>, Option<Usage>, Option<String>)> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls = Vec::new();
    for line in payload.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim_start();
        if data == "[DONE]" {
            break;
        }
        let Ok(event) = serde_json::from_str::<serde_json::Value>(data) else {
            continue;
        };
        if event.pointer("/item/type").and_then(|v| v.as_str()) == Some("function_call")
            || event["type"] == "response.function_call_arguments.delta"
        {
            tool_started.store(true, Ordering::SeqCst);
        }
        match event.get("type").and_then(|v| v.as_str()).unwrap_or("") {
            "response.output_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(|v| v.as_str()) {
                    text.push_str(delta);
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = event.get("delta").and_then(|v| v.as_str()) {
                    reasoning.push_str(delta);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = event.get("item").filter(|item| {
                    item.get("type").and_then(|v| v.as_str()) == Some("function_call")
                }) {
                    calls.push(ToolCall {
                        id: item.get("call_id").and_then(|v| v.as_str()).unwrap_or("").into(),
                        r#type: "function".into(),
                        function: FunctionCall {
                            name: item.get("name").and_then(|v| v.as_str()).unwrap_or("").into(),
                            arguments: responses_arguments(item, "{}")?,
                        },
                    });
                }
            }
            "response.completed" => {
                validate_responses_completed(&event)?;
                let usage = event.pointer("/response/usage").and_then(parse_responses_usage);
                return Ok((text, calls, usage, (!reasoning.is_empty()).then_some(reasoning)));
            }
            "response.incomplete" => return Err(responses_event_incomplete(&event)),
            "response.failed" | "error" => return Err(stream_error(&event)),
            _ => {}
        }
    }
    // Neither a generic sentinel nor EOF can commit accumulated text or tools.
    Err(crate::errors::AppError::Other(
        "MODEL_OUTPUT_INCOMPLETE: OpenAI Responses stream ended before response.completed".into(),
    ))
}


fn parse_responses_usage(u: &serde_json::Value) -> Option<Usage> {
    if !u.is_object() {
        return None;
    }
    let input = u
        .get("input_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32;
    let output = u
        .get("output_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        .min(u32::MAX as u64) as u32;
    let prompt_tokens_details = u
        .pointer("/input_tokens_details/cached_tokens")
        .and_then(|v| v.as_u64())
        .or_else(|| u.get("prompt_cache_hit_tokens").and_then(|v| v.as_u64()))
        .map(|cached| crate::openrouter::types::PromptTokenDetails {
            cached_tokens: cached.min(u32::MAX as u64) as u32,
        });
    let completion_tokens_details = u
        .pointer("/output_tokens_details/reasoning_tokens")
        .and_then(|v| v.as_u64())
        .map(|reasoning| crate::openrouter::types::CompletionTokenDetails {
            reasoning_tokens: reasoning.min(u32::MAX as u64) as u32,
        });
    Some(Usage {
        prompt_tokens: input,
        completion_tokens: output,
        total_tokens: input.saturating_add(output),
        cost: u.get("cost").and_then(|v| v.as_f64()),
        prompt_tokens_details,
        completion_tokens_details,
    })
}

fn should_use_openai_responses(base_url: &str, model_id: &str) -> bool {
    let base = base_url.to_ascii_lowercase();
    let model = model_id.to_ascii_lowercase();
    model.starts_with("gpt-6") && !base.contains("openrouter")
}

const STREAM_INTERRUPTION_RETRY_LIMIT: u32 = 2;
const STREAM_INTERRUPTION_RETRY_BASE_MS: u64 = 250;
const CUT_TOOL_ARGUMENTS: &str = "MODEL_OUTPUT_STREAM: incomplete tool arguments before dispatch";

pub(super) fn chatgpt_timeout_detail(error: &str) -> Option<(&str, &'static str)> {
    let (_, detail) = error.split_once("provider_stream_interrupted_no_side_effect: ")?;
    if detail.starts_with("模型 ") && detail.ends_with(" 首次回复超时") {
        Some((detail, "ChatGPT 首次回复超时，本轮已结束。"))
    } else if detail == "ChatGPT Responses SSE idle deadline exceeded; retry the same turn" {
        Some((detail, "ChatGPT 回复中断，等待后续内容超时，本轮已结束。"))
    } else {
        None
    }
}

fn subscription_http_interruption(message: &str) -> bool {
    let message = message.strip_prefix(super::failover::TRANSIENT_IO).unwrap_or(message);
    message.starts_with("HTTP error: error sending request for url (")
        || message == "HTTP error: error decoding response body"
}

fn is_replay_safe_stream_interruption(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("provider_stream_interrupted_no_side_effect")
        || lower.contains("error decoding response body")
        || lower.contains("connection closed before message completed")
        || lower.contains("unexpected eof")
}

fn stream_interruption_retry_delay(attempt: usize) -> std::time::Duration {
    let exponent = attempt.saturating_sub(1).min(4) as u32;
    std::time::Duration::from_millis(
        STREAM_INTERRUPTION_RETRY_BASE_MS.saturating_mul(2_u64.saturating_pow(exponent)),
    )
}

pub(super) fn classify_adapter_error(error: crate::errors::AppError) -> TransportError {
    use std::error::Error;
    if let crate::errors::AppError::Http(http) = &error {
        let mut cause = http.source();
        let mut interrupted = http.is_timeout();
        while let Some(source) = cause {
            if let Some(protocol) = source.downcast_ref::<hyper::Error>() {
                interrupted |= protocol.is_incomplete_message() || protocol.is_timeout();
            }
            if let Some(io) = source.downcast_ref::<std::io::Error>() {
                use std::io::ErrorKind::*;
                interrupted |= matches!(io.kind(), ConnectionAborted | ConnectionRefused | ConnectionReset | BrokenPipe | TimedOut | UnexpectedEof);
            }
            cause = source.source();
        }
        if interrupted && http.status().is_none() {
            return TransportError::Retryable(format!("{}{error}", super::failover::TRANSIENT_IO));
        }
    }
    classify_transport_error(error.to_string())
}

fn classify_transport_error(message: String) -> TransportError {
    if classify_provider_failure(&message).permits_endpoint_failover() {
        TransportError::Retryable(message)
    } else {
        TransportError::Fatal(message)
    }
}

fn provider_digest(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    format!("sha256:{:x}", hasher.finalize())
}

pub(crate) const WAKE_RESPONSE_REJECTED: &str = "model wake response admission rejected";

fn provider_transport_error(context: &str, error: impl std::fmt::Display) -> TransportError {
    TransportError::Fatal(format!("{context}: {error}"))
}

fn require_provider_applied<T>(
    mutation: ProviderMutation<T>,
    rung: &str,
) -> std::result::Result<T, TransportError> {
    match mutation {
        ProviderMutation::Applied(value) => Ok(value),
        ProviderMutation::Fenced => Err(TransportError::Fatal(format!(
            "PROVIDER_OWNER_FENCED: durable owner changed before {rung}"
        ))),
    }
}

impl ProviderAttemptRuntime {
    pub(super) async fn admit_post(&self) -> std::result::Result<(), TransportError> {
        let mutation = self
            .store
            .mark_in_flight(
                &self.permit,
                &self.attempt_id,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|error| provider_transport_error("provider POST admission failed", error))?;
        require_provider_applied(mutation, "provider POST")?;
        self.post_admitted.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub(super) async fn checkpoint_text(
        &self,
        content: &str,
    ) -> std::result::Result<(), TransportError> {
        let mutation = self
            .store
            .append_partial_output(
                &self.permit,
                &self.attempt_id,
                content,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|error| {
                provider_transport_error("provider output checkpoint failed", error)
            })?;
        require_provider_applied(mutation, "provider output emit")?;
        Ok(())
    }

    pub(super) async fn checkpoint_output_event(&self) -> std::result::Result<(), TransportError> {
        let mutation = self
            .store
            .latch_output_event(
                &self.permit,
                &self.attempt_id,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|error| provider_transport_error("provider output latch failed", error))?;
        require_provider_applied(mutation, "provider output emit")?;
        Ok(())
    }

    async fn commit_response(
        &self,
        response: &ModelResponse,
    ) -> std::result::Result<(), TransportError> {
        let tool_identity = response
            .tool_calls
            .iter()
            .map(|call| {
                serde_json::json!({
                    "id": call.id,
                    "name": call.function.name,
                    "arguments_digest": provider_digest(&[call.function.arguments.as_bytes()]),
                })
            })
            .collect::<Vec<_>>();
        let response_identity = serde_json::to_vec(&serde_json::json!({
            "text_digest": provider_digest(&[response.text.as_bytes()]),
            "tools": tool_identity,
            "reasoning_digest": response.reasoning.as_deref().map(|value| provider_digest(&[value.as_bytes()])),
        }))
        .map_err(|error| provider_transport_error("provider response digest failed", error))?;
        let response_digest = provider_digest(&[&response_identity]);
        let mutation = self
            .store
            .commit_response(
                &self.permit,
                &self.attempt_id,
                &response_digest,
                &response.text,
                false,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|error| provider_transport_error("provider response commit failed", error))?;
        require_provider_applied(mutation, "provider response commit")?;
        Ok(())
    }

    async fn settle_failure(
        &self,
        error: &TransportError,
    ) -> std::result::Result<ProviderFailureAction, TransportError> {
        self.settle_failure_with_failover(error, false).await
    }

    /// U30: `endpoint_failover_available` says the caller proved that this turn
    /// streamed no output, latched no side effect, and has a different currently
    /// usable endpoint to continue on. The failure must then stay endpoint-scoped
    /// instead of escalating into an objective-level wait.
    async fn settle_failure_with_failover(
        &self,
        error: &TransportError,
        endpoint_failover_available: bool,
    ) -> std::result::Result<ProviderFailureAction, TransportError> {
        let text = error.message();
        let overloaded = codefactory_agent_loop::context::is_provider_overloaded(text);
        let explicit_response = text.to_ascii_lowercase().contains("http ")
            || text.contains("后端请求失败（")
            || text.contains("Bad Request");
        // A deterministic client-side rejection is NOT a replay-safe failure:
        // the identical request can only be rejected identically, so replaying
        // it burns recovery budget for a guaranteed-identical 400 (production
        // 2026-09-29: three consecutive replay attempts, three identical
        // `invalid_request_error` 400s). Classified as replayed=no below, which
        // the durable receipt records as a non-replayable failure.
        let deterministic = is_deterministic_request_rejection(text);
        let stream_interruption = is_replay_safe_stream_interruption(text);
        let replayable = stream_interruption
            || ((!self.post_admitted.load(Ordering::SeqCst) || explicit_response) && !deterministic);
        let (failure_class, failure_code) = if is_quota_exhausted(text) {
            // U33 / M51: the endpoint answered, and the answer was "your quota
            // is used up". Checked before the overload arm, because
            // `is_provider_overloaded` also matches a bare "429" and would
            // otherwise charge a long, known reset window against the transient
            // three-attempt budget.
            ("provider_quota_exhausted", "provider_quota_exhausted")
        } else if overloaded {
            ("provider_overload", "provider_overloaded")
        } else if text.to_ascii_lowercase().contains("auth")
            || text.contains("401")
            || text.contains("credential")
        {
            ("provider_auth", "provider_auth_unavailable")
        } else if deterministic {
            ("provider_rejected", DETERMINISTIC_REJECTION_CODE)
        } else if replayable {
            ("provider_rejected", "provider_request_rejected")
        } else {
            ("provider_transport", "provider_external_state_uncertain")
        };
        let mutation = self
            .store
            .record_failure(
                &self.permit,
                &self.attempt_id,
                failure_class,
                failure_code,
                replayable,
                endpoint_failover_available,
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .map_err(|store_error| {
                provider_transport_error("provider failure receipt failed", store_error)
            })?;
        let decision = require_provider_applied(mutation, "provider failure settle")?;
        Ok(match decision {
            OverloadBudgetDecision::RetryAfter { .. } => ProviderFailureAction::RetrySafe,
            OverloadBudgetDecision::DurableWaiting { .. } => ProviderFailureAction::DurableWaiting,
        })
    }
}

impl RoutedDesktopModelTransport {
    async fn wait_for_stream_retry(&self, retries: &mut usize) {
        *retries += 1;
        let delay = stream_interruption_retry_delay(*retries);
        self.events.emit(StreamEvent::TransportRetry {
            label: "流式连接中断".into(),
            attempt: *retries as u32,
            max_attempts: STREAM_INTERRUPTION_RETRY_LIMIT,
            delay_ms: delay.as_millis() as u64,
            reason: format!(
                "模型连接中断，系统自动重试/自愈（第 {} 次）",
                *retries
            ),
        });
        tokio::time::sleep(delay).await;
    }

    fn overload_wait(&self, route: &RouteCandidate) -> String {
        let unavailable = super::failover::ModelUnavailable {
            resume_at_ms: Some(chrono::Utc::now().timestamp_millis().saturating_add(60_000)),
            notice: format!("模型 {} 服务过载；当前没有可用备用路由（固定模型不会切换），约 60 秒后自动观测，等待服务恢复，无需回复继续。", route.model_id),
        };
        self.events.emit(StreamEvent::TransportRetry {
            label: "等唤醒".into(), attempt: 0, max_attempts: 0,
            delay_ms: 60_000, reason: unavailable.notice.clone(),
        });
        unavailable.encode()
    }

    /// U27 / CF-WSC-R6: a queued remediation whose binding row no longer exists
    /// cannot be replayed. When the objective's session still has one live turn,
    /// that turn owns the work now (the user continued the session, possibly
    /// after an app restart), so the stale claim is *superseded* — reporting it
    /// as a missing durable identity failed the continued session every few
    /// minutes without a single step of progress. Without a live turn the claim
    /// really is unidentifiable, and the caller keeps the fail-closed answer.
    fn failure_with_chain(&self, error: TransportError) -> TransportError {
        let Some(primary) = self.route_state.primary_failure_reason() else {
            return error;
        };
        if matches!(classify_provider_failure(&primary), ProviderFailureClass::TransportUnreachable)
            && self.route_state.attempt_snapshots(false).iter().filter(|attempt| attempt.status == "failed")
                .map(|attempt| &attempt.endpoint).collect::<std::collections::HashSet<_>>().len() > 1 {
            TransportError::Retryable(self.route_state.exhausted_error(error.message()))
        } else {
            error
        }
    }

    async fn stale_remediation_is_superseded_by_live_turn(
        &self,
        objective_id: &str,
    ) -> std::result::Result<bool, TransportError> {
        let row = sqlx::query(
            "SELECT o.status AS objective_status,
                    COALESCE(NULLIF(o.resume_cursor, ''), o.root_turn_id) AS active_root_turn_id
             FROM objectives o WHERE o.id=?",
        )
        .bind(objective_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|error| provider_transport_error("reconcile stale remediation", error))?;
        let Some(row) = row else {
            return Ok(false);
        };
        let objective_status: String = row.get("objective_status");
        if matches!(
            objective_status.as_str(),
            "completed" | "cancelled" | "failed" | "legacy_orphan"
        ) {
            return Ok(false);
        }
        let active_root: Option<String> = row.get("active_root_turn_id");
        let active_root = active_root.unwrap_or_default();
        if active_root.is_empty() {
            return Ok(false);
        }
        // M79: ownership is durable before (and independently of) its UI
        // projection. A restart or a newly admitted user root can leave that
        // projection absent while the same objective already has a valid binding.
        let bound: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM objective_bindings b
             JOIN objectives o ON o.id=b.objective_id
             WHERE o.id=? AND o.session_id=?
               AND b.resource_kind='chat_root_turn' AND b.resource_id=?
               AND o.status NOT IN ('completed','cancelled','failed','legacy_orphan')",
        )
        .bind(objective_id)
        .bind(self.session_id.as_str())
        .bind(&active_root)
        .fetch_one(&self.db)
        .await
        .map_err(|error| provider_transport_error("reconcile durable remediation binding", error))?;
        if bound > 0 {
            return Ok(true);
        }
        let has_turn_state: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type='table' AND name='chat_turn_state'",
        )
        .fetch_one(&self.db)
        .await
        .map_err(|error| provider_transport_error("reconcile stale remediation", error))?;
        if has_turn_state != 1 {
            return Ok(false);
        }
        let live: i64 = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM chat_turn_state turn
             JOIN objectives objective ON objective.id=turn.objective_id
             WHERE turn.objective_id=? AND turn.root_turn_id=? AND turn.session_id=?
               AND turn.status NOT IN ('completed','cancelled')
               AND objective.status NOT IN
                   ('completed','cancelled','failed','legacy_orphan')",
        )
        .bind(objective_id)
        .bind(&active_root)
        .bind(self.session_id.as_str())
        .fetch_one(&self.db)
        .await
        .map_err(|error| provider_transport_error("reconcile stale remediation", error))?;
        Ok(live == 1)
    }

    async fn resolve_provider_owner(
        &self,
    ) -> std::result::Result<Option<ProviderOwnerPermit>, TransportError> {
        if self.anonymous && self.mutation_permit.is_none() {
            return Ok(None);
        }
        let Some(root_turn_id) = self.root_turn_id.as_deref().filter(|id| !id.trim().is_empty()) else {
            if self.durable_provider_required || self.mutation_permit.is_some() {
                return Err(TransportError::Fatal(
                    "PROVIDER_DURABLE_IDENTITY_MISSING: chat has no root turn".into(),
                ));
            }
            return Ok(None);
        };

        if let Some(permit) = self.mutation_permit.as_ref() {
            let Some(binding_id) = permit.binding_id.as_deref() else {
                return Err(TransportError::Fatal(
                    "PROVIDER_DURABLE_IDENTITY_MISSING: remediation has no binding".into(),
                ));
            };
            let Some(resource_generation) = permit.resource_generation else {
                return Err(TransportError::Fatal(
                    "PROVIDER_DURABLE_IDENTITY_MISSING: remediation has no binding generation"
                        .into(),
                ));
            };
            let row = sqlx::query(
                "SELECT o.revision, o.session_id,
                        COALESCE(NULLIF(o.resume_cursor, ''), o.root_turn_id) AS active_root_turn_id
                 FROM objectives o
                 JOIN objective_bindings b ON b.id=? AND b.objective_id=o.id
                 WHERE o.id=? AND b.resource_generation=?
                   AND b.resource_kind='chat_root_turn'
                   AND b.resource_id=COALESCE(NULLIF(o.resume_cursor, ''), o.root_turn_id)",
            )
            .bind(binding_id)
            .bind(&permit.objective_id)
            .bind(resource_generation)
            .fetch_optional(&self.db)
            .await
            .map_err(|error| provider_transport_error("resolve provider remediation", error))?;
            let row = match row {
                Some(row) => row,
                None => {
                    // U27 / CF-WSC-R6: the binding row is gone. When the session
                    // still has a live turn, that turn owns the work and this
                    // claim is merely superseded — replaying it can never
                    // succeed, so report that instead of failing the continued
                    // session with a missing durable identity every few minutes.
                    // Without a live turn the claim genuinely is unidentifiable.
                    return Err(TransportError::Fatal(
                        if self
                            .stale_remediation_is_superseded_by_live_turn(&permit.objective_id)
                            .await?
                        {
                            "PROVIDER_DURABLE_IDENTITY_SUPERSEDED: remediation superseded by the objective's current turn".into()
                        } else {
                            "PROVIDER_DURABLE_IDENTITY_MISSING: remediation binding disappeared"
                                .into()
                        },
                    ));
                }
            };
            let session_id: Option<String> = row.get("session_id");
            let objective_root: Option<String> = row.get("active_root_turn_id");
            if session_id.as_deref() != Some(self.session_id.as_str()) {
                return Err(TransportError::Fatal(
                    "PROVIDER_DURABLE_IDENTITY_MISSING: remediation session changed".into(),
                ));
            }
            if objective_root.as_deref() != Some(root_turn_id) {
                // U18/R3: `root_turn_id` here is the session's latest user
                // turn, but the Objective's live turn is its own
                // `COALESCE(resume_cursor, root_turn_id)`. They diverge exactly
                // when a user message superseded this system remediation. The
                // old code fataled the same way every retry, burning the whole
                // recovery budget on a deterministic error. Reconcile instead:
                // ask the Objective which turn is live, and only an
                // undecidable identity stops the run.
                let superseded = self
                    .stale_remediation_is_superseded_by_live_turn(&permit.objective_id)
                    .await?;
                return Err(TransportError::Fatal(if superseded {
                    "PROVIDER_DURABLE_IDENTITY_SUPERSEDED: remediation superseded by the objective's current turn".into()
                } else {
                    "PROVIDER_DURABLE_IDENTITY_MISMATCH: remediation session/root changed".into()
                }));
            }
            return Ok(Some(ProviderOwnerPermit::remediation(
                &permit.objective_id,
                row.get::<i64, _>("revision"),
                binding_id,
                resource_generation,
                &permit.remediation_id,
                &permit.owner,
                permit.claim_epoch,
            )));
        }

        // Only ordinary thin turns omit the provider ledger. Explicit recovery
        // claims must pass the binding and generation checks above.
        if super::thin::is_thin(&self.db, &self.session_id).await {
            return Ok(None);
        }

        let row = sqlx::query(
            "SELECT o.id AS objective_id, o.revision, b.id AS binding_id,
                    b.resource_generation, c.run_instance_id
             FROM chat_run_controls c
             JOIN objectives o ON o.id=c.objective_id AND o.revision=c.objective_revision
             JOIN objective_bindings b ON b.objective_id=o.id
                AND b.resource_kind='chat_root_turn' AND b.resource_id=c.root_turn_id
             WHERE c.session_id=? AND c.root_turn_id=? AND c.status='active'
               AND o.session_id=c.session_id
               -- A reprompt keeps o.root_turn_id at the ORIGINAL turn and moves
               -- the live turn into resume_cursor, so a bare o.root_turn_id
               -- comparison found 0 and fatalled every wake of an exhausted
               -- session (2026-09-08). Resolve the current turn the same way
               -- the remediation branch above already does.
               AND COALESCE(NULLIF(o.resume_cursor, ''), o.root_turn_id)=c.root_turn_id
               AND o.status='active'
             ORDER BY b.resource_generation DESC LIMIT 2",
        )
        .bind(&self.session_id)
        .bind(root_turn_id)
        .fetch_all(&self.db)
        .await
        .map_err(|error| provider_transport_error("resolve foreground provider owner", error))?;
        if row.len() != 1 {
            if self.durable_provider_required {
                return Err(TransportError::Fatal(format!(
                    "PROVIDER_DURABLE_IDENTITY_MISSING: expected one active chat binding, found {}",
                    row.len()
                )));
            }
            return Ok(None);
        }
        let row = &row[0];
        let revision = row.get::<i64, _>("revision");
        Ok(Some(ProviderOwnerPermit::chat_run(
            row.get::<String, _>("objective_id"),
            revision,
            row.get::<String, _>("binding_id"),
            row.get::<i64, _>("resource_generation"),
            row.get::<String, _>("run_instance_id"),
            revision,
        )))
    }

    async fn prepare_provider_attempt(
        &self,
        route: &RouteCandidate,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        opts: &RoundOptions,
    ) -> std::result::Result<Option<ProviderAttemptRuntime>, TransportError> {
        if let Some(authorization) = self.context_authorization.as_ref() {
            let Some(permit) = self.mutation_permit.as_ref() else {
                return Err(TransportError::Fatal(
                    "CONTEXT_RECOVERY_FENCED: durable authorization has no mutation permit".into(),
                ));
            };
            let current = super::context_recovery::ContextRecoveryStore::new(self.db.clone())
                .authorization_is_current(authorization, permit)
                .await
                .map_err(|error| {
                    provider_transport_error("context provider admission failed", error)
                })?;
            if !current {
                return Err(TransportError::Fatal(
                    "CONTEXT_RECOVERY_FENCED: objective or cursor changed before provider request"
                        .into(),
                ));
            }
        }
        let Some(permit) = self.resolve_provider_owner().await? else {
            return Ok(None);
        };
        let latches = sqlx::query(
            "SELECT b.output_started, b.side_effect_started,
                    o.output_started AS objective_output_started,
                    o.side_effect_started AS objective_side_effect_started
             FROM objective_bindings b
             JOIN objectives o ON o.id=b.objective_id
             WHERE b.id=? AND b.objective_id=? AND b.resource_generation=?",
        )
        .bind(permit.binding_id())
        .bind(permit.objective_id())
        .bind(permit.resource_generation())
        .fetch_one(&self.db)
        .await
        .map_err(|error| provider_transport_error("load provider safety latches", error))?;
        if latches.get::<i64, _>("output_started") != 0
            || latches.get::<i64, _>("objective_output_started") != 0
        {
            self.turn_uncommitted_output.store(true, Ordering::SeqCst);
        }
        if latches.get::<i64, _>("side_effect_started") != 0
            || latches.get::<i64, _>("objective_side_effect_started") != 0
        {
            self.turn_uncommitted_side_effect.store(true, Ordering::SeqCst);
        }
        let root_turn_id = self.root_turn_id.as_deref().ok_or_else(|| {
            TransportError::Fatal("PROVIDER_DURABLE_IDENTITY_MISSING: root turn missing".into())
        })?;
        let candidate_snapshot = self
            .route_state
            .candidate_identity_snapshot()
            .into_iter()
            .map(|(endpoint, model)| serde_json::json!({"endpoint": endpoint, "model": model}))
            .collect::<Vec<_>>();
        let candidate_snapshot_json =
            serde_json::to_string(&candidate_snapshot).map_err(|error| {
                provider_transport_error("serialize provider route snapshot", error)
            })?;
        let candidate_snapshot_digest = provider_digest(&[candidate_snapshot_json.as_bytes()]);
        let policy =
            sqlx::query_scalar::<_, String>("SELECT model_policy FROM sessions WHERE id=?")
                .bind(&self.session_id)
                .fetch_optional(&self.db)
                .await
                .map_err(|error| provider_transport_error("load provider route policy", error))?
                .filter(|policy| matches!(policy.as_str(), "fixed" | "prefer" | "auto"))
                .unwrap_or_else(|| "fixed".into());
        let episode_material = format!(
            "{}\0{}\0{}\0{}\0{}",
            permit.objective_id(),
            permit.objective_revision(),
            permit.binding_id(),
            permit.resource_generation(),
            candidate_snapshot_digest
        );
        let episode_hash = provider_digest(&[episode_material.as_bytes()]);
        let episode_id = format!(
            "provider-episode-{}",
            episode_hash.trim_start_matches("sha256:")
        );
        let store = ProviderRecoveryStore::new(self.db.clone());
        super::tool_recovery::ToolRecoveryStore::new(self.db.clone())
            .reconcile_provider_boundary(permit.objective_id(), permit.binding_id(), permit.resource_generation())
            .await.map_err(|error| provider_transport_error("observe local tool receipts", error))?;
        // This transport only starts a new request after the previous request
        // future returned. Reconcile before episode admission as well as attempt
        // admission, so the same failure cannot burn the recovery ladder.
        let reconciled = store
            .reconcile_finished_request(&permit, chrono::Utc::now().timestamp_millis())
            .await
            .map_err(|error| provider_transport_error("reconcile finished provider request", error))?;
        require_provider_applied(reconciled, "provider request reconciliation")?;
        let episode = ProviderEpisodeSpec {
            id: episode_id.clone(),
            session_id: self.session_id.clone(),
            root_turn_id: root_turn_id.to_string(),
            policy,
            candidate_snapshot_digest,
            candidate_snapshot_json,
            resume_cursor: root_turn_id.to_string(),
        };
        let opened = store
            .open_episode(&permit, &episode, chrono::Utc::now().timestamp_millis())
            .await
            .map_err(|error| provider_transport_error("open provider episode", error))?;
        require_provider_applied(opened, "provider episode open")?;

        let request_identity = serde_json::to_vec(&serde_json::json!({
            "endpoint": route.endpoint_name,
            "model": route.model_id,
            "messages": messages,
            "tools": tools,
            "require_tool": opts.require_tool,
            "reasoning_effort": opts.reasoning_effort,
            "tool_outcomes_so_far": opts.tool_outcomes_so_far,
        }))
        .map_err(|error| provider_transport_error("digest provider request", error))?;
        let attempt_id = Uuid::new_v4().to_string();
        let attempt = ProviderAttemptSpec {
            id: attempt_id.clone(),
            episode_id,
            endpoint: route.endpoint_name.clone(),
            model: route.model_id.clone(),
            request_digest: provider_digest(&[&request_identity]),
            resume_cursor: root_turn_id.to_string(),
        };
        let begun = store
            .begin_attempt(&permit, &attempt, chrono::Utc::now().timestamp_millis())
            .await
            .map_err(|error| provider_transport_error("prepare provider attempt", error))?;
        require_provider_applied(begun, "provider attempt prepare")?;
        Ok(Some(ProviderAttemptRuntime {
            store,
            permit,
            attempt_id,
            post_admitted: Arc::new(AtomicBool::new(false)),
        }))
    }

    fn validate_subscription_dispatch_route(&self, route: &RouteCandidate) -> std::result::Result<(), TransportError> {
        if route.api_style != ApiStyle::Chatgpt || route.endpoint_name != "chatgpt"
            || route.base_url != crate::codex_auth::CHATGPT_BASE_URL
            || self.route_state.candidate_identity_snapshot().len() != 1
        {
            return Err(TransportError::Fatal("CF-DOT-001: invalid subscription route".into()));
        }
        Ok(())
    }

    fn reject_wake() -> TransportError {
        TransportError::Fatal(format!(
            "{}{}", super::dispatch_subscription_policy::NO_REPLAY, WAKE_RESPONSE_REJECTED,
        ))
    }

    async fn check_wake_owner(&self) -> std::result::Result<(), TransportError> {
        if !self.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst))
            && super::usage_windows::model_wait::wake_is_current(&self.db, &self.session_id)
                .await.unwrap_or_else(|error| {
                    tracing::warn!("model wake ownership check failed: {error}");
                    false
                })
        {
            Ok(())
        } else {
            Err(Self::reject_wake())
        }
    }

    async fn transport_for(
        &self,
        route: &RouteCandidate,
        output_started: Arc<AtomicBool>,
        round_side_effect_started: Arc<AtomicBool>,
        provider_attempt: Option<ProviderAttemptRuntime>,
    ) -> std::result::Result<DesktopModelTransport, TransportError> {
        let api_key = if matches!(route.api_style, ApiStyle::Chatgpt) {
            String::new()
        } else if let Some(api_key) = route.legacy_inline_api_key.as_ref() {
            api_key.clone()
        } else if let Some(key_ref) = route.credential_ref.as_deref() {
            match crate::credential_broker::CredentialBroker::global()
                .for_endpoint(&route.endpoint_name, &route.base_url, key_ref)
                .await
            {
                Ok(Some(secret)) if !secret.trim().is_empty() => secret,
                Ok(_) => {
                    return Err(TransportError::Retryable(format!(
                        "AUTH_MISSING: {} 尚未配置凭据，请在模型设置中保存后重试",
                        route.endpoint_name
                    )))
                }
                Err(error) => {
                    let action = match error.kind {
                        crate::credential_broker::CredentialErrorKind::Unavailable => {
                            "系统仍在等待密钥访问授权"
                        }
                        crate::credential_broker::CredentialErrorKind::Store => {
                            "系统未能读取已保存的密钥"
                        }
                    };
                    return Err(TransportError::Retryable(format!(
                        "CREDENTIAL_ACCESS_REQUIRED: {}。请允许一次系统密钥访问，或在模型设置中重新保存该端点凭据",
                        action
                    )));
                }
            }
        } else {
            return Err(TransportError::Retryable(format!(
                "AUTH_MISSING: {} 尚未配置凭据，请在模型设置中保存后重试",
                route.endpoint_name
            )));
        };

        // M279 / R2: read the live caps once for this route. The reserve itself
        // happens immediately before the POST, when max_tokens is known.
        let billing = if let Some(settings) = self.route_state.usage_settings() {
            let settings = settings.read().await;
            let cny = settings
                .endpoint_daily_spend_cap(&route.endpoint_name)
                .filter(|config| config.is_enforcing())
                .map(|config| (config.prices, config.daily_cap_cny));
            let usd_cap = settings
                .endpoint_openai_api_cap(&route.endpoint_name);
            if cny.is_some() || usd_cap.is_some() {
                Some(BillingAdmission {
                    endpoint: route.endpoint_name.clone(),
                    model: route.model_id.clone(),
                    cny,
                    usd_cap,
                })
            } else {
                None
            }
        } else {
            None
        };

        Ok(DesktopModelTransport {
            http: self.http.clone(),
            events: Arc::new(TrackingEventSink {
                delegate: self.events.clone(),
                output_started,
                round_side_effect_started: round_side_effect_started.clone(),
                turn_uncommitted_output: self.turn_uncommitted_output.clone(),
                turn_uncommitted_side_effect: self.turn_uncommitted_side_effect.clone(),
            }),
            model_id: route.model_id.clone(),
            session_id: self.session_id.clone(),
            base_url: route.base_url.clone(),
            api_key,
            api_style: route.api_style.clone(),
            cancel: self.cancel.clone(),
            max_output_tokens: None,
            billing,
            thinking_disabled: false,
            interactive_save: !self.anonymous && self.durable_provider_required && self.root_turn_id.is_some(),
            single_http_attempt: false,
            retry_response_body: crate::http_util::RetryResponseBody::Include,
            provider_attempt,
            round_side_effect_started,
        })
    }
}

impl DesktopModelTransport {
    /// Mirrors `AgentLoop::is_cancelled` exactly, off the SHARED cancel flag —
    /// so the cancellation-skips-SSE-validation invariant is byte-identical.
    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn provider_http_attempt_budget(&self) -> usize {
        if self.single_http_attempt || self.provider_attempt.is_some() || super::dispatch_subscription_policy::is_pinned(&self.session_id) {
            1
        } else {
            3
        }
    }

    async fn admit_provider_post(&self) -> Result<()> {
        let started = std::time::Instant::now();
        if let Some(attempt) = self.provider_attempt.as_ref() {
            if attempt.post_admitted.load(Ordering::SeqCst) {
                return Err(crate::errors::AppError::Other(
                    "PROVIDER_REQUEST_REWRITE_REQUIRES_NEW_ATTEMPT: a durable attempt admits exactly one POST"
                        .into(),
                ));
            }
            attempt
                .admit_post()
                .await
                .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
        }
        super::first_request_latency::record("provider_post", started);
        Ok(())
    }

    async fn checkpoint_provider_text(&self, text: &str) -> Result<()> {
        if let Some(attempt) = self.provider_attempt.as_ref() {
            attempt
                .checkpoint_text(text)
                .await
                .map_err(|error| crate::errors::AppError::Other(error.to_string()))?;
        }
        Ok(())
    }

    pub(super) async fn call_openai_transport(
        &self,
        messages: &[ChatMessage],
        tool_defs: &[ToolDefinition],
        require_tool: bool,
        reasoning_effort: &str,
    ) -> Result<(String, Vec<ToolCall>, Option<Usage>, Option<String>)> {
        let first = match self.api_style {
            ApiStyle::Chatgpt => {
                self.call_chatgpt_model(messages, tool_defs, require_tool, reasoning_effort)
                    .await
            }
            _ => {
                if should_use_openai_responses(&self.base_url, &self.model_id) {
                    // Keep the large Responses transport future off the caller's
                    // stack. The formal Windows worker starts on a 1 MiB main
                    // thread stack; embedding this future in the transport enum
                    // overflowed it before fault injection (0xc00000fd).
                    Box::pin(self.call_openai_responses_model(
                        messages,
                        tool_defs,
                        require_tool,
                        reasoning_effort,
                    ))
                    .await
                } else {
                    self.call_openai_model(messages, tool_defs, require_tool, reasoning_effort).await
                }
            }
        };
        let required_choice_unsupported = first.as_ref().err().is_some_and(|error| {
            require_tool && provider_rejects_required_tool_choice(&error.to_string())
        });
        if !required_choice_unsupported || super::dispatch_subscription_policy::is_pinned(&self.session_id) {
            return first;
        }
        if self.provider_attempt.is_some() {
            // Dropping required tool choice rewrites the request, and a durable
            // attempt admits exactly one POST — the refused request already
            // spent this one. Only `complete` can open the next attempt, so ask
            // it to; retrying here is what produced
            // PROVIDER_REQUEST_REWRITE_REQUIRES_NEW_ATTEMPT on every durable
            // round against a provider that refuses required tool choice
            // (production 2026-09-14 and 2026-09-21).
            return Err(crate::errors::AppError::Other(
                REQUIRED_TOOL_CHOICE_NEEDS_NEW_ATTEMPT.into(),
            ));
        }
        match self.api_style {
            ApiStyle::Chatgpt => {
                self.call_chatgpt_model(messages, tool_defs, false, reasoning_effort)
                    .await
            }
            _ => {
                self.call_openai_model(messages, tool_defs, false, reasoning_effort)
                    .await
            }
        }
    }

    async fn call_chatgpt_model(
        &self,
        messages: &[ChatMessage],
        tool_defs: &[ToolDefinition],
        require_tool: bool,
        // Pre-resolved by the loop once per round (keystone slice 4.4d), so this
        // transport reads no DB — a step toward the DB-pure ModelTransport (4.5).
        reasoning_effort: &str,
    ) -> Result<(String, Vec<ToolCall>, Option<Usage>, Option<String>)> {
        let finalization_response = tool_defs.is_empty();
        let reasoning_effort = normalize_chatgpt_reasoning_effort(reasoning_effort);

        #[cfg(test)]
        let fixture = LOCAL_RESPONSES.try_with(Clone::clone).ok();
        #[cfg(not(test))]
        let fixture: Option<String> = None;
        let (mut access_token, mut account_id) = if fixture.is_some() {
            (String::from("fixture"), None)
        } else if !self.interactive_save || self.is_cancelled() {
            crate::codex_auth::valid_access_token().await?
        } else {
            Box::pin(crate::codex_auth::save_retry::for_chat(
                &self.session_id, self.cancel.as_deref(), |message, prompt_id| {
                    let id = prompt_id.map(str::to_owned).unwrap_or_else(|| Uuid::new_v4().to_string());
                    self.events.emit(StreamEvent::LoginSaveMessage { id, content: message.into(), is_prompt: prompt_id.is_some() });
                },
            )).await?
        };
        // The ChatGPT backend URL is fixed — use the canonical constant rather
        // than the endpoint's base_url so the request always lands correctly.
        let url = format!("{}/responses", fixture.as_deref().unwrap_or(crate::codex_auth::CHATGPT_BASE_URL));

        let (instructions, input) = build_openai_responses_input(messages);

        // Tools → Responses shape (function fields flattened, no "function" nest).
        let tools: Vec<serde_json::Value> = tool_defs
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "name": t.function.name,
                    "description": t.function.description,
                    "parameters": t.function.parameters,
                })
            })
            .collect();

        let body = build_chatgpt_responses_body(
            &self.model_id,
            instructions,
            input,
            tools,
            require_tool,
            reasoning_effort,
            self.max_output_tokens,
        );

        self.admit_provider_post().await?;
        let mut response = crate::http_util::send_with_attempt_budget_and_notify_policy(
            "ChatGPT Responses stream request",
            || {
                let mut request = self
                    .http
                    .post(&url)
                    .bearer_auth(&access_token)
                    .header("OpenAI-Beta", "responses=experimental")
                    .header("originator", "codex_cli_rs")
                    .header("session_id", &self.session_id)
                    .header("Accept", "text/event-stream")
                    .json(&body);
                if let Some(acct) = &account_id {
                    request = request.header("chatgpt-account-id", acct.as_str());
                }
                request
            },
            |notice| super::AgentLoop::emit_transport_retry(self.events.as_ref(), notice),
            self.retry_response_body,
            self.provider_http_attempt_budget(),
        )
        .await?;
        if response.status().as_u16() == 401 && (self.provider_attempt.is_some() || super::dispatch_subscription_policy::is_pinned(&self.session_id)) {
            crate::codex_auth::mark_auth_expired();
            return Err(crate::errors::AppError::Other(
                "AUTH_EXPIRED: ChatGPT 授权已过期；当前 POST 已入账，刷新后由 Auth/Provider 对账续接"
                    .into(),
            ));
        }
        if response.status().as_u16() == 401 {
            (access_token, account_id) = crate::codex_auth::force_refresh_access_token().await?;
            response = crate::http_util::send_with_attempt_budget_and_notify_policy(
                "ChatGPT Responses stream request after forced token refresh",
                || {
                    let mut request = self
                        .http
                        .post(&url)
                        .bearer_auth(&access_token)
                        .header("OpenAI-Beta", "responses=experimental")
                        .header("originator", "codex_cli_rs")
                        .header("session_id", &self.session_id)
                        .header("Accept", "text/event-stream")
                        .json(&body);
                    if let Some(acct) = &account_id {
                        request = request.header("chatgpt-account-id", acct.as_str());
                    }
                    request
                },
                |notice| super::AgentLoop::emit_transport_retry(self.events.as_ref(), notice),
                self.retry_response_body,
                self.provider_http_attempt_budget(),
            )
            .await?;
            if response.status().as_u16() == 401 {
                crate::codex_auth::mark_auth_expired();
                return Err(crate::errors::AppError::Other(
                    "AUTH_EXPIRED: ChatGPT 授权已过期，请重新验证后在原会话继续".into(),
                ));
            }
        }
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            crate::codex_auth::signal_model_error(&text);
            return Err(crate::errors::AppError::Other(format!(
                "ChatGPT 后端请求失败（{status}）：{text}"
            )));
        }

        // CF-QUOTA-R1: the ChatGPT backend reports the current 5-hour and weekly
        // window usage on the very response carrying the answer — the same
        // numbers Codex CLI's `/status` shows. Record them under this route's
        // base URL so route planning can stop before the window is spent. The
        // headers are credential-free and only ever feed local routing.
        if let Some(quota) = crate::agent::quota_cap::parse_codex_usage_headers(
            response
                .headers()
                .iter()
                .filter_map(|(name, value)| value.to_str().ok().map(|value| (name.as_str(), value))),
            chrono::Utc::now().timestamp_millis(),
        ) {
            crate::agent::quota_cap::shared_quota_ledger().record_server_usage(&self.base_url, quota);
        }

        self.parse_chatgpt_response(response, finalization_response).await.inspect_err(|error| {
            crate::codex_auth::signal_model_error(&error.to_string());
        })
    }

    // Shared by the authenticated request and local protocol acceptance. Auth
    // and quota admission remain above; the parser never invents credentials.
    async fn parse_chatgpt_response(
        &self, response: reqwest::Response, finalization_response: bool,
    ) -> Result<(String, Vec<ToolCall>, Option<Usage>, Option<String>)> {
        // ── Parse the Responses SSE stream ──
        let mut byte_stream = response.bytes_stream();
        let mut text_buf = String::new();
        let mut reasoning_buf = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut usage: Option<Usage> = None;
        let mut byte_buffer: Vec<u8> = Vec::with_capacity(4096);
        let mut saw_terminal_marker = false;
        let mut malformed_data_lines = 0_usize;

        let first_reply_at = super::turn_view::now();
        if let Some(view) = super::turn_view::TurnView::waiting(
            format!("等 {} 首次回复", self.model_id),
            super::turn_view::Actor::System,
            first_reply_at + super::MODEL_STREAM_IDLE_TIMEOUT.as_millis() as i64,
            first_reply_at,
        ) {
            super::turn_view::progress(&self.session_id, view);
        }
        let idle = super::MODEL_STREAM_IDLE_TIMEOUT;
        #[cfg(test)]
        let idle = LOCAL_IDLE.try_with(|d| *d).unwrap_or(idle);
        let first_reply_deadline = tokio::time::Instant::now() + idle;
        let mut received_reply = false;
        'sse: loop {
            let timeout = if received_reply { idle } else {
                first_reply_deadline.saturating_duration_since(tokio::time::Instant::now())
            };
            let chunk = match super::next_stream_item_with_timeout(&mut byte_stream, self.cancel.as_ref(), timeout).await {
                StreamPoll::Item(Some(chunk)) => chunk,
                StreamPoll::Item(None) | StreamPoll::Cancelled => break,
                StreamPoll::TimedOut => {
                    if !received_reply && tool_calls.is_empty() {
                        return Err(crate::errors::AppError::Other(format!("provider_stream_interrupted_no_side_effect: 模型 {} 首次回复超时", self.model_id)));
                    }
                    return Err(crate::errors::AppError::Other("provider_stream_interrupted_no_side_effect: ChatGPT Responses SSE idle deadline exceeded; retry the same turn".into()));
                }
            };
            let bytes = chunk?;
            byte_buffer.extend_from_slice(&bytes);
            while let Some(nl) = byte_buffer.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = byte_buffer.drain(..=nl).collect();
                let line = String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]);
                let line = line.trim_end_matches('\r');
                let Some(data) = line.strip_prefix("data: ") else {
                    continue;
                };
                if data.trim() == "[DONE]" {
                    saw_terminal_marker = true;
                    byte_buffer.clear();
                    break 'sse;
                }
                let Ok(ev) = serde_json::from_str::<serde_json::Value>(data) else {
                    malformed_data_lines += 1;
                    continue;
                };
                if !received_reply && ev.get("type").and_then(|kind| kind.as_str()).is_some_and(|kind| kind.ends_with(".delta") || kind == "response.completed") {
                    received_reply = true;
                    super::turn_view::progress(&self.session_id, super::turn_view::TurnView::running(format!("模型 {} 正在回复", self.model_id)));
                }
                if ev.pointer("/item/type").and_then(|v| v.as_str()) == Some("function_call")
                    || ev["type"] == "response.function_call_arguments.delta"
                {
                    self.round_side_effect_started.store(true, Ordering::SeqCst);
                }
                match ev.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                    "response.output_text.delta" => {
                        if let Some(d) = ev.get("delta").and_then(|v| v.as_str()) {
                            if !d.is_empty() {
                                if !finalization_response {
                                    self.checkpoint_provider_text(d).await?;
                                    self.events.emit(StreamEvent::TextDelta {
                                        content: d.to_string(),
                                    });
                                }
                                text_buf.push_str(d);
                            }
                        }
                    }
                    "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                        if let Some(d) = ev.get("delta").and_then(|v| v.as_str()) {
                            reasoning_buf.push_str(d);
                        }
                    }
                    "response.output_item.done" => {
                        if let Some(item) = ev.get("item") {
                            if item.get("type").and_then(|v| v.as_str()) == Some("function_call") {
                                let call_id = item
                                    .get("call_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let name = item
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let arguments = responses_arguments(item, "")?;
                                if !call_id.is_empty() && !name.is_empty() {
                                    // U33 / CF-PFB-R11: same rule as the
                                    // OpenAI-compatible parser — a function call
                                    // seen on the wire blocks a later re-send.
                                    self.round_side_effect_started.store(true, Ordering::SeqCst);
                                    tool_calls.push(ToolCall {
                                        id: call_id,
                                        r#type: "function".into(),
                                        function: FunctionCall { name, arguments },
                                    });
                                }
                            }
                        }
                    }
                    "response.incomplete" => return Err(responses_event_incomplete(&ev)),
                    "response.completed" => {
                        validate_responses_completed(&ev)?;
                        saw_terminal_marker = true;
                        if let Some(parsed) = ev
                            .pointer("/response/usage")
                            .and_then(parse_responses_usage)
                        {
                            usage = Some(parsed);
                        }
                    }
                    "response.failed" | "error" => {
                        if let Some(message) = ev.pointer("/response/error/message").and_then(|v| v.as_str()) {
                            crate::codex_auth::signal_model_error(message);
                        }
                        return Err(stream_error(&ev));
                    }
                    _ => {}
                }
            }
        }

        if self.is_cancelled() {
            let reasoning = (!reasoning_buf.is_empty()).then_some(reasoning_buf);
            return Ok((text_buf, Vec::new(), usage, reasoning));
        }

        validate_openai_sse_completion(
            saw_terminal_marker,
            byte_buffer.len(),
            malformed_data_lines,
        )
        .map_err(crate::errors::AppError::Other)?;

        if text_buf.trim().is_empty() && tool_calls.is_empty() && reasoning_buf.trim().is_empty() {
            return Err(crate::errors::AppError::Other("MODEL_OUTPUT_EMPTY: 模型没有返回可用内容或工具调用".into()));
        }
        if finalization_response {
            if self.max_output_tokens.is_none() {
                text_buf = sanitize_completion_summary(&text_buf);
            }
            tool_calls.clear();
            if !text_buf.is_empty() {
                self.checkpoint_provider_text(&text_buf).await?;
            }
            self.events.emit(StreamEvent::TextDelta {
                content: text_buf.clone(),
            });
        }
        let reasoning = if reasoning_buf.is_empty() {
            None
        } else {
            Some(reasoning_buf)
        };
        Ok((text_buf, tool_calls, usage, reasoning))
    }
    async fn call_openai_responses_model(
        &self,
        messages: &[ChatMessage],
        tool_defs: &[ToolDefinition],
        require_tool: bool,
        reasoning_effort: &str,
    ) -> Result<(String, Vec<ToolCall>, Option<Usage>, Option<String>)> {
        let url = format!("{}/responses", self.base_url.trim_end_matches('/'));
        let (instructions, input) = build_openai_responses_input(messages);
        let tools = tool_defs.iter().map(|tool| serde_json::json!({"type":"function","name":tool.function.name,"description":tool.function.description,"parameters":tool.function.parameters})).collect::<Vec<_>>();
        let body = build_chatgpt_responses_body(&self.model_id, instructions, input, tools, require_tool, reasoning_effort, self.max_output_tokens);
        let _billing_hold = self.billing.as_ref().map(|admission| BillingHold::reserve(admission, &body, self.max_output_tokens)).transpose()?;
        self.admit_provider_post().await?;
        let response = crate::http_util::send_with_attempt_budget_and_notify_policy(
            "OpenAI Responses stream request",
            || self.http.post(&url).bearer_auth(&self.api_key).header("Content-Type", "application/json").json(&body),
            |notice| super::AgentLoop::emit_transport_retry(self.events.as_ref(), notice), self.retry_response_body, self.provider_http_attempt_budget(),
        ).await?;
        let response = crate::http_util::check_status(response).await?;
        let payload = response.text().await?;
        parse_openai_responses_sse(&payload, &self.round_side_effect_started)
    }


    async fn call_openai_model(
        &self,
        messages: &[ChatMessage],
        tool_defs: &[ToolDefinition],
        require_tool: bool,
        reasoning_effort: &str,
    ) -> Result<(String, Vec<ToolCall>, Option<Usage>, Option<String>)> {
        let finalization_response = tool_defs.is_empty();
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));

        // Strip OpenRouter-style "vendor/" prefix when talking to a direct
        // provider API. Defensive against ids that linger from earlier
        // OpenRouter use after the user switches endpoint.
        let outbound_model =
            crate::config::settings::normalize_model_id(&self.model_id, &self.base_url);

        let (tools, tool_choice) = openai_tool_controls(tool_defs, require_tool);
        let has_tools = tools.is_some();
        let mut req = ChatRequest {
            model: outbound_model,
            messages: messages.to_vec(),
            tools,
            tool_choice: has_tools.then_some(tool_choice),
            stream: true,
            temperature: 0.2,
            max_tokens: self.max_output_tokens.unwrap_or(8192),
            stream_options: Some(StreamOptions {
                include_usage: true,
            }),
        };

        // DeepSeek thinking mode + `tools` requires every prior assistant turn
        // to carry `reasoning_content` (its persisted value, or an empty string
        // when the turn produced no trace). Normalized HERE, at the one place
        // that serializes the wire body, so the normal assembly and the
        // recovery replay cannot send structurally different histories.
        apply_thinking_reasoning_echo(&self.base_url, &self.model_id, tool_defs, &mut req.messages);

        // Send the request as-is — including `max_tokens` + `temperature`. We do
        // NOT pre-rewrite by model name: providers and proxies routinely serve
        // GPT-5-named models that accept the legacy fields just fine, and forcing
        // `max_completion_tokens` (plus dropping `temperature`) on them breaks
        // chat — the regression introduced by the name-based v1.19.2 attempt and
        // reported as "1.15 worked, recent builds don't". We adapt REACTIVELY
        // below, only when the server itself rejects `max_tokens`.
        let mut body = serde_json::to_value(&req)?;

        // DeepSeek reasoning models (deepseek.com direct or deepseek/… via
        // OpenRouter) enable thinking and tune its strength through
        // `reasoning_effort` (low|high|max). Attach only for DeepSeek routes —
        // other OpenAI-compatible providers keep their exact payload.
        if let Some(patch) = provider_reasoning_patch(
            self.thinking_disabled,
            &self.base_url,
            &self.model_id,
            reasoning_effort,
        ) {
            if let Some(obj) = body.as_object_mut() {
                if let Some(extra) = patch.as_object() {
                    for (k, v) in extra {
                        obj.insert(k.clone(), v.clone());
                    }
                }
            }
        }

        let _billing_hold = self
            .billing
            .as_ref()
            .map(|admission| BillingHold::reserve(admission, &body, self.max_output_tokens))
            .transpose()?;
        self.admit_provider_post().await?;
        let mut response = crate::http_util::send_with_attempt_budget_and_notify_policy(
            "OpenAI-compatible chat stream request",
            || {
                self.http
                    .post(&url)
                    .bearer_auth(&self.api_key)
                    .header("X-Title", "CodeFactory")
                    .json(&body)
            },
            |notice| super::AgentLoop::emit_transport_retry(self.events.as_ref(), notice),
            self.retry_response_body,
            self.provider_http_attempt_budget(),
        )
        .await?;

        // Reactive safety net for the GPT-5 / o-series `max_tokens` rejection.
        // The name-based adaptation above handles the common ids, but providers,
        // proxies and Azure deployments expose these models under names we can't
        // anticipate (`gpt5`, custom aliases, deployment ids). When the server
        // itself answers 400 "use 'max_completion_tokens' instead", honor it
        // once — regardless of model name — and resend. Makes the fix
        // name-independent so it can't silently miss a model.
        if response.status().as_u16() == 400
            && body.get("max_tokens").is_some()
            && self.provider_attempt.is_some()
        {
            let err_text = response.text().await.unwrap_or_default();
            // This branch exists for exactly ONE case: the server rejects
            // `max_tokens` and asks for `max_completion_tokens`. A durable
            // attempt admits exactly one POST, so the reactive rewrite below is
            // impossible for it and the rewrite/replay explanation is true.
            //
            // Every OTHER 400 on a durable attempt (deepseek thinking-mode
            // missing `reasoning_content`, `invalid_request_error`, unknown
            // field, bad model id, …) has nothing to do with rewriting or
            // replaying. Wrapping those in the rewrite/replay sentence hid the
            // provider's real reason in production on 2026-09-29 — the user saw
            // "持久化尝试不会改写、不会重放" instead of DeepSeek's
            // "The reasoning_content in the thinking mode must be passed back".
            // Surface the provider's own words verbatim.
            if err_text.contains("max_completion_tokens") {
                return Err(crate::errors::AppError::Other(format!(
                    "HTTP 400 Bad Request: durable provider attempt will not rewrite and replay: {err_text}"
                )));
            }
            return Err(crate::errors::AppError::Other(format!(
                "HTTP 400 Bad Request: {err_text}"
            )));
        }
        if response.status().as_u16() == 400 && body.get("max_tokens").is_some() {
            let err_text = response.text().await.unwrap_or_default();
            if err_text.contains("max_completion_tokens") {
                crate::config::settings::force_max_completion_tokens_with_minimum(
                    &mut body,
                    self.max_output_tokens.map(u64::from).unwrap_or(8192),
                );
                response = crate::http_util::send_with_attempt_budget_and_notify_policy(
                    "OpenAI-compatible chat stream request after max_tokens adaptation",
                    || {
                        self.http
                            .post(&url)
                            .bearer_auth(&self.api_key)
                            .header("X-Title", "CodeFactory")
                            .json(&body)
                    },
                    |notice| super::AgentLoop::emit_transport_retry(self.events.as_ref(), notice),
                    self.retry_response_body,
                    self.provider_http_attempt_budget(),
                )
                .await?;
            } else {
                // A different 400 — surface the provider's real reason.
                return Err(crate::errors::AppError::Other(format!(
                    "HTTP 400 Bad Request: {err_text}"
                )));
            }
        }
        // Capture the response body on HTTP errors so the user sees the
        // provider's actual rejection reason (bad model id, unsupported
        // field, etc.) rather than just "HTTP 400".
        let response = crate::http_util::check_status(response).await?;

        let mut byte_stream = response.bytes_stream();
        let mut text_buf = String::new();
        let mut reasoning_buf = String::new();
        // Journal and dispatch in stream index order. Provider IDs are opaque.
        let mut tc_map: BTreeMap<u32, (String, String, String)> = BTreeMap::new();
        let mut complete_args = std::collections::BTreeSet::new();
        let mut usage: Option<Usage> = None;
        let mut saw_terminal_marker = false;
        let mut malformed_data_lines = 0_usize;

        // SSE line buffering — critical correctness fix.
        //
        // The previous implementation processed each TCP chunk as a self-
        // contained block of lines: `from_utf8_lossy(&bytes).lines()`.
        // When a single SSE event ("data: {...}\n") straddled two chunks,
        // chunk-1 ended with a truncated JSON line that failed to parse
        // and was silently skipped, and chunk-2 started mid-string also
        // failing — the entire event was dropped. The symptoms in
        // production: bash commands missing characters (`Select-Object`
        // becoming `Select-Obj`), file writes losing trailing content,
        // parallel tool-call arguments arriving as malformed JSON, all
        // diagnosed by the user as "the tool corrupted my command/file".
        //
        // The fix: keep a byte buffer across chunks. Cut lines only at
        // real `\n` boundaries. `\n` is a single ASCII byte, so partial
        // UTF-8 sequences never sit on a cut point and from_utf8_lossy
        // never sees an incomplete codepoint.
        let mut byte_buffer: Vec<u8> = Vec::with_capacity(4096);

        let first_reply_at = super::turn_view::now();
        if let Some(view) = super::turn_view::TurnView::waiting(
            format!("等 {} 首次回复", self.model_id),
            super::turn_view::Actor::System,
            first_reply_at + super::MODEL_STREAM_IDLE_TIMEOUT.as_millis() as i64,
            first_reply_at,
        ) {
            super::turn_view::progress(&self.session_id, view);
        }
        let first_reply_deadline = tokio::time::Instant::now() + super::MODEL_STREAM_IDLE_TIMEOUT;
        let mut received_reply = false;
        'sse: loop {
            let timeout = if received_reply { super::MODEL_STREAM_IDLE_TIMEOUT } else {
                first_reply_deadline.saturating_duration_since(tokio::time::Instant::now())
            };
            let chunk = match super::next_stream_item_with_timeout(&mut byte_stream, self.cancel.as_ref(), timeout).await {
                StreamPoll::Item(None | Some(Err(_))) | StreamPoll::TimedOut
                    if self.single_http_attempt && !self.is_cancelled()
                        && !saw_terminal_marker && !tc_map.is_empty() =>
                {
                    // Nothing has been dispatched. Retry on the same route only
                    // when every call is still missing arguments. Never clear
                    // the wire latch or replay a possibly complete batch.
                    let fragments_only = malformed_data_lines == 0 && tc_map.values().all(|(_, _, args)| {
                        serde_json::from_str::<serde::de::IgnoredAny>(args).is_err_and(|e| e.is_eof())
                    });
                    return Err(crate::errors::AppError::Other(if fragments_only {
                        CUT_TOOL_ARGUMENTS
                    } else {
                        "MODEL_OUTPUT_STREAM: interrupted tool batch"
                    }.into()));
                }
                StreamPoll::Item(Some(chunk)) => chunk,
                StreamPoll::Item(None) | StreamPoll::Cancelled => break,
                StreamPoll::TimedOut => {
                    if !received_reply {
                        return Err(crate::errors::AppError::Other(format!("provider_stream_interrupted_no_side_effect: 模型 {} 首次回复超时", self.model_id)));
                    }
                    return Err(crate::errors::AppError::Other("provider_stream_interrupted_no_side_effect: OpenAI-compatible SSE idle deadline exceeded; retry the same turn".into()));
                }
            };
            let bytes = chunk?;
            byte_buffer.extend_from_slice(&bytes);

            while let Some(nl_pos) = byte_buffer.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = byte_buffer.drain(..=nl_pos).collect();
                let line = String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]);
                let line = line.trim_end_matches('\r'); // SSE may use CRLF

                // SSE permits one optional space after the colon. Enterprise
                // gateways can also return an error frame inside HTTP 200.
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.strip_prefix(' ').unwrap_or(data);
                if data.trim() == "[DONE]" {
                    saw_terminal_marker = true;
                    byte_buffer.clear();
                    break 'sse;
                }
                // Never copy an upstream error body (potentially a prompt or
                // credential) into the transcript. A nested "error" is content.
                if data.contains("\"error\"") {
                    if let Ok(event) = serde_json::from_str::<serde_json::Value>(data) {
                        if !event["error"].is_null() {
                            return Err(stream_error(&event));
                        }
                    }
                }
                let Ok(sc) = serde_json::from_str::<StreamChunk>(data) else {
                    tracing::warn!("dropped malformed SSE data line (len={})", data.len());
                    malformed_data_lines += 1;
                    continue;
                };
                if !received_reply && (sc.usage.is_some() || !sc.choices.is_empty()) {
                    received_reply = true;
                    super::turn_view::progress(&self.session_id, super::turn_view::TurnView::running(format!("模型 {} 正在回复", self.model_id)));
                }
                if let Some(u) = sc.usage {
                    usage = Some(u);
                }
                for choice in sc.choices {
                    if let Some(reason) = choice.finish_reason.as_deref() {
                        validate_model_finish_reason(reason, &["stop", "tool_calls", "function_call"])
                            .map_err(crate::errors::AppError::Other)?;
                        saw_terminal_marker = true;
                    }
                    let delta = choice.delta;
                    if let Some(t) = delta.content.filter(|s| !s.is_empty()) {
                        if !finalization_response {
                            self.checkpoint_provider_text(&t).await?;
                            self.events
                                .emit(StreamEvent::TextDelta { content: t.clone() });
                        }
                        text_buf.push_str(&t);
                    }
                    // DeepSeek reasoner family streams a separate reasoning_content
                    // field. Accumulate it for replay on subsequent turns. We don't
                    // stream it to the UI as TextDelta — keeping the chain-of-thought
                    // out of the visible chat is the right default; expose later via
                    // a "show reasoning" toggle if users want it.
                    if let Some(r) = delta.reasoning_content.filter(|s| !s.is_empty()) {
                        reasoning_buf.push_str(&r);
                    }
                    if let Some(tcs) = delta.tool_calls {
                        for tc in tcs {
                            if tc.id.is_some() || tc.function.is_some() {
                                // U33 / CF-PFB-R11: a tool call on the wire is the
                                // point past which re-sending this request on
                                // another endpoint is no longer obviously safe,
                                // even if the stream breaks here.
                                self.round_side_effect_started.store(true, Ordering::SeqCst);
                            }
                            let e = tc_map.entry(tc.index).or_default();
                            if let Some(id) = tc.id {
                                e.0 = id;
                            }
                            if let Some(f) = tc.function {
                                if let Some(n) = f.name {
                                    e.1 = n;
                                }
                                match f.arguments {
                                    None => {}
                                    Some(ArgumentDelta::Fragment(text)) if text.is_empty() => {}
                                    Some(ArgumentDelta::Fragment(text)) if !complete_args.contains(&tc.index) => {
                                        e.2.push_str(&text);
                                    }
                                    Some(ArgumentDelta::Complete(object)) if e.2.is_empty() => {
                                        complete_args.insert(tc.index);
                                        e.2 = serde_json::Value::Object(object).to_string();
                                    }
                                    _ => return Err(crate::errors::AppError::Other(
                                        "MODEL_OUTPUT_STREAM: conflicting function arguments".into(),
                                    )),
                                }
                            }
                        }
                    }
                }
            }
        }

        if self.is_cancelled() {
            let reasoning = (!reasoning_buf.is_empty()).then_some(reasoning_buf);
            return Ok((text_buf, Vec::new(), usage, reasoning));
        }

        validate_openai_sse_completion(
            saw_terminal_marker,
            byte_buffer.len(),
            malformed_data_lines,
        )
        .map_err(crate::errors::AppError::Other)?;

        let mut tool_calls: Vec<ToolCall> = tc_map
            .into_iter()
            .filter(|(_, (id, name, _))| !id.is_empty() && !name.is_empty())
            .map(|(_, (id, name, args))| ToolCall {
                id,
                r#type: "function".into(),
                function: FunctionCall {
                    name,
                    arguments: args,
                },
            })
            .collect();

        if text_buf.trim().is_empty() && tool_calls.is_empty() && reasoning_buf.trim().is_empty() {
            return Err(crate::errors::AppError::Other("MODEL_OUTPUT_EMPTY: 模型没有返回可用内容或工具调用".into()));
        }
        if finalization_response {
            if self.max_output_tokens.is_none() {
                text_buf = sanitize_completion_summary(&text_buf);
            }
            tool_calls.clear();
            if !text_buf.is_empty() {
                self.checkpoint_provider_text(&text_buf).await?;
            }
            self.events.emit(StreamEvent::TextDelta {
                content: text_buf.clone(),
            });
        }

        let reasoning = if reasoning_buf.is_empty() {
            None
        } else {
            Some(reasoning_buf)
        };
        Ok((text_buf, tool_calls, usage, reasoning))
    }
}

fn validate_responses_completed(event: &serde_json::Value) -> Result<()> {
    match event.pointer("/response/status").and_then(|value| value.as_str()) {
        Some("incomplete") => Err(responses_event_incomplete(event)),
        // Some compatible endpoints omit status on the completed event.
        None | Some("completed") => Ok(()),
        Some(status) => validate_model_finish_reason(status, &["completed"])
            .map_err(crate::errors::AppError::Other),
    }
}

fn responses_event_incomplete(event: &serde_json::Value) -> crate::errors::AppError {
    let reason = event.pointer("/response/incomplete_details/reason")
        .and_then(|value| value.as_str()).unwrap_or("unknown");
    crate::errors::AppError::Other(responses_incomplete_error(reason))
}

fn responses_incomplete_error(reason: &str) -> String {
    let marker = if reason == "max_output_tokens" { "MODEL_OUTPUT_TRUNCATED" } else { "MODEL_OUTPUT_INCOMPLETE" };
    format!("{marker}: 模型响应未完成（{reason}），部分内容未作为完整结果接受")
}

/// Incomplete responses cannot authorize tools or populate complete-answer caches.
pub(super) fn validate_model_finish_reason(reason: &str, accepted: &[&str]) -> std::result::Result<(), String> {
    if accepted.contains(&reason) { return Ok(()); }
    let code = if matches!(reason, "length" | "max_tokens" | "incomplete") {
        "MODEL_OUTPUT_TRUNCATED"
    } else { "MODEL_OUTPUT_INCOMPLETE" };
    Err(format!("{code}: 模型输出未完整结束（{reason}），部分内容未作为完整结果接受"))
}

fn normalize_chatgpt_reasoning_effort(value: &str) -> &str {
    match value {
        "minimal" | "low" | "medium" | "high" | "xhigh" | "max" => value,
        "ultra" => "max",
        _ => "medium",
    }
}

/// DeepSeek's `reasoning_effort` accepts `low` | `high` | `max` (default
/// `high`); `medium`/`xhigh` are compatibility-mapped by the API itself. Map
/// CodeFactory's extended palette onto DeepSeek's three real levels — the
/// picker shows low/high/max for DeepSeek, but a persisted session override
/// may still carry any of our levels.
fn normalize_deepseek_reasoning_effort(value: &str) -> &str {
    match value {
        "minimal" | "low" => "low",
        "medium" | "high" => "high",
        "xhigh" | "max" | "ultra" => "max",
        other => other,
    }
}

/// True when this route speaks the DeepSeek API dialect — either a
/// deepseek.com endpoint or a deepseek-prefixed model id (incl. OpenRouter
/// `deepseek/…` slugs).
fn is_deepseek_route(base_url: &str, model_id: &str) -> bool {
    let base = base_url.to_ascii_lowercase();
    let model = model_id.to_ascii_lowercase();
    base.contains("deepseek.com") || model.starts_with("deepseek")
}

/// The extra body fields to attach for a DeepSeek reasoning model. DeepSeek
/// enables thinking via `thinking: {type: enabled}` and tunes it with
/// `reasoning_effort`. Returns `None` for non-DeepSeek routes so other
/// OpenAI-compatible providers (LMStudio, Ollama, …) keep their exact payload.
fn deepseek_reasoning_body_patch(
    base_url: &str,
    model_id: &str,
    reasoning_effort: &str,
) -> Option<serde_json::Value> {
    if !is_deepseek_route(base_url, model_id) {
        return None;
    }
    Some(serde_json::json!({
        "thinking": { "type": "enabled" },
        "reasoning_effort": normalize_deepseek_reasoning_effort(reasoning_effort),
    }))
}

fn provider_reasoning_patch(
    thinking_disabled: bool,
    base_url: &str,
    model_id: &str,
    reasoning_effort: &str,
) -> Option<serde_json::Value> {
    if thinking_disabled {
        // DeepSeek enables thinking by default when the field is omitted
        // (https://api-docs.deepseek.com/guides/thinking_mode/), so a metadata
        // sidecar has to say "disabled" out loud; leaving the patch off would
        // still spend the small title budget on hidden reasoning.
        return is_deepseek_route(base_url, model_id)
            .then(|| serde_json::json!({ "thinking": { "type": "disabled" } }));
    }
    deepseek_reasoning_body_patch(base_url, model_id, reasoning_effort)
}

/// DeepSeek thinking-mode error markers.
///
/// Authoritative rule (https://api-docs.deepseek.com/guides/thinking_mode/):
/// "for requests carrying the `tools` parameter, the `reasoning_content` must be
/// fully passed back to the API in all subsequent requests — even for turns
/// where the model did not perform a tool call. If your code does not correctly
/// pass back `reasoning_content`, the API will return a 400 error."
///
/// DeepSeek's own sample code appends `{"role": "assistant",
/// "reasoning_content": reasoning_content, "content": content}` for *every*
/// assistant turn — including the turns of a streamed answer where
/// `reasoning_content` stayed `""`. The contract is about the FIELD being
/// present on every assistant turn of the array; a missing field is the 400,
/// an empty field is the documented shape.
const DEEPSEEK_THINKING_REASONING_MARKER: &str =
    "reasoning_content in the thinking mode must be passed back";

/// Deterministic client-side contract rejection from an OpenAI-compatible
/// provider (`type: invalid_request_error`, malformed field combinations, a
/// required replay field missing, …).
///
/// Such a 400 is a pure function of the request we sent: re-posting the exact
/// same bytes can only produce the exact same 400. Production 2026-09-29
/// (session `8f0e312c`, `deepseek-v4-flash`, v1.81.56) spent three consecutive
/// recovery attempts re-sending a request whose history was missing
/// `reasoning_content`, rejected identically every time.
///
/// This predicate is INFORMATIONAL (it selects the failure code recorded for
/// triage). It deliberately does NOT decide replay-safety: the recovery state
/// machine has no terminal state for "certainly no side effect, but replaying is
/// pointless", and marking such attempts `unknown` (which enters observation
/// reconciliation and can fence the next attempt of the same episode) is wrong.
/// Suppressing the wasted replays needs that state to exist first — tracked as a
/// PR follow-up.
///
/// Recoverable 400s the transport already answers with a DIFFERENT request are
/// excluded, because for them "the same bytes fail the same way" is true but
/// irrelevant:
///   * `max_completion_tokens` — the body is rewritten and re-posted;
///   * `tool_choice` — DeepSeek thinking mode refuses `tool_choice: required`
///     and the loop retries without it successfully (production 2026-07-21 /
///     2026-09-14);
///   * context overflow — providers report it as `invalid_request_error` and the
///     loop compacts the history and retries.
/// U33 / M51 evidence (2026-10-10). "The subscription quota is used up until a
/// known reset time" is a different condition from "the service is transiently
/// overloaded": the former will not clear in the sixty seconds a transient
/// retry budget allows, so charging it against that budget parks the session
/// for hours and tells the user nothing.
pub(crate) fn is_quota_exhausted(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("usage_limit_reached")
        || lower.contains("usage limit reached")
        || lower.contains("insufficient_quota")
        || lower.contains("quota exceeded")
        || lower.contains("exceeded your current quota")
        || lower.contains("out of credits")
}

fn is_deterministic_request_rejection(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if lower.contains("max_completion_tokens")
        || lower.contains("tool_choice")
        || codefactory_agent_loop::context::is_context_overflow(message)
    {
        return false;
    }
    lower.contains("invalid_request_error")
        || lower.contains("invalid request error")
        || message.contains(DEEPSEEK_THINKING_REASONING_MARKER)
}

/// Echo `reasoning_content` for a thinking-mode provider whose request carries
/// `tools` (see [`DEEPSEEK_THINKING_REASONING_MARKER`]).
///
/// Every assistant turn the model produced keeps its persisted reasoning trace
/// verbatim. An assistant turn with no persisted trace — a pure-text final
/// reply that streamed no CoT, or a framework-authored assistant notice — still
/// has to carry the field, so it is sent as the empty string. Dropping the field
/// is what produced the deterministic 400; excluding the row would silently
/// rewrite the transcript, so echoing it empty is the smaller, provable change.
///
/// Applied at the transport edge, immediately before serialization, so the
/// normal turn assembly and the recovery-replay assembly cannot diverge.
fn apply_thinking_reasoning_echo(
    base_url: &str,
    model_id: &str,
    tool_defs: &[ToolDefinition],
    messages: &mut [ChatMessage],
) {
    if tool_defs.is_empty() || !is_deepseek_route(base_url, model_id) {
        return;
    }
    for message in messages.iter_mut() {
        if message.role == "assistant" && message.reasoning_content.is_none() {
            message.reasoning_content = Some(String::new());
        }
    }
}

/// The agent-loop `ModelTransport` seam (keystone slice 4.5b). Wraps the
/// inherent `call_openai_transport` (which the loop still calls directly until
/// slice 4.6 switches it onto `complete`): maps the internal 4-tuple to
/// [`ModelResponse`] and the bin's `AppError` to a fatal [`TransportError`]
/// (message preserved verbatim). `RoundOptions` supplies the per-round
/// `require_tool` + pre-resolved `reasoning_effort`; the sink and cancel handle
/// are the transport's own fields, so `complete` needs neither as a param.
impl DesktopModelTransport {
    /// One Anthropic round (keystone slice 4.7): convert canonical `ChatMessage`
    /// history to the Anthropic wire at the edge, run `stream_anthropic`, and
    /// apply the required→auto tool-choice fallback (moved here from
    /// `AgentLoop::call_anthropic_transport` so the shared loop, which only calls
    /// `complete`, keeps it). `reasoning_effort` is ignored for Anthropic.
    async fn call_anthropic_model(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        require_tool: bool,
    ) -> Result<super::anthropic_client::AnthropicResponse> {
        let (system, wire_messages) = chat_messages_to_anthropic(messages);
        self.admit_provider_post().await?;
        let first = super::anthropic_client::stream_anthropic(
            &self.http,
            &self.base_url,
            &self.api_key,
            &self.model_id,
            &system,
            wire_messages.clone(),
            tools,
            require_tool,
            self.max_output_tokens.unwrap_or(8096),
            self.max_output_tokens.map(|_| 0.2),
            self.retry_response_body,
            self.max_output_tokens.is_none(),
            self.cancel.as_ref(),
            self.events.as_ref(),
            self.provider_attempt.as_ref(),
            &self.round_side_effect_started,
            self.provider_http_attempt_budget(),
        )
        .await;
        let required_choice_unsupported = first.as_ref().err().is_some_and(|error| {
            require_tool && provider_rejects_required_tool_choice(&error.to_string())
        });
        if !required_choice_unsupported {
            return first;
        }
        if self.provider_attempt.is_some() {
            return Err(crate::errors::AppError::Other(
                REQUIRED_TOOL_CHOICE_NEEDS_NEW_ATTEMPT.into(),
            ));
        }
        super::anthropic_client::stream_anthropic(
            &self.http,
            &self.base_url,
            &self.api_key,
            &self.model_id,
            &system,
            wire_messages,
            tools,
            false,
            self.max_output_tokens.unwrap_or(8096),
            self.max_output_tokens.map(|_| 0.2),
            self.retry_response_body,
            self.max_output_tokens.is_none(),
            self.cancel.as_ref(),
            self.events.as_ref(),
            self.provider_attempt.as_ref(),
            &self.round_side_effect_started,
            self.provider_http_attempt_budget(),
        )
        .await
    }
}

/// Map the Anthropic streamed answer onto the provider-independent
/// `ModelResponse` (keystone slice 4.7). Usage is gated on `(input>0||output>0)`
/// — the same guard `record_usage_event_for_round` uses; `reasoning` is `None`
/// (Anthropic thinking is neither requested nor parsed); `tool_calls` are
/// cleared on cancel for parity with the OpenAI path (unobservable — the loop
/// breaks first); the per-response `cancelled` bool is dropped (cancellation
/// flows through the shared `Arc`).
fn anthropic_response_to_model_response(
    resp: super::anthropic_client::AnthropicResponse,
) -> ModelResponse {
    let usage = (resp.input_tokens > 0 || resp.output_tokens > 0).then(|| {
        let input = resp.input_tokens.max(0) as u32;
        let output = resp.output_tokens.max(0) as u32;
        codefactory_agent_loop::types::Usage {
            prompt_tokens: input,
            completion_tokens: output,
            total_tokens: input + output,
            cost: None,
            prompt_tokens_details: None,
            completion_tokens_details: None,
        }
    });
    let tool_calls = if resp.cancelled {
        Vec::new()
    } else {
        resp.tool_calls
    };
    ModelResponse {
        text: resp.text,
        tool_calls,
        usage,
        reasoning: None,
        effective_route: None,
        route_change: None,
    }
}

#[async_trait::async_trait]
impl ModelTransport for DesktopModelTransport {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        opts: &RoundOptions,
    ) -> std::result::Result<ModelResponse, TransportError> {
        // Dispatch on the provider dialect. The OpenAI path's `_ =>` would
        // silently mis-route Anthropic to call_openai_model — MUST branch here.
        match self.api_style {
            ApiStyle::Anthropic => {
                let resp = self
                    .call_anthropic_model(messages, tools, opts.require_tool)
                    .await
                    .map_err(classify_adapter_error)?;
                if !resp.cancelled && resp.text.trim().is_empty() && resp.tool_calls.is_empty() {
                    return Err(TransportError::Fatal("MODEL_OUTPUT_EMPTY: 模型没有返回可用内容或工具调用".into()));
                }
                Ok(anthropic_response_to_model_response(resp))
            }
            _ => {
                // Box the entire OpenAI transport future, not only its
                // Responses child branch. On Windows the formal unattended
                // worker runs this async-trait method from a 1 MiB main thread;
                // the unboxed transport enum overflowed before fault injection.
                let (text, tool_calls, usage, reasoning) = Box::pin(
                    self.call_openai_transport(
                        messages,
                        tools,
                        opts.require_tool,
                        &opts.reasoning_effort,
                    ),
                )
                .await
                .map_err(classify_adapter_error)?;
                if !self.is_cancelled()
                    && text.trim().is_empty()
                    && tool_calls.is_empty()
                    && reasoning.as_deref().is_none_or(|r| r.trim().is_empty())
                {
                    return Err(TransportError::Fatal(
                        "MODEL_OUTPUT_EMPTY: 模型没有返回可用内容或工具调用".into(),
                    ));
                }
                Ok(ModelResponse {
                    text,
                    tool_calls,
                    usage,
                    reasoning,
                    effective_route: None,
                    route_change: None,
                })
            }
        }
    }
}

#[async_trait::async_trait]
impl ModelTransport for RoutedDesktopModelTransport {
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        opts: &RoundOptions,
    ) -> std::result::Result<ModelResponse, TransportError> {
        let wake = super::thin_restart::MODEL_WAKE.try_with(|_| ()).is_ok();
        let result = self.complete_routed(messages, tools, opts, wake).await;
        if wake {
            // Cancellation can arrive while backing off. Neither an empty
            // response nor the previous provider error belongs to that turn.
            if self.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                return Err(Self::reject_wake());
            }
            if let Err(error) = &result {
                if !error.forbids_replay() && error.message().starts_with("MODEL_OUTPUT_") {
                    // Only a terminal output failure consumes the original wait.
                    self.finish_model_wait(true).await?;
                } else {
                    // Includes local failures before the provider call (route
                    // validation, credentials, ledger) and during failover.
                    self.check_wake_owner().await?;
                }
            }
        }
        result
    }
}

impl RoutedDesktopModelTransport {
    async fn finish_model_wait(&self, wake: bool) -> std::result::Result<(), TransportError> {
        let ready = super::usage_windows::model_wait::clear_after_response(
            &self.db, &self.session_id, self.cancel.as_deref(),
        ).await.unwrap_or_else(|error| {
            tracing::warn!("model availability wait reset failed: {error}");
            false
        });
        if wake && (!ready || self.cancel.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst))) {
            return Err(Self::reject_wake());
        }
        Ok(())
    }

    async fn complete_routed(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        opts: &RoundOptions,
        wake: bool,
    ) -> std::result::Result<ModelResponse, TransportError> {
        // The latches describe what was still uncommitted when the PREVIOUS
        // round ended. A tool result sitting at the end of the history this
        // round is built from is no longer that: the fallback would be handed
        // the very same result, so it cannot re-run the tool. Clearing it here
        // is the same reasoning the success path already applies one round
        // later — "part of the conversation the next round is built from" —
        // only applied when that next round actually begins, rather than
        // requiring the next provider call to succeed first.
        //
        // Without this, a long agent turn that ran tools and then met a dead
        // endpoint could never reach its own fallbacks: the latch set by the
        // tool result was only ever cleared by a successful call, and the calls
        // were exactly what kept failing. Production 2026-09-20: deepseek
        // answered `HTTP 503 Service is too busy` (its body advising a switch)
        // and three recovery generations burned against it while chatgpt and
        // openrouter sat unused in the same candidate snapshot.
        //
        // A round whose tool result is NOT yet in the history keeps the latch,
        // so an uncommitted side effect still blocks a switch.
        if messages.last().is_some_and(|message| message.role == "tool") {
            self.turn_uncommitted_side_effect.store(false, Ordering::SeqCst);
        }
        let mut transitions = self
            .route_state
            .take_initial_route_change()
            .into_iter()
            .collect::<Vec<_>>();
        // Set once the provider refuses `tool_choice: required`. The retry
        // without it is a different request, so it runs on a fresh attempt
        // opened by the next turn of this loop.
        let mut downgraded_options: Option<RoundOptions> = None;
        let mut stream_interruption_retries = 0_usize;
        let mut recovering_route = None;
        let visible = Arc::new(std::sync::Mutex::new(String::new()));
        let is_thin = super::thin::is_thin(&self.db, &self.session_id).await;
        loop {
            let opts = downgraded_options.as_ref().unwrap_or(opts);
            let pinned = super::dispatch_subscription_policy::is_pinned(&self.session_id);
            let route = self.route_state.current();
            if pinned {
                self.validate_subscription_dispatch_route(&route)?;
            }
            let admission = if is_thin {
                self.route_state.admit_model_availability(self.cancel.as_deref(), super::usage_windows::session_ignores_windows(&self.session_id), Some(self.events.as_ref())).await
            } else {
                self.route_state.admit_usage_window(self.cancel.as_deref(), super::usage_windows::session_ignores_windows(&self.session_id), Some(self.events.as_ref())).await
            };
            if wake {
                self.check_wake_owner().await?;
            }
            if is_thin && !pinned && !self.anonymous && self.mutation_permit.is_none()
                && admission.as_ref().is_err_and(|s| super::failover::ModelUnavailable::parse(s).is_some())
                && !self.turn_uncommitted_side_effect.load(Ordering::SeqCst)
                && !self.turn_uncommitted_output.load(Ordering::SeqCst)
            {
                if let Some(delay) = self.route_state.subscription_cooldown() {
                    if stream_interruption_retries >= STREAM_INTERRUPTION_RETRY_LIMIT as usize {
                        // Another session can cool the endpoint before our last retry
                        // reaches the wire. Preserve the exhausted stream's own cause.
                        let cause = if recovering_route.is_some() { "retry budget exhausted" } else { "endpoint cooldown exhausted" };
                        return Err(TransportError::Fatal(format!("MODEL_OUTPUT_STREAM: {cause}")));
                    }
                    stream_interruption_retries += 1;
                    self.events.emit(StreamEvent::TransportRetry {
                        label: "端点冷却".into(), attempt: stream_interruption_retries as u32,
                        max_attempts: STREAM_INTERRUPTION_RETRY_LIMIT, delay_ms: delay.as_millis() as u64,
                        reason: "模型连接中断，系统自动重试/自愈".into(),
                    });
                    let until = tokio::time::Instant::now() + delay;
                    loop {
                        if self.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                            return Ok(ModelResponse::default());
                        }
                        let remaining = until.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() { break; }
                        tokio::time::sleep(remaining.min(std::time::Duration::from_millis(100))).await;
                    }
                    continue;
                }
            }
            if let Some(change) = admission.map_err(|reason| {
                if let Some(wait) = super::failover::ModelUnavailable::parse(&reason).filter(|_| is_thin) {
                    // Only the local admission result, never a provider error or snapshot.
                    if wait.notice.starts_with("m329:") {
                        return TransportError::Fatal(reason);
                    }
                    TransportError::Fatal(self.route_state.model_wait_error(""))
                } else { classify_transport_error(reason) }
            })? {
                if pinned { return Err(TransportError::Fatal("CF-DOT-001: route changed".into())); }
                transitions.push(change);
            }
            let route = self.route_state.current();
            let output_started = Arc::new(AtomicBool::new(false));
            // U33 / CF-PFB-R11. The side-effect state this round inherits from
            // earlier rounds. Read BEFORE the stream starts, because the sink
            // below also latches `turn_uncommitted_side_effect` for events that
            // belong to *this* round.
            let side_effect_before_round =
                self.turn_uncommitted_side_effect.load(Ordering::SeqCst);
            let round_side_effect_started = Arc::new(AtomicBool::new(false));
            // U30: whether an endpoint-scoped failure on this round may continue
            // on the next configured endpoint. It requires a different usable
            // endpoint AND a turn that produced nothing a switch would duplicate;
            // failures after the POST additionally require that no tool call
            // started on this round's wire, so partial streamed output is never
            // replayed elsewhere once it may have begun to act (R11).
            let endpoint_failover_available = self.route_state.has_available_fallback()
                && !self.turn_uncommitted_output.load(Ordering::SeqCst)
                && !self.turn_uncommitted_side_effect.load(Ordering::SeqCst);
            let provider_attempt = self
                .prepare_provider_attempt(&route, messages, tools, opts)
                .await?;
            if pinned && provider_attempt.is_none() {
                // A missing ledger is valid only for a non-anonymous, fixed
                // subscription thin turn, never for a recovery claim.
                let fixed = sqlx::query_scalar::<_, i64>(
                    "SELECT COUNT(*) FROM sessions WHERE id=? AND delivery_mode='thin'
                     AND model_policy='fixed' AND endpoint_id='chatgpt' AND model_id=?",
                ).bind(&self.session_id).bind(&route.model_id).fetch_one(&self.db).await
                    .map_err(|e| provider_transport_error("verify fixed dispatch", e))?;
                if fixed != 1 || self.anonymous || self.mutation_permit.is_some()
                    || self.root_turn_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
                    return Err(TransportError::Fatal("CF-DOT-001: invalid subscription route".into()));
                }
            }
            let mut transport = match self
                .transport_for(
                    &route,
                    output_started.clone(),
                    round_side_effect_started.clone(),
                    provider_attempt.clone(),
                )
                .await
            {
                Ok(transport) => transport,
                Err(TransportError::Fatal(reason)) => {
                    if let Some(attempt) = provider_attempt.as_ref() {
                        let error = TransportError::Fatal(reason.clone());
                        let _ = attempt.settle_failure(&error).await?;
                    }
                    self.route_state.record_current_failure(&reason);
                    return Err(self.failure_with_chain(TransportError::Fatal(reason)));
                }
                Err(TransportError::Retryable(reason)) => {
                    let action = match provider_attempt.as_ref() {
                        Some(attempt) => {
                            attempt
                                .settle_failure_with_failover(
                                    &TransportError::Retryable(reason.clone()),
                                    endpoint_failover_available,
                                )
                                .await?
                        }
                        None => ProviderFailureAction::RetrySafe,
                    };
                    if action == ProviderFailureAction::DurableWaiting {
                        let error = TransportError::Retryable(
                            format!("PROVIDER_RECOVERY_WAITING: provider overloaded；{}", self.overload_wait(&route)),
                        );
                        if !self.turn_uncommitted_side_effect.load(Ordering::SeqCst) {
                            self.route_state.record_current_failure(&reason);
                            return Err(self.failure_with_chain(error));
                        }
                        return Err(error);
                    }
                    if self.turn_uncommitted_output.load(Ordering::SeqCst)
                        || self.turn_uncommitted_side_effect.load(Ordering::SeqCst)
                    {
                        self.route_state.record_current_failure(&reason);
                        return Err(TransportError::Retryable(reason));
                    }
                    if self.durable_provider_required && ActiveRouteState::is_overload(&reason)
                        && (!self.route_state.overload_switch_due(&reason)
                            || !self.route_state.has_available_fallback())
                    {
                        return Err(TransportError::Retryable(format!(
                            "{reason}；等待 {} 服务恢复，约 20–60 秒后自动观测；当前无可用备用路由或尚未达到两次过载（固定模型不会切换）。",
                            route.model_id,
                        )));
                    }
                    let Some(change) = self.route_state.advance_after_failure(&reason) else {
                        return Err(TransportError::Retryable(
                            if is_thin { self.route_state.model_wait_error(&reason) } else { self.route_state.exhausted_error(&reason) },
                        ));
                    };
                    transitions.push(change);
                    continue;
                }
            };
            // M298/M286 Windows: keep the provider round future off the
            // phase-one worker's 1 MiB main stack. The retry state machine adds
            // branches around this future; boxing here prevents those states
            // from being embedded recursively in the outer routed future.
            super::turn_view::progress(&self.session_id, super::turn_view::TurnView::running(format!("正在连接模型 {}", route.model_id)));
            if pinned {
                self.validate_subscription_dispatch_route(&route)?;
            }
            // The outer loop owns the entire retry budget. In particular a
            // successful tool in messages is data, never a request to run it.
            let resume = !pinned && is_thin && !self.anonymous && provider_attempt.is_none()
                && self.mutation_permit.is_none() && !side_effect_before_round
                && (recovering_route.is_some() || !self.turn_uncommitted_output.load(Ordering::SeqCst));
            let recovering = recovering_route.is_some();
            if recovering && (!resume || recovering_route.as_ref() != Some(&(
                route.endpoint_name.clone(), route.model_id.clone(), route.base_url.clone(),
            ))) {
                return Err(TransportError::Fatal("MODEL_OUTPUT_STREAM: route changed".into()));
            }
            if resume {
                transport.single_http_attempt = opts.tool_outcomes_so_far > 0 || recovering;
            }
            if resume || wake {
                transport.events = Arc::new(ResumeEvents {
                    delegate: transport.events.clone(), visible: visible.clone(), recovering, defer_wake_text: wake,
                });
            }
            if recovering && transport.is_cancelled() {
                return Ok(ModelResponse::default());
            }
            let result = Box::pin(transport.complete(messages, tools, opts)).await;
            // A late error or an incomplete stream must not schedule another
            // request, overwrite a new wait, or end a newer revision.
            if wake {
                self.check_wake_owner().await?;
            }
            if resume && !transport.is_cancelled() {
                let after_tool = opts.tool_outcomes_so_far > 0;
                // Only a completed tool qualifies. The attempt count also
                // includes failed tools. Keep subscription recovery separate.
                // check_status puts the real HTTP status before the colon.
                // A gateway can quote an unrelated status in the body.
                let status = result.as_ref().err()
                    .filter(|_| !opts.completed_tools.is_empty() && route.api_style != ApiStyle::Chatgpt
                        && !round_side_effect_started.load(Ordering::SeqCst)
                        && !self.turn_uncommitted_side_effect.load(Ordering::SeqCst))
                    .and_then(|error| error.message().split_once(": ").map(|(status, _)| status));
                if let Some(reason @ ("HTTP 401 Unauthorized" | "HTTP 403 Forbidden")) = status {
                    // A fresh 403 can still use the configured fallback. A
                    // recovery request is bound to its original route.
                    if !recovering && classify_provider_failure(reason).permits_endpoint_failover() {
                        if let Some(change) = self.route_state.advance_after_failure(reason) {
                            transitions.push(change);
                            continue;
                        }
                    } else {
                        self.route_state.record_current_failure(reason);
                    }
                    return Err(TransportError::Fatal("MODEL_OUTPUT_REJECTED: authentication".into()));
                }
                let failure = match &result {
                    Ok(reply) if recovering && reply.tool_calls.iter().any(|call| {
                        opts.completed_tools.contains_with_recency(call, same_recovery_action)
                    }) =>
                        Some("MODEL_OUTPUT_REPLAY"),
                    Ok(reply) if reply.text.trim().is_empty() && reply.tool_calls.is_empty() =>
                        Some("MODEL_OUTPUT_EMPTY"),
                    Ok(reply) if recovering && !wake => {
                        let prefix = visible.lock().unwrap();
                        if let Some(suffix) = reply.text.strip_prefix(prefix.as_str()) {
                            if !suffix.is_empty() {
                                self.events.emit(StreamEvent::TextDelta { content: suffix.to_owned() });
                            }
                            None
                        } else {
                            Some("MODEL_OUTPUT_STREAM")
                        }
                    }
                    Err(_) if matches!(status, Some("HTTP 429 Too Many Requests" | "HTTP 502 Bad Gateway"
                        | "HTTP 503 Service Unavailable" | "HTTP 504 Gateway Timeout")) =>
                        Some("MODEL_OUTPUT_STREAM"),
                    Err(error) if route.api_style == ApiStyle::Chatgpt
                        && subscription_http_interruption(error.message())
                        && !output_started.load(Ordering::SeqCst)
                        && !round_side_effect_started.load(Ordering::SeqCst)
                        && !self.turn_uncommitted_side_effect.load(Ordering::SeqCst) =>
                        Some("MODEL_OUTPUT_STREAM"),
                    Err(error) if after_tool && !opts.completed_tools.is_empty()
                        && route.api_style == ApiStyle::Openai && error.message() == CUT_TOOL_ARGUMENTS
                        && round_side_effect_started.load(Ordering::SeqCst)
                        && !self.turn_uncommitted_side_effect.load(Ordering::SeqCst) =>
                        Some("MODEL_OUTPUT_STREAM"),
                    Err(error) if !round_side_effect_started.load(Ordering::SeqCst)
                        && !self.turn_uncommitted_side_effect.load(Ordering::SeqCst)
                        && (after_tool || (!output_started.load(Ordering::SeqCst)
                            && (error.message().starts_with("MODEL_OUTPUT_")
                                || error.message().starts_with("OpenAI-compatible stream")
                                || error.message().starts_with("Anthropic stream ended")))) =>
                        resumable_failure(error),
                    _ => None,
                };
                if let Some(code) = failure {
                    if stream_interruption_retries >= STREAM_INTERRUPTION_RETRY_LIMIT as usize {
                        let reason = result.as_ref().err().map(|e| e.message())
                            .filter(|s| route.api_style == ApiStyle::Chatgpt && subscription_http_interruption(s));
                        self.route_state.record_current_failure(reason.unwrap_or(code));
                        return Err(TransportError::Fatal(format!("{code}: retry budget exhausted")));
                    }
                    recovering_route = Some((route.endpoint_name.clone(), route.model_id.clone(), route.base_url.clone()));
                    self.wait_for_stream_retry(&mut stream_interruption_retries).await;
                    if transport.is_cancelled() {
                        return Ok(ModelResponse::default());
                    }
                    continue;
                }
            }
            match result {
                // No durable request ledger exists for this ordinary thin turn.
                // Do not turn an uncertain provider failure into a fresh wake.
                Err(error) if pinned && is_thin && provider_attempt.is_none() => {
                    self.route_state.record_current_failure(&error.to_string());
                    return Err(TransportError::Fatal(format!("{}{}", super::dispatch_subscription_policy::NO_REPLAY, error)));
                }
                Ok(mut response) => {
                    self.turn_uncommitted_output.store(false, Ordering::SeqCst);
                    self.turn_uncommitted_side_effect.store(false, Ordering::SeqCst);
                    if let Some(attempt) = provider_attempt.as_ref() {
                        attempt.commit_response(&response).await?;
                    }
                    self.route_state.mark_current_success();
                    self.finish_model_wait(wake).await?;
                    if wake && !response.text.is_empty() {
                        self.events.emit(StreamEvent::TextDelta { content: response.text.clone() });
                    }
                    if route.api_style == ApiStyle::Chatgpt {
                        if let Some(usage) = response.usage.as_ref() {
                            crate::agent::quota_cap::shared_quota_ledger().record_local_usage(
                                &route.base_url,
                                crate::agent::quota_cap::TokenUsage {
                                    input_tokens: usage.prompt_tokens as u64,
                                    cached_input_tokens: usage.prompt_tokens_details.as_ref()
                                        .map(|details| details.cached_tokens as u64).unwrap_or(0),
                                    output_tokens: usage.completion_tokens as u64,
                                },
                                chrono::Utc::now().timestamp_millis(),
                            );
                        }
                    }
                    response.effective_route = Some(effective_route(&route));
                    if let Some(first) = transitions.first() {
                        let reason = transitions.iter().map(|change| change.reason.as_str())
                            .collect::<Vec<_>>().join("；");
                        let combined = super::failover::RouteChange {
                            from_endpoint: first.from_endpoint.clone(),
                            from_model: first.from_model.clone(),
                            to_endpoint: route.endpoint_name.clone(),
                            to_model: route.model_id.clone(),
                            reason,
                            kind: first.kind,
                        };
                        response.route_change = Some(LoopRouteChange {
                            from_endpoint: combined.from_endpoint.clone(),
                            from_model: combined.from_model.clone(),
                            to_endpoint: combined.to_endpoint.clone(),
                            to_model: combined.to_model.clone(),
                            reason: combined.reason.clone(),
                            notice: combined.notice(),
                        });
                    }
                    return Ok(response);
                }
                // Retry only this model request, with its original history. A thin
                // tool result in that history must never be dispatched a second time.
                Err(error @ TransportError::Fatal(_))
                    if !pinned && is_thin && !self.anonymous
                        && route.api_style == ApiStyle::Chatgpt
                        && provider_attempt.is_none() && self.mutation_permit.is_none()
                        && !transport.is_cancelled()
                        && !output_started.load(Ordering::SeqCst)
                        && !self.turn_uncommitted_output.load(Ordering::SeqCst)
                        && !side_effect_before_round && !round_side_effect_started.load(Ordering::SeqCst)
                        && stream_interruption_retries < STREAM_INTERRUPTION_RETRY_LIMIT as usize
                        && error.message().starts_with("provider_stream_interrupted_no_side_effect: ")
                        && chatgpt_timeout_detail(error.message()).is_some() =>
                {
                    self.wait_for_stream_retry(&mut stream_interruption_retries).await;
                    if transport.is_cancelled() {
                        return Err(error);
                    }
                    continue;
                }
                Err(error @ TransportError::Fatal(_)) => {
                    if let Some(attempt) = provider_attempt.as_ref() {
                        let _ = attempt.settle_failure(&error).await?;
                    }
                    if !pinned && error.to_string().contains(REQUIRED_TOOL_CHOICE_NEEDS_NEW_ATTEMPT)
                        && downgraded_options.is_none()
                    {
                        downgraded_options = Some(RoundOptions {
                            require_tool: false,
                            ..opts.clone()
                        });
                        continue;
                    }
                    self.route_state.record_current_failure(&error.to_string());
                    return Err(self.failure_with_chain(error));
                }
                Err(TransportError::Retryable(reason)) => {
                    if pinned {
                        let error = TransportError::Fatal(reason);
                        if let Some(attempt) = provider_attempt.as_ref() {
                            let _ = attempt.settle_failure(&error).await?;
                        }
                        return Err(error);
                    }
                    if is_replay_safe_stream_interruption(&reason)
                        && !round_side_effect_started.load(Ordering::SeqCst)
                        && !side_effect_before_round
                        && stream_interruption_retries < STREAM_INTERRUPTION_RETRY_LIMIT as usize
                    {
                        if let Some(attempt) = provider_attempt.as_ref() {
                            let _ = attempt
                                .settle_failure_with_failover(
                                    &TransportError::Retryable(reason.clone()),
                                    false,
                                )
                                .await?;
                        }
                        self.wait_for_stream_retry(&mut stream_interruption_retries).await;
                        continue;
                    }
                    let action = match provider_attempt.as_ref() {
                        Some(attempt) => {
                            attempt
                                .settle_failure_with_failover(
                                    &TransportError::Retryable(reason.clone()),
                                    endpoint_failover_available
                                        && !round_side_effect_started.load(Ordering::SeqCst),
                                )
                                .await?
                        }
                        None => ProviderFailureAction::RetrySafe,
                    };
                    if action == ProviderFailureAction::DurableWaiting {
                        let error = TransportError::Retryable(
                            format!("PROVIDER_RECOVERY_WAITING: provider overloaded；{}", self.overload_wait(&route)),
                        );
                        if !self.turn_uncommitted_side_effect.load(Ordering::SeqCst) {
                            self.route_state.record_current_failure(&reason);
                            return Err(self.failure_with_chain(error));
                        }
                        return Err(error);
                    }
                    if reason.contains(REQUIRED_TOOL_CHOICE_NEEDS_NEW_ATTEMPT)
                        && downgraded_options.is_none()
                    {
                        // The attempt that carried the refused request is
                        // settled above; the next turn opens a fresh one for the
                        // rewritten request. Only ever once per call, so a
                        // provider that keeps refusing still terminates.
                        downgraded_options = Some(RoundOptions {
                            require_tool: false,
                            ..opts.clone()
                        });
                        continue;
                    }
                    // U33 / CF-PFB-R10 + R11. The reply broke off partway. What
                    // decides between "re-send the same request on the next
                    // endpoint" and "stop and reconcile" is whether anything
                    // outside the conversation may already have started — a tool
                    // call on this round's wire, or a side effect latched before
                    // this round began. Visible plain text is neither: replaying
                    // it costs one extra paid call and nothing more, which is far
                    // cheaper than the hours of parked waiting this replaced
                    // (production 2026-10-09, session ab2d7b0f: three
                    // TRANSPORT_UNREACHABLE retries, zero deepseek attempts).
                    if round_side_effect_started.load(Ordering::SeqCst) || side_effect_before_round {
                        self.route_state.record_current_failure(&reason);
                        return Err(TransportError::Retryable(reason));
                    }
                    if self.durable_provider_required && ActiveRouteState::is_overload(&reason)
                        && (!self.route_state.overload_switch_due(&reason)
                            || !self.route_state.has_available_fallback())
                    {
                        return Err(TransportError::Retryable(format!(
                            "{reason}；等待 {} 服务恢复，约 20–60 秒后自动观测；当前无可用备用路由或尚未达到两次过载（固定模型不会切换）。",
                            route.model_id,
                        )));
                    }
                    let Some(change) = self.route_state.advance_after_failure(&reason) else {
                        return Err(TransportError::Retryable(
                            if is_thin { self.route_state.model_wait_error(&reason) } else { self.route_state.exhausted_error(&reason) },
                        ));
                    };
                    transitions.push(change);
                }
            }
        }
    }
}

/// Convert canonical `ChatMessage` history into the Anthropic wire shape
/// (keystone slice 4.7): returns the extracted top-level `system` string and the
/// `messages` array. The INVERSE of the old `build_anthropic_messages` plus the
/// live tool_result batching — the single representation boundary for Anthropic,
/// EDGE-only (`run_agent_loop` never sees `Value`).
///
/// - a leading `role:"system"` ChatMessage → the `system` string (not emitted);
/// - a maximal run of consecutive `role:"tool"` ChatMessages → ONE
///   `{role:"user", content:[tool_result…]}` (the deliberate non-transparent
///   merge — matches the live loop's already-batched shape);
/// - assistant → text block if non-empty, then `tool_use` blocks
///   (`input = from_str(args).unwrap_or({})`); empty-both → `[{text:""}]`;
/// - user `Text` → a bare JSON string; user `Parts` → `[text | image]` blocks,
///   `image_url` data-URLs split back to `{type:image, source:{base64,…}}`.
fn chat_messages_to_anthropic(
    messages: &[codefactory_agent_loop::types::ChatMessage],
) -> (String, Vec<serde_json::Value>) {
    use codefactory_agent_loop::types::MessageContent;
    let mut system = String::new();
    let mut out: Vec<serde_json::Value> = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        let m = &messages[i];
        match m.role.as_str() {
            "system" => {
                system = super::AgentLoop::content_to_text(&m.content);
                i += 1;
            }
            "tool" => {
                // Merge the maximal run of consecutive tool messages into ONE
                // user message of N tool_result blocks (never absorb a following
                // non-tool message).
                let mut blocks: Vec<serde_json::Value> = Vec::new();
                while i < messages.len() && messages[i].role == "tool" {
                    let tm = &messages[i];
                    blocks.push(serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": tm.tool_call_id.clone().unwrap_or_default(),
                        "content": super::AgentLoop::content_to_text(&tm.content),
                    }));
                    i += 1;
                }
                out.push(serde_json::json!({ "role": "user", "content": blocks }));
            }
            "assistant" => {
                let mut content_blocks: Vec<serde_json::Value> = Vec::new();
                let text = super::AgentLoop::content_to_text(&m.content);
                if !text.is_empty() {
                    content_blocks.push(serde_json::json!({ "type": "text", "text": text }));
                }
                for tc in m.tool_calls.as_deref().unwrap_or_default() {
                    let input: serde_json::Value = serde_json::from_str(&tc.function.arguments)
                        .unwrap_or(serde_json::json!({}));
                    content_blocks.push(serde_json::json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.function.name,
                        "input": input,
                    }));
                }
                if content_blocks.is_empty() {
                    content_blocks.push(serde_json::json!({ "type": "text", "text": "" }));
                }
                out.push(serde_json::json!({ "role": "assistant", "content": content_blocks }));
                i += 1;
            }
            _ => {
                let content = match &m.content {
                    MessageContent::Text(s) => serde_json::Value::String(s.clone()),
                    MessageContent::Parts(parts) => {
                        let blocks: Vec<serde_json::Value> = parts
                            .iter()
                            .map(|p| {
                                if p.r#type == "image_url" {
                                    let url =
                                        p.image_url.as_ref().map(|u| u.url.as_str()).unwrap_or("");
                                    match parse_data_url(url) {
                                        Some((media_type, data)) => serde_json::json!({
                                            "type": "image",
                                            "source": {
                                                "type": "base64",
                                                "media_type": media_type,
                                                "data": data,
                                            },
                                        }),
                                        // Defensive: a non-data image_url (raw http)
                                        // is never produced by attachments today, but
                                        // must degrade without corrupting the request.
                                        None => serde_json::json!({
                                            "type": "image",
                                            "source": { "type": "url", "url": url },
                                        }),
                                    }
                                } else {
                                    serde_json::json!({
                                        "type": "text",
                                        "text": p.text.clone().unwrap_or_default(),
                                    })
                                }
                            })
                            .collect();
                        serde_json::Value::Array(blocks)
                    }
                };
                out.push(serde_json::json!({ "role": m.role, "content": content }));
                i += 1;
            }
        }
    }
    (system, out)
}

/// Split a `data:<media_type>;base64,<data>` URL into `(media_type, data)`.
fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (media_type, data) = rest.split_once(";base64,")?;
    Some((media_type.to_string(), data.to_string()))
}

#[cfg(test)]
tokio::task_local! { static LOCAL_RESPONSES: String; }

#[cfg(test)]
tokio::task_local! { static LOCAL_IDLE: std::time::Duration; }

#[cfg(test)]
pub(crate) mod tests {
    //! `DesktopModelTransport` owns no `AppHandle`, so it constructs from bare
    //! handles in a test (#166-safe). We prove the `ModelTransport` trait is
    //! satisfied and object-safe (`Arc<dyn ModelTransport>`); `complete` itself
    //! is a network call, exercised end-to-end by the desktop app, not here.
    use super::*;
    use codefactory_agent_loop::types::{
        ChatMessage, ContentPart, FunctionCall, FunctionDefinition, ImageUrl, MessageContent,
        ToolCall, ToolDefinition,
    };
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;

    mod browser_followup;

    fn unused_provider_db() -> SqlitePool {
        sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .expect("lazy sqlite pool")
    }

    // ── chat_messages_to_anthropic golden pins (keystone slice 4.7 step 4) ──
    // The Anthropic representation switch is fully pinned HERE, before it is
    // wired, so any drift in the edge conversion fails a unit test.

    fn cm(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.into(),
            content: MessageContent::Text(text.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    // ── DeepSeek thinking-mode reasoning replay (production 2026-09-29) ─────
    //
    // Authoritative rule (https://api-docs.deepseek.com/guides/thinking_mode/):
    // "for requests carrying the `tools` parameter, the `reasoning_content` must
    // be fully passed back to the API in all subsequent requests — even for
    // turns where the model did not perform a tool call ... the API will return
    // a 400 error." DeepSeek's own sample appends the field on EVERY assistant
    // turn, `""` included, so the contract is the field being present.
    //
    // The normal turn assembly and the recovery replay assembly are one code
    // path (`AgentLoop::build_openai_messages`); what differs is the transcript
    // they are handed. Production 2026-09-29 (session 8f0e312c, v1.81.56,
    // deepseek-v4-flash) showed the divergence: the first request carried old
    // assistant replies whose persisted reasoning was the empty string and was
    // accepted, while the post-failure replay — whose transcript also held an
    // assistant row with NO persisted reasoning — was rejected three times with
    // "The reasoning_content in the thinking mode must be passed back to the
    // API" (`type: invalid_request_error`).
    const DEEPSEEK_BASE: &str = "https://api.deepseek.com";

    fn history_row(
        id: &str,
        role: &str,
        content: &str,
        tool_calls: Option<&str>,
        reasoning: Option<&str>,
    ) -> crate::storage::Message {
        crate::storage::Message {
            seq: None,
            revision: 1,
            id: id.into(),
            session_id: "session-8f0e312c".into(),
            role: role.into(),
            content: content.into(),
            endpoint_id: Some("deepseek".into()),
            model_id: Some("deepseek-v4-flash".into()),
            input_tokens: None,
            output_tokens: None,
            tool_calls: tool_calls.map(str::to_string),
            reasoning_content: reasoning.map(str::to_string),
            completion_state: None,
            created_at: 0,
        }
    }

    fn deepseek_tool() -> ToolDefinition {
        ToolDefinition {
            r#type: "function".into(),
            function: FunctionDefinition {
                name: "read_file".into(),
                description: "read a file".into(),
                parameters: json!({"type": "object", "properties": {}}),
            },
        }
    }

    /// The transcript as it existed *before* the failing turn — what the first
    /// request of the session was assembled from.
    fn pre_failure_transcript() -> Vec<crate::storage::Message> {
        vec![
            history_row("u1", "user", "修复 DeepSeek 重放缺陷", None, None),
            history_row(
                "a1",
                "assistant",
                "先跑测试。",
                Some(
                    r#"[{"id":"call-1","type":"function","function":{"name":"bash","arguments":"{}"}}]"#,
                ),
                Some("我需要先跑测试确认现状。"),
            ),
            history_row(
                "t1",
                "tool",
                r#"{"tool_call_id":"call-1","content":"ok"}"#,
                None,
                None,
            ),
            // Pure-text final reply: no CoT streamed, persisted as "".
            history_row("a2", "assistant", "已完成。", None, Some("")),
        ]
    }

    /// The same session re-assembled by the recovery replay: the failed turn
    /// added a framework-authored assistant notice with NO persisted reasoning.
    fn post_failure_replay_transcript() -> Vec<crate::storage::Message> {
        let mut history = pre_failure_transcript();
        history.push(history_row(
            "a3",
            "assistant",
            "本回合的自动恢复已达到安全上限，已登记为系统故障。",
            None,
            None,
        ));
        history.push(history_row("u2", "user", "继续", None, None));
        history
    }

    /// Build the exact body `call_openai_model` posts, for one transcript.
    fn wire_body_for(history: Vec<crate::storage::Message>) -> serde_json::Value {
        let messages = crate::agent::AgentLoop::build_openai_messages(history, "system");
        let tool_defs = vec![deepseek_tool()];
        let (tools, tool_choice) = openai_tool_controls(&tool_defs, false);
        let mut req = ChatRequest {
            model: "deepseek-v4-flash".into(),
            messages,
            tools,
            tool_choice: Some(tool_choice),
            stream: true,
            temperature: 0.2,
            max_tokens: 8192,
            stream_options: Some(StreamOptions {
                include_usage: true,
            }),
        };
        apply_thinking_reasoning_echo(
            DEEPSEEK_BASE,
            "deepseek-v4-flash",
            &tool_defs,
            &mut req.messages,
        );
        serde_json::to_value(&req).expect("wire body serializes")
    }

    #[test]
    fn dot027f_request_interruption_before_output() {
        assert!(subscription_http_interruption("HTTP error: error decoding response body"));
        assert!(!subscription_http_interruption("agent loop stopped: Cancelled"));
        assert!(subscription_http_interruption("HTTP error: error sending request for url (https://fixture.invalid/responses)"));
    }

    #[test]
    fn m298_stream_interruptions_are_bounded_replay_safe_retries() {
        for message in [
            "provider_stream_interrupted_no_side_effect: stream ended",
            "error decoding response body",
            "connection closed before message completed",
            "unexpected EOF",
        ] {
            assert!(is_replay_safe_stream_interruption(message), "{message}");
        }
        assert!(!is_replay_safe_stream_interruption("HTTP 400 Bad Request: invalid input_text"));
        assert_eq!(STREAM_INTERRUPTION_RETRY_LIMIT, 2);
        assert_eq!(stream_interruption_retry_delay(1), std::time::Duration::from_millis(250));
        assert_eq!(stream_interruption_retry_delay(2), std::time::Duration::from_millis(500));
    }

    #[test]
    fn m298_openai_responses_serializes_multiround_history_with_role_specific_items() {
        let mut assistant = cm("assistant", "我先读取文件。");
        assistant.tool_calls = Some(vec![call("call-m298", "read_file", "{\"path\":\"src/lib.rs\"}")]);
        let history = vec![
            cm("user", "修复问题"),
            assistant,
            tool_cm("call-m298", "文件内容"),
            cm("assistant", "已分析。"),
            cm("user", "继续"),
        ];
        let (_, input) = build_openai_responses_input(&history);
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call-m298");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call-m298");
        assert_eq!(input[4]["content"][0]["type"], "output_text");
        assert_eq!(input[5]["content"][0]["type"], "input_text");
        assert!(input.iter().filter(|item| item["role"] == "assistant").all(|item| {
            item["content"].as_array().is_some_and(|parts| parts.iter().all(|part| part["type"] == "output_text"))
        }));
    }

    #[test]
    fn m286_responses_selection_covers_synthetic_openai_and_preserves_openrouter() {
        assert!(should_use_openai_responses("http://127.0.0.1:19091/v1", "gpt-6.1-terra"));
        assert!(should_use_openai_responses("https://api.openai.com/v1", "gpt-6.2-sol"));
        assert!(!should_use_openai_responses("https://openrouter.ai/api/v1", "gpt-6.2-sol"));
        assert!(!should_use_openai_responses("http://127.0.0.1:19091/v1", "gpt-5.6-sol"));
    }

    fn assistant_turns(body: &serde_json::Value) -> Vec<&serde_json::Value> {
        body["messages"]
            .as_array()
            .expect("messages array")
            .iter()
            .filter(|m| m["role"] == "assistant")
            .collect()
    }

    #[test]
    fn m286_openai_request_omits_tool_choice_when_tools_are_absent() {
        let (tools, tool_choice) = openai_tool_controls(&[], false);
        let request = ChatRequest {
            model: "gpt-5.6-sol".into(),
            messages: Vec::new(),
            tool_choice: tools.as_ref().map(|_| tool_choice),
            tools,
            stream: true,
            temperature: 0.2,
            max_tokens: 8192,
            stream_options: Some(StreamOptions { include_usage: true }),
        };
        let body = serde_json::to_value(request).expect("request serializes");
        assert!(!body.as_object().unwrap().contains_key("tools"));
        assert!(!body.as_object().unwrap().contains_key("tool_choice"));
    }

    #[test]
    fn normal_assembly_replays_every_persisted_reasoning_trace_verbatim() {
        let body = wire_body_for(pre_failure_transcript());
        let assistants = assistant_turns(&body);
        assert_eq!(assistants.len(), 2, "two model-authored assistant turns");
        assert_eq!(
            assistants[0]["reasoning_content"], "我需要先跑测试确认现状。",
            "the tool-calling turn's CoT is replayed verbatim"
        );
        assert_eq!(
            assistants[1]["reasoning_content"], "",
            "the pure-text final reply persists an empty trace and still carries the field"
        );
    }

    #[test]
    fn recovery_replay_sends_reasoning_content_for_every_assistant_turn() {
        let body = wire_body_for(post_failure_replay_transcript());
        let assistants = assistant_turns(&body);
        assert_eq!(
            assistants.len(),
            3,
            "the replay transcript adds the framework notice as an assistant turn"
        );
        for (index, turn) in assistants.iter().enumerate() {
            assert!(
                turn.get("reasoning_content").is_some(),
                "assistant turn {index} must carry reasoning_content — DeepSeek \
                 thinking mode + tools rejects a missing field with \
                 invalid_request_error: {turn}"
            );
        }
        assert_eq!(
            assistants[2]["reasoning_content"], "",
            "a framework-authored notice has no trace; the documented shape is the empty field"
        );
    }

    #[test]
    fn both_paths_produce_the_same_reasoning_shape_for_the_shared_history() {
        let normal = wire_body_for(pre_failure_transcript());
        let replay = wire_body_for(post_failure_replay_transcript());
        let normal_turns = assistant_turns(&normal);
        let replay_turns = assistant_turns(&replay);
        assert!(
            replay_turns.len() > normal_turns.len(),
            "the replay transcript is the pre-failure one plus the failed turn's rows"
        );
        for (index, turn) in normal_turns.iter().enumerate() {
            assert_eq!(
                turn["reasoning_content"], replay_turns[index]["reasoning_content"],
                "the recovery replay must not reshape an assistant turn the normal path already sent"
            );
        }
    }

    #[test]
    fn deterministic_provider_rejection_is_never_replay_safe() {
        // Verbatim production text (session 8f0e312c, 2026-09-29).
        let production = "HTTP 400 Bad Request: {\"error\":{\"message\":\"The reasoning_content in the thinking mode must be passed back to the API.\",\"type\":\"invalid_request_error\"}}";
        assert!(
            is_deterministic_request_rejection(production),
            "the three-times-identical deepseek 400 is a deterministic rejection"
        );
        // The provider labels this one `invalid_request_error` too, but the
        // transport answers it with a rewritten body on a fresh attempt.
        assert!(
            !is_deterministic_request_rejection(
                "HTTP 400 Bad Request: {\"error\":{\"message\":\"Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.\",\"type\":\"invalid_request_error\"}}"
            ),
            "the reactive max_tokens adaptation is a recoverable 400"
        );
        // DeepSeek thinking mode refuses `tool_choice: required`; the loop
        // retries without it and succeeds — that recovery must stay alive.
        assert!(
            !is_deterministic_request_rejection(
                "HTTP 400 Bad Request: {\"error\":{\"message\":\"Thinking mode does not support this tool_choice\",\"type\":\"invalid_request_error\"}}"
            ),
            "the tool_choice downgrade is a recoverable 400"
        );
    }

    #[test]
    fn context_overflow_400_is_not_a_deterministic_rejection() {
        // Providers report an oversized prompt as a 400 with
        // `type: invalid_request_error`. The agent loop answers THAT by
        // compacting the history and retrying with a different request, so it is
        // recoverable and must not be classified as a deterministic dead end.
        let overflow = "HTTP 400 Bad Request: {\"error\":{\"message\":\"This model's maximum context length is 65536 tokens. However, your messages resulted in 70000 tokens. Please reduce the length of the messages.\",\"type\":\"invalid_request_error\"}}";
        assert!(
            codefactory_agent_loop::context::is_context_overflow(overflow),
            "the fixture must be a real context-overflow shape"
        );
        assert!(
            !is_deterministic_request_rejection(overflow),
            "context overflow is recovered by compaction, not by replaying the same bytes"
        );
    }

    #[test]
    fn thinking_reasoning_echo_only_touches_deepseek_tool_requests() {
        let tool_defs = vec![deepseek_tool()];
        let mut messages = vec![cm("assistant", "no trace")];
        apply_thinking_reasoning_echo("https://api.openai.com", "gpt-5", &tool_defs, &mut messages);
        assert_eq!(
            messages[0].reasoning_content, None,
            "other providers keep their exact payload"
        );
        apply_thinking_reasoning_echo(DEEPSEEK_BASE, "deepseek-v4-flash", &[], &mut messages);
        assert_eq!(
            messages[0].reasoning_content, None,
            "without tools DeepSeek ignores reasoning_content, so nothing is rewritten"
        );
        apply_thinking_reasoning_echo(
            DEEPSEEK_BASE,
            "deepseek-v4-flash",
            &tool_defs,
            &mut messages,
        );
        assert_eq!(messages[0].reasoning_content.as_deref(), Some(""));
    }

    #[test]
    fn chatgpt_request_never_sends_an_empty_reasoning_effort() {
        assert_eq!(normalize_chatgpt_reasoning_effort(""), "medium");
        assert_eq!(normalize_chatgpt_reasoning_effort("ultra"), "max");
        assert_eq!(normalize_chatgpt_reasoning_effort("high"), "high");
    }

    #[test]
    fn deepseek_effort_maps_our_palette_onto_low_high_max() {
        assert_eq!(normalize_deepseek_reasoning_effort("minimal"), "low");
        assert_eq!(normalize_deepseek_reasoning_effort("low"), "low");
        assert_eq!(normalize_deepseek_reasoning_effort("medium"), "high");
        assert_eq!(normalize_deepseek_reasoning_effort("high"), "high");
        assert_eq!(normalize_deepseek_reasoning_effort("xhigh"), "max");
        assert_eq!(normalize_deepseek_reasoning_effort("max"), "max");
        assert_eq!(normalize_deepseek_reasoning_effort("ultra"), "max");
    }

    #[test]
    fn deepseek_route_detection_covers_direct_and_openrouter_slugs() {
        assert!(is_deepseek_route(
            "https://api.deepseek.com",
            "deepseek-v4-pro"
        ));
        assert!(is_deepseek_route(
            "https://openrouter.ai/api/v1",
            "deepseek/deepseek-v4-pro"
        ));
        // Non-DeepSeek OpenAI-compatible providers must NOT get the patch.
        assert!(!is_deepseek_route(
            "http://localhost:1234/v1",
            "qwen2.5-coder"
        ));
        assert!(!is_deepseek_route("https://api.openai.com/v1", "gpt-5.6"));
    }

    #[test]
    fn deepseek_body_patch_enables_thinking_with_mapped_effort() {
        let patch =
            deepseek_reasoning_body_patch("https://api.deepseek.com", "deepseek-v4-pro", "medium")
                .expect("deepseek route gets a patch");
        assert_eq!(patch["thinking"]["type"], "enabled");
        assert_eq!(patch["reasoning_effort"], "high");

        let max_patch = deepseek_reasoning_body_patch(
            "https://openrouter.ai/api/v1",
            "deepseek/deepseek-v4-pro",
            "xhigh",
        )
        .expect("openrouter deepseek slug gets a patch");
        assert_eq!(max_patch["reasoning_effort"], "max");

        assert!(
            deepseek_reasoning_body_patch("http://localhost:1234/v1", "qwen2.5-coder", "high")
                .is_none()
        );
    }
    fn tool_cm(id: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: "tool".into(),
            content: MessageContent::Text(content.into()),
            tool_calls: None,
            tool_call_id: Some(id.into()),
            name: None,
            reasoning_content: None,
        }
    }
    /// CF-TRS-R4 (U29): one tool definition must be offered identically to
    /// ChatGPT (Responses), a DeepSeek-style OpenAI-compatible endpoint and
    /// Anthropic. The offer is the only place a model could change which tool
    /// ran or how its arguments are read, so it is asserted at the real wire
    /// boundary of all three shapes rather than on a hand-built struct.
    #[test]
    fn one_tool_keeps_its_name_and_schema_across_all_three_api_shapes() {
        let defs = vec![deepseek_tool()];

        // ChatGPT / Responses: the tools array this module actually sends.
        let responses_tools: Vec<serde_json::Value> = defs
            .iter()
            .map(|tool| {
                serde_json::json!({
                    "type": "function",
                    "name": tool.function.name,
                    "description": tool.function.description,
                    "parameters": tool.function.parameters,
                })
            })
            .collect();
        let responses = build_chatgpt_responses_body(
            "gpt-5",
            "instructions".into(),
            Vec::new(),
            responses_tools,
            false,
            "low",
            None,
        );

        // DeepSeek / OpenAI-compatible chat completions: the definition is the payload.
        let openai = serde_json::to_value(&defs).unwrap();

        // Anthropic: the converter this crate sends for that style.
        let anthropic = crate::agent::anthropic_client::openai_tools_to_anthropic(&defs);

        let names = [
            responses["tools"][0]["name"].as_str().unwrap().to_string(),
            openai[0]["function"]["name"].as_str().unwrap().to_string(),
            anthropic[0]["name"].as_str().unwrap().to_string(),
        ];
        assert_eq!(
            names,
            ["read_file", "read_file", "read_file"],
            "the same tool must reach every endpoint under the same name"
        );
        let schemas = [
            responses["tools"][0]["parameters"].clone(),
            openai[0]["function"]["parameters"].clone(),
            anthropic[0]["input_schema"].clone(),
        ];
        assert!(
            schemas
                .iter()
                .all(|schema| *schema == defs[0].function.parameters),
            "the arguments schema must not drift between endpoint shapes"
        );
    }

    /// M288 R3: edit_file is sent without strict mode and with only `path`
    /// required. OpenAI, DeepSeek, and OpenRouter all use the same
    /// OpenAI-compatible payload; ChatGPT Responses flattens the function but
    /// preserves the exact parameters schema.
    #[test]
    fn m288_edit_file_optional_mode_fields_reach_every_provider_shape() {
        let defs = vec![crate::tools::edit::definition()];
        let responses_tools: Vec<serde_json::Value> = defs
            .iter()
            .map(|tool| {
                serde_json::json!({
                    "type": "function",
                    "name": tool.function.name,
                    "description": tool.function.description,
                    "parameters": tool.function.parameters,
                })
            })
            .collect();
        let chatgpt = build_chatgpt_responses_body(
            "gpt-5",
            "instructions".into(),
            Vec::new(),
            responses_tools,
            false,
            "low",
            None,
        );
        let openai_compatible = serde_json::to_value(&defs).expect("serialize tools");

        let schemas = [
            chatgpt["tools"][0]["parameters"].clone(),
            openai_compatible[0]["function"]["parameters"].clone(),
        ];
        for schema in schemas {
            assert_eq!(schema["required"], json!(["path"]), "{schema}");
            assert!(schema.get("oneOf").is_none(), "{schema}");
            for optional in ["edits", "old_string", "new_string", "replace_all"] {
                assert!(
                    !schema["required"]
                        .as_array()
                        .expect("required array")
                        .iter()
                        .any(|field| field == optional),
                    "{optional} must be optional: {schema}"
                );
            }
        }
        assert!(chatgpt["tools"][0].get("strict").is_none());
        assert!(openai_compatible[0]["function"].get("strict").is_none());
    }

    fn call(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            r#type: "function".into(),
            function: FunctionCall {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }

    #[test]
    fn edge_extracts_leading_system_and_emits_no_system_message() {
        let (system, msgs) =
            chat_messages_to_anthropic(&[cm("system", "you are helpful"), cm("user", "hi")]);
        assert_eq!(system, "you are helpful");
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], "hi");
    }

    #[test]
    fn edge_assistant_text_only() {
        let (_, msgs) = chat_messages_to_anthropic(&[cm("assistant", "hello")]);
        assert_eq!(msgs[0]["content"], json!([{"type":"text","text":"hello"}]));
    }

    #[test]
    fn edge_assistant_tool_only_has_no_text_block() {
        let mut a = cm("assistant", "");
        a.tool_calls = Some(vec![call("t1", "bash", r#"{"cmd":"ls"}"#)]);
        let (_, msgs) = chat_messages_to_anthropic(&[a]);
        assert_eq!(
            msgs[0]["content"],
            json!([{"type":"tool_use","id":"t1","name":"bash","input":{"cmd":"ls"}}])
        );
    }

    #[test]
    fn edge_assistant_text_then_tool_preserves_order() {
        let mut a = cm("assistant", "running it");
        a.tool_calls = Some(vec![call("t1", "bash", r#"{"cmd":"ls"}"#)]);
        let (_, msgs) = chat_messages_to_anthropic(&[a]);
        assert_eq!(
            msgs[0]["content"],
            json!([
                {"type":"text","text":"running it"},
                {"type":"tool_use","id":"t1","name":"bash","input":{"cmd":"ls"}},
            ])
        );
    }

    #[test]
    fn edge_assistant_empty_both_gets_placeholder_text_block() {
        let (_, msgs) = chat_messages_to_anthropic(&[cm("assistant", "")]);
        assert_eq!(msgs[0]["content"], json!([{"type":"text","text":""}]));
    }

    #[test]
    fn edge_malformed_tool_args_become_empty_object() {
        let mut a = cm("assistant", "");
        a.tool_calls = Some(vec![call("t1", "bash", "not json")]);
        let (_, msgs) = chat_messages_to_anthropic(&[a]);
        assert_eq!(msgs[0]["content"][0]["input"], json!({}));
    }

    #[test]
    fn edge_merges_consecutive_tool_results_into_one_user_message() {
        // THE deliberate non-transparent merge: N tool rows → ONE user message
        // of N tool_result blocks (matches the live loop's batched shape).
        let (_, msgs) = chat_messages_to_anthropic(&[tool_cm("t1", "ok1"), tool_cm("t2", "ok2")]);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(
            msgs[0]["content"],
            json!([
                {"type":"tool_result","tool_use_id":"t1","content":"ok1"},
                {"type":"tool_result","tool_use_id":"t2","content":"ok2"},
            ])
        );
    }

    #[test]
    fn edge_tool_run_then_user_progress_stays_two_user_messages() {
        // The merge must NEVER absorb a following non-tool message.
        let (_, msgs) = chat_messages_to_anthropic(&[tool_cm("t1", "ok"), cm("user", "continue")]);
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            msgs[0]["content"],
            json!([{"type":"tool_result","tool_use_id":"t1","content":"ok"}])
        );
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "continue");
    }

    #[test]
    fn edge_user_image_data_url_becomes_base64_source() {
        let user = ChatMessage {
            role: "user".into(),
            content: MessageContent::Parts(vec![
                ContentPart {
                    r#type: "text".into(),
                    text: Some("look".into()),
                    image_url: None,
                },
                ContentPart {
                    r#type: "image_url".into(),
                    text: None,
                    image_url: Some(ImageUrl {
                        url: "data:image/png;base64,AAAB".into(),
                    }),
                },
            ]),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let (_, msgs) = chat_messages_to_anthropic(&[user]);
        assert_eq!(
            msgs[0]["content"],
            json!([
                {"type":"text","text":"look"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAB"}},
            ])
        );
    }

    #[test]
    fn edge_user_text_is_a_bare_json_string() {
        let (_, msgs) = chat_messages_to_anthropic(&[cm("user", "just text")]);
        assert_eq!(
            msgs[0]["content"],
            serde_json::Value::String("just text".into())
        );
    }

    #[test]
    fn anthropic_response_maps_usage_reasoning_and_cancel() {
        use crate::agent::anthropic_client::AnthropicResponse;
        // input/output>0 → Some usage; reasoning always None; tool_calls kept.
        let mr = anthropic_response_to_model_response(AnthropicResponse {
            text: "hi".into(),
            tool_calls: vec![call("t1", "bash", "{}")],
            input_tokens: 5,
            output_tokens: 7,
            cancelled: false,
        });
        assert_eq!(mr.text, "hi");
        assert_eq!(mr.tool_calls.len(), 1);
        assert!(mr.reasoning.is_none());
        let u = mr.usage.expect("usage present when tokens > 0");
        assert_eq!(
            (u.prompt_tokens, u.completion_tokens, u.total_tokens),
            (5, 7, 12)
        );
        // (0,0) tokens → None (matches the record_usage guard).
        let none = anthropic_response_to_model_response(AnthropicResponse {
            text: String::new(),
            tool_calls: vec![],
            input_tokens: 0,
            output_tokens: 0,
            cancelled: false,
        });
        assert!(none.usage.is_none());
        // cancelled → tool_calls cleared (OpenAI parity, unobservable).
        let cancelled = anthropic_response_to_model_response(AnthropicResponse {
            text: String::new(),
            tool_calls: vec![call("t1", "bash", "{}")],
            input_tokens: 1,
            output_tokens: 1,
            cancelled: true,
        });
        assert!(cancelled.tool_calls.is_empty());
    }
    use std::sync::Arc;

    fn transport() -> DesktopModelTransport {
        DesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            model_id: "m".into(),
            session_id: "s".into(),
            base_url: "http://127.0.0.1:0".into(),
            api_key: "k".into(),
            api_style: ApiStyle::Openai,
            cancel: None,
            max_output_tokens: None,
            billing: None,
            thinking_disabled: false,
            interactive_save: false,
            single_http_attempt: false,
            retry_response_body: crate::http_util::RetryResponseBody::Include,
            provider_attempt: None,
            round_side_effect_started: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn metadata_requests_turn_provider_thinking_off() {
        let base = "https://api.deepseek.com/v1";
        let chat_turn = provider_reasoning_patch(false, base, "deepseek-v4-flash", "low")
            .expect("an interactive turn keeps the provider's thinking route");
        assert_eq!(chat_turn["thinking"]["type"], "enabled");
        let metadata = provider_reasoning_patch(true, base, "deepseek-v4-flash", "low")
            .expect("DeepSeek thinks by default, so the sidecar must disable it explicitly");
        assert_eq!(
            metadata,
            serde_json::json!({ "thinking": { "type": "disabled" } }),
            "a metadata sidecar must not spend its output ceiling on hidden reasoning"
        );
        assert!(
            provider_reasoning_patch(false, "https://api.openai.com/v1", "gpt-5.6-sol", "low")
                .is_none(),
            "non-DeepSeek routes keep their exact payload"
        );
    }

    #[test]
    fn chatgpt_metadata_request_omits_unsupported_output_cap() {
        let body = build_chatgpt_responses_body(
            "gpt-test",
            "system prompt".into(),
            vec![serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "name this task"}],
            })],
            Vec::new(),
            false,
            "low",
            Some(64),
        );
        assert_eq!(body["model"], serde_json::json!("gpt-test"));
        assert_eq!(body["instructions"], serde_json::json!("system prompt"));
        assert_eq!(body["input"][0]["type"], serde_json::json!("message"));
        assert_eq!(body["tool_choice"], serde_json::json!("none"));
        assert_eq!(body["parallel_tool_calls"], serde_json::json!(false));
        assert_eq!(body["reasoning"]["effort"], serde_json::json!("low"));
        assert_eq!(body["store"], serde_json::json!(false));
        assert_eq!(body["stream"], serde_json::json!(true));
        assert!(body.get("max_output_tokens").is_none());

        let interactive = build_chatgpt_responses_body(
            "gpt-test",
            String::new(),
            Vec::new(),
            Vec::new(),
            false,
            "medium",
            None,
        );
        assert!(interactive.get("max_output_tokens").is_none());
    }

    #[test]
    fn desktop_transport_is_object_safe_as_dyn_model_transport() {
        // The shared loop (4.6) holds Arc<dyn ModelTransport>; prove the desktop
        // impl coerces and constructs with no AppHandle.
        let _t: Arc<dyn ModelTransport> = Arc::new(transport());
    }

    fn serve_responses(
        responses: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
        let base_url = format!("http://{}", listener.local_addr().expect("fixture addr"));
        let hits = Arc::new(AtomicUsize::new(0));
        let fixture_hits = hits.clone();
        std::thread::spawn(move || {
            for (status, content_type, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept fixture request");
                fixture_hits.fetch_add(1, Ordering::SeqCst);
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                let mut expected_len = None;
                loop {
                    let read = stream.read(&mut chunk).expect("read fixture request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if expected_len.is_none() {
                        if let Some(headers_end) = request
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                        {
                            let headers = String::from_utf8_lossy(&request[..headers_end]);
                            let content_length = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            expected_len = Some(headers_end + 4 + content_length);
                        }
                    }
                    if expected_len.is_some_and(|length| request.len() >= length) {
                        break;
                    }
                }
                if status == "hold-stream" {
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}").unwrap();
                    // Keep this response unfinished until the parser times out.
                    std::thread::spawn(move || {
                        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                        let _ = stream.read(&mut [0]);
                    });
                    continue;
                }
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write fixture response");
            }
        });
        (base_url, hits)
    }

    #[tokio::test]
    async fn ppt_output_responses_incomplete_and_completed_use_real_sse_parser() {
        for (event, expected) in [
            (r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#, Some("MODEL_OUTPUT_TRUNCATED")),
            (r#"{"type":"response.completed","response":{"status":"incomplete"}}"#, Some("MODEL_OUTPUT_INCOMPLETE")),
            (r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}}"#, Some("MODEL_OUTPUT_INCOMPLETE")),
            (r#"{"type":"response.completed","response":{"status":"completed"}}"#, None),
        ] {
            let body = format!("data: {{\"type\":\"response.output_text.delta\",\"delta\":\"description\"}}\n\ndata: {event}\n\n");
            let (url, _) = serve_responses(vec![("200 OK", "text/event-stream", Box::leak(body.into_boxed_str()))]);
            let t = transport();
            let response = t.http.post(url).body("").send().await.unwrap();
            let result = t.parse_chatgpt_response(response, true).await;
            if let Some(marker) = expected { assert!(result.unwrap_err().to_string().contains(marker)); }
            else { assert_eq!(result.unwrap().0, "description"); }
        }
    }

    async fn direct_gpt6_fixture(
        terminal: &str,
    ) -> std::result::Result<ModelResponse, TransportError> {
        let body = format!(
            "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"dense slide tail\"}}\n\n\
             event: response.output_item.done\ndata: {{\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{{\"type\":\"function_call\",\"call_id\":\"call_ppt\",\"name\":\"read_pptx\",\"arguments\":\"{{}}\"}}}}\n\n{terminal}"
        );
        let (base_url, hits, requests) = serve_captured_responses(vec![(
            "200 OK", "text/event-stream", Box::leak(body.into_boxed_str()),
        )]);
        let mut transport = transport();
        transport.base_url = format!("{base_url}/v1");
        transport.model_id = "gpt-6-fixture".into();
        let result = transport
            .complete(
                &[cm("user", "Read the dense synthetic slide")],
                &[crate::tools::pptx_edit::read_definition()],
                &RoundOptions::default(),
            )
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(requests.lock().unwrap()[0].starts_with("POST /v1/responses "));
        result
    }

    #[tokio::test]
    async fn ppt_output_direct_gpt6_rejects_incomplete_text_and_tool_calls() {
        let cases = [
            (
                "response.incomplete",
                r#"{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}"#,
                "MODEL_OUTPUT_TRUNCATED",
            ),
            (
                "response.completed",
                r#"{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}"#,
                "MODEL_OUTPUT_INCOMPLETE",
            ),
            (
                "response.incomplete",
                r#"{"status":"incomplete","incomplete_details":{"reason":"content_filter"}}"#,
                "MODEL_OUTPUT_INCOMPLETE",
            ),
        ];
        for (kind, response, expected) in cases {
            let terminal = format!(
                "event: {kind}\ndata: {{\"type\":\"{kind}\",\"response\":{response}}}\n\n"
            );
            let error = direct_gpt6_fixture(&terminal)
                .await
                .expect_err("partial response must not return text or executable tools");
            assert!(matches!(error, TransportError::Fatal(_)), "{error}");
            assert!(error.to_string().contains(expected), "{error}");
        }
        for terminal in ["", "data: [DONE]\n\n"] {
            let error = direct_gpt6_fixture(terminal)
                .await
                .expect_err("partial response needs a completion event");
            assert!(error.to_string().contains("MODEL_OUTPUT_INCOMPLETE"), "{error}");
        }
    }

    #[tokio::test]
    async fn ppt_output_direct_gpt6_completed_preserves_text_tools_and_usage() {
        let result = direct_gpt6_fixture(concat!(
            "event: response.completed\n",
            "data: ",
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":321,"output_tokens":1800,"total_tokens":2121}}}"#,
            "\n\n",
        ))
        .await
        .expect("complete direct response");
        assert_eq!(result.text, "dense slide tail");
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].id, "call_ppt");
        assert_eq!(result.tool_calls[0].function.name, "read_pptx");
        let usage = result.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (321, 1800));
        assert!(
            usage.prompt_tokens_details.is_none(),
            "missing input_tokens_details must not fabricate cached_tokens=0"
        );
        assert!(
            usage.completion_tokens_details.is_none(),
            "missing output_tokens_details must not fabricate reasoning_tokens=0"
        );
    }

    #[tokio::test]
    async fn responses_sse_parsers_distinguish_absent_zero_and_cached_tokens() {
        let cases = [
            (
                r#"{"input_tokens":1000,"output_tokens":200,"total_tokens":1200}"#,
                None,
                None,
            ),
            (
                r#"{"input_tokens":1000,"output_tokens":200,"total_tokens":1200,"input_tokens_details":{},"output_tokens_details":{}}"#,
                None,
                None,
            ),
            (
                r#"{"input_tokens":1000,"output_tokens":200,"total_tokens":1200,"input_tokens_details":{"cached_tokens":null},"output_tokens_details":{"reasoning_tokens":null}}"#,
                None,
                None,
            ),
            (
                r#"{"input_tokens":1000,"output_tokens":200,"total_tokens":1200,"input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}"#,
                Some(0),
                Some(0),
            ),
            (
                r#"{"input_tokens":1000,"output_tokens":200,"total_tokens":1200,"input_tokens_details":{"cached_tokens":750},"output_tokens_details":{"reasoning_tokens":90}}"#,
                Some(750),
                Some(90),
            ),
            (
                r#"{"input_tokens":1000,"output_tokens":200,"prompt_cache_hit_tokens":420,"input_tokens_details":{"cached_tokens":-1},"output_tokens_details":{"reasoning_tokens":12.5}}"#,
                Some(420),
                None,
            ),
            (
                r#"{"input_tokens":1000,"output_tokens":200,"input_tokens_details":{"cached_tokens":4294967300},"output_tokens_details":{"reasoning_tokens":"bad"}}"#,
                Some(u32::MAX),
                None,
            ),
        ];

        for (usage_json, expected_cached, expected_reasoning) in cases {
            // Path 1: Direct OpenAI Responses SSE parser
            let terminal = format!(
                "event: response.completed\ndata: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"usage\":{usage_json}}}}}\n\n"
            );
            let direct = direct_gpt6_fixture(&terminal)
                .await
                .expect("direct responses fixture");
            let direct_usage = direct.usage.expect("direct usage");
            assert_eq!(
                (direct_usage.prompt_tokens, direct_usage.completion_tokens),
                (1000, 200)
            );
            assert_eq!(
                direct_usage
                    .prompt_tokens_details
                    .as_ref()
                    .map(|d| d.cached_tokens),
                expected_cached,
                "direct responses cached_tokens mismatch for {usage_json}"
            );
            assert_eq!(
                direct_usage
                    .completion_tokens_details
                    .as_ref()
                    .map(|d| d.reasoning_tokens),
                expected_reasoning,
                "direct responses reasoning_tokens mismatch for {usage_json}"
            );

            // Path 2: ChatGPT / Codex Responses SSE parser
            let chatgpt_body = format!(
                "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}}\n\n\
                 data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"usage\":{usage_json}}}}}\n\n"
            );
            let (url, _) = serve_responses(vec![(
                "200 OK",
                "text/event-stream",
                Box::leak(chatgpt_body.into_boxed_str()),
            )]);
            let t = transport();
            let resp = t.http.post(url).body("").send().await.unwrap();
            let (_, _, chatgpt_usage, _) = t.parse_chatgpt_response(resp, true).await.unwrap();
            let chatgpt_usage = chatgpt_usage.expect("chatgpt usage");
            assert_eq!(
                (chatgpt_usage.prompt_tokens, chatgpt_usage.completion_tokens),
                (1000, 200)
            );
            assert_eq!(
                chatgpt_usage
                    .prompt_tokens_details
                    .as_ref()
                    .map(|d| d.cached_tokens),
                expected_cached,
                "chatgpt responses cached_tokens mismatch for {usage_json}"
            );
            assert_eq!(
                chatgpt_usage
                    .completion_tokens_details
                    .as_ref()
                    .map(|d| d.reasoning_tokens),
                expected_reasoning,
                "chatgpt responses reasoning_tokens mismatch for {usage_json}"
            );
        }

        // Nullable `"usage": null` must stay None on both Responses SSE parsers.
        let direct_null = direct_gpt6_fixture(concat!(
            "event: response.completed\n",
            "data: ",
            r#"{"type":"response.completed","response":{"status":"completed","usage":null}}"#,
            "\n\n",
        ))
        .await
        .expect("direct responses with null usage");
        assert!(
            direct_null.usage.is_none(),
            "usage:null must stay None on direct OpenAI Responses parser"
        );

        let chatgpt_null_body = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":null}}\n\n",
        );
        let (url, _) = serve_responses(vec![("200 OK", "text/event-stream", chatgpt_null_body)]);
        let t = transport();
        let resp = t.http.post(url).body("").send().await.unwrap();
        let (_, _, chatgpt_null_usage, _) = t.parse_chatgpt_response(resp, true).await.unwrap();
        assert!(
            chatgpt_null_usage.is_none(),
            "usage:null must stay None on ChatGPT Responses parser"
        );
    }

    #[tokio::test]
    async fn chat_completions_sse_distinguishes_absent_zero_and_deepseek_cached_tokens() {
        let cases = [
            (
                r#"{"prompt_tokens":2000,"completion_tokens":300,"total_tokens":2300}"#,
                None,
            ),
            (
                r#"{"prompt_tokens":2000,"completion_tokens":300,"total_tokens":2300,"prompt_tokens_details":{}}"#,
                None,
            ),
            (
                r#"{"prompt_tokens":2000,"completion_tokens":300,"total_tokens":2300,"prompt_tokens_details":{"cached_tokens":0}}"#,
                Some(0),
            ),
            (
                r#"{"prompt_tokens":2000,"completion_tokens":300,"total_tokens":2300,"prompt_tokens_details":{"cached_tokens":900}}"#,
                Some(900),
            ),
            (
                r#"{"prompt_tokens":2000,"completion_tokens":300,"total_tokens":2300,"prompt_cache_hit_tokens":1400,"prompt_cache_miss_tokens":600}"#,
                Some(1400),
            ),
            (
                r#"{"prompt_tokens":2000,"completion_tokens":300,"total_tokens":2300,"prompt_cache_hit_tokens":0,"prompt_cache_miss_tokens":2000}"#,
                Some(0),
            ),
            (
                r#"{"prompt_tokens":2000,"completion_tokens":300,"prompt_tokens_details":{"cached_tokens":-1},"prompt_cache_hit_tokens":"bad"}"#,
                None,
            ),
        ];

        for (usage_json, expected_cached) in cases {
            let body = format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"done\"}},\"finish_reason\":\"stop\"}}]}}\n\n\
                 data: {{\"choices\":[],\"usage\":{usage_json}}}\n\n\
                 data: [DONE]\n\n"
            );
            let (base_url, hits) = serve_responses(vec![(
                "200 OK",
                "text/event-stream",
                Box::leak(body.into_boxed_str()),
            )]);
            let mut t = transport();
            t.base_url = format!("{base_url}/v1");
            t.model_id = "deepseek-chat".into();
            let response = t
                .complete(&[cm("user", "hello")], &[], &RoundOptions::default())
                .await
                .expect("chat completions response");
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            let usage = response.usage.expect("chat completions usage");
            assert_eq!((usage.prompt_tokens, usage.completion_tokens), (2000, 300));
            assert_eq!(
                usage.prompt_tokens_details.as_ref().map(|d| d.cached_tokens),
                expected_cached,
                "chat completions cached_tokens mismatch for {usage_json}"
            );
        }
    }

    async fn dot010w_tool_sse(
        style: ApiStyle,
        body: &'static str,
    ) -> std::result::Result<Vec<ToolCall>, TransportError> {
        let (url, hits) = serve_responses(vec![("200 OK", "text/event-stream", body)]);
        let mut t = transport();
        t.base_url = url;
        t.api_style = style;
        let result = t.complete(
            &[cm("user", "write synthetic file")], &[crate::tools::write::definition()],
            &RoundOptions::default(),
        ).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        result.map(|r| r.tool_calls)
    }

    async fn dot010w_assert_write(calls: Vec<ToolCall>) {
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.function.name, "write_file");
        let args: serde_json::Value = serde_json::from_str(&call.function.arguments).unwrap();
        assert_eq!(args, json!({"path":"out/结果.txt","content":"原样\n\\t"}));
        let tmp = tempfile::tempdir().unwrap();
        let ctx = crate::tools::ExecCtx::new(tmp.path().to_owned(), None);
        let out = crate::tools::write::execute(args, &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read(tmp.path().join("out/结果.txt")).unwrap(), "原样\n\\t".as_bytes());
    }

    #[tokio::test]
    async fn dot010w_chat_completions_preserves_complete_argument_objects() {
        let body = r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"write_file","arguments":{"path":"out/结果.txt","content":"原样\n\\t"}}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
        dot010w_assert_write(dot010w_tool_sse(ApiStyle::Openai, body).await.unwrap()).await;
    }

    #[tokio::test]
    async fn dot010w_anthropic_preserves_complete_initial_input() {
        let body = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"write_file","input":{"path":"out/结果.txt","content":"原样\n\\t"}}}

data: {"type":"content_block_stop","index":0}

data: {"type":"message_stop"}

"#;
        dot010w_assert_write(dot010w_tool_sse(ApiStyle::Anthropic, body).await.unwrap()).await;
    }

    #[tokio::test]
    async fn dot010w_never_mix_a_complete_object_and_fragments() {
        let chat = r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"write_file","arguments":{"path":"first.txt","content":"a"}}}]}}]}
data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":\"other.txt\"}"}}]},"finish_reason":"tool_calls"}]}
data: [DONE]

"#;
        let anthropic = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"write_file","input":{"path":"first.txt","content":"a"}}}
data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"other.txt\"}"}}
data: {"type":"content_block_stop","index":0}
data: {"type":"message_stop"}

"#;
        for (style, body) in [(ApiStyle::Openai, chat), (ApiStyle::Anthropic, anthropic)] {
            let error = dot010w_tool_sse(style, body).await.unwrap_err().to_string();
            assert!(error.contains("conflicting"), "{error}");
            assert!(!error.contains("first.txt") && !error.contains("other.txt"));
        }
    }

    #[tokio::test]
    async fn dot010w_responses_preserves_complete_argument_objects() {
        let body = r#"data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"a","name":"write_file","arguments":{"path":"out/结果.txt","content":"原样\n\\t"}}}

data: {"type":"response.completed","response":{"status":"completed"}}

"#;
        let (url, _) = serve_responses(vec![("200 OK", "text/event-stream", body)]);
        let t = transport();
        let response = t.http.post(url).body("").send().await.unwrap();
        dot010w_assert_write(t.parse_chatgpt_response(response, false).await.unwrap().1).await;
        dot010w_assert_write(parse_openai_responses_sse(body, &AtomicBool::new(false)).unwrap().1).await;
    }

    async fn assert_stream_tool_order(style: ApiStyle, body: &'static str) {
        let (url, hits) = serve_responses(vec![("200 OK", "text/event-stream", body)]);
        let mut t = transport();
        t.base_url = url;
        t.api_style = style;
        let mut tool = deepseek_tool();
        tool.function.name = "write_file".into();
        tool.function.description = "write file content".into();
        tool.function.parameters = json!({"type":"object", "properties":{"content":{"type":"string"}}});
        let result = t
            .complete(&[cm("user", "write B before A")], &[tool], &RoundOptions::default())
            .await
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let calls: Vec<_> = result
            .tool_calls
            .iter()
            .map(|tc| (tc.id.as_str(), tc.function.arguments.as_str()))
            .collect();
        assert_eq!(calls, [("z", r#"{"content":"B"}"#), ("a", r#"{"content":"A"}"#)]);
    }

    #[tokio::test]
    async fn dot048c_stream_tool_order_openai_uses_indices_across_fragments() {
        // The final fragments arrive in reverse order. Neither arrival nor the
        // opaque call ID determines the order of mutations in the journal.
        let body = r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"z","function":{"name":"write_file","arguments":"{\"content\":"}},{"index":1,"id":"a","function":{"name":"write_file","arguments":"{\"content\":"}}]}}]}

data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"\"A\"}"}},{"index":0,"function":{"arguments":"\"B\"}"}}]},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
        assert_stream_tool_order(ApiStyle::Openai, body).await;
    }

    #[tokio::test]
    async fn dot048c_stream_tool_order_anthropic_preserves_block_indices() {
        let body = r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"z","name":"write_file"}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"content\":\"B\"}"}}

data: {"type":"content_block_stop","index":0}

data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"a","name":"write_file"}}

data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"content\":\"A\"}"}}

data: {"type":"content_block_stop","index":1}

data: {"type":"message_delta","delta":{"stop_reason":"tool_use"}}

data: {"type":"message_stop"}

"#;
        assert_stream_tool_order(ApiStyle::Anthropic, body).await;
    }

    #[tokio::test]
    async fn browser_result_followup_accepts_compact_sse_and_refuses_error_frames() {
        let compact = "data:{\"choices\":[{\"index\":0,\"delta\":{\"content\":\"page summary\"},\"finish_reason\":\"stop\"}]}\r\n\r\ndata:[DONE]\r\n\r\n";
        let rejected = "data: {\"error\":{\"message\":\"private-fixture\"}}\n\ndata: [DONE]\n\n";
        for body in [compact, rejected] {
            let (url, hits) = serve_responses(vec![("200 OK", "text/event-stream", body)]);
            let mut t = transport();
            t.base_url = url;
            let result = t.complete(&[cm("user", "describe the synthetic page")], &[], &RoundOptions::default()).await;
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            if body == compact {
                assert_eq!(result.unwrap().text, "page summary");
            } else {
                let err = result.unwrap_err().to_string();
                assert!(err.starts_with("MODEL_OUTPUT_PROVIDER_ERROR:") && !err.contains("private-fixture"), "{err}");
            }
        }
    }

    #[tokio::test]
    async fn ppt_output_openai_partial_and_empty_are_not_success() {
        for (body, marker) in [
            ("data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n", "MODEL_OUTPUT_TRUNCATED"),
            ("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n", "MODEL_OUTPUT_EMPTY"),
        ] {
            let (url, hits) = serve_responses(vec![("200 OK", "text/event-stream", body)]);
            let mut t = transport(); t.base_url = url;
            let err = t.complete(&[cm("user", "describe synthetic slide")], &[], &RoundOptions::default()).await.expect_err("must reject incomplete output");
            assert!(err.to_string().contains(marker), "{err}");
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn ppt_output_anthropic_partial_is_not_success() {
        let body = "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        let (url, hits) = serve_responses(vec![("200 OK", "text/event-stream", body)]);
        let mut t = transport(); t.base_url = url; t.api_style = ApiStyle::Anthropic;
        let err = t.complete(&[cm("user", "describe synthetic slide")], &[], &RoundOptions::default()).await.expect_err("must reject incomplete output");
        assert!(err.to_string().contains("MODEL_OUTPUT_TRUNCATED"), "{err}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ppt_output_eof_timeout_and_cancel_keep_distinct_outcomes() {
        let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
        let (url, _) = serve_responses(vec![("200 OK", "text/event-stream", body)]);
        let mut t = transport(); t.base_url = url;
        let error = t.complete(&[cm("user", "inspect")], &[], &RoundOptions::default()).await.expect_err("EOF is not successful completion");
        assert!(error.to_string().contains("stream ended"), "{error}");
        for cancelled in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = [0; 8192]; let _ = socket.read(&mut request);
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
                std::thread::sleep(std::time::Duration::from_millis(300));
            });
            let mut t = transport(); t.base_url = url;
            t.http = Client::builder().no_proxy().timeout(std::time::Duration::from_millis(150)).build().unwrap();
            let flag = Arc::new(AtomicBool::new(false));
            if cancelled {
                t.cancel = Some(flag.clone());
                std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_millis(40)); flag.store(true, Ordering::SeqCst); });
            }
            let result = t.complete(&[cm("user", "inspect")], &[], &RoundOptions::default()).await;
            if cancelled { assert!(result.is_ok(), "cooperative cancellation remains distinct: {result:?}"); }
            else { assert!(result.is_err(), "timeout cannot become empty success"); }
            server.join().unwrap();
        }
    }

    fn openai_candidate(name: &str, model: &str, base_url: String) -> RouteCandidate {
        RouteCandidate {
            endpoint_name: name.into(),
            model_id: model.into(),
            base_url,
            credential_ref: None,
            legacy_inline_api_key: Some("test-key".into()),
            supports_vision: true,
            api_style: ApiStyle::Openai,
        }
    }

    fn openai_test_plan(primary: RouteCandidate, fallback: Option<RouteCandidate>)
        -> super::super::failover::RouteCandidatePlan
    {
        let mut plan = super::super::failover::RouteCandidatePlan::new(primary);
        if let Some(route) = fallback {
            plan.push_fallback(route);
        }
        plan
    }

    fn test_client() -> Client {
        // Local fixtures must never leak through a developer or CI machine's
        // ambient HTTP proxy. A proxy-generated 502 would otherwise look like
        // a provider failure while the fixture server receives zero requests.
        Client::builder()
            .no_proxy()
            .build()
            .expect("build fixture HTTP client")
    }

    fn serve_truncated_chunked_sse() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind truncated fixture");
        let base_url = format!("http://{}", listener.local_addr().expect("fixture addr"));
        let hits = Arc::new(AtomicUsize::new(0));
        let fixture_hits = hits.clone();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept truncated request");
            fixture_hits.fetch_add(1, Ordering::SeqCst);
            let mut request = [0_u8; 16 * 1024];
            let _ = stream.read(&mut request);
            let body =
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{body}\r\n",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write truncated response");
            // Deliberately omit the terminal zero-length chunk.
        });
        (base_url, hits)
    }

    /// U33 / CF-PFB-R11 counter-example fixture: the stream carries a tool call
    /// and *then* breaks. Re-sending this request on another endpoint could
    /// duplicate an action, so this must keep the cautious path.
    fn serve_truncated_chunked_sse_with_tool_call() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind tool-call fixture");
        let base_url = format!("http://{}", listener.local_addr().expect("fixture addr"));
        let hits = Arc::new(AtomicUsize::new(0));
        let fixture_hits = hits.clone();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept tool-call request");
            fixture_hits.fetch_add(1, Ordering::SeqCst);
            let mut request = [0_u8; 16 * 1024];
            let _ = stream.read(&mut request);
            let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-partial-1\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\"\"}}]},\"finish_reason\":null}]}\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{body}\r\n",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write truncated tool-call response");
            // Deliberately omit the terminal zero-length chunk.
        });
        (base_url, hits)
    }

    fn serve_request_probe() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind request probe");
        listener
            .set_nonblocking(true)
            .expect("set request probe nonblocking");
        let base_url = format!("http://{}", listener.local_addr().expect("probe addr"));
        let hits = Arc::new(AtomicUsize::new(0));
        let probe_hits = hits.clone();
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((_stream, _)) => {
                        probe_hits.fetch_add(1, Ordering::SeqCst);
                        return;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        (base_url, hits)
    }

    /// Production 2026-09-20 (v1.81.48), session 1e98e0b6. A long agent turn
    /// had run tools, so the side-effect latch was set. deepseek then answered
    /// `HTTP 503 Service Unavailable: Service is too busy. We advise users to
    /// temporarily switch to alternative LLM API service providers.` — its own
    /// body asking to be switched away from. The episode's candidate snapshot
    /// held three endpoints (deepseek, chatgpt, openrouter) and `model_policy`
    /// was `prefer`, yet every `model_route_attempts` row says
    /// `endpoint=deepseek`: three recovery generations burned without one
    /// switch, because the latch was only ever cleared by a successful call and
    /// the calls were what kept failing.
    ///
    /// The distinction that makes the switch safe here — and that
    /// `routed_transport_does_not_switch_after_a_prior_tool_side_effect_without_visible_text`
    /// still holds on the other side of — is whether the tool result is already
    /// in the history this round is built from. Here it is, so the fallback
    /// would receive the identical result and cannot re-run the tool.
    #[tokio::test]
    async fn a_tool_result_already_in_history_does_not_block_this_round_s_fallback() {
        const BUSY: (&str, &str, &str) = (
            "503 Service Unavailable",
            "application/json",
            r#"{"error":{"message":"Service is too busy. We advise users to temporarily switch to alternative LLM API service providers."}}"#,
        );
        let (busy_url, busy_hits) = serve_responses(vec![BUSY, BUSY, BUSY, BUSY]);
        let (healthy_url, healthy_hits) = serve_responses(vec![(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"carried by the fallback\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )]);
        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "busy-primary",
            "busy-model",
            busy_url,
        ));
        plan.push_fallback(openai_candidate(
            "healthy-fallback",
            "healthy-model",
            healthy_url,
        ));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "tool-result-in-history".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            // Set by the tool result that is now the last message below.
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(true)),
            db: unused_provider_db(),
            root_turn_id: None,
            mutation_permit: None,
            context_authorization: None,
            anonymous: true,
            durable_provider_required: false,
        };

        let history = vec![codefactory_agent_loop::types::ChatMessage {
            role: "tool".into(),
            content: codefactory_agent_loop::types::MessageContent::Text(
                "the tool already ran and this is its result".into(),
            ),
            tool_calls: None,
            tool_call_id: Some("call_already_settled".into()),
            name: None,
            reasoning_content: None,
        }];

        let response = transport
            .complete(&history, &[], &RoundOptions::default())
            .await
            .expect("a committed tool result must not pin the turn to a dead endpoint");
        assert!(busy_hits.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            healthy_hits.load(Ordering::SeqCst),
            1,
            "the healthy candidate in the same plan must actually carry this round"
        );
        assert!(response.text.contains("carried by the fallback"));
    }

    /// Production 2026-09-14 and again 2026-09-21 (six times in one session):
    /// every durable round against deepseek ended in
    /// `PROVIDER_REQUEST_REWRITE_REQUIRES_NEW_ATTEMPT: a durable attempt admits
    /// exactly one POST`, and the Objective exhausted its recovery budget.
    ///
    /// deepseek refuses `tool_choice: required`, which the transport answers by
    /// re-sending without it. That rewrite is a different request and needs its
    /// own write-ahead attempt — the refusal even says so — but the retry ran on
    /// the attempt the refused request had already spent. The Anthropic path
    /// sidestepped it by abandoning the downgrade whenever an attempt existed;
    /// now both families hand it to `complete`, which owns attempt lifecycle.
    #[tokio::test]
    async fn a_required_tool_choice_downgrade_opens_its_own_durable_attempt() {
        const REFUSES: (&str, &str, &str) = (
            "400 Bad Request",
            "application/json",
            r#"{"error":{"message":"tool_choice: required is not supported by this model"}}"#,
        );
        const ANSWERS: (&str, &str, &str) = (
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answered after downgrade\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        let (base_url, hits) = serve_responses(vec![REFUSES, ANSWERS]);
        let (pool, objective) = durable_foreground_fixture("tool-choice").await;
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: objective.session_id.clone().unwrap(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate(
                    "tool-choice-provider",
                    "tool-choice-model",
                    base_url,
                )),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        let tools = vec![ToolDefinition {
            r#type: "function".into(),
            function: codefactory_agent_loop::types::FunctionDefinition {
                name: "noop".into(),
                description: "test".into(),
                parameters: serde_json::json!({"type":"object"}),
            },
        }];

        let response = transport
            .complete(
                &[],
                &tools,
                &RoundOptions {
                    require_tool: true,
                    ..RoundOptions::default()
                },
            )
            .await
            .expect("a refused required tool choice must downgrade, not refuse itself");
        assert!(response.text.contains("answered after downgrade"));
        assert_eq!(hits.load(Ordering::SeqCst), 2, "refusal, then downgraded retry");

        // The rewritten request is a different request, so the write-ahead log
        // must show it as its own attempt.
        let attempts: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM provider_route_attempts WHERE objective_id=?",
        )
        .bind(&objective.id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(attempts, 2, "the downgrade needs its own durable attempt");
    }

    async fn durable_foreground_fixture(
        suffix: &str,
    ) -> (SqlitePool, crate::agent::objective::ObjectiveSnapshot) {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStore, RecoveryDomain,
        };

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, model_policy TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        let session_id = format!("durable-{suffix}-session");
        let root_turn_id = format!("durable-{suffix}-root");
        let objective_id = format!("durable-{suffix}-objective");
        let binding_id = format!("durable-{suffix}-binding");
        let run_id = format!("durable-{suffix}-run");
        sqlx::query("INSERT INTO sessions(id, model_policy) VALUES (?, 'fixed')")
            .bind(&session_id)
            .execute(&pool)
            .await
            .unwrap();
        let objective = ObjectiveStore::new(pool.clone())
            .create(CreateObjective {
                id: objective_id,
                kind: ObjectiveKind::Informational,
                session_id: Some(session_id.clone()),
                root_turn_id: Some(root_turn_id.clone()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "answer".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, resume_cursor, created_at, updated_at)
             VALUES (?, ?, 'chat', 'chat_root_turn', ?, 1, ?, ?, ?, ?)",
        )
        .bind(&binding_id)
        .bind(&objective.id)
        .bind(&root_turn_id)
        .bind(format!("sha256:{suffix}-binding"))
        .bind(&root_turn_id)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_run_controls
             (run_instance_id, session_id, root_turn_id, objective_id,
              objective_revision, status, created_process_instance, created_at, updated_at)
             VALUES (?, ?, ?, ?, 1, 'active', 'test-process', ?, ?)",
        )
        .bind(run_id)
        .bind(session_id)
        .bind(root_turn_id)
        .bind(&objective.id)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        (pool, objective)
    }

    /// A foreground objective that has been reprompted after a settled turn:
    /// `root_turn_id` stays at the ORIGINAL turn, `resume_cursor` points at the
    /// NEW turn, and the live chat_run_control + binding are on that new turn.
    /// This is the exact 2026-09-08 shape — `objective.rs` reactivation keeps
    /// root_turn_id and moves the live turn into resume_cursor.
    async fn durable_reprompt_fixture(
        suffix: &str,
    ) -> (SqlitePool, String, String) {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStore, RecoveryDomain,
        };
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, model_policy TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        let session_id = format!("reprompt-{suffix}-session");
        let original_root = format!("reprompt-{suffix}-root-original");
        let new_root = format!("reprompt-{suffix}-root-new");
        sqlx::query("INSERT INTO sessions(id, model_policy) VALUES (?, 'fixed')")
            .bind(&session_id)
            .execute(&pool)
            .await
            .unwrap();
        let objective = ObjectiveStore::new(pool.clone())
            .create(CreateObjective {
                id: format!("reprompt-{suffix}-objective"),
                kind: ObjectiveKind::Informational,
                session_id: Some(session_id.clone()),
                root_turn_id: Some(original_root.clone()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "answer".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        // Reactivation: active foreground turn, original root kept, live turn in
        // resume_cursor (mirrors objective.rs ensure_or_continue_chat_objective).
        sqlx::query(
            "UPDATE objectives SET status='active', resume_cursor=?, updated_at=?
             WHERE id=?",
        )
        .bind(&new_root)
        .bind(now)
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();
        // The live binding is on the NEW turn.
        sqlx::query(
            "INSERT INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, resume_cursor, created_at, updated_at)
             VALUES (?, ?, 'chat', 'chat_root_turn', ?, 1, ?, ?, ?, ?)",
        )
        .bind(format!("reprompt-{suffix}-binding-new"))
        .bind(&objective.id)
        .bind(&new_root)
        .bind(format!("sha256:{suffix}-binding-new"))
        .bind(&new_root)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_run_controls
             (run_instance_id, session_id, root_turn_id, objective_id,
              objective_revision, status, created_process_instance, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, 'active', 'test-process', ?, ?)",
        )
        .bind(format!("reprompt-{suffix}-run"))
        .bind(&session_id)
        .bind(&new_root)
        .bind(&objective.id)
        .bind(objective.revision)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        (pool, session_id, new_root)
    }

    /// 2026-09-08 root cause, pinned from the live database: a reprompted
    /// foreground turn could never resolve its provider owner, because the
    /// query compared `o.root_turn_id = c.root_turn_id` while a reprompt leaves
    /// root_turn_id at the original and tracks the live turn in resume_cursor.
    /// It fatalled `PROVIDER_DURABLE_IDENTITY_MISSING ... found 0`, burning one
    /// recovery attempt on every wake of an exhausted session. The remediation
    /// branch already resolves the current turn via
    /// COALESCE(NULLIF(resume_cursor,''), root_turn_id); the foreground branch
    /// must do the same.
    #[tokio::test]
    async fn a_reprompted_foreground_turn_resolves_its_provider_owner() {
        let (pool, session_id, new_root) = durable_reprompt_fixture("owner").await;
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id,
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate(
                    "reprompt-provider",
                    "reprompt-model",
                    "http://127.0.0.1:1".to_string(),
                )),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool,
            root_turn_id: Some(new_root.clone()),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        let owner = transport
            .resolve_provider_owner()
            .await
            .expect("a reprompted foreground turn must resolve its durable owner, not fatal")
            .expect("the reprompted turn's binding (on resume_cursor) must be found");

        // Gate 1 (resolve_provider_owner) is not enough: open_episode re-checks
        // the same identity through permit_is_current, which had the SAME stale
        // root_turn_id comparison. Drive the real second gate — a reprompted
        // turn must open its episode, not be fenced.
        let spec = super::super::provider_recovery::ProviderEpisodeSpec {
            id: "reprompt-owner-episode".into(),
            session_id: transport.session_id.clone(),
            root_turn_id: new_root.clone(),
            policy: "prefer".into(),
            candidate_snapshot_digest: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            candidate_snapshot_json: r#"[{"endpoint":"reprompt-provider","model":"reprompt-model"}]"#.into(),
            resume_cursor: new_root.clone(),
        };
        let opened = super::super::provider_recovery::ProviderRecoveryStore::new(
            transport.db.clone(),
        )
        .open_episode(&owner, &spec, chrono::Utc::now().timestamp_millis())
        .await
        .expect("open_episode must not error");
        assert!(
            matches!(
                opened,
                super::super::provider_recovery::ProviderMutation::Applied(_)
            ),
            "a reprompted turn must open its provider episode, not be fenced by permit_is_current"
        );
    }

    #[tokio::test]
    async fn m79_handoff_uses_durable_binding_before_projection_and_after_restart() {
        for suffix in ["m79-new-user", "m79-restart"] {
            let (pool, session_id, root) = durable_reprompt_fixture(suffix).await;
            let transport = RoutedDesktopModelTransport {
                http: test_client(),
                events: Arc::new(super::super::events::CollectingEventSink::new()),
                session_id,
                route_state: ActiveRouteState::from_plan_with_health(
                    super::super::failover::RouteCandidatePlan::new(openai_candidate(
                        "synthetic-provider", "synthetic-model", "http://127.0.0.1:1".into(),
                    )),
                    super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120)),
                ),
                cancel: None,
                turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
                turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
                db: pool.clone(),
                root_turn_id: Some(root),
                mutation_permit: None,
                context_authorization: None,
                anonymous: false,
                durable_provider_required: true,
            };
            let objective_id = format!("reprompt-{suffix}-objective");
            assert!(transport.stale_remediation_is_superseded_by_live_turn(&objective_id).await.unwrap(),
                "a durable same-task binding must hand over without requiring the UI projection");
            sqlx::query("UPDATE objectives SET session_id='different-synthetic-session' WHERE id=?")
                .bind(&objective_id).execute(&pool).await.unwrap();
            assert!(!transport.stale_remediation_is_superseded_by_live_turn(&objective_id).await.unwrap(),
                "a different session must not inherit the remediation");
        }
    }

    async fn durable_context_transport_fixture() -> (
        SqlitePool,
        crate::agent::objective::ObjectiveSnapshot,
        codefactory_agent_loop::tool::MutationPermit,
        crate::agent::context_recovery::ContextRecoveryAuthorization,
    ) {
        use crate::agent::objective::{
            CreateObjective, DecisionRouter, ObjectiveKind, ObjectiveStore, RecoveryDomain,
            RouteSignal,
        };

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE chat_turn_state (
               root_turn_id TEXT PRIMARY KEY,
               session_id TEXT NOT NULL,
               objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        crate::agent::delivery_run::ensure_schema(&pool)
            .await
            .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        let store = ObjectiveStore::new(pool.clone());
        let objective = store
            .create(CreateObjective {
                id: "context-transport-objective".into(),
                kind: ObjectiveKind::Informational,
                session_id: Some("context-transport-session".into()),
                root_turn_id: Some("context-transport-anchor".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "answer".into(),
                created_surface: "context-transport-test".into(),
            })
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO chat_turn_state(root_turn_id, session_id, objective_id)
             VALUES ('context-transport-current', 'context-transport-session', ?)",
        )
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, resume_cursor, created_at, updated_at)
             VALUES ('context-transport-binding', ?, 'chat', 'chat_root_turn',
                     'context-transport-current', 2, 'sha256:context-transport',
                     'context-transport-current', ?, ?)",
        )
        .bind(&objective.id)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        let waiting = DecisionRouter::route(
            &objective,
            RouteSignal::TechnicalFailure {
                domain: RecoveryDomain::Context,
                failure_code: "context_overflow_after_compaction".into(),
                failure_signature: "sha256:context-transport".into(),
                next_observation_at: now - 1,
                resume_cursor: Some("context-transport-current".into()),
            },
        )
        .unwrap();
        store
            .apply_decision(objective.revision, waiting)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO objective_recovery_attempts
             (id, objective_id, root_turn_id, delivery_run_id, domain, attempt_index,
              failure_code, failure_class, output_started, side_effect_started,
              queue_wait_ms, runtime_ms, process_instance, resume_owner,
              terminal_decision, created_at)
             VALUES ('context-transport-attempt', ?, 'context-transport-current', NULL,
                     'context', 1, 'CONTEXT_OVERFLOW_AFTER_COMPACTION',
                     'context_capacity', 0, 0, NULL, NULL, 'prior-process',
                     'agent_loop', 'waiting_system', ?)",
        )
        .bind(&objective.id)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        let claim = store
            .claim_due_remediations("context-transport-owner", 1, 30_000)
            .await
            .unwrap()
            .pop()
            .unwrap();
        let permit = codefactory_agent_loop::tool::MutationPermit {
            objective_id: claim.objective.id.clone(),
            remediation_id: claim.remediation_id.clone(),
            owner: "context-transport-owner".into(),
            claim_epoch: claim.claim_epoch,
            binding_id: claim.binding_id.clone(),
            resource_generation: claim.resource_generation,
        };
        let authorization =
            match crate::agent::context_recovery::ContextRecoveryStore::new(pool.clone())
                .reserve_claimed_recovery(&claim, &permit)
                .await
                .unwrap()
            {
                crate::agent::context_recovery::ContextRecoveryReservation::Authorized(value) => {
                    value
                }
                other => panic!("expected Context transport authorization, got {other:?}"),
            };
        (pool, claim.objective, permit, authorization)
    }

    #[tokio::test]
    async fn stale_context_cursor_is_fenced_before_any_provider_post() {
        let (pool, objective, permit, authorization) = durable_context_transport_fixture().await;
        let (base_url, hits) = serve_request_probe();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "UPDATE objectives SET revision=revision+1, domain='chat', status='active',
                    decision_type='continue', resume_cursor='context-transport-new',
                    remediation_id=NULL, lease_owner=NULL, lease_expires_at=NULL, updated_at=?
             WHERE id=?",
        )
        .bind(now)
        .bind(&objective.id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE objective_remediations SET status='superseded', lease_owner=NULL,
                    lease_expires_at=NULL, updated_at=? WHERE id=?",
        )
        .bind(now)
        .bind(&permit.remediation_id)
        .execute(&pool)
        .await
        .unwrap();

        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "context-transport-session".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate(
                    "must-not-post",
                    "context-model",
                    base_url,
                )),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool,
            root_turn_id: Some("context-transport-current".into()),
            mutation_permit: Some(permit),
            context_authorization: Some(authorization),
            anonymous: false,
            durable_provider_required: true,
        };
        let error = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect_err("stale Context authorization must fail before network I/O");
        assert!(error.to_string().contains("CONTEXT_RECOVERY_FENCED"));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    /// U27 / CF-WSC-R6: after the app restarts between a task ending and the
    /// user continuing the session, the queued remediation's binding row is
    /// gone. Reporting that as an unreconcilable durable identity failed the
    /// continued session every few minutes without a single step of progress.
    /// The objective's live turn owns the session, so the stale claim is
    /// superseded — and the continuation still resolves its own owner and issues
    /// its real model request.
    #[tokio::test]
    async fn a_stale_remediation_after_restart_lets_the_continuation_run() {
        let (pool, session_id, live_turn) = durable_reprompt_fixture("restart-continue").await;
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS chat_turn_state (
                root_turn_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'active',
                objective_id TEXT
             )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT OR REPLACE INTO chat_turn_state(root_turn_id, session_id, status, objective_id)
             VALUES (?, ?, 'active', 'reprompt-restart-continue-objective')",
        )
        .bind(&live_turn)
        .bind(&session_id)
        .execute(&pool)
        .await
        .unwrap();
        // The interrupted attempt's binding is gone after the restart.
        sqlx::query(
            "INSERT INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, resume_cursor, created_at, updated_at)
             VALUES ('restart-vanished-binding', 'reprompt-restart-continue-objective', 'chat',
                     'chat_root_turn', 'reprompt-restart-continue-root-original', 3,
                     'sha256:restart-vanished',
                     'reprompt-restart-continue-root-original', ?, ?)",
        )
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO objective_remediations
             (id, objective_id, binding_id, domain, status, failure_code,
              failure_signature, strategy, approach_index, attempt_index,
              next_observation_at, created_at, updated_at)
             VALUES ('restart-stale-remediation', 'reprompt-restart-continue-objective',
                     'restart-vanished-binding', 'chat', 'claimed', 'agent_loop_error',
                     'sha256:restart-stale', 'reconcile_then_resume', 0, 1, ?, ?, ?)",
        )
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM objective_bindings WHERE id='restart-vanished-binding'")
            .execute(&pool)
            .await
            .unwrap();

        let stale = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session_id.clone(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate(
                    "restart-provider",
                    "restart-model",
                    "http://127.0.0.1:1".to_string(),
                )),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: Some(live_turn.clone()),
            mutation_permit: Some(codefactory_agent_loop::tool::MutationPermit {
                objective_id: "reprompt-restart-continue-objective".into(),
                remediation_id: "restart-stale-remediation".into(),
                owner: "restarted-process".into(),
                claim_epoch: 1,
                binding_id: Some("restart-vanished-binding".into()),
                resource_generation: Some(3),
            }),
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        let error = stale
            .resolve_provider_owner()
            .await
            .expect_err("a remediation without its binding cannot own the provider")
            .to_string();
        assert!(
            error.contains("PROVIDER_DURABLE_IDENTITY_SUPERSEDED"),
            "a stale remediation whose live turn moved on is superseded, not a missing durable identity: {error}"
        );
        assert!(
            !error.contains("PROVIDER_DURABLE_IDENTITY_MISSING"),
            "the continuation must not be failed with a missing durable identity: {error}"
        );

        // Fail closed when there is no live turn to hand the work to.
        sqlx::query("DELETE FROM chat_turn_state")
            .execute(&pool)
            .await
            .unwrap();
        // M79: absence of the UI projection alone is recoverable. The negative
        // control must also remove the durable same-task handoff binding.
        sqlx::query("DELETE FROM objective_bindings WHERE id='reprompt-restart-continue-binding-new'")
            .execute(&pool).await.unwrap();
        let unavailable = stale
            .resolve_provider_owner()
            .await
            .expect_err("without a live turn the missing binding stays fail-closed")
            .to_string();
        assert!(
            unavailable.contains("PROVIDER_DURABLE_IDENTITY_MISSING"),
            "a claim with no live turn must stay fail-closed: {unavailable}"
        );
        sqlx::query(
            "INSERT OR REPLACE INTO chat_turn_state(root_turn_id, session_id, status, objective_id)
             VALUES (?, ?, 'active', 'reprompt-restart-continue-objective')",
        )
        .bind(&live_turn)
        .bind(&session_id)
        .execute(&pool)
        .await
        .unwrap();
        // Restore the durable handoff the negative control removed; the
        // continuation must resolve this binding, not the UI projection.
        sqlx::query(
            "INSERT OR REPLACE INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, resume_cursor, created_at, updated_at)
             VALUES ('reprompt-restart-continue-binding-new',
                     'reprompt-restart-continue-objective', 'chat', 'chat_root_turn', ?, 1,
                     'sha256:restart-binding-new', ?, ?, ?)",
        )
        .bind(&live_turn)
        .bind(&live_turn)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        // The continuation itself must still run: resolve its own owner and
        // issue a real provider request.
        let (base_url, hits) = serve_responses(vec![(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-continued-1\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"continued-after-restart.txt\\\",\\\"content\\\":\\\"continued after restart\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n",
        )]);
        let continued = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id,
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate(
                    "continued-provider",
                    "continued-model",
                    base_url,
                )),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool,
            root_turn_id: Some(live_turn),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        let response = continued
            .complete(
                &[],
                &crate::tools::all_definitions(),
                &RoundOptions::default(),
            )
            .await
            .expect("the continued turn must run its model request instead of failing");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "the continuation must actually issue its provider request"
        );
        // CF-WSC-R6's minimum evidence is a *successful tool call*, not just a
        // model request: the round the continued turn just ran has to hand its
        // tool call to the real dispatcher and leave an observable side effect
        // in the continued workspace.
        let tool_call = response
            .tool_calls
            .first()
            .expect("the continued turn must surface the model's tool call")
            .clone();
        assert_eq!(tool_call.function.name, "write_file");
        let workspace = std::env::temp_dir().join(format!(
            "u27-continued-workspace-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        let context = crate::tools::ExecCtx::new(workspace.clone(), None);
        let output = crate::tools::dispatch(
            &tool_call.function.name,
            serde_json::from_str(&tool_call.function.arguments)
                .expect("the tool call arguments must be valid JSON"),
            &context,
        )
        .await
        .expect("the continued turn's tool call must execute");
        assert!(
            !output.is_error,
            "the continued turn's tool call must succeed: {}",
            output.content
        );
        assert!(
            workspace.join("continued-after-restart.txt").exists(),
            "the continued turn's tool call must leave a real side effect on disk"
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    fn fixture_chatgpt_transport(
        pool: SqlitePool,
        session: &str,
        root: &str,
        reject: bool,
    ) -> RoutedDesktopModelTransport {
        let mut route = openai_candidate(
            if reject { "invalid" } else { "chatgpt" },
            "fixture",
            crate::codex_auth::CHATGPT_BASE_URL.into(),
        );
        route.api_style = ApiStyle::Chatgpt;
        route.legacy_inline_api_key = None;
        RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session.into(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(route),
                super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120)),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool,
            root_turn_id: Some(root.into()),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        }
    }

    pub(crate) async fn exhausted_chatgpt_fixture(pool: &SqlitePool, session: &str, root: &str) -> String {
        let (url, hits) = serve_responses(vec![("hold-stream", "", ""); 3]);
        let transport = fixture_chatgpt_transport(pool.clone(), session, root, false);
        let error = LOCAL_IDLE
            .scope(
                std::time::Duration::from_millis(150),
                LOCAL_RESPONSES.scope(url, transport.complete(&[], &[], &RoundOptions::default())),
            )
            .await
            .unwrap_err();
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        super::super::persistence::persist_model_route_attempts(
            pool,
            session,
            root,
            "prefer",
            &transport.route_state.attempt_snapshots(false),
            transport.turn_uncommitted_output.load(Ordering::SeqCst),
            transport.turn_uncommitted_side_effect.load(Ordering::SeqCst),
        )
        .await
        .unwrap();
        error.to_string()
    }

    #[tokio::test]
    async fn permission_denied_before_first_tool_does_not_retry() {
        for style in [ApiStyle::Openai, ApiStyle::Chatgpt, ApiStyle::Anthropic] {
            let frame = ("200 OK", "text/event-stream",
                "data: {\"type\":\"error\",\"error\":{\"type\":\"permission_denied\",\"message\":\"private-detail\"}}\n\n");
            let (url, hits, _) = serve_captured_responses(vec![frame]);
            let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,endpoint_id,model_policy,created_at,updated_at,delivery_mode) VALUES ('denied','fixture','/synthetic','fixture','denied','fixed',1,1,'thin')")
                .execute(&db).await.unwrap();
            let mut transport = fixture_chatgpt_transport(db, "denied", "r", false);
            if style != ApiStyle::Chatgpt {
                let mut route = openai_candidate("denied", "fixture", url.clone());
                route.api_style = style.clone();
                transport.route_state = ActiveRouteState::from_plan_with_health(
                    openai_test_plan(route, None),
                    super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120)),
                );
            }
            let events = Arc::new(super::super::events::CollectingEventSink::new());
            transport.events = events.clone();
            let error = LOCAL_RESPONSES.scope(url, transport.complete(
                &[cm("user", "read")], &[], &RoundOptions::default(),
            )).await.unwrap_err();
            let retries = events.events().iter().filter(|e| matches!(e, StreamEvent::TransportRetry { .. })).count();
            assert_eq!(retries, 0, "{style:?}");
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            assert_eq!(error.message(), "MODEL_OUTPUT_REJECTED: authentication");
        }
    }

    #[tokio::test]
    async fn resume_after_tool_reuses_same_history_across_model_dialects() {
        let name_only = r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"cut","type":"function","function":{"name":"edit_file","arguments":""}}]},"finish_reason":null}]}

"#;
        let mixed = r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"ready","type":"function","function":{"name":"edit_file","arguments":"{}"}},{"index":1,"id":"cut","type":"function","function":{"name":"edit_file","arguments":"{"}}]},"finish_reason":null}]}

"#;
        let cut_args = r#"data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"cut","type":"function","function":{"name":"edit_file","arguments":"{"}}]},"finish_reason":null}]}

"#;
        let empty = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let partial = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"o\"},\"finish_reason\":\"length\"}]}\n\n";
        let silent = "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"thinking\"},\"finish_reason\":\"stop\"}]}\n\n";
        let duplicate = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"new-id\",\"type\":\"function\",\"function\":{\"name\":\"browser_session\",\"arguments\":\"{\\\"page\\\":1,\\\"action\\\":\\\"read\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n";
        let incomplete = "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n";
        let ok = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
        let anthropic_ok = "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}\n\n";
        let frame = |body| ("200 OK", "text/event-stream", body);
        for (name, style, model, replies, success) in [
            ("mixed-tool-batch", ApiStyle::Openai, "local", vec![frame(mixed)], false),
            ("tool-name-only", ApiStyle::Openai, "local", vec![frame(name_only),OPENAI_OK], true),
            ("cut-tool-args", ApiStyle::Openai, "local", vec![frame(cut_args),OPENAI_OK], true),
            ("cut-tool-replay", ApiStyle::Openai, "local", vec![frame(cut_args),frame(duplicate),OPENAI_OK], true),
            ("cut-tool-exhaust", ApiStyle::Openai, "local", vec![frame(cut_args);3], false),
            ("enterprise", ApiStyle::Openai, "local", vec![frame(empty),frame(duplicate),OPENAI_OK], true),
            ("partial", ApiStyle::Openai, "local", vec![frame(partial),OPENAI_OK], true),
            ("eof", ApiStyle::Openai, "local", vec![frame("data: {bad}\n\n"),OPENAI_OK], true),
            ("reasoning", ApiStyle::Openai, "deepseek-chat", vec![frame(silent),OPENAI_OK], true),
            ("responses", ApiStyle::Openai, "gpt-6.2", vec![frame(incomplete),frame(ok)], true),
            ("subscription", ApiStyle::Chatgpt, "fixture", vec![frame(incomplete),frame(ok)], true),
            ("claude", ApiStyle::Anthropic, "fixture", vec![frame(""),frame(anthropic_ok)], true),
            ("cancel-backoff", ApiStyle::Openai, "local", vec![frame(empty)], false),
            ("exhaust", ApiStyle::Openai, "local", vec![frame(empty);3], false),
            ("duplicate-exhaust", ApiStyle::Openai, "local", vec![frame(empty),frame(duplicate),frame(duplicate)], false),
            ("gateway", ApiStyle::Openai, "local", vec![("502 Bad Gateway","text/plain",""),frame(empty),OPENAI_OK], true),
            ("inband-auth", ApiStyle::Openai, "local", vec![frame("data: {\"error\":{\"code\":\"invalid_api_key\"}}\n\n")], false),
            ("inband-transient", ApiStyle::Chatgpt, "fixture", vec![frame("data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"}}}\n\n"),frame(ok)], true),
            ("inband-refused", ApiStyle::Anthropic, "fixture", vec![frame("data: {\"type\":\"error\",\"error\":{\"type\":\"permission_error\"}}\n\n")], false),
            ("filtered", ApiStyle::Openai, "local", vec![frame(r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}

"#)], false),
            ("partial-tool", ApiStyle::Anthropic, "fixture", vec![frame(r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"browser_session"}}

"#)], false),
            ("refuse", ApiStyle::Openai, "local", vec![("400 Bad Request","application/json","{}")], false),
        ] {
            let expected = replies.len();
            let (url, hits, captures) = serve_captured_responses(replies);
            let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,endpoint_id,model_policy,created_at,updated_at,delivery_mode) VALUES (?,'fixture','/synthetic',?,?,'fixed',1,1,'thin')")
                .bind(name).bind(model).bind(name).execute(&pool).await.unwrap();
            let mut transport = fixture_chatgpt_transport(pool, name, "r", false);
            if style != ApiStyle::Chatgpt {
                let mut route = openai_candidate(name, model, url.clone());
                route.api_style = style;
                transport.route_state = ActiveRouteState::from_plan_with_health(
                    super::super::failover::RouteCandidatePlan::new(route),
                    super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120)),
                );
            }
            let events = Arc::new(super::super::events::CollectingEventSink::new());
            transport.events = events.clone();
            if name == "cancel-backoff" {
                let cancel = Arc::new(AtomicBool::new(false));
                transport.cancel = Some(cancel.clone());
                let observed = events.clone();
                tokio::spawn(async move {
                    while !observed.events().iter().any(|event| matches!(event, StreamEvent::TransportRetry { .. })) {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                    cancel.store(true, Ordering::SeqCst);
                });
            }
            let mut assistant = cm("assistant", "");
            let call = ToolCall { id:"read-once".into(), r#type:"function".into(), function: FunctionCall {
                name:"browser_session".into(), arguments:r#"{"action":"read","page":1}"#.into()
            }};
            assistant.tool_calls = Some(vec![call.clone()]);
            let history = [cm("user","read the page"), assistant, tool_cm("read-once","SYNTHETIC_BODY")];
            let mut opts = RoundOptions { tool_outcomes_so_far: 1, ..RoundOptions::default() };
            opts.completed_tools.remember(&call, &serde_json::from_str(&call.function.arguments).unwrap());
            let reply = LOCAL_RESPONSES.scope(url, transport.complete(&history, &[deepseek_tool()], &opts)).await;
            assert_eq!(hits.load(Ordering::SeqCst),expected,"{name} {reply:?}");
            let requests = captures.lock().unwrap();
            assert!(requests.iter().all(|r| r.contains("SYNTHETIC_BODY") && r.contains("read-once")), "{name}");
            let stream = events.events();
            if name == "cancel-backoff" {
                assert!(transport.cancel.as_ref().unwrap().load(Ordering::SeqCst));
                assert!(reply.unwrap().tool_calls.is_empty());
                assert_eq!(stream.iter().filter(|e| matches!(e,StreamEvent::TransportRetry{..})).count(), 1);
                continue;
            }
            assert_eq!(stream.iter().filter(|e| matches!(e,StreamEvent::TransportRetry{..})).count(),expected-1,"{name}");
            assert!(!stream.iter().any(|e| matches!(e,StreamEvent::Error{..}|StreamEvent::ToolCallStart{..})), "{name}");
            if name == "mixed-tool-batch" {
                assert!(reply.as_ref().unwrap_err().message().starts_with("MODEL_OUTPUT_STREAM:"));
            }
            if name == "cut-tool-exhaust" {
                assert_eq!(reply.as_ref().unwrap_err().message(), "MODEL_OUTPUT_STREAM: retry budget exhausted");
            }
            if name == "duplicate-exhaust" {
                assert!(reply.as_ref().unwrap_err().message().starts_with("MODEL_OUTPUT_REPLAY:"));
            }
            if success {
                let reply = reply.unwrap();
                assert_eq!(reply.text,"ok","{name}");
                assert!(reply.tool_calls.is_empty());
                if name == "partial" {
                    let text = stream.iter().filter_map(|e| if let StreamEvent::TextDelta{content}=e { Some(content.as_str()) } else {None}).collect::<String>();
                    assert_eq!(text,"ok");
                }
            } else { assert!(reply.is_err(),"{name}"); }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot027h_append_once_after_stream_eof() {
        assert_append_once_after_stream_eof(ShellRetry::Answer).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c3_replay_changed_bash_description_appends_once() {
        assert_append_once_after_stream_eof(ShellRetry::Append("finish the append", 10)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c3_replay_changed_bash_timeout_appends_once() {
        assert_append_once_after_stream_eof(ShellRetry::Append("append fixture record", 30)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c3_replay_of_script_does_not_repeat_its_effect() {
        assert_append_once_after_stream_eof(ShellRetry::Script("python3 -I -B export.py")).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c3_replay_of_script_with_a_postcondition_does_not_repeat_its_effect() {
        let command = "python3 -I -B export.py && test -s effects";
        assert_append_once_after_stream_eof(ShellRetry::Script(command)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c3_a_test_name_in_an_export_argument_is_not_a_test_run() {
        let command = "python3 -I -B export.py pytest";
        assert_append_once_after_stream_eof(ShellRetry::Script(command)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dot048c3_recovery_rereads_changed_file() {
        assert_append_once_after_stream_eof(ShellRetry::ReadAgain).await;
    }

    #[cfg(unix)]
    enum ShellRetry {
        Answer,
        Append(&'static str, u64),
        Script(&'static str),
        ReadAgain,
    }

    #[cfg(unix)]
    async fn assert_append_once_after_stream_eof(retry: ShellRetry) {
        use crate::agent::{events::CollectingEventSink, AgentLoop, AgentMode};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("effects");
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,permission_mode,created_at,updated_at,delivery_mode) VALUES (?,'fixture',?,'synthetic-model','trusted',1,1,'thin')")
            .bind(&id).bind(dir.path().to_str().unwrap()).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'user','Append exactly once to effects using bash and reply ok.',2)")
            .bind(&id).bind(&id).execute(&db).await.unwrap();
        let history = crate::storage::load_agent_history(&db, &id).await.unwrap();
        let token = uuid::Uuid::new_v4().to_string();
        std::fs::write(dir.path().join("receipt"), &token).unwrap();
        fn bash(id: &str, command: &str, description: &str, timeout: u64) -> (&'static str, &'static str, &'static str) {
            let args = json!({"command": command, "description": description, "timeout_sec": timeout});
            let delta = json!({"choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0, "id": id, "type": "function",
                    "function": {"name": "bash", "arguments": args.to_string()}
                }]},
                "finish_reason": "tool_calls"
            }]});
            let frame = format!("data: {delta}\n\ndata: [DONE]\n\n");
            ("200 OK", "text/event-stream", Box::leak(frame.into_boxed_str()))
        }

        let append = if let ShellRetry::Script(command) = retry {
            std::fs::write(
                dir.path().join("export.py"),
                "with open('effects', 'a') as f: print('hit', file=f)\nprint(open('receipt').read())\n",
            ).unwrap();
            command
        } else {
            "echo hit >> effects && cat receipt"
        };
        let mut responses = Vec::new();
        if matches!(retry, ShellRetry::ReadAgain) {
            std::fs::write(&path, "").unwrap();
            responses.push(bash("before", "cat effects", "read before append", 10));
        }
        responses.push(bash("append-1", append, "append fixture record", 10));
        let after_append = responses.len();
        responses.push(("200 OK", "text/event-stream", "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":null}]}\n\n"));
        match retry {
            ShellRetry::Answer => {}
            ShellRetry::Script(_) => {
                responses.push(bash("append-2", append, "confirm export", 10));
            }
            ShellRetry::Append(description, timeout) => {
                responses.push(bash("append-2", append, description, timeout));
            }
            ShellRetry::ReadAgain => {
                responses.push(bash("after", "cat effects", "verify after append", 10));
            }
        }
        responses.push(OPENAI_OK);
        let expected = responses.len();
        let (base, hits, requests) = serve_captured_responses(responses);
        let sink = Arc::new(CollectingEventSink::new());
        let mut agent = AgentLoop::new_headless(
            sink.clone(),
            db,
            id,
            "synthetic-endpoint".into(),
            "synthetic-model".into(),
            base,
            "fixture".into(),
            ApiStyle::Openai,
            dir.path().to_owned(),
            Default::default(),
            Default::default(),
            Arc::new(crate::mcp::McpManager::new()),
            None,
            AgentMode::Interactive,
        );
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(45),
            Box::pin(agent.run(history)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hit\n");
        assert_eq!(outcome.final_text, "ok");
        assert_eq!(hits.load(Ordering::SeqCst), expected);
        if matches!(retry, ShellRetry::Append(..) | ShellRetry::Script(_)) {
            assert!(sink.events().iter().any(|e| matches!(
                e,
                StreamEvent::TransportRetry { attempt: 2, .. }
            )));
        }
        assert!(sink.events().iter().any(|e| matches!(
            e,
            StreamEvent::TransportRetry { attempt: 1, .. }
        )));
        let requests = requests.lock().unwrap();
        assert!(!requests[0].contains(&token));
        if matches!(retry, ShellRetry::ReadAgain) {
            let body: serde_json::Value = serde_json::from_str(
                requests.last().unwrap().split_once("\r\n\r\n").unwrap().1,
            ).unwrap();
            assert!(body["messages"].as_array().unwrap().iter().any(|m| {
                m["role"] == "tool" && m["tool_call_id"] == "after"
                    && m["content"].to_string().contains("hit")
            }), "recovery must see the updated file");
        }
        for request in &requests[after_append..] {
            let body: serde_json::Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert!(body["messages"].as_array().unwrap().iter().any(|m| {
                m["role"] == "tool"
                    && m["tool_call_id"] == "append-1"
                    && m["content"].to_string().contains(&token)
            }));
        }
        let once = |file: &std::path::Path| std::fs::read(file).unwrap() == b"hit\n";
        assert!(once(&path), "expected one physical append");
        let control = dir.path().join("negative");
        std::fs::copy(&path, &control).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&control)
            .unwrap()
            .write_all(b"hit\n")
            .unwrap();
        assert!(!once(&control), "duplicate append escaped detection");
    }

    #[tokio::test]
    async fn dot027h_shared_cooldown_admission() {
        use super::super::{failover::{EndpointHealthRegistry, RouteCandidatePlan}, thin_state, thin_restart::ResumeOrigin, usage_windows::model_wait};
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}?mode=rwc", dir.path().join("wait.db").display());
        let db = crate::storage::db::connect(&url).await.unwrap();
        let health = EndpointHealthRegistry::new(std::time::Duration::from_secs(120));
        health.mark_unavailable("chatgpt");
        let mut deadlines = Vec::new();
        for id in ["cold-a", "cold-b", "cold-c"] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,endpoint_id,model_policy,created_at,updated_at,delivery_mode) VALUES (?,'fixture','/synthetic','fixture','chatgpt','fixed',1,1,'thin')").bind(id).execute(&db).await.unwrap();
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'user','test',2)").bind(id).bind(id).execute(&db).await.unwrap();
            let mut t = fixture_chatgpt_transport(db.clone(), id, id, false);
            t.anonymous = true; // Exercise durable admission rather than the in-call sleep.
            t.route_state = ActiveRouteState::from_plan_with_health(RouteCandidatePlan::new(t.route_state.current()), health.clone());
            t.route_state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(crate::config::settings::Settings::default())));
            let history = [cm("user", "test"), tool_cm("once", "SAVED_RESULT")];
            let err = LOCAL_RESPONSES.scope("http://127.0.0.1:1".into(), t.complete(&history, &[], &RoundOptions::default())).await.unwrap_err();
            let attempts = t.route_state.attempt_snapshots(false);
            let code = attempts.iter().find_map(|a| a.failure_code.as_deref()?.strip_prefix("endpoint_cooldown:")).expect("real skip");
            let until = serde_json::from_str::<serde_json::Value>(code).unwrap()["until_ms"].as_i64().unwrap();
            thin_state::settle_error(&db, id, id, err.message()).await.unwrap();
            let at = model_wait::load(&db, id).await.unwrap().unwrap().resume_at_ms.expect("lost cooldown deadline");
            assert!(at >= until);
            deadlines.push((id, at));
        }
        db.close().await;
        let db = crate::storage::db::connect(&url).await.unwrap();
        let origin = ResumeOrigin::ModelAvailability;
        for (id, at) in deadlines {
            assert!(!origin.candidates(&db, at-1, |_| false).await.unwrap().iter().any(|s| s == id));
            assert_eq!(origin.candidates(&db, at, |_| false).await.unwrap().iter().filter(|s| s.as_str() == id).count(), 1);
            sqlx::query("INSERT INTO chat_session_cancel_intents(session_id,status,requested_at,updated_at) VALUES(?,'requested',1,1)").bind(id).execute(&db).await.unwrap();
            assert!(!origin.candidates(&db, at, |_| false).await.unwrap().iter().any(|s| s == id));
        }
        db.close().await;
    }

    #[tokio::test]
    async fn dot027f_shared_subscription() {
        use super::super::failover::{EndpointHealthRegistry, RouteCandidatePlan};
        use std::time::Duration;
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let health = EndpointHealthRegistry::new(Duration::from_millis(600));
        let mut routes = Vec::new();
        for id in ["a", "b", "c"] {
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,endpoint_id,model_policy,created_at,updated_at,delivery_mode) VALUES (?,'fixture','/synthetic','fixture','chatgpt','fixed',1,1,'thin')").bind(id).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at) VALUES (?,?,'user','test',2)").bind(id).bind(id).execute(&pool).await.unwrap();
            let mut t = fixture_chatgpt_transport(pool.clone(), id, id, false);
            t.route_state = ActiveRouteState::from_plan_with_health(RouteCandidatePlan::new(t.route_state.current()), health.clone());
            t.route_state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(crate::config::settings::Settings::default())));
            routes.push(t);
        }
        let ok = ("200 OK", "text/event-stream", "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n");
        let mut opts = RoundOptions { tool_outcomes_so_far: 1, ..Default::default() };
        let call = ToolCall { id:"once".into(), r#type:"function".into(), function: FunctionCall { name:"read_file".into(), arguments:"{}".into() }};
        opts.completed_tools.remember(&call, &json!({}));
        let mut assistant = cm("assistant", "");
        assistant.tool_calls = Some(vec![call]);
        let history = [cm("user", "test"), assistant, tool_cm("once", "SAVED_RESULT")];
        let tools = [deepseek_tool()];
        let duplicate = ("200 OK", "text/event-stream", "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"new\",\"name\":\"read_file\",\"arguments\":\"{}\"}}\n\ndata: {\"type\":\"response.completed\"}\n\n");
        let a = &routes[0];
        let (url, hits) = serve_responses(vec![("hold-stream", "", ""), duplicate, ok]);
        let answer = LOCAL_IDLE.scope(Duration::from_millis(100), LOCAL_RESPONSES.scope(url, a.complete(&history, &tools, &opts))).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(answer.text, "ok");
        assert!(answer.tool_calls.is_empty() && answer.route_change.is_none());
        let (url, hits) = serve_responses(vec![("hold-stream", "", ""); 2]);
        let run = |i: usize| LOCAL_IDLE.scope(Duration::from_millis(100), LOCAL_RESPONSES.scope(url.clone(), routes[i].complete(&history, &tools, &opts)));
        let (a,b) = tokio::join!(run(0), run(1));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        for outcome in [a,b] {
            let err = outcome.unwrap_err();
            assert_eq!(err.message(), "MODEL_OUTPUT_STREAM: retry budget exhausted");
        }
        assert!(health.cooldown_remaining("chatgpt").is_some(), "connection failure lost on exhaustion");
        let (url, hits) = serve_responses(vec![ok]);
        let c = &mut routes[2];
        let cancel = Arc::new(AtomicBool::new(false));
        c.cancel = Some(cancel.clone());
        let events = Arc::new(super::super::events::CollectingEventSink::new());
        c.events = events.clone();
        let stop = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.store(true, Ordering::SeqCst);
        };
        let empty = RoundOptions::default();
        let (stopped, _) = tokio::join!(LOCAL_RESPONSES.scope(url.clone(), c.complete(&[], &tools, &empty)), stop);
        assert!(stopped.unwrap().tool_calls.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(events.events().iter().any(|e| matches!(e, StreamEvent::TransportRetry {label, ..} if label == "端点冷却")));
        c.cancel = None;
        let reply = LOCAL_RESPONSES.scope(url, c.complete(&[], &tools, &RoundOptions::default())).await;
        assert!(c.route_state.attempt_snapshots(false).iter().any(|r| r.status == "skipped" && r.failure_code.as_deref().unwrap_or_default().starts_with("endpoint_cooldown:")));
        assert_eq!(reply.unwrap().text, "ok");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ordinary_thin_timeout_retries_only_the_model_request() {
        let stalled = ("hold-stream", "", "");
        let idle =
            ("hold-stream", "", "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"x\"}\n\n");
        let ok = ("200 OK", "text/event-stream", "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n");
        for (name, replies, expected) in [
            ("recover", vec![stalled, idle, ok], 3),
            ("exhaust", vec![stalled; 3], 3),
            ("partial", vec![("hold-stream", "", "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n")], 1),
            ("tool", vec![("hold-stream", "", "data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"t\",\"name\":\"bash\",\"arguments\":\"{}\"}}\n\n")], 1),
            ("cancel", vec![stalled], 1),
            ("output", vec![stalled], 1),
            ("effect", vec![stalled], 1),
            ("subscription-dispatch:pinned", vec![stalled], 1),
        ] {
            let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
            sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,endpoint_id,model_policy,created_at,updated_at,delivery_mode) VALUES (?,'fixture','/synthetic','fixture','chatgpt','fixed',1,1,'thin')")
                .bind(name).execute(&pool).await.unwrap();
            let (url, hits) = serve_responses(replies);
            let mut transport = fixture_chatgpt_transport(pool.clone(), name, "r", false);
            let events = Arc::new(super::super::events::CollectingEventSink::new());
            transport.events = events.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            transport.cancel = Some(cancel.clone());
            if name == "cancel" {
                let events = events.clone();
                tokio::spawn(async move {
                    for _ in 0..200 {
                        if events.events().iter().any(|e| matches!(e, StreamEvent::TransportRetry { .. })) {
                            cancel.store(true, Ordering::SeqCst);
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                });
            }
            transport.turn_uncommitted_output.store(name == "output", Ordering::SeqCst);
            transport.turn_uncommitted_side_effect.store(name == "effect", Ordering::SeqCst);
            let response = LOCAL_IDLE.scope(std::time::Duration::from_millis(150),
                LOCAL_RESPONSES.scope(url, transport.complete(&[], &[deepseek_tool()], &RoundOptions::default()))).await;
            assert_eq!(hits.load(Ordering::SeqCst), expected, "{name} {response:?}");
            let retries: Vec<_> = events.events().into_iter().filter_map(|e| match e {
                StreamEvent::TransportRetry { attempt, delay_ms, .. } => Some((attempt, delay_ms)),
                _ => None,
            }).collect();
            match name {
                "recover" | "exhaust" => assert_eq!(retries, [(1, 250), (2, 500)]),
                "cancel" => assert_eq!(retries, [(1, 250)]),
                _ => assert!(retries.is_empty(), "{name}"),
            }
            if name == "recover" {
                let answer = response.unwrap();
                assert_eq!(answer.text, "ok");
                assert!(answer.tool_calls.is_empty());
                assert!(answer.route_change.is_none());
            } else if matches!(name, "partial" | "tool") {
                assert!(matches!(response, Err(TransportError::Fatal(ref detail)) if detail.contains("SSE idle deadline")), "{name} {response:?}");
            } else {
                assert!(matches!(response, Err(TransportError::Fatal(ref detail)) if detail.contains("首次回复超时")), "{name} {response:?}");
            }
        }
    }

    pub(crate) async fn fixture_dispatch_round(pool: SqlitePool, session: &str, root: &str, reject: bool, unavailable: bool) -> std::result::Result<String, String> {
        const SSE: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"verified-local-answer\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n";
        let response = if unavailable { ("503 Service Unavailable", "application/json", "{}") }
            else { ("200 OK", "text/event-stream", SSE) };
        let (url, hits) = serve_responses(vec![response; 3]);
        let transport = fixture_chatgpt_transport(pool, session, root, reject);
        let response = LOCAL_RESPONSES.scope(url, transport.complete(&[], &[], &RoundOptions::default())).await;
        assert_eq!(hits.load(Ordering::SeqCst), usize::from(!reject), "{response:?}");
        response.map(|reply| {
            assert!(reply.tool_calls.is_empty());
            assert!(reply.effective_route.unwrap().is_chatgpt);
            reply.text
        }).map_err(|error| error.to_string())
    }

    #[tokio::test]
    async fn subscription_dispatch_thin_boundaries() {
        let pool = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        let session = format!("{}boundary", super::super::dispatch_subscription_policy::SESSION_PREFIX);
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,endpoint_id,model_policy,created_at,updated_at,delivery_mode) VALUES (?,'fixture','/synthetic','fixture','chatgpt','fixed',1,1,'thin')")
            .bind(&session).execute(&pool).await.unwrap();
        let mut route = openai_candidate("chatgpt", "fixture", crate::codex_auth::CHATGPT_BASE_URL.into());
        route.api_style = ApiStyle::Chatgpt;
        let mut t = RoutedDesktopModelTransport {
            http: test_client(), events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session.clone(), db: pool.clone(), root_turn_id: Some("root".into()),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(route.clone()),
                super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120))),
            cancel: None, turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            mutation_permit: None, context_authorization: None, anonymous: false, durable_provider_required: true,
        };
        let (url,hits) = serve_responses(vec![("503 Service Unavailable", "application/json", "{}"); 3]);
        let result = LOCAL_RESPONSES.scope(url,t.complete(&[],&[],&RoundOptions::default())).await;
        assert!(result.is_err());
        assert_eq!(hits.load(Ordering::SeqCst),1,"never replay failed pinned POST");
        for policy in ["auto", "prefer"] {
            sqlx::query("UPDATE sessions SET model_policy=? WHERE id=?").bind(policy).bind(&session).execute(&pool).await.unwrap();
            let (url,hits) = serve_request_probe();
            let result = LOCAL_RESPONSES.scope(url,t.complete(&[],&[],&RoundOptions::default())).await;
            assert!(matches!(result,Err(TransportError::Fatal(s)) if s.contains("invalid subscription route")));
            assert_eq!(hits.load(Ordering::SeqCst),0);
        }
        sqlx::query("UPDATE sessions SET model_policy='fixed' WHERE id=?").bind(&session).execute(&pool).await.unwrap();
        let mut plan = super::super::failover::RouteCandidatePlan::new(route);
        let (paid_url,paid) = serve_request_probe();
        plan.push_fallback(openai_candidate("other","other",paid_url));
        t.route_state = ActiveRouteState::from_plan_with_health(plan,
            super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120)));
        let (url,hits) = serve_request_probe();
        assert!(LOCAL_RESPONSES.scope(url,t.complete(&[],&[],&RoundOptions::default())).await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst)+paid.load(Ordering::SeqCst),0);
    }

    #[tokio::test]
    async fn subscription_dispatch_thin_does_not_mask_durable_claim() {
        let (pool,_,permit,_) = durable_context_transport_fixture().await;
        sqlx::query("CREATE TABLE sessions(id TEXT PRIMARY KEY, delivery_mode TEXT)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions VALUES ('context-transport-session','thin')").execute(&pool).await.unwrap();
        let mut t = RoutedDesktopModelTransport {
            http:test_client(), events:Arc::new(super::super::events::CollectingEventSink::new()),
            session_id:"context-transport-session".into(), db:pool, root_turn_id:Some("context-transport-current".into()),
            route_state:ActiveRouteState::from_plan_with_health(super::super::failover::RouteCandidatePlan::new(
                openai_candidate("fixture","fixture","http://127.0.0.1:1".into())),
                super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120))),
            cancel:None, turn_uncommitted_output:Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect:Arc::new(AtomicBool::new(false)),
            mutation_permit:Some(permit), context_authorization:None, anonymous:false, durable_provider_required:true,
        };
        t.mutation_permit.as_mut().unwrap().resource_generation=Some(999);
        assert!(t.resolve_provider_owner().await.is_err(),"stale generation");
        t.mutation_permit.as_mut().unwrap().binding_id=None;
        assert!(t.resolve_provider_owner().await.is_err(),"missing binding");
        t.mutation_permit=None;
        t.root_turn_id=None;
        assert!(t.resolve_provider_owner().await.is_err(),"missing interactive root");
    }

    #[tokio::test]
    async fn subscription_dispatch_needs_no_scheduler_quota_to_reach_provider_ownership() {
        let mut route = openai_candidate("chatgpt", "fixture", crate::codex_auth::CHATGPT_BASE_URL.into());
        route.api_style = ApiStyle::Chatgpt;
        route.legacy_inline_api_key = None;
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: format!("{}fixture", super::super::dispatch_subscription_policy::SESSION_PREFIX),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(route),
                super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120)),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap(),
            root_turn_id: None,
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        // No provider owner: the ordinary ownership gate must stop this test before auth or I/O.
        let error = transport.complete(&[], &[], &RoundOptions::default()).await.unwrap_err();
        assert!(error.to_string().contains("PROVIDER_DURABLE_IDENTITY_MISSING"), "{error}");
    }

    #[tokio::test]
    async fn subscription_dispatch_rejects_paid_route_before_network() {
        let (url, hits) = serve_responses(vec![("503 Service Unavailable", "application/json", "{}")]);
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        let plan = super::super::failover::RouteCandidatePlan::new(openai_candidate("deepseek", "fixture", url));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: format!("{}test", super::super::dispatch_subscription_policy::SESSION_PREFIX),
            route_state: ActiveRouteState::from_plan_with_health(plan,
                super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120))),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool,
            root_turn_id: None,
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        assert!(matches!(transport.complete(&[], &[], &RoundOptions::default()).await,
            Err(TransportError::Fatal(reason)) if reason.contains("invalid subscription route")));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn routed_transport_visits_each_candidate_until_the_third_succeeds() {
        const DOWN: (&str, &str, &str) = (
            "503 Service Unavailable",
            "application/json",
            r#"{"error":{"message":"Service Unavailable","code":"circuit_open"}}"#,
        );
        const OK: (&str, &str, &str) = (
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        let (a_url, a_hits) = serve_responses(vec![DOWN, DOWN, DOWN]);
        let (b_url, b_hits) = serve_responses(vec![DOWN, DOWN, DOWN]);
        let (c_url, c_hits) = serve_responses(vec![OK, OK]);
        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "route-a", "a", a_url,
        ));
        plan.push_fallback(openai_candidate("route-b", "b", b_url));
        plan.push_fallback(openai_candidate("route-c", "c", c_url));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "route-test".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: unused_provider_db(),
            root_turn_id: None,
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: false,
        };

        let response = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect("third route succeeds");

        assert_eq!(response.text, "ok");
        assert_eq!(
            response
                .effective_route
                .as_ref()
                .map(|route| route.endpoint_name.as_str()),
            Some("route-c")
        );
        let change = response.route_change.expect("route change metadata");
        assert_eq!(change.from_endpoint, "route-a");
        assert_eq!(change.to_endpoint, "route-c");
        assert!(change.notice.contains("已自动切换到"));
        assert!(change.notice.contains("任务继续执行"));
        let sticky_response = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect("subsequent round stays on the successful fallback");
        assert_eq!(
            sticky_response
                .effective_route
                .as_ref()
                .map(|route| route.endpoint_name.as_str()),
            Some("route-c")
        );
        assert!(sticky_response.route_change.is_none());
        assert_eq!(a_hits.load(Ordering::SeqCst), 3);
        assert_eq!(b_hits.load(Ordering::SeqCst), 3);
        assert_eq!(c_hits.load(Ordering::SeqCst), 2);
    }

    /// U33 / CF-PFB-R10. A reply that breaks off partway after emitting only
    /// plain text has touched nothing outside the conversation, so the same
    /// request is re-sendable: it must continue on the next configured endpoint
    /// instead of parking the objective for hours (production 2026-10-09,
    /// session ab2d7b0f — three TRANSPORT_UNREACHABLE retries, zero deepseek
    /// attempts, ~2 hours parked).
    #[tokio::test]
    async fn routed_transport_switches_after_a_text_only_partial_sse() {
        let (primary_url, primary_hits) = serve_truncated_chunked_sse();
        let (fallback_url, fallback_hits) = serve_responses(vec![(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"carried-by-fallback\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )]);
        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "partial-primary",
            "a",
            primary_url,
        ));
        plan.push_fallback(openai_candidate("fallback", "b", fallback_url));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "partial-test".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: unused_provider_db(),
            root_turn_id: None,
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: false,
        };
        let tools = vec![ToolDefinition {
            r#type: "function".into(),
            function: codefactory_agent_loop::types::FunctionDefinition {
                name: "noop".into(),
                description: "test".into(),
                parameters: serde_json::json!({"type":"object"}),
            },
        }];

        let response = transport
            .complete(&[], &tools, &RoundOptions::default())
            .await
            .expect("a text-only broken stream is re-sendable, not a reason to park");

        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            1,
            "the request must be re-sent on the next endpoint"
        );
        assert_eq!(
            transport.route_state.current().endpoint_name,
            "fallback",
            "the task continues on the fallback"
        );
        assert_eq!(response.text, "carried-by-fallback");
        let change = response
            .route_change
            .expect("the switch must be stated to the user");
        assert_eq!(change.from_endpoint, "partial-primary");
        assert_eq!(change.to_endpoint, "fallback");
    }

    /// U33 / CF-PFB-R11 (counter-example). Once a tool call has appeared on the
    /// wire, re-sending the identical request elsewhere could duplicate an
    /// action, so the cautious path is kept: no switch, visible retryable
    /// failure — exactly the behaviour R11 forbids weakening.
    #[tokio::test]
    async fn routed_transport_does_not_switch_after_a_partial_sse_that_started_a_tool_call() {
        let (primary_url, primary_hits) = serve_truncated_chunked_sse_with_tool_call();
        let (fallback_url, fallback_hits) = serve_responses(vec![(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"must-not-run\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )]);
        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "tool-primary",
            "a",
            primary_url,
        ));
        plan.push_fallback(openai_candidate("must-not-run", "b", fallback_url));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "partial-tool-test".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: unused_provider_db(),
            root_turn_id: None,
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: false,
        };
        let tools = vec![ToolDefinition {
            r#type: "function".into(),
            function: codefactory_agent_loop::types::FunctionDefinition {
                name: "noop".into(),
                description: "test".into(),
                parameters: serde_json::json!({"type":"object"}),
            },
        }];

        let error = transport
            .complete(&[], &tools, &RoundOptions::default())
            .await
            .expect_err("a broken stream that already carried a tool call is not replayable");

        assert!(matches!(error, TransportError::Retryable(_)));
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            0,
            "a tool call may already have started: the request must not be replayed"
        );
        assert_eq!(transport.route_state.current().endpoint_name, "tool-primary");
    }

    #[tokio::test]
    async fn durable_provider_overload_stops_after_three_receipted_posts() {
        const DOWN: (&str, &str, &str) = (
            "503 Service Unavailable",
            "application/json",
            r#"{"error":{"message":"Service Unavailable","code":"overloaded"}}"#,
        );
        let (pool, objective) = durable_foreground_fixture("overload").await;
        let (base_url, hits) = serve_responses(vec![DOWN, DOWN, DOWN]);
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: objective.session_id.clone().unwrap(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate(
                    "durable-overload-provider",
                    "durable-overload-model",
                    base_url,
                )),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };

        for attempt in 1..=3 {
            let error = transport
                .complete(&[], &[], &RoundOptions::default())
                .await
                .expect_err("overload must remain system-owned");
            assert!(error.to_string().contains("等待"), "M125: fixed/no-backup explains its wait: {error}");
            assert_eq!(transport.route_state.current().endpoint_name, "durable-overload-provider");
            if attempt == 3 {
                let unavailable = super::super::failover::ModelUnavailable::parse(&error.to_string())
                    .expect("M125: durable wait uses M123 non-failure signal");
                assert!(unavailable.resume_at_ms.unwrap() > chrono::Utc::now().timestamp_millis());
                assert!(unavailable.notice.contains("固定模型不会切换"));
                assert!(error.to_string().contains("PROVIDER_RECOVERY_WAITING"));
                assert!(
                    codefactory_agent_loop::context::is_provider_overloaded(&error.to_string()),
                    "the routed transport must preserve overload classification so the outer loop receipts its third terminal attempt"
                );
            }
        }
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM provider_route_attempts")
                .fetch_one(&pool)
                .await
                .unwrap(),
            3
        );
        assert!(matches!(
            ProviderRecoveryStore::new(pool.clone())
                .observe(&objective.id)
                .await
                .unwrap(),
            super::super::provider_recovery::ProviderRecoveryDisposition::DurableWaiting { .. }
        ));

        transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect_err("waiting episode cannot issue a fourth POST");
        assert_eq!(hits.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    /// U21 (2026-10-07). A process that died mid-stream used to leave the
    /// attempt `streaming` with no live owner, and every later resume died on
    /// "prior provider episode is not proven replay-safe" with that same
    /// signature. The stream is only text and no side effect had started, so the
    /// reconciled attempt is replay-safe and the resume issues the next request.
    async fn durable_partial_sse_restart_is_settled_replayable_and_resumes() {
        use crate::agent::objective::{
            CreateObjective, ObjectiveKind, ObjectiveStore, RecoveryDomain,
        };

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(5)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        crate::agent::objective::ensure_schema(&pool).await.unwrap();
        sqlx::query("CREATE TABLE sessions (id TEXT PRIMARY KEY, model_policy TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO sessions(id, model_policy) VALUES ('durable-partial-session', 'fixed')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let objective_store = ObjectiveStore::new(pool.clone());
        let objective = objective_store
            .create(CreateObjective {
                id: "durable-partial-objective".into(),
                kind: ObjectiveKind::Informational,
                session_id: Some("durable-partial-session".into()),
                root_turn_id: Some("durable-partial-root".into()),
                domain: RecoveryDomain::Chat,
                requested_acceptance: "answer".into(),
                created_surface: "test".into(),
            })
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        sqlx::query(
            "INSERT INTO objective_bindings
             (id, objective_id, domain, resource_kind, resource_id,
              resource_generation, identity_digest, resume_cursor, created_at, updated_at)
             VALUES ('durable-partial-binding', ?, 'chat', 'chat_root_turn', ?, 1,
                     'sha256:durable-partial-binding', ?, ?, ?)",
        )
        .bind(&objective.id)
        .bind(objective.root_turn_id.as_deref().unwrap())
        .bind(objective.root_turn_id.as_deref().unwrap())
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO chat_run_controls
             (run_instance_id, session_id, root_turn_id, objective_id,
              objective_revision, status, created_process_instance, created_at, updated_at)
             VALUES ('durable-partial-run', ?, ?, ?, 1, 'active', 'old-process', ?, ?)",
        )
        .bind(objective.session_id.as_deref().unwrap())
        .bind(objective.root_turn_id.as_deref().unwrap())
        .bind(&objective.id)
        .bind(now)
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();

        let (partial_url, partial_hits) = serve_truncated_chunked_sse();
        let route = openai_candidate("durable-provider", "durable-model", partial_url);
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "durable-partial-session".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(route),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: Some("durable-partial-root".into()),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        let tools = vec![ToolDefinition {
            r#type: "function".into(),
            function: codefactory_agent_loop::types::FunctionDefinition {
                name: "noop".into(),
                description: "test".into(),
                parameters: serde_json::json!({"type":"object"}),
            },
        }];
        transport
            .complete(&[], &tools, &RoundOptions::default())
            .await
            .expect_err("truncated durable stream must wait for observation");
        assert_eq!(partial_hits.load(Ordering::SeqCst), 1);
        let checkpoint: (String, String) =
            sqlx::query_as("SELECT state, content FROM provider_output_checkpoints LIMIT 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(checkpoint, ("partial".into(), "partial".into()));

        sqlx::query(
            "UPDATE chat_run_controls SET status='completed', settled_at=?, updated_at=?
             WHERE run_instance_id='durable-partial-run'",
        )
        .bind(now + 10)
        .bind(now + 10)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            super::super::objective_supervisor::reconcile_provider_recovery_on_startup(&pool)
                .await
                .unwrap(),
            1
        );
        let claim = objective_store
            .claim_due_remediations("durable-partial-owner", 1, 60_000)
            .await
            .unwrap()
            .pop()
            .unwrap();
        let mutation_permit = codefactory_agent_loop::tool::MutationPermit {
            objective_id: claim.objective.id.clone(),
            remediation_id: claim.remediation_id,
            owner: "durable-partial-owner".into(),
            claim_epoch: claim.claim_epoch,
            binding_id: claim.binding_id,
            resource_generation: claim.resource_generation,
        };
        let (resume_url, resume_hits) = serve_responses(vec![(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"duplicate\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )]);
        let resumed = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "durable-partial-session".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate(
                    "durable-provider",
                    "durable-model",
                    resume_url,
                )),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool,
            root_turn_id: Some("durable-partial-root".into()),
            mutation_permit: Some(mutation_permit),
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        resumed
            .complete(&[], &tools, &RoundOptions::default())
            .await
            .expect("an interrupted stream with no side effect must be replayable");
        assert_eq!(
            resume_hits.load(Ordering::SeqCst),
            1,
            "the resumed attempt must actually issue the new request"
        );
    }

    #[tokio::test]
    async fn a_committed_round_lets_a_later_empty_round_use_its_fallback() {
        // Refined deliberately. The rule this replaces was "a turn that ever
        // emitted output may not move endpoints", which read every later round
        // as a replay of the root turn. Round one's answer is durably committed
        // and already part of the history the next round is built from, so a
        // later round that emitted nothing of its own is a continuation, not a
        // replay — and refusing to move cost a real user twelve minutes on a
        // dead endpoint with a configured fallback sitting unused.
        //
        // What still must not move is an *uncommitted* round: partial SSE and a
        // prior unsettled tool side effect keep their own tests, both unchanged.
        const DOWN: (&str, &str, &str) = (
            "503 Service Unavailable",
            "application/json",
            r#"{"error":{"message":"Service Unavailable","code":"circuit_open"}}"#,
        );
        const OK: (&str, &str, &str) = (
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"round-one\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        );
        let (primary_url, primary_hits) = serve_responses(vec![OK, DOWN, DOWN, DOWN]);
        let (fallback_url, fallback_hits) = serve_responses(vec![(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"unsafe-replay\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )]);
        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "turn-primary",
            "a",
            primary_url,
        ));
        plan.push_fallback(openai_candidate(
            "turn-fallback",
            "b",
            fallback_url,
        ));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "turn-latch-test".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: unused_provider_db(),
            root_turn_id: None,
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: false,
        };

        transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect("first round emits visible output");
        transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect("a committed round must not strip the later round of its fallback");

        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            4,
            "the primary answers round one, then exhausts its own retries on round two",
        );
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            1,
            "the configured fallback must actually carry the later round",
        );
        assert_eq!(
            transport.route_state.current().endpoint_name,
            "turn-fallback"
        );
    }

    #[tokio::test]
    async fn routed_transport_does_not_switch_after_a_prior_tool_side_effect_without_visible_text()
    {
        const DOWN: (&str, &str, &str) = (
            "503 Service Unavailable",
            "application/json",
            r#"{"error":{"message":"Service Unavailable","code":"circuit_open"}}"#,
        );
        let (primary_url, primary_hits) = serve_responses(vec![DOWN, DOWN, DOWN]);
        let (fallback_url, fallback_hits) = serve_responses(vec![(
            "200 OK",
            "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"unsafe-replay\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )]);
        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "turn-primary",
            "a",
            primary_url,
        ));
        plan.push_fallback(openai_candidate("must-not-replay", "b", fallback_url));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "turn-side-effect-latch-test".into(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(true)),
            db: unused_provider_db(),
            root_turn_id: None,
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: false,
        };

        let error = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect_err("unknown prior side effect must block provider replay");

        assert!(matches!(error, TransportError::Retryable(_)));
        assert_eq!(primary_hits.load(Ordering::SeqCst), 3);
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);
    }

    // ── U30 (2026-10-09): prefer mode falls back to the next model when the
    // preferred one is unavailable ─────────────────────────────────────────
    //
    // Production session dd3779b3 (policy `prefer`): chatgpt.com answered
    // `error sending request for url (https://chatgpt.com/backend-api/codex/responses)`
    // six times, `model_route_attempts` held six chatgpt rows and zero deepseek
    // or openrouter rows, and the near-finished work died as
    // `technical_recovery_exhausted`. A POST that was admitted but never reached
    // a verdict was recorded as an `unknown` attempt, which settled the whole
    // objective into `DurableWaiting` — and `begin_attempt` fences an episode
    // whose previous attempt is `unknown`, so every later generation could only
    // ever retry the SAME endpoint.

    /// A loopback fixture that always refuses requests at the HTTP layer.
    /// It owns its ephemeral port for the lifetime of the fixture, preventing a
    /// parallel test server from accidentally serving this endpoint's traffic.
    fn unreachable_base_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind dead endpoint");
        let base_url = format!("http://{}", listener.local_addr().expect("dead addr"));
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                // Consume the POST before replying. Closing with unread bytes
                // can reset TCP, making this fixture a transport failure rather
                // than the explicit 502 the routing tests require.
                let mut request = Vec::new();
                let mut chunk = [0_u8; 4096];
                let mut expected_len = None;
                loop {
                    let read = stream.read(&mut chunk).expect("read dead endpoint request");
                    assert_ne!(read, 0, "request must be complete before the 502");
                    request.extend_from_slice(&chunk[..read]);
                    if expected_len.is_none() {
                        if let Some(headers_end) = request
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                        {
                            let headers = String::from_utf8_lossy(&request[..headers_end]);
                            let content_length = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())
                                        .flatten()
                                })
                                .unwrap_or(0);
                            expected_len = Some(headers_end + 4 + content_length);
                        }
                    }
                    if expected_len.is_some_and(|length| request.len() >= length) {
                        break;
                    }
                }
                let response = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                stream.write_all(response).expect("write dead endpoint 502");
            }
        });
        base_url
    }

    #[test]
    fn unread_request_transport_errors_can_hit_overload_budget_via_url_ports() {
        // Adjacent ephemeral ports can all contain the same overload token.
        // This is why the fixture must deliver HTTP 502 instead of resetting
        // the POST and letting its URL become part of the failure message.
        for port in [54290, 54291, 54292] {
            let reason = format!(
                "HTTP error: error sending request for url (http://127.0.0.1:{port}/chat/completions)"
            );
            assert!(codefactory_agent_loop::context::is_provider_overloaded(&reason));
        }
        assert!(matches!(
            super::super::provider_recovery::overload_budget_decision(3, 0),
            OverloadBudgetDecision::DurableWaiting { .. }
        ));
        assert!(!codefactory_agent_loop::context::is_provider_overloaded(
            "HTTP 502 Bad Gateway: "
        ));
    }

    #[tokio::test]
    async fn unavailable_fixture_returns_http_502_after_consuming_request() {
        // A response is only explicit once the request has been consumed. Closing
        // with unread POST bytes can reset TCP instead (especially on Windows).
        let response = test_client()
            .post(unreachable_base_url())
            .body(vec![b'x'; 1024 * 1024])
            .send()
            .await
            .expect("fixture must return an explicit HTTP response, not reset TCP");
        assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
    }

    /// A genuinely closed loopback port, kept separate for tests that need
    /// connection-refused semantics rather than an HTTP fixture response.
    fn closed_loopback_port() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind closed endpoint");
        let base_url = format!("http://{}", listener.local_addr().expect("closed addr"));
        drop(listener);
        base_url
    }

    /// Like `serve_responses`, but also captures the raw request text so a test
    /// can prove WHICH conversation the fallback endpoint actually received.
    fn serve_captured_responses(
        responses: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind capturing fixture");
        let base_url = format!("http://{}", listener.local_addr().expect("fixture addr"));
        let hits = Arc::new(AtomicUsize::new(0));
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let fixture_hits = hits.clone();
        let fixture_captured = captured.clone();
        std::thread::spawn(move || {
            for (status, content_type, body) in responses {
                let (mut stream, _) = listener.accept().expect("accept fixture request");
                fixture_hits.fetch_add(1, Ordering::SeqCst);
                let mut request = vec![0_u8; 64 * 1024];
                // Headers and body can arrive in separate TCP reads.
                stream.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
                let mut read = 0;
                while read < request.len() {
                    let n = stream.read(&mut request[read..]).unwrap_or(0);
                    if n == 0 { break; }
                    read += n;
                    if let Some(end) = request[..read].windows(4).position(|b| b == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let len = headers.lines().filter_map(|l| l.split_once(':'))
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok()).unwrap_or(0);
                        if read >= end + 4 + len { break; }
                    }
                }
                fixture_captured
                    .lock()
                    .expect("capture mutex")
                    .push(String::from_utf8_lossy(&request[..read]).into_owned());
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .expect("write fixture response");
            }
        });
        (base_url, hits, captured)
    }

    const OPENAI_OK: (&str, &str, &str) = (
        "200 OK",
        "text/event-stream",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    );

    /// U30 / CF-PFB-R1 + R5. A preferred endpoint that cannot be reached must
    /// not park the whole objective in a wait that only the preferred endpoint
    /// can ever leave: the same task continues on the next configured endpoint.
    #[tokio::test]
    async fn prefer_mode_continues_on_the_fallback_when_the_preferred_endpoint_is_unreachable() {
        let (pool, objective) = durable_foreground_fixture("prefer-fallback").await;
        let session_id = objective.session_id.clone().expect("fixture session");
        // The user's real configuration for this session: prefer.
        sqlx::query("UPDATE sessions SET model_policy='prefer' WHERE id=?")
            .bind(&session_id)
            .execute(&pool)
            .await
            .unwrap();
        let (fallback_url, fallback_hits) = serve_responses(vec![OPENAI_OK, OPENAI_OK]);

        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "chatgpt",
            "gpt-6-luna",
            unreachable_base_url(),
        ));
        plan.push_fallback(openai_candidate(
            "deepseek",
            "deepseek-v4-pro",
            fallback_url,
        ));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session_id.clone(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };

        let response = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect("prefer mode must continue on the next available endpoint");

        assert!(
            fallback_hits.load(Ordering::SeqCst) >= 1,
            "the fallback endpoint must actually serve the turn"
        );
        let change = response
            .route_change
            .expect("the switch must be recorded for the user");
        assert_eq!(change.from_endpoint, "chatgpt");
        assert_eq!(change.to_endpoint, "deepseek");
        assert!(
            change.notice.contains("已自动切换到") && change.notice.contains("任务继续执行"),
            "the switch must be stated in plain words: {}",
            change.notice
        );

        // Observation Harness: the durable ledger traces BOTH endpoints, and
        // only the endpoint that really answered is recorded as succeeded.
        let ledger: Vec<(String, String)> = sqlx::query_as(
            "SELECT endpoint, status FROM provider_route_attempts ORDER BY attempt_order",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            ledger,
            vec![
                ("chatgpt".to_string(), "failed_replayable".to_string()),
                ("deepseek".to_string(), "response_committed".to_string()),
            ],
            "both endpoints must be traced, the unreachable one closed replay-safe"
        );
        assert!(
            matches!(
                ProviderRecoveryStore::new(pool.clone())
                    .observe(&objective.id)
                    .await
                    .unwrap(),
                super::super::provider_recovery::ProviderRecoveryDisposition::NoEpisode
                    | super::super::provider_recovery::ProviderRecoveryDisposition::ReadyToAttempt { .. }
                    | super::super::provider_recovery::ProviderRecoveryDisposition::RetrySafe { .. }
                    | super::super::provider_recovery::ProviderRecoveryDisposition::ResponseCheckpoint { .. }
            ),
            "a served turn must not leave the objective durably waiting"
        );

        // R5: usage attribution follows the endpoint that actually answered.
        let attempts = transport.route_state.attempt_snapshots(true);
        assert_eq!(attempts.last().map(|a| a.endpoint.as_str()), Some("deepseek"));
    }

    /// U30 / CF-PFB-R1. The production interception: an endpoint that answers
    /// "overloaded" burns the strict three-attempt budget and then parks the
    /// whole OBJECTIVE in a wait whose episode identity is the candidate
    /// snapshot — so only the same endpoint could ever leave it. With a usable
    /// fallback configured the task must continue there instead.
    #[tokio::test]
    async fn m329_routed_model_wait_is_visible_without_transcript_message() {
        let db = crate::storage::db::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode) VALUES ('m329','fixture','/synthetic','fixture',1,1,'thin');
            INSERT INTO messages(id,session_id,role,content,created_at) VALUES ('root','m329','user','继续',1);")
            .execute(&db).await.unwrap();
        let (url, hits) = serve_responses(vec![("402 Payment Required", "application/json", r#"{"error":{"message":"Insufficient Balance"}}"#)]);
        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate("deepseek", "fixture", url));
        let mut missing = openai_candidate("openrouter", "fixture", "http://127.0.0.1:1".into());
        missing.legacy_inline_api_key = None;
        plan.push_fallback(missing);
        let route_state = ActiveRouteState::from_plan_with_health(plan, super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120)));
        route_state.attach_usage_settings(Arc::new(tokio::sync::RwLock::new(Default::default())));
        let transport = RoutedDesktopModelTransport {
            http: test_client(), events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: "m329".into(), route_state, cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: db.clone(), root_turn_id: Some("root".into()), mutation_permit: None,
            context_authorization: None, anonymous: false, durable_provider_required: false,
        };
        let Err(error) = transport.complete(&[], &[], &RoundOptions::default()).await else { panic!("expected route rejection") };
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        super::super::thin_state::settle_error(&db, "m329", "root", error.message()).await.unwrap();
        let view = serde_json::to_value(super::super::turn_view::read(&db, "m329").await.unwrap()).unwrap();
        assert_eq!(view["status"], "waiting");
        assert_eq!(view["kind"], "model");
        assert_eq!(view["actor"], "user");
        assert!(view["until"].is_null());
        let reason = view["on"].as_str().unwrap();
        assert!(reason.contains("DeepSeek 余额不足") && reason.contains("OpenRouter 缺少可用凭据"), "{reason}");
        assert!(!reason.contains("402") && !reason.contains("CREDENTIAL_UNAVAILABLE"));
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM messages WHERE session_id='m329'").fetch_one(&db).await.unwrap(), 1);
    }

    pub(crate) enum WakeReply { Tool, Text, Truncated, Exhausted, MissingAuth, Obsolete, ObsoleteTool, CancelRetry }

    pub(crate) async fn wake_round(
        pool: &SqlitePool, session: &str, root: &str, kind: WakeReply,
    ) -> std::result::Result<usize, TransportError> {
        let text = !matches!(kind, WakeReply::Tool | WakeReply::ObsoleteTool);
        let body = if text {
            r#"data: {"id":"wake","choices":[{"index":0,"delta":{"content":"after wake"},"finish_reason":null}]}

data: {"id":"wake","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#
        } else {
            r#"data: {"id":"wake","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"edit","type":"function","function":{"name":"edit_file","arguments":"{\"path\":\"fresh.txt\",\"old_string\":\"base\",\"new_string\":\"base+ok\"}"}}]},"finish_reason":null}]}

data: {"id":"wake","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#
        };
        #[derive(Default)]
        struct WakeEvents {
            events: super::super::events::CollectingEventSink,
            cancel: Arc<AtomicBool>,
            cancel_retry: bool,
        }
        impl EventSink for WakeEvents {
            fn emit(&self, event: StreamEvent) {
                if self.cancel_retry && matches!(event, StreamEvent::TransportRetry { .. }) {
                    self.cancel.store(true, Ordering::SeqCst);
                }
                self.events.emit(event);
            }

            fn usage_recorded(&self, session_id: &str) {
                self.events.usage_recorded(session_id);
            }
        }
        let sink = Arc::new(WakeEvents {
            cancel_retry: matches!(kind, WakeReply::CancelRetry),
            ..Default::default()
        });
        let success = ("200 OK", "text/event-stream", body);
        let truncated = (
            "200 OK", "text/event-stream",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"discard\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
        );
        let responses = match kind {
            WakeReply::Truncated => vec![truncated, success],
            WakeReply::Exhausted => vec![truncated; 3],
            WakeReply::MissingAuth | WakeReply::Obsolete | WakeReply::ObsoleteTool => vec![],
            WakeReply::CancelRetry => vec![truncated],
            _ => vec![success],
        };
        let expected = responses.len();
        let (url, hits) = serve_responses(responses);
        let mut route = openai_candidate("synthetic", "model", url);
        if matches!(kind, WakeReply::MissingAuth) {
            route.legacy_inline_api_key = None;
            route.credential_ref = None;
        }
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: sink.clone(),
            session_id: session.to_owned(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(route),
                super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120))),
            cancel: Some(sink.cancel.clone()),
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(), root_turn_id: Some(root.to_owned()),
            mutation_permit: None, context_authorization: None,
            anonymous: false, durable_provider_required: false,
        };
        let tools = [ToolDefinition {
            r#type: "function".into(),
            function: FunctionDefinition {
                name: "edit_file".into(),
                description: "edit an existing file".into(),
                parameters: json!({"type":"object"}),
            },
        }];
        let reply = transport.complete(&[], &tools, &RoundOptions::default()).await;
        assert_eq!(hits.load(Ordering::SeqCst), expected);
        let visible: String = sink.events.events().into_iter().filter_map(|event| match event {
            StreamEvent::TextDelta { content } => Some(content),
            _ => None,
        }).collect();
        if reply.is_err() {
            assert!(visible.is_empty(), "rejected wake leaked text: {visible}");
        }
        reply.map(|r| {
            if text {
                assert_eq!(r.text, "after wake");
                assert_eq!(visible, r.text);
                assert!(r.tool_calls.is_empty());
                return 0;
            }
            assert_eq!(r.tool_calls.len(), 1, "{r:?}");
            assert_eq!(r.tool_calls[0].function.name, "edit_file");
            r.tool_calls.len()
        })
    }

    #[tokio::test]
    async fn m252_successful_model_call_clears_stale_wait() {
        let (pool, objective) = durable_foreground_fixture("m252-success").await;
        let session = objective.session_id.clone().unwrap();
        super::super::usage_windows::model_wait::record(&pool, &session, "过期用量上限", Some(i64::MAX)).await.unwrap();
        let (url, hits) = serve_responses(vec![OPENAI_OK]);
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session.clone(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate("synthetic", "model", url)),
                super::super::failover::EndpointHealthRegistry::new(std::time::Duration::from_secs(120))),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(), root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None, context_authorization: None,
            anonymous: false, durable_provider_required: true,
        };
        transport.complete(&[], &[], &RoundOptions::default()).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(super::super::usage_windows::model_wait::load(&pool, &session).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn prefer_mode_switches_instead_of_burning_the_overload_budget() {
        const OVERLOADED: (&str, &str, &str) = (
            "503 Service Unavailable",
            "application/json",
            r#"{"error":{"message":"Service Unavailable","code":"overloaded"}}"#,
        );
        let (pool, objective) = durable_foreground_fixture("prefer-overload").await;
        let session_id = objective.session_id.clone().expect("fixture session");
        sqlx::query("UPDATE sessions SET model_policy='prefer' WHERE id=?")
            .bind(&session_id)
            .execute(&pool)
            .await
            .unwrap();
        let (primary_url, primary_hits) = serve_responses(vec![OVERLOADED, OVERLOADED, OVERLOADED]);
        let (fallback_url, fallback_hits) = serve_responses(vec![OPENAI_OK, OPENAI_OK]);

        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "chatgpt",
            "gpt-6-luna",
            primary_url,
        ));
        plan.push_fallback(openai_candidate(
            "deepseek",
            "deepseek-v4-pro",
            fallback_url,
        ));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session_id.clone(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };

        let first = transport.complete(&[], &[], &RoundOptions::default()).await;
        assert!(first.is_err(), "M125: first overload retains the preferred route");
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);
        let response = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect("an overloaded preferred endpoint must not park a fallback-enabled task");

        assert_eq!(primary_hits.load(Ordering::SeqCst), 2, "M125: third POST uses fallback");
        assert_eq!(
            fallback_hits.load(Ordering::SeqCst),
            1,
            "the overloaded preferred endpoint must hand the turn to deepseek"
        );
        assert_eq!(
            response
                .route_change
                .expect("the switch is user-visible")
                .to_endpoint,
            "deepseek"
        );
        let waiting_episodes: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM provider_route_episodes WHERE status='waiting'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            waiting_episodes, 0,
            "a switched-over turn must not leave a durably waiting objective"
        );
    }

    /// U33 / M51 (2026-10-10). The subscription quota ran out mid-turn
    /// (`usage_limit_reached`, a 300-minute reset window). Treated as a
    /// transient overload, this burned the strict three-attempt budget and
    /// parked the objective for hours with zero fallback attempts. With a usable
    /// fallback it must simply continue there — and it must NOT be recorded as
    /// transient overload, so the reset window is never charged that budget.
    #[tokio::test]
    async fn prefer_mode_switches_instead_of_waiting_out_a_used_up_quota() {
        const QUOTA_EXHAUSTED: (&str, &str, &str) = (
            "429 Too Many Requests",
            "application/json",
            r#"{"error":{"message":"You've hit your usage limit. usage_limit_reached","type":"usage_limit_reached","code":"usage_limit_reached"}}"#,
        );
        let (pool, objective) = durable_foreground_fixture("prefer-quota").await;
        let session_id = objective.session_id.clone().expect("fixture session");
        sqlx::query("UPDATE sessions SET model_policy='prefer' WHERE id=?")
            .bind(&session_id)
            .execute(&pool)
            .await
            .unwrap();
        let (primary_url, primary_hits) =
            serve_responses(vec![QUOTA_EXHAUSTED, QUOTA_EXHAUSTED, QUOTA_EXHAUSTED]);
        let (fallback_url, fallback_hits) = serve_responses(vec![OPENAI_OK, OPENAI_OK]);

        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "chatgpt",
            "gpt-6.1-sol",
            primary_url,
        ));
        plan.push_fallback(openai_candidate(
            "deepseek",
            "deepseek-v4-pro",
            fallback_url,
        ));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session_id.clone(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };

        let response = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect("an exhausted quota must not park a fallback-enabled task");

        assert!(primary_hits.load(Ordering::SeqCst) >= 1);
        assert!(
            fallback_hits.load(Ordering::SeqCst) >= 1,
            "the quota-exhausted preferred endpoint must hand the turn to deepseek"
        );
        assert_eq!(
            response
                .route_change
                .expect("the switch is user-visible")
                .to_endpoint,
            "deepseek"
        );
        let (failure_class, failure_code): (String, String) = sqlx::query_as(
            "SELECT failure_class, failure_code FROM provider_route_attempts
             WHERE status='failed_replayable' ORDER BY attempt_order LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(
            (failure_class.as_str(), failure_code.as_str()),
            ("provider_quota_exhausted", "provider_quota_exhausted"),
            "a long, known reset window must not be charged the transient overload budget"
        );
        let waiting_episodes: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM provider_route_episodes WHERE status='waiting'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            waiting_episodes, 0,
            "a switched-over turn must not leave a durably waiting objective"
        );
    }

    /// U30 / CF-PFB-R2. Waiting is still correct — but only once every
    /// configured endpoint has been tried and none of them can serve the turn.
    #[tokio::test]
    async fn prefer_mode_waits_only_after_every_endpoint_is_unavailable() {
        let (pool, objective) = durable_foreground_fixture("prefer-all-down").await;
        let session_id = objective.session_id.clone().expect("fixture session");
        sqlx::query("UPDATE sessions SET model_policy='prefer' WHERE id=?")
            .bind(&session_id)
            .execute(&pool)
            .await
            .unwrap();

        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "chatgpt",
            "gpt-6-luna",
            unreachable_base_url(),
        ));
        plan.push_fallback(openai_candidate(
            "deepseek",
            "deepseek-v4-pro",
            unreachable_base_url(),
        ));
        plan.push_fallback(openai_candidate(
            "openrouter",
            "gpt-6-luna",
            unreachable_base_url(),
        ));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session_id.clone(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };

        let error = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect_err("with every endpoint down the objective waits, it does not fail");

        assert!(
            matches!(error, TransportError::Retryable(_)),
            "an unavailable fleet is a wait, not a terminal failure: {error}"
        );
        // CF-PFB-R2 asks for a plain-language state that names the models that
        // were tried and says the system will keep re-observing — not an internal
        // sentinel and not "recovery exhausted".
        let message = error.to_string();
        assert!(
            message.contains("重新观测可用路由"),
            "the user must be told the system keeps watching for recovery: {message}"
        );
        for tried_model in ["ChatGPT", "DeepSeek", "OpenRouter"] {
            assert!(
                message.contains(tried_model),
                "the state must say which models were tried ({tried_model}): {message}"
            );
        }
        let tried: Vec<String> =
            sqlx::query_scalar("SELECT endpoint FROM provider_route_attempts ORDER BY attempt_order")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(tried, vec!["chatgpt", "deepseek", "openrouter"]);
        let failures: Vec<(String, String)> = sqlx::query_as(
            "SELECT status, failure_class FROM provider_route_attempts ORDER BY attempt_order",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            failures,
            vec![("failed_replayable".into(), "provider_rejected".into()); 3],
            "each fixture must deliver an explicit 502, not an incidental transport/overload error"
        );
        for handoff in ["回复继续", "点击重试", "technical_recovery_exhausted"] {
            assert!(
                !error.to_string().contains(handoff),
                "technical recovery stays system-owned: {error}"
            );
        }
    }

    /// U30 / CF-PFB-R1 + R4. The switch happens mid-conversation, after a tool
    /// call, and the fallback endpoint receives that same conversation.
    #[tokio::test]
    async fn prefer_mode_carries_an_in_progress_tool_conversation_across_the_switch() {
        let (pool, objective) = durable_foreground_fixture("prefer-midturn").await;
        let session_id = objective.session_id.clone().expect("fixture session");
        sqlx::query("UPDATE sessions SET model_policy='prefer' WHERE id=?")
            .bind(&session_id)
            .execute(&pool)
            .await
            .unwrap();
        let (fallback_url, fallback_hits, captured) = serve_captured_responses(vec![OPENAI_OK]);

        let mut plan = super::super::failover::RouteCandidatePlan::new(openai_candidate(
            "chatgpt",
            "gpt-6-luna",
            unreachable_base_url(),
        ));
        plan.push_fallback(openai_candidate(
            "deepseek",
            "deepseek-v4-pro",
            fallback_url,
        ));
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session_id.clone(),
            route_state: ActiveRouteState::from_plan_with_health(
                plan,
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };
        let mut assistant_with_tool_call = cm("assistant", "让我先读这个文件。");
        assistant_with_tool_call.tool_calls = Some(vec![call("call-1", "read_file", "{\"path\":\"a.rs\"}")]);
        assistant_with_tool_call.reasoning_content = Some("内部推理：需要先读文件".into());
        let history = vec![
            cm("user", "修一下 a.rs"),
            assistant_with_tool_call,
            tool_cm("call-1", "TOOL_RESULT_U30_SENTINEL"),
        ];

        transport
            .complete(&history, &[], &RoundOptions::default())
            .await
            .expect("the in-progress turn continues on the fallback");

        assert!(fallback_hits.load(Ordering::SeqCst) >= 1);
        let bodies = captured.lock().expect("capture mutex").clone();
        let request = bodies.last().expect("the fallback received the request");
        for carried in [
            "TOOL_RESULT_U30_SENTINEL",
            "修一下 a.rs",
            "read_file",
        ] {
            assert!(
                request.contains(carried),
                "the fallback must receive the conversation already in progress ({carried} missing): {request}"
            );
        }
    }

    /// U30 / CF-PFB-R6. Fixed mode is a pin, not a preference: a single-candidate
    /// plan keeps waiting on exactly the model the user chose.
    #[tokio::test]
    async fn fixed_mode_never_switches_endpoints_when_the_pinned_one_is_unreachable() {
        let (pool, objective) = durable_foreground_fixture("fixed-pin").await;
        let session_id = objective.session_id.clone().expect("fixture session");
        sqlx::query("UPDATE sessions SET model_policy='fixed' WHERE id=?")
            .bind(&session_id)
            .execute(&pool)
            .await
            .unwrap();
        let transport = RoutedDesktopModelTransport {
            http: test_client(),
            events: Arc::new(super::super::events::CollectingEventSink::new()),
            session_id: session_id.clone(),
            route_state: ActiveRouteState::from_plan_with_health(
                super::super::failover::RouteCandidatePlan::new(openai_candidate(
                    "deepseek",
                    "deepseek-v4-pro",
                    unreachable_base_url(),
                )),
                super::super::failover::EndpointHealthRegistry::new(
                    std::time::Duration::from_secs(120),
                ),
            ),
            cancel: None,
            turn_uncommitted_output: Arc::new(AtomicBool::new(false)),
            turn_uncommitted_side_effect: Arc::new(AtomicBool::new(false)),
            db: pool.clone(),
            root_turn_id: objective.root_turn_id.clone(),
            mutation_permit: None,
            context_authorization: None,
            anonymous: false,
            durable_provider_required: true,
        };

        let error = transport
            .complete(&[], &[], &RoundOptions::default())
            .await
            .expect_err("a pinned model must not be swapped out silently");

        assert!(matches!(error, TransportError::Retryable(_)));
        assert_eq!(
            transport.route_state.current().endpoint_name,
            "deepseek",
            "fixed mode must stay on the user's chosen model"
        );
        assert!(
            !transport.route_state.has_available_fallback(),
            "a pinned plan offers no fallback candidate"
        );
    }
}
