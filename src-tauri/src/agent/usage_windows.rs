// SPDX-License-Identifier: Apache-2.0
//! CF-WINDOW: data-driven, per-endpoint/model request admission.
use chrono::{Datelike, TimeZone, Timelike, Utc};
use std::sync::{Mutex, OnceLock};
static SESSION_OVERRIDES: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
fn overrides() -> &'static Mutex<std::collections::HashSet<String>> {
    SESSION_OVERRIDES.get_or_init(Default::default)
}
pub fn session_ignores_windows(session: &str) -> bool {
    overrides().lock().expect("usage override lock").contains(session)
}

/// CF-WINDOW-R6（M86 返修）：豁免不再只活在内存里。用户按下「本会话忽略时段
/// 限制」后写进 Settings，随应用重启一起回来——「一重启豁免就没了、会话被
/// 悄悄拦下」正是这条要修的问题。返回是否真的改了配置。
pub fn persist_session_override(
    settings: &mut crate::config::settings::Settings,
    session: &str,
    ignore: bool,
) -> bool {
    if ignore {
        if settings.session_usage_window_overrides.iter().any(|existing| existing == session) {
            return false;
        }
        settings.session_usage_window_overrides.push(session.to_string());
        true
    } else {
        let before = settings.session_usage_window_overrides.len();
        settings.session_usage_window_overrides.retain(|existing| existing != session);
        settings.session_usage_window_overrides.len() != before
    }
}

/// 进程启动时把持久化的会话豁免读回内存缓存——这就是"重启后仍然有效"的
/// 那一步。
pub fn apply_persisted_overrides(sessions: &[String]) {
    let mut cache = overrides().lock().expect("usage override lock");
    for session in sessions {
        cache.insert(session.clone());
    }
}

/// 启动路径调用：从磁盘上的设置读回豁免。
pub fn hydrate_session_overrides() {
    apply_persisted_overrides(&crate::config::settings::load().session_usage_window_overrides);
}

#[doc(hidden)]
pub fn clear_session_overrides_for_test() {
    overrides().lock().expect("usage override lock").clear();
}

#[tauri::command]
pub async fn set_session_usage_window_override(session_id: String, ignore: bool, state: tauri::State<'_, crate::AppState>) -> Result<(), String> {
    if session_id.trim().is_empty() { return Err("session_id must be nonempty".into()); }
    let mut current = state.settings.write().await;
    let mut candidate = current.clone();
    if persist_session_override(&mut candidate, &session_id, ignore) {
        crate::config::settings::save(&candidate).map_err(|error| error.to_string())?;
        *current = candidate;
    }
    cache_session_override(session_id, ignore)
}

pub(crate) fn cache_session_override(session_id: String, ignore: bool) -> Result<(), String> {
    let mut cache = overrides().lock().map_err(|e| e.to_string())?;
    if ignore { cache.insert(session_id); } else { cache.remove(&session_id); }
    Ok(())
}

/// CF-WINDOW-R6：让界面能显示"本会话已忽略时段限制"，并提供撤销入口。
#[tauri::command]
pub fn get_session_usage_window_overrides() -> Vec<String> {
    let mut sessions = overrides().lock().expect("usage override lock").iter().cloned().collect::<Vec<_>>();
    sessions.sort();
    sessions
}
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Calendar {
    #[serde(default)] pub years: Vec<i32>,
    #[serde(default)] pub holidays: Vec<String>,
    #[serde(default)] pub workdays: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Period { pub start: String, pub end: String }
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct UsageWindow {
    pub mode: String,
    #[serde(default)] pub timezone: Option<String>,
    #[serde(default)] pub weekdays: Vec<u32>,
    #[serde(default)] pub periods: Vec<Period>,
    #[serde(default)] pub exclude_holidays: bool,
    #[serde(default)] pub invert: bool,
    #[serde(default)] pub calendar: Calendar,
}
#[derive(Clone, Debug, Serialize)]
pub struct WindowStatus { pub available: bool, pub next_transition_ms: Option<i64> }
pub fn model_key(endpoint: &str, model: &str) -> String {
    serde_json::to_string(&(endpoint, model)).expect("string tuple")
}

pub fn effective_rule<'a>(settings: &'a crate::config::settings::Settings, endpoint: &str, model: &str) -> Option<&'a UsageWindow> {
    settings.model_usage_windows.get(&model_key(endpoint, model)).or_else(|| settings.endpoint_usage_windows.get(endpoint))
}

/// Only identical legacy rules are promoted; mixed groups retain their exact rules.
pub fn migrate_endpoint_defaults(settings: &mut crate::config::settings::Settings) -> bool {
    let mut groups: std::collections::HashMap<String, Vec<(String, UsageWindow)>> = Default::default();
    for (key, rule) in &settings.model_usage_windows {
        if let Ok((endpoint, _)) = serde_json::from_str::<(String, String)>(key) {
            groups.entry(endpoint).or_default().push((key.clone(), rule.clone()));
        }
    }
    let mut changed = false;
    for (endpoint, rules) in groups {
        if settings.endpoint_usage_windows.contains_key(&endpoint) || !rules.iter().all(|(_, rule)| rule == &rules[0].1) { continue; }
        if let Some(config) = settings.endpoints.get(&endpoint) {
            for model in config.custom_models.iter().map(|m| m.id.as_str()).chain(config.active_model.as_deref()) {
                let key = model_key(&endpoint, model);
                if !settings.model_usage_windows.contains_key(&key) {
                    settings.model_usage_windows.insert(key, serde_json::from_value(serde_json::json!({"mode":"anytime"})).unwrap());
                }
            }
        }
        settings.endpoint_usage_windows.insert(endpoint, rules[0].1.clone());
        for (key, _) in rules { settings.model_usage_windows.remove(&key); }
        changed = true;
    }
    changed
}

/// 未固定时的哨兵值：沿用系统时钟。
const WALL_CLOCK: i64 = i64::MIN;
#[cfg(not(test))]
static CLOCK_OVERRIDE_MS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(WALL_CLOCK);

// M249/R1: a test pin must not expire another test's quota readings. Libtest
// and the quota consumers' current-thread Tokio runtimes retain this scope.
#[cfg(test)]
std::thread_local! {
    static TEST_CLOCK_OVERRIDE_MS: std::cell::Cell<i64> =
        const { std::cell::Cell::new(WALL_CLOCK) };
}

/// 时段判定读的唯一时钟。CF-WINDOW-R4/R5 的验收要把"跨过边界"做成
/// 可注入的积分测试（不真的等到 18:00），所以时钟在这里留一个接缝；
/// 生产路径不设置它，读到的就是真实时间。
pub fn now_ms() -> i64 {
    #[cfg(not(test))]
    let pinned = CLOCK_OVERRIDE_MS.load(std::sync::atomic::Ordering::SeqCst);
    #[cfg(test)]
    let pinned = TEST_CLOCK_OVERRIDE_MS.with(std::cell::Cell::get);
    match pinned {
        WALL_CLOCK => chrono::Utc::now().timestamp_millis(),
        pinned => pinned,
    }
}

/// 测试接缝：`None` 恢复真实时钟。
#[doc(hidden)]
pub fn set_clock_override_ms(pinned: Option<i64>) {
    #[cfg(not(test))]
    CLOCK_OVERRIDE_MS.store(pinned.unwrap_or(WALL_CLOCK), std::sync::atomic::Ordering::SeqCst);
    #[cfg(test)]
    TEST_CLOCK_OVERRIDE_MS.with(|clock| clock.set(pinned.unwrap_or(WALL_CLOCK)));
}

/// 固定时钟的测试之间串行进行——时钟是进程级的，不能让两个测试互相插队。
#[doc(hidden)]
pub fn clock_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(Default::default).lock().unwrap_or_else(|poison| poison.into_inner())
}

/// CF-WINDOW-R5：等待提示必须写明"在等谁、几点开始、用户能做什么"，
/// 且明确它不是技术失败。抽成纯函数，好让验收直接断言这句话。
pub fn wait_notice(label: &str, next_available_ms: Option<i64>) -> String {
    let clock = next_available_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| at.with_timezone(&chrono_tz::Asia::Shanghai).format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "允许时段恢复".into());
    format!("等 {label} 闲时（{clock} 开始）后继续；可在设置里放开时段，或换一个模型")
}

/// CF-WINDOW-R5 + CF-QUOTA + M86：一个候选为什么不可用。
///
/// 等待只有在"时间会让它变好"时才成立——时段会到点、额度会重置；缺凭据不会
/// 自己好，它需要用户动作，所以它是一条**原因**，不是一条等待理由。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitCauseKind { UsageWindow, QuotaCap, DailySpendCap, MonthlySpendCap, MissingCredential, Transient }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitCause {
    pub label: String,
    pub kind: WaitCauseKind,
    pub until_ms: Option<i64>,
}

impl WaitCause {
    pub fn new(label: impl Into<String>, kind: WaitCauseKind, until_ms: Option<i64>) -> Self {
        Self { label: label.into(), kind, until_ms }
    }
    fn clock(&self) -> Option<String> {
        self.until_ms
            .and_then(chrono::DateTime::from_timestamp_millis)
            .map(|at| at.with_timezone(&chrono_tz::Asia::Shanghai).format("%m-%d %H:%M").to_string())
    }
    /// 一句话，写明原因和（若有）恢复时间。
    pub fn sentence(&self) -> String {
        match (self.kind, self.clock()) {
            (WaitCauseKind::UsageWindow, Some(clock)) => format!("{} 高峰时段，{clock} 可用", self.label),
            (WaitCauseKind::UsageWindow, None) => format!("{} 不在允许使用时段", self.label),
            (WaitCauseKind::QuotaCap, Some(clock)) => format!("{} 已达订阅用量上限，{clock} 重置", self.label),
            (WaitCauseKind::QuotaCap, None) => format!("{} 已达订阅用量上限", self.label),
            (WaitCauseKind::DailySpendCap, Some(clock)) => format!("{} 今日预算已用完，{clock} 后继续", self.label),
            (WaitCauseKind::DailySpendCap, None) => format!("{} 今日预算已用完", self.label),
            (WaitCauseKind::MonthlySpendCap, Some(clock)) => format!("{} 本月预算已用完，{clock} 后继续", self.label),
            (WaitCauseKind::MonthlySpendCap, None) => format!("{} 本月预算已用完", self.label),
            (WaitCauseKind::MissingCredential, _) => format!("{} 尚未配置凭据", self.label),
            // M234/R4：重试时间不是一个固定说法，而是这条原因真正的终点
            // （冷却结束、或 M220 退避的下一档）。说 1 分钟却等 5 分钟就是撒谎。
            (WaitCauseKind::Transient, _) => {
                let minutes = self.until_ms
                    .map(|until| (((until - now_ms()).max(1) + 59_999) / 60_000).clamp(1, 60))
                    .unwrap_or(1);
                format!("{} 连接出错，{minutes} 分钟后重试", self.label)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvailabilityDecision {
    /// 有没有"等一等就会好"的原因（时段到点 / 额度重置）。
    pub waitable: bool,
    /// 最早可以再试的时间（时段边界或额度重置里较早的那个）。
    pub earliest_ms: Option<i64>,
    pub causes: Vec<WaitCause>,
    /// 会话里如实显示的那句话：列出全部原因与最早可用时间。
    pub notice: String,
}

/// CF-WINDOW-R5 / M86：所有候选都不可用时，判定该等还是该报错。
///
/// M86 的真实场景：GPT 已达订阅上限（14:05 重置）、DeepSeek 处于高峰
/// （12:00 可用）、OpenRouter 未配置凭据。三者都不可用，但**时间会让前两个
/// 变好**，所以任务是"可理解的等待"，不是失败。只有"等也不会变好"的原因
/// （例如全部候选都没凭据）才交给原来的错误路径，不在这里空转。
pub fn availability_decision(causes: Vec<WaitCause>) -> AvailabilityDecision {
    let earliest_ms = causes.iter().filter_map(|cause| cause.until_ms).min();
    let notice = wait_notice_causes(&causes, earliest_ms);
    AvailabilityDecision { waitable: earliest_ms.is_some(), earliest_ms, causes, notice }
}

/// 等待说明：全部原因 + 最早可用时间 + 用户能做什么，并明确它不是技术失败。
pub fn wait_notice_causes(causes: &[WaitCause], earliest_ms: Option<i64>) -> String {
    let clock = earliest_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| at.with_timezone(&chrono_tz::Asia::Shanghai).format("%m-%d %H:%M").to_string());
    let reasons = causes.iter().map(WaitCause::sentence).collect::<Vec<_>>().join("；");
    match clock {
        Some(clock) => format!("等待模型可用：{reasons}；最早 {clock} 自动继续。等待不计入技术恢复次数；可在设置里放开时段，或换一个模型"),
        None => format!("{reasons}；等待不计入技术恢复次数；可在设置里放开时段、换一个模型，或先配好凭据"),
    }
}
pub fn presets() -> std::collections::HashMap<String, UsageWindow> {
    serde_json::from_str(include_str!("../../../src/lib/usageWindowPresets.json")).expect("validated preset data")
}
impl UsageWindow {
    pub fn validate(&self) -> Result<(), String> {
        if !["anytime", "official_off_peak", "custom"].contains(&self.mode.as_str()) { return Err("unknown usage window mode".into()); }
        self.timezone.as_deref().unwrap_or("UTC").parse::<chrono_tz::Tz>().map_err(|_| "invalid IANA timezone")?;
        if self.weekdays.iter().any(|d| *d > 6) { return Err("weekday must be 0..6".into()); }
        for period in &self.periods {
            for clock in [&period.start, &period.end] {
                chrono::NaiveTime::parse_from_str(clock, "%H:%M").map_err(|_| "invalid HH:MM period")?;
            }
        }
        Ok(())
    }
    fn available(&self, now_ms: i64) -> bool {
        if self.mode == "anytime" { return true; }
        let Ok(tz) = self.timezone.as_deref().unwrap_or("UTC").parse::<chrono_tz::Tz>() else { return false; };
        let Some(now) = Utc.timestamp_millis_opt(now_ms).single() else { return false; };
        let local = now.with_timezone(&tz);
        let date = local.date_naive();
        // CF-WINDOW-R3: a year outside the bundled notice has no holiday data,
        // so holidays/workdays are unknown and the conservative weekday-is-peak
        // rule stands. Settings states this explicitly.
        let covered = self.calendar.years.contains(&date.year());
        let workday = |date: chrono::NaiveDate| {
            let key = date.to_string();
            if covered && self.calendar.workdays.contains(&key) { return true; }
            if self.exclude_holidays && covered && self.calendar.holidays.contains(&key) { return false; }
            self.weekdays.contains(&date.weekday().num_days_from_sunday())
        };
        let minute = local.hour() * 60 + local.minute();
        let matches = self.periods.iter().any(|p| {
            let parse = |s: &str| chrono::NaiveTime::parse_from_str(s, "%H:%M").ok().map(|t| t.hour() * 60 + t.minute());
            let (Some(start), Some(end)) = (parse(&p.start), parse(&p.end)) else { return false; };
            if start < end { workday(date) && minute >= start && minute < end }
            else { (workday(date) && minute >= start) || (date.pred_opt().is_some_and(workday) && minute < end) }
        });
        if self.invert { !matches } else { matches }
    }
    pub fn evaluate(&self, now_ms: i64) -> WindowStatus {
        let available = self.available(now_ms);
        if self.mode == "anytime" { return WindowStatus { available, next_transition_ms: None }; }
        let first = now_ms.div_euclid(60000) * 60000 + 60000;
        let next = (0..=8*24*60).map(|i| first + i * 60000).find(|ms| self.available(*ms) != available);
        WindowStatus { available, next_transition_ms: next }
    }
}

/// M210: 模型可用性等待（所有候选模型都不可用）是一等持久事实。
///
/// 用户看到的真相是「没有可用模型，HH:MM 恢复后自动继续」，不是「系统自动重试
/// 两次仍未推进」。所以这条等待必须有自己的一张表：它有自己的恢复时间点，不计入
/// `thin-source-repair` 的自愈次数，也不能被升级成对用户的提问。
pub(crate) mod model_wait {
    use sqlx::SqlitePool;

    /// M234：去掉 `…连接出错，N 分钟后重试` 这一段——N 现在由冷却剩余或退避档位
    /// 决定，不再是固定值，所以按形状剥离而不是按字面替换。
    fn strip_transient_retry(notice: &str) -> String {
        const TAIL: &str = " 分钟后重试";
        let mut out = String::with_capacity(notice.len());
        let mut rest = notice;
        while let Some(pos) = rest.find(TAIL) {
            let head = &rest[..pos];
            // 往回跳过数字，落在最后一个非数字字符之后（必须走 char 边界，不能 +1 字节）。
            let digits_start = head.char_indices().rev()
                .find(|(_, c)| !c.is_ascii_digit())
                .map(|(at, c)| at + c.len_utf8())
                .unwrap_or(0);
            let cut = head[..digits_start].strip_suffix('，').map_or(digits_start, |head| head.len());
            out.push_str(&head[..cut]);
            rest = &rest[pos + TAIL.len()..];
        }
        out.push_str(rest);
        out
    }

    /// M210/R2：没有任何「时间会修好」的原因（全是致命错误）时的重试窗口。
    pub(crate) const FATAL_RETRY_MS: i64 = 5 * 60 * 1000;
    /// M123/M210：恢复时间已过但模型仍不可用时的下一次自动尝试间隔。
    pub(crate) const BLIND_RETRY_MS: i64 = 60 * 1000;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct ModelWait {
        /// 会话里显示的那句人话（含供应商与最早可用时间）。
        pub reason: String,
        /// `None` = 没有可预期恢复时间（全为致命错误）。
        pub resume_at_ms: Option<i64>,
        pub attempts: i64,
    }

    pub(crate) async fn ensure(db: &SqlitePool) -> sqlx::Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS model_availability_waits (
                session_id   TEXT PRIMARY KEY,
                reason       TEXT NOT NULL,
                resume_at_ms INTEGER,
                attempts     INTEGER NOT NULL DEFAULT 0,
                updated_at   INTEGER NOT NULL
            )",
        )
        .execute(db)
        .await?;
        Ok(())
    }

    pub(crate) async fn load(db: &SqlitePool, session: &str) -> sqlx::Result<Option<ModelWait>> {
        ensure(db).await?;
        let row: Option<(String, Option<i64>, i64)> = sqlx::query_as(
            "SELECT reason,resume_at_ms,attempts FROM model_availability_waits WHERE session_id=?",
        )
        .bind(session)
        .fetch_optional(db)
        .await?;
        Ok(row.map(|(reason, resume_at_ms, attempts)| ModelWait {
            reason,
            resume_at_ms,
            attempts,
        }))
    }

    /// 记录/续期一次模型等待。重复结算同一等待只累加 `attempts`，不产生第二行。
    pub(crate) async fn record(
        db: &SqlitePool,
        session: &str,
        reason: &str,
        resume_at_ms: Option<i64>,
    ) -> sqlx::Result<ModelWait> {
        ensure(db).await?;
        let now = chrono::Utc::now().timestamp_millis();
        let reason = if reason.trim().is_empty() { "当前没有可用模型" } else { reason.trim() };
        sqlx::query(
            "INSERT INTO model_availability_waits(session_id,reason,resume_at_ms,attempts,updated_at)
             VALUES (?,?,?,1,?)
             ON CONFLICT(session_id) DO UPDATE SET reason=excluded.reason,
               resume_at_ms=excluded.resume_at_ms, attempts=model_availability_waits.attempts+1,
               updated_at=excluded.updated_at",
        )
        .bind(session)
        .bind(reason)
        .bind(resume_at_ms)
        .bind(now)
        .execute(db)
        .await?;
        load(db, session).await?.ok_or(sqlx::Error::RowNotFound)
    }

    /// M220：按会话和端点持久记账，重启不重置退避；恢复成功时统一清除。
    pub(crate) async fn bound_transient(
        db: &SqlitePool, session: &str, error: &str,
        mut unavailable: crate::agent::failover::ModelUnavailable,
    ) -> sqlx::Result<(crate::agent::failover::ModelUnavailable, bool)> {
        let payload = error.split_once("MODEL_UNAVAILABLE:").and_then(|(_, data)|
            serde_json::Deserializer::from_str(data).into_iter::<serde_json::Value>().next()?.ok());
        let endpoints = payload.as_ref().and_then(|value| value["transient_endpoints"].as_array());
        let Some(endpoints) = endpoints else { return Ok((unavailable, false)); };
        sqlx::query("CREATE TABLE IF NOT EXISTS model_transient_retries (session_id TEXT NOT NULL, endpoint TEXT NOT NULL, attempts INTEGER NOT NULL, PRIMARY KEY(session_id,endpoint))")
            .execute(db).await?;
        let now = chrono::Utc::now().timestamp_millis();
        let restriction = payload.as_ref().and_then(|value| value["restriction_resume_at_ms"].as_i64());
        // M234：端点还在冷却里，比任何退避档位都更早唤醒只会空转一次。
        let not_before = payload.as_ref().and_then(|value| value["transient_not_before_ms"].as_i64());
        let mut earliest = restriction;
        let mut retries = Vec::new();
        let mut exhausted = Vec::new();
        for endpoint in endpoints.iter().filter_map(|value| value.as_str()) {
            let attempts: i64 = sqlx::query_scalar("INSERT INTO model_transient_retries(session_id,endpoint,attempts) VALUES (?,?,1) ON CONFLICT(session_id,endpoint) DO UPDATE SET attempts=attempts+1 RETURNING attempts")
                .bind(session).bind(endpoint).fetch_one(db).await?;
            let label = crate::agent::failover::endpoint_label(endpoint);
            if attempts > 12 {
                exhausted.push(format!("{label} 已连续重试 12 次仍连接失败（含响应读取、网络及 5xx 故障）"));
                continue;
            }
            let minutes = [1, 2, 5, 10, 30][((attempts - 1) as usize).min(4)];
            // 退避档位和"端点还在冷却"取较晚者：早了只会在冷却里空转一轮。
            let at = (now + minutes * 60_000 + 250).max(not_before.unwrap_or(0));
            earliest = Some(earliest.map_or(at, |old| old.min(at)));
            // M234/R4：说多久就等多久。冷却比退避档位更长时，文案跟着冷却走。
            let shown = minutes
                .max(not_before.map(|floor| ((floor - now).max(1) + 59_999) / 60_000).unwrap_or(0))
                .clamp(1, 60);
            retries.push(format!("{label} 连接出错，{shown} 分钟后重试（第 {attempts} 次）"));
        }
        unavailable.resume_at_ms = earliest;
        let terminal = !exhausted.is_empty() && retries.is_empty() && restriction.is_none();
        unavailable.notice = format!("{}；{}", strip_transient_retry(&unavailable.notice), retries.into_iter().chain(exhausted).collect::<Vec<_>>().join("；"));
        if terminal {
            unavailable.notice = format!("已结束：连续瞬时故障已超过重试上限。{}。目标与失败证据已保留。", unavailable.notice
                .replace("系统自动重试/自愈，届时自动继续。", "")
                .replace("系统自动重试/自愈", "")
                .replace("系统将按退避策略重新观测可用路由。", ""));
        }
        Ok((unavailable, terminal))
    }

    pub(crate) async fn clear_transient_endpoint(db: &SqlitePool, session: &str, endpoint: &str) -> sqlx::Result<()> {
        sqlx::query("CREATE TABLE IF NOT EXISTS model_transient_retries (session_id TEXT NOT NULL, endpoint TEXT NOT NULL, attempts INTEGER NOT NULL, PRIMARY KEY(session_id,endpoint))").execute(db).await?;
        sqlx::query("DELETE FROM model_transient_retries WHERE session_id=? AND endpoint=?").bind(session).bind(endpoint).execute(db).await?;
        Ok(())
    }

    // None means that this executor no longer owns the response. A valid
    // later round has no pending timer and returns Some(false).
    async fn wake_wait_status(
        conn: &mut sqlx::SqliteConnection, session: &str, root: &str, run: &str, now: i64,
    ) -> sqlx::Result<Option<bool>> {
        sqlx::query_scalar::<_, bool>(
            "SELECT w.session_id IS NOT NULL FROM chat_run_controls r
             JOIN chat_turn_state t USING(session_id,root_turn_id,objective_id)
             JOIN objectives o ON o.id=t.objective_id
             JOIN thin_session_state s ON s.session_id=t.session_id
             LEFT JOIN model_availability_waits w ON w.session_id=t.session_id
             WHERE r.session_id=?1 AND r.root_turn_id=?3 AND r.run_instance_id=?4
               AND r.status='active' AND r.cancel_requested_at IS NULL AND r.settled_at IS NULL
               AND o.revision=r.objective_revision AND o.status IN ('active','waiting_system')
               AND t.status='active' AND t.completed_at IS NULL AND t.terminal_reason IS NULL
               AND t.terminal_revision IS NULL AND t.visible_final_message_id IS NULL
               AND (w.session_id IS NULL OR (w.updated_at<=r.created_at
                 AND (w.resume_at_ms IS NULL OR w.resume_at_ms<=?2)))
               AND (s.state='running' OR (w.session_id IS NOT NULL AND s.state='waiting_wake'
                 AND s.wake_source='model-availability' AND s.question IS NULL AND s.failure_signature IS NULL))
               AND NOT EXISTS (SELECT 1 FROM chat_turn_state n WHERE n.session_id=?1 AND n.rowid>t.rowid)
               AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents c
                 WHERE c.session_id=?1 AND c.status='requested')",
        )
        .bind(session).bind(now).bind(root).bind(run)
        .fetch_optional(conn).await
    }

    /// Errors and retries must respect the same owner as a successful reply
    /// without consuming the timer or resetting the retry budget.
    pub(crate) async fn wake_is_current(db: &SqlitePool, session: &str) -> sqlx::Result<bool> {
        let Ok((owner, root, run)) = crate::agent::thin_restart::MODEL_WAKE.try_with(Clone::clone) else {
            return Ok(false);
        };
        let mut conn = db.acquire().await?;
        Ok(owner == session
            && crate::session_executor_run(session).as_deref() == Some(run.as_str())
            && wake_wait_status(&mut conn, session, &root, &run, chrono::Utc::now().timestamp_millis())
                .await?.is_some())
    }

    // 首个响应要兑现等待，后续响应没有等待。两者都必须仍属于同一执行者和
    // 目标版本。工具执行前与失败收尾共用这项检查，全程持有写事务。
    pub(crate) async fn claim_wake_response(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        session: &str, root: &str, run: &str, now: i64,
    ) -> sqlx::Result<bool> {
        let pending = wake_wait_status(tx, session, root, run, now).await?;
        match pending {
            None => Ok(false),
            Some(false) => Ok(true),
            Some(true) => Ok(sqlx::query("DELETE FROM model_availability_waits WHERE session_id=?")
                .bind(session).execute(&mut **tx).await?.rows_affected() == 1),
        }
    }

    /// 模型可用性唤醒的第一轮响应可能只有工具调用。删除等待和恢复运行状态
    /// 必须在同一事务内完成，否则下一次中断会留下没有定时器的等待状态。
    pub(crate) async fn clear_after_response(
        db: &SqlitePool, session: &str, cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> sqlx::Result<bool> {
        let Ok((owner, root, run)) = crate::agent::thin_restart::MODEL_WAKE.try_with(Clone::clone) else {
            return clear(db, session).await.map(|_| true);
        };
        let owns = || owner == session
            && !cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
            && crate::session_executor_run(session).as_deref() == Some(run.as_str());
        if !owns() {
            return Ok(false);
        }
        let mut tx = crate::storage::db::begin_write(db).await?;
        let now = chrono::Utc::now().timestamp_millis();
        if !claim_wake_response(&mut tx, session, &root, &run, now).await? {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query("UPDATE thin_session_state SET state='running', waiting_for=NULL, wake_source=NULL,
                     reason=NULL, updated_at=? WHERE session_id=? AND state='waiting_wake'")
            .bind(now).bind(session).execute(&mut *tx).await?;
        if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM sqlite_master
                WHERE type='table' AND name='model_transient_retries')").fetch_one(&mut *tx).await? {
            sqlx::query("DELETE FROM model_transient_retries WHERE session_id=?")
                .bind(session).execute(&mut *tx).await?;
        }
        // The executor may have been stopped or replaced while SQLite
        // waited for the writer. Roll back both state changes together.
        if !owns() {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// 真正的模型回合跑出来了（拿到了回答）——等待结束。
    ///
    /// 同时退休还挂着的模型唤醒：模型已经可用，再叫醒它一次就是把会话从已完成的
    /// 回合里拽回等待状态。
    pub(crate) async fn clear(db: &SqlitePool, session: &str) -> sqlx::Result<()> {
        ensure(db).await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS model_transient_retries (session_id TEXT NOT NULL, endpoint TEXT NOT NULL, attempts INTEGER NOT NULL, PRIMARY KEY(session_id,endpoint))").execute(db).await?;
        sqlx::query("DELETE FROM model_transient_retries WHERE session_id=?").bind(session).execute(db).await?;
        sqlx::query("DELETE FROM model_availability_waits WHERE session_id=?")
            .bind(session)
            .execute(db)
            .await?;
        Ok(())
    }

    /// 下一次该在什么时候重新检查模型可用性。
    ///
    /// 有恢复时间且还没到点 → 就是那个时间点；已经过点（刷新过但模型仍不可用）→
    /// 立刻再试一次；完全没有恢复时间 → `FATAL_RETRY_MS` 窗口后继续。
    pub(crate) fn next_at(wait: &ModelWait, now_ms: i64) -> i64 {
        match wait.resume_at_ms {
            Some(at) if at > now_ms + 1_000 => at,
            Some(_) => now_ms + BLIND_RETRY_MS,
            None => now_ms + FATAL_RETRY_MS,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        async fn db() -> SqlitePool {
            crate::storage::db::connect("sqlite::memory:").await.unwrap()
        }

        #[tokio::test]
        async fn record_is_idempotent_and_counts_attempts() {
            let db = db().await;
            let first = record(&db, "s1", "当前没有可用模型：GPT 已达订阅用量上限，09:02 重置", Some(1_000)).await.unwrap();
            assert_eq!(first.attempts, 1);
            let second = record(&db, "s1", "当前没有可用模型：GPT 已达订阅用量上限，09:02 重置", Some(2_000)).await.unwrap();
            assert_eq!(second.attempts, 2);
            assert_eq!(second.resume_at_ms, Some(2_000));
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_availability_waits")
                .fetch_one(&db).await.unwrap();
            assert_eq!(rows, 1);
            clear(&db, "s1").await.unwrap();
            assert!(load(&db, "s1").await.unwrap().is_none());
            db.close().await;
        }

        #[test]
        fn next_at_follows_recovery_time_then_falls_back() {
            let far = ModelWait { reason: "x".into(), resume_at_ms: Some(10_000), attempts: 1 };
            assert_eq!(next_at(&far, 1_000), 10_000);
            // 恢复时间已过但模型仍不可用：立刻再试，不无限等到旧时间点。
            assert_eq!(next_at(&far, 20_000), 20_000 + BLIND_RETRY_MS);
            let fatal = ModelWait { reason: "x".into(), resume_at_ms: None, attempts: 1 };
            assert_eq!(next_at(&fatal, 1_000), 1_000 + FATAL_RETRY_MS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // CF-WINDOW-R3: the bundled notice covers 2026 only. A year with no notice
    // must fall back conservatively (weekday = peak) instead of guessing.
    #[test]
    fn endpoint_default_migration_preserves_existing_admission() {
        let mut settings = crate::config::settings::Settings::default();
        let rule = presets().remove("deepseek_off_peak").unwrap();
        settings.model_usage_windows.insert(model_key("synthetic", "pro"), rule.clone());
        settings.model_usage_windows.insert(model_key("synthetic", "flash"), rule);
        let before = settings.clone();
        assert!(migrate_endpoint_defaults(&mut settings));
        assert!(settings.model_usage_windows.is_empty());
        assert!(!migrate_endpoint_defaults(&mut settings));
        for model in ["pro", "flash"] {
            for hour in 0..24 {
                let at = chrono::DateTime::parse_from_rfc3339(&format!("2026-10-13T{hour:02}:00:00+08:00")).unwrap().timestamp_millis();
                assert_eq!(effective_rule(&before, "synthetic", model).unwrap().evaluate(at).available, effective_rule(&settings, "synthetic", model).unwrap().evaluate(at).available);
            }
        }
        assert!(effective_rule(&settings, "synthetic", "new-model").is_some());
        let anytime: UsageWindow = serde_json::from_value(serde_json::json!({"mode":"anytime"})).unwrap();
        settings.model_usage_windows.insert(model_key("synthetic", "pro"), anytime);
        assert_eq!(effective_rule(&settings, "synthetic", "pro").unwrap().mode, "anytime");
        let mut mixed = before;
        mixed.model_usage_windows.get_mut(&model_key("synthetic", "pro")).unwrap().mode = "anytime".into();
        assert!(!migrate_endpoint_defaults(&mut mixed));
        assert!(mixed.endpoint_usage_windows.is_empty());
    }

    #[test]
    fn years_without_a_bundled_notice_stay_conservative() {
        let rule = presets().remove("deepseek_off_peak").unwrap();
        assert_eq!(rule.calendar.years, vec![2026]);
        let at = |stamp: &str| chrono::DateTime::parse_from_rfc3339(stamp).unwrap().timestamp_millis();
        // 2026-10-01 is a holiday → off-peak all day.
        assert!(rule.evaluate(at("2026-10-01T10:00:00+08:00")).available);
        // 2026-10-10 is an adjusted working Saturday → peak.
        assert!(!rule.evaluate(at("2026-10-10T10:00:00+08:00")).available);
        // 2027 has no published notice → weekday stays peak, weekend stays off-peak.
        assert!(!rule.evaluate(at("2027-10-01T10:00:00+08:00")).available);
        assert!(rule.evaluate(at("2027-10-03T10:00:00+08:00")).available);
        assert!(!rule.evaluate(at("2027-10-01T10:00:00+08:00")).available, "no holiday may be assumed for an uncovered year");
    }

    #[test]
    fn model_keys_and_official_boundaries_match_frontend() {
        assert_ne!(model_key("a", "pro"), model_key("a", "flash"));
        assert_ne!(model_key("a", "pro"), model_key("b", "pro"));
        let rule = presets().remove("deepseek_off_peak").unwrap();
        rule.validate().unwrap();
        for (clock, expected) in [("08:59",true),("09:00",false),("11:59",false),("12:00",true),("13:59",true),("14:00",false),("17:59",false),("18:00",true)] {
            let now = chrono::DateTime::parse_from_rfc3339(&format!("2026-10-13T{clock}:00+08:00")).unwrap().timestamp_millis();
            assert_eq!(rule.evaluate(now).available, expected, "{clock}");
        }
    }

    /// CF-WINDOW-R6（M86 返修）：豁免写进设置，所以**重启之后仍然有效**；
    /// 用户撤销之后，重启也不会把它带回来。这里用一个真实的 Settings JSON
    /// 往返来代表"重启"：内存缓存清空 → 从设置读回。
    #[test]
    fn a_session_override_survives_a_restart_and_can_be_revoked() {
        let _serial = clock_test_lock();
        clear_session_overrides_for_test();
        let mut settings = crate::config::settings::Settings::default();
        assert!(persist_session_override(&mut settings, "session-synthetic-a", true), "第一次授予应当改动配置");
        assert!(!persist_session_override(&mut settings, "session-synthetic-a", true), "重复授予不必再写一次");

        // 重启：新的 Settings 实例来自磁盘上的 JSON，进程内缓存是空的。
        let persisted = serde_json::to_string(&settings).expect("settings serialize");
        let mut restarted: crate::config::settings::Settings = serde_json::from_str(&persisted).expect("settings deserialize");
        clear_session_overrides_for_test();
        assert!(!session_ignores_windows("session-synthetic-a"), "重启瞬间缓存是空的");
        apply_persisted_overrides(&restarted.session_usage_window_overrides);
        assert!(session_ignores_windows("session-synthetic-a"), "重启后豁免必须还在");
        assert!(!session_ignores_windows("session-synthetic-b"), "豁免仍然只属于那一个会话");

        // 撤销：同样要挺过一次重启。
        assert!(persist_session_override(&mut restarted, "session-synthetic-a", false));
        let revoked = serde_json::to_string(&restarted).expect("settings serialize");
        let after_revoke: crate::config::settings::Settings = serde_json::from_str(&revoked).expect("settings deserialize");
        clear_session_overrides_for_test();
        apply_persisted_overrides(&after_revoke.session_usage_window_overrides);
        assert!(!session_ignores_windows("session-synthetic-a"), "撤销之后不得复活");
        clear_session_overrides_for_test();
    }
}
