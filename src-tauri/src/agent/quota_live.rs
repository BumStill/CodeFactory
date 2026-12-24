// SPDX-License-Identifier: Apache-2.0
//! CF-QUOTA live-query parser; transport wiring follows the task specification.
use super::quota_cap::{EndpointQuota, UsageSource, WindowUsage};

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Credits {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<f64>,
}

pub fn parse_credits(value: &serde_json::Value) -> Option<Credits> {
    let credits = value.get("credits")?.as_object()?;
    let balance = credits.get("balance").and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
        .filter(|n: &f64| n.is_finite() && *n >= 0.0);
    Some(Credits {
        has_credits: credits.get("has_credits").and_then(|v| v.as_bool()).unwrap_or(false),
        unlimited: credits.get("unlimited").and_then(|v| v.as_bool()).unwrap_or(false),
        balance,
    })
}

static CREDITS: std::sync::OnceLock<std::sync::Mutex<Option<Credits>>> = std::sync::OnceLock::new();

pub fn credits_snapshot() -> Option<Credits> {
    *CREDITS.get_or_init(|| std::sync::Mutex::new(None)).lock().expect("credits mutex poisoned")
}

pub const USAGE_URLS: [&str; 2] = [
    "https://chatgpt.com/backend-api/wham/usage",
    "https://chatgpt.com/backend-api/codex/usage",
];

const WEEKLY_WINDOW_MIN_SECONDS: i64 = 86_400;

/// Windows are told apart by their length, because a plan may report only a
/// weekly limit in `primary_window`. A reading with no weekly window stays
/// unreadable and cannot establish provider exhaustion.
pub fn parse_usage(value: &serde_json::Value, now_ms: i64) -> Option<EndpointQuota> {
    let limits = value.get("rate_limit")?;
    let read = |v: &serde_json::Value| -> Option<WindowUsage> {
        let percent = v.get("used_percent")?.as_f64()?;
        if !percent.is_finite() || !(0.0..=100.0).contains(&percent) { return None; }
        let reset = v.get("reset_at").and_then(|v| v.as_i64())
            .and_then(|secs| secs.checked_mul(1000))
            .or_else(|| v.get("reset_after_seconds")?.as_i64()?.checked_mul(1000)?.checked_add(now_ms));
        Some(WindowUsage { used_ratio: percent / 100.0, resets_at_ms: reset })
    };
    let (mut five_hour, mut weekly) = (None, None);
    for (name, weekly_by_position) in [("primary_window", false), ("secondary_window", true)] {
        let Some(v) = limits.get(name).filter(|v| !v.is_null()) else { continue };
        let window = read(v)?;
        let is_weekly = v.get("limit_window_seconds").and_then(|v| v.as_i64())
            .map_or(weekly_by_position, |seconds| seconds >= WEEKLY_WINDOW_MIN_SECONDS);
        let slot: &mut Option<WindowUsage> = if is_weekly { &mut weekly } else { &mut five_hour };
        if slot.is_none_or(|kept| window.used_ratio > kept.used_ratio) { *slot = Some(window); }
    }
    Some(EndpointQuota {
        source: UsageSource::LiveQuery,
        // A full display percentage can precede the service cutoff. A balance
        // or a missing denial alone is not permission to consume paid credits.
        provider_allows_usage: limits.get("allowed").and_then(|v| v.as_bool()) == Some(true)
            && limits.get("limit_reached").and_then(|v| v.as_bool()) == Some(false),
        five_hour: five_hour.unwrap_or_else(WindowUsage::empty),
        weekly: weekly?,
        observed_at_ms: now_ms,
    })
}

/// Field names only, so a changed usage response can be diagnosed from the log.
fn usage_shape(value: &serde_json::Value) -> String {
    let keys = |v: Option<&serde_json::Value>| v.and_then(|v| v.as_object())
        .map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default();
    let limits = value.get("rate_limit");
    format!(
        "top=[{}] rate_limit=[{}] primary=[{}] secondary=[{}]",
        keys(Some(value)), keys(limits),
        keys(limits.and_then(|v| v.get("primary_window"))),
        keys(limits.and_then(|v| v.get("secondary_window"))),
    )
}

/// No configurable URLs, redirects, response bodies or credential-bearing errors.
pub async fn refresh(settings: &crate::config::settings::Settings) -> Option<&'static str> {
    refresh_if_needed(settings, true).await
}

static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub async fn refresh_if_needed(settings: &crate::config::settings::Settings, force: bool) -> Option<&'static str> {
    use crate::config::settings::ApiStyle;
    if !settings.endpoints.values().any(|e| e.api_style == ApiStyle::Chatgpt) { return None; }
    // A fresh reading is already sufficient for the route gate (including
    // above-cap readings). Do not queue it behind unrelated background I/O.
    // Recheck after acquiring the lock: another refresher may have populated
    // the ledger while this caller was waiting.
    let fresh = || {
        let now = chrono::Utc::now().timestamp_millis();
        let ledger = super::quota_cap::shared_quota_ledger();
        settings.endpoints.iter().filter(|(_, e)| e.api_style == ApiStyle::Chatgpt).all(|(name, _)| {
            ledger.snapshot(name, super::quota_cap::SubscriptionBudget::default(), now)
                .map(|q| q.source == UsageSource::LiveQuery && now - q.observed_at_ms < 120_000 && !q.five_hour.has_reset(now) && !q.weekly.has_reset(now)).unwrap_or(false)
        })
    };
    if !force && fresh() { return None; }
    let wait_started = std::time::Instant::now();
    let _guard = REFRESH_LOCK.lock().await;
    tracing::debug!(stage = "quota_refresh_lock", elapsed_ms = wait_started.elapsed().as_millis() as u64, "first request preparation");
    if !force && fresh() { return None; }
    let (token, account) = match crate::codex_auth::probe_access_token().await {
        Ok(auth) => auth,
        #[cfg(target_os = "macos")]
        Err(_) => return Some("Unknown"),
        #[cfg(not(target_os = "macos"))]
        Err(_) => return Some("未登录或登录已过期"),
    };
    let client = match reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10)).build() {
        Ok(client) => client, Err(_) => return Some("网络连接失败"),
    };
    let mut error = "用量接口已变更";
    for url in USAGE_URLS {
        let mut request = client.get(url).bearer_auth(&token);
        if let Some(id) = &account { request = request.header("chatgpt-account-id", id); }
        match request.send().await {
            Ok(response) if response.status().is_success() => {
                if let Ok(value) = response.json::<serde_json::Value>().await {
                    if let Some(quota) = parse_usage(&value, chrono::Utc::now().timestamp_millis()) {
                        *CREDITS.get_or_init(|| std::sync::Mutex::new(None)).lock().expect("credits mutex poisoned") = parse_credits(&value);
                        let ledger = super::quota_cap::shared_quota_ledger();
                        for (name, endpoint) in &settings.endpoints {
                            if endpoint.api_style == ApiStyle::Chatgpt {
                                ledger.record_server_usage(name, quota);
                                ledger.record_server_usage(&endpoint.base_url, quota);
                            }
                        }
                        return None;
                    }
                    tracing::warn!(shape = %usage_shape(&value), "unreadable ChatGPT usage response");
                }
                error = "用量接口已变更";
            }
            Ok(response) if response.status().as_u16() == 401 => error = "登录已过期",
            Ok(_) => error = "用量接口不可用",
            Err(_) => error = "网络连接失败",
        }
    }
    Some(error)
}

pub fn spawn_refresh(app: tauri::AppHandle) {
    use tauri::Manager;
    tauri::async_runtime::spawn(async move {
        loop {
            let settings = app.state::<crate::AppState>().settings.read().await.clone();
            refresh_if_needed(&settings, false).await;
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_with_only_a_weekly_window_is_read_as_weekly() {
        let now = 1_000_000;
        for limits in [
            serde_json::json!({"primary_window": {"used_percent": 42.0, "limit_window_seconds": 604800, "reset_after_seconds": 100}, "secondary_window": null}),
            serde_json::json!({"primary_window": {"used_percent": 42.0, "limit_window_seconds": 604800, "reset_after_seconds": 100}}),
            serde_json::json!({"secondary_window": {"used_percent": 42.0, "limit_window_seconds": 604800, "reset_after_seconds": 100}}),
        ] {
            let quota = parse_usage(&serde_json::json!({"rate_limit": limits}), now).unwrap();
            assert_eq!(quota.weekly.used_ratio, 0.42);
            assert_eq!(quota.weekly.resets_at_ms, Some(now + 100_000));
            assert_eq!(quota.five_hour.used_ratio, 0.0);
        }
    }

    #[test]
    fn both_windows_keep_their_meaning_whatever_order_they_arrive_in() {
        let short = serde_json::json!({"used_percent": 10.0, "limit_window_seconds": 18000});
        let long = serde_json::json!({"used_percent": 60.0, "limit_window_seconds": 604800});
        let swapped = serde_json::json!({"rate_limit": {"primary_window": long, "secondary_window": short}});
        let quota = parse_usage(&swapped, 0).unwrap();
        assert_eq!((quota.five_hour.used_ratio, quota.weekly.used_ratio), (0.1, 0.6));
        let unlabelled = serde_json::json!({"rate_limit": {
            "primary_window": {"used_percent": 10.0}, "secondary_window": {"used_percent": 60.0}}});
        let quota = parse_usage(&unlabelled, 0).unwrap();
        assert_eq!((quota.five_hour.used_ratio, quota.weekly.used_ratio), (0.1, 0.6));
    }

    #[test]
    fn usage_without_a_weekly_reading_stays_unreadable() {
        for limits in [
            serde_json::json!({"primary_window": {"used_percent": 10.0, "limit_window_seconds": 18000}}),
            serde_json::json!({"primary_window": {"used_percent": 10.0}}),
            serde_json::json!({"primary_window": null, "secondary_window": null}),
        ] {
            assert!(parse_usage(&serde_json::json!({"rate_limit": limits}), 0).is_none());
        }
    }

    #[tokio::test]
    async fn fresh_quota_does_not_wait_for_background_refresh_lock() {
        use crate::config::settings::{ApiStyle, Endpoint, Settings};
        let mut settings = Settings::default();
        settings.endpoints.clear();
        let name = "synthetic-m4-fresh";
        settings.endpoints.insert(name.into(), Endpoint {
            base_url: "https://synthetic.invalid/m4".into(),
            key_ref: None, api_style: ApiStyle::Chatgpt,
            custom_models: vec![], active_model: Some("synthetic-model".into()),
        });
        let now = chrono::Utc::now().timestamp_millis();
        super::super::quota_cap::shared_quota_ledger().record_server_usage(name, EndpointQuota {
            source: UsageSource::LiveQuery,
            provider_allows_usage: false,
            five_hour: WindowUsage { used_ratio: 0.9, resets_at_ms: Some(now + 300_000) },
            weekly: WindowUsage { used_ratio: 0.9, resets_at_ms: Some(now + 600_000) },
            observed_at_ms: now,
        });
        let _background_refresh = REFRESH_LOCK.lock().await;
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(std::time::Duration::from_millis(100),
            refresh_if_needed(&settings, false)).await;
        eprintln!("M4 fresh-cache route gate elapsed_ms={}", started.elapsed().as_millis());
        assert!(result.is_ok(), "fresh quota must not wait behind background network I/O");
        assert_eq!(result.unwrap(), None);
        let (reading, blocked) = super::super::quota_cap::shared_quota_ledger()
            .subscription_status(name, "https://synthetic.invalid/m4", now);
        assert_eq!(reading.unwrap().weekly.used_percent(now), 90);
        assert!(blocked.is_none(), "a fast-path reading below 100% must not block");
    }

    #[tokio::test]
    async fn stale_reset_missing_and_forced_quota_still_wait_for_refresh() {
        use crate::config::settings::{ApiStyle, Endpoint, Settings};
        let _background_refresh = REFRESH_LOCK.lock().await;
        for case in ["stale", "reset", "missing", "forced"] {
            let name = format!("synthetic-m4-{case}");
            let mut settings = Settings::default();
            settings.endpoints.clear();
            settings.endpoints.insert(name.clone(), Endpoint {
                base_url: format!("https://synthetic.invalid/{case}"),
                key_ref: None, api_style: ApiStyle::Chatgpt,
                custom_models: vec![], active_model: Some("synthetic-model".into()),
            });
            let now = chrono::Utc::now().timestamp_millis();
            if case != "missing" {
                super::super::quota_cap::shared_quota_ledger().record_server_usage(&name, EndpointQuota {
                    source: UsageSource::LiveQuery,
                    provider_allows_usage: false,
                    five_hour: WindowUsage { used_ratio: 0.2, resets_at_ms: Some(if case == "reset" { now - 1 } else { now + 300_000 }) },
                    weekly: WindowUsage { used_ratio: 0.2, resets_at_ms: Some(now + 600_000) },
                    observed_at_ms: if case == "stale" { now - 120_001 } else { now },
                });
            }
            assert!(tokio::time::timeout(std::time::Duration::from_millis(20),
                refresh_if_needed(&settings, case == "forced")).await.is_err(),
                "{case} must not bypass required refresh");
        }
    }

    #[test]
    fn credits_are_optional_typed_and_never_replace_window_caps() {
        let credits = parse_credits(&serde_json::json!({"credits": {
            "has_credits": true, "unlimited": false, "balance": "12.50", "private": "ignored"
        }})).unwrap();
        assert_eq!(credits.balance, Some(12.5));
        assert!(credits.has_credits);
        assert!(!credits.unlimited);
        assert!(parse_credits(&serde_json::json!({})).is_none());
        assert_eq!(parse_credits(&serde_json::json!({"credits":{"balance":"secret"}})).unwrap().balance, None);
    }

    #[test]
    fn synthetic_usage_preserves_percent_and_reset_units() {
        let value = serde_json::json!({"rate_limit": {
            "primary_window": {"used_percent": 0.5, "reset_at": 1800000000},
            "secondary_window": {"used_percent": 87, "reset_after_seconds": 600}},
            "credits": {"balance": "12.5"}, "unknown": true});
        let q = parse_usage(&value, 1000).unwrap();
        assert_eq!(q.source, UsageSource::LiveQuery);
        assert_eq!(q.five_hour.used_ratio, 0.005);
        assert_eq!(q.weekly.used_ratio, 0.87);
        assert_eq!(q.five_hour.resets_at_ms, Some(1800000000000));
        assert_eq!(q.weekly.resets_at_ms, Some(601000));
        assert!(parse_usage(&serde_json::json!({"unexpected": 42}), 1000).is_none());
    }
}
