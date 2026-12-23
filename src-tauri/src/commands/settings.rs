// SPDX-License-Identifier: Apache-2.0
use tauri::State;

use crate::config::settings::{self, ApiStyle, Settings};
use crate::errors::AppError;
use crate::AppState;

/// CF-QUOTA-R4: one subscription endpoint's usage, caps and reset times for the
/// settings/usage surfaces. Only routing and display fields are exposed — never
/// a credential, and never a raw provider response body.
#[derive(serde::Serialize)]
pub struct SubscriptionQuotaStatus {
    pub endpoint: String,
    pub label: String,
    /// "服务端读数" / "本地估算" / "尚无用量记录".
    pub observed_at_ms: Option<i64>,
    pub refresh_error: Option<&'static str>,
    /// Optional purchased credits; never used to override subscription caps.
    pub credits: Option<crate::agent::quota_live::Credits>,
    pub source: &'static str,
    pub five_hour_percent: u8,
    pub weekly_percent: u8,
    pub five_hour_cap_percent: u8,
    pub weekly_cap_percent: u8,
    pub five_hour_resets_at_ms: Option<i64>,
    pub weekly_resets_at_ms: Option<i64>,
    /// True while CodeFactory is handing this endpoint's turns to the next one.
    pub over_cap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_spend: Option<crate::agent::quota_cap::daily_spend::EndpointSpendStatus>,
}

/// CF-QUOTA-R4. Read the current subscription metering state. Used by the
/// settings/usage surface so the user sees which endpoints are capped, at what
/// share, and when each window resets.
#[tauri::command]
pub async fn subscription_quota_status(
    state: State<'_, AppState>,
) -> Result<Vec<SubscriptionQuotaStatus>, AppError> {
    let settings = state.settings.read().await.clone();
    let refresh_error = crate::agent::quota_live::refresh(&settings).await;
    let ledger = crate::agent::quota_cap::shared_quota_ledger();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let budget = crate::agent::quota_cap::SubscriptionBudget::default();
    let mut statuses = Vec::new();
    crate::agent::daily_spend_live::refresh(&settings, false).await;
    for (name, endpoint) in settings.endpoints.iter() {
        if endpoint.api_style != ApiStyle::Chatgpt {
            if let Some(config) = settings.endpoint_daily_spend_cap(name) {
                let spend = crate::agent::quota_cap::daily_spend::status_for(name, &config, now_ms);
                statuses.push(SubscriptionQuotaStatus {
                    endpoint: name.clone(), label: crate::agent::failover::endpoint_label(name),
                    observed_at_ms: Some(now_ms), refresh_error: None, credits: None,
                    source: if spend.source.is_estimate() { "本地估算" } else { "余额" },
                    five_hour_percent: 0, weekly_percent: 0, five_hour_cap_percent: 0, weekly_cap_percent: 0,
                    five_hour_resets_at_ms: None, weekly_resets_at_ms: None,
                    over_cap: spend.cap_reached, daily_spend: Some(spend),
                });
            }
            continue;
        }
        let cap = settings.quota_cap_for(name);
        // The transport records usage under the route's base URL; a settings- or
        // test-driven writer may use the endpoint name. Try both keys.
        let snapshot = ledger
            .snapshot(name, budget, now_ms)
            .or_else(|| ledger.snapshot(&endpoint.base_url, budget, now_ms));
        let over_cap = ledger
            .evaluate(name, cap, budget, now_ms)
            .or_else(|| ledger.evaluate(&endpoint.base_url, cap, budget, now_ms))
            .is_some();
        statuses.push(SubscriptionQuotaStatus {
            endpoint: name.clone(),
            label: crate::agent::failover::endpoint_label(name),
            observed_at_ms: snapshot.map(|quota| quota.observed_at_ms),
            refresh_error,
            credits: crate::agent::quota_live::credits_snapshot(),
            source: snapshot
                .map(|quota| quota.source_label(now_ms))
                .unwrap_or("尚无用量记录"),
            five_hour_percent: snapshot
                .map(|quota| quota.five_hour.used_percent(now_ms))
                .unwrap_or(0),
            weekly_percent: snapshot
                .map(|quota| quota.weekly.used_percent(now_ms))
                .unwrap_or(0),
            five_hour_cap_percent: cap.five_hour_percent,
            weekly_cap_percent: cap.weekly_percent,
            five_hour_resets_at_ms: snapshot.and_then(|quota| quota.five_hour.resets_at_ms),
            weekly_resets_at_ms: snapshot.and_then(|quota| quota.weekly.resets_at_ms),
            over_cap,
            daily_spend: None,
        });
    }
    statuses.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
    Ok(statuses)
}

#[tauri::command]
pub async fn get_settings(state: State<'_, AppState>) -> Result<Settings, AppError> {
    Ok(state.settings.read().await.clone())
}

fn reconcile_settings_save(current: &Settings, incoming: &mut Settings) {
    // The UI omits this policy. Its serde default must not replace a legacy choice.
    incoming.plaintext_key_fallback = current.plaintext_key_fallback;
    crate::codex_auth::reconcile_chatgpt_settings(current, incoming);
}

#[test]
fn settings_save_preserves_backend_credential_policy() {
    for value in [false, true] {
        let current = Settings { plaintext_key_fallback: value, ..Settings::default() };
        let mut payload = serde_json::to_value(&current).unwrap();
        payload.as_object_mut().unwrap().remove("plaintext_key_fallback");
        let mut incoming: Settings = serde_json::from_value(payload).unwrap();
        assert!(!incoming.plaintext_key_fallback);
        reconcile_settings_save(&current, &mut incoming);
        assert_eq!(incoming.plaintext_key_fallback, value);

        incoming.plaintext_key_fallback = !value;
        reconcile_settings_save(&current, &mut incoming);
        assert_eq!(incoming.plaintext_key_fallback, value);
    }
}

#[tauri::command]
pub async fn save_settings(
    app: tauri::AppHandle,
    mut new_settings: Settings,
    state: State<'_, AppState>,
) -> Result<Settings, AppError> {
    let mut current = state.settings.write().await;
    reconcile_settings_save(&current, &mut new_settings);
    if new_settings.delivery_ceiling != current.delivery_ceiling
        || !current.delivery_ceiling_explicit
    {
        new_settings.delivery_ceiling_explicit = true;
    }
    settings::persist_git_remote_inline_tokens(&mut new_settings)?;
    let routing_changed = current.openai_api_daily_cap != new_settings.openai_api_daily_cap
        || current.endpoint_daily_spend_caps != new_settings.endpoint_daily_spend_caps
        || current.subscription_quota_caps != new_settings.subscription_quota_caps
        || serde_json::to_value(&current.endpoints)? != serde_json::to_value(&new_settings.endpoints)?;
    settings::save(&new_settings)?;
    *current = new_settings.clone();
    drop(current);
    if routing_changed {
        let db = state.db.read().await.clone();
        tauri::async_runtime::spawn(async move {
            crate::agent::thin_restart::resume_running_without_executor(
                app, &db, crate::agent::thin_restart::ResumeOrigin::ModelAvailability,
            ).await;
        });
    }
    Ok(new_settings)
}

#[tauri::command]
pub async fn save_api_key(
    key_ref: String,
    value: String,
    endpoint_name: Option<String>,
    base_url: Option<String>,
) -> Result<(), AppError> {
    // The edited route has not been persisted yet. A legacy IPC call or
    // incomplete draft still saves to the OS, without populating the cache.
    let official = endpoint_name.as_deref().zip(base_url.as_deref())
        .is_some_and(|(name, base)| crate::secrets::is_official_openai(name, base, &key_ref));
    crate::credential_broker::CredentialBroker::global()
        .put(&key_ref, &value, official)
        .await
        .map(|_| ())
        .map_err(|error| AppError::Other(error.message))
}

#[tauri::command]
pub async fn delete_api_key(key_ref: String) -> Result<(), AppError> {
    crate::credential_broker::CredentialBroker::global()
        .delete(&key_ref)
        .await
        .map_err(|error| AppError::Other(error.message))
}
