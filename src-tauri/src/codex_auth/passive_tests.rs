use super::*;
use crate::agent::auth_recovery::{AuthRecoveryDisposition, AuthRecoveryStore};
use crate::agent::objective::{
    CreateObjective, DecisionRouter, ObjectiveKind, ObjectiveStore, RecoveryDomain, RouteSignal,
};
use crate::config::settings::{ApiStyle, Endpoint, Settings};
use crate::secrets::quiet_fixture::Guard;

#[tokio::test]
async fn interaction_required_stays_unknown_through_product_entries() {
    assert_passive_entries(Guard::new(None)).await;
}

async fn assert_passive_entries(fixture: Guard) {
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::agent::objective::ensure_schema(&pool).await.unwrap();
    let store = ObjectiveStore::new(pool.clone());
    let id = "quiet-fixture";
    store
        .create(CreateObjective {
            id: id.into(),
            kind: ObjectiveKind::Informational,
            session_id: Some(id.into()),
            root_turn_id: Some(id.into()),
            domain: RecoveryDomain::Chat,
            requested_acceptance: "continue".into(),
            created_surface: "test".into(),
        })
        .await
        .unwrap();
    let objective = store.get(id).await.unwrap().unwrap();
    let decision = DecisionRouter::route(
        &objective,
        RouteSignal::AuthorizationRequired {
            domain: RecoveryDomain::Auth,
            request_key: format!("chatgpt-auth:{id}"),
            action_signature: format!("oauth:chatgpt:resume:{id}"),
            resume_cursor: Some(id.into()),
        },
    )
    .unwrap();
    let waiting = store
        .apply_decision(objective.revision, decision)
        .await
        .unwrap();
    let observation = observe_chatgpt_auth_on_startup(&pool).await.unwrap();
    assert_eq!(
        (
            observation.queued_objectives,
            observation.receipts_recorded,
            fixture.reads()
        ),
        (0, 1, 1)
    );
    assert_eq!(
        store.get(id).await.unwrap().unwrap().revision,
        waiting.revision
    );
    assert!(matches!(
        AuthRecoveryStore::new(pool).observe(id).await.unwrap(),
        AuthRecoveryDisposition::ObserveOnlyUnknown { .. }
    ));
    assert!(
        matches!(codex_account().await, Err(AppError::Other(ref e)) if e == "CHATGPT_PROBE_UNKNOWN")
    );
    assert_eq!(fixture.reads(), 2);
    assert!(
        matches!(codex_models().await, Err(AppError::Other(ref e)) if e == "CHATGPT_PROBE_UNKNOWN")
    );
    assert_eq!(fixture.reads(), 3);
    let mut settings = Settings::default();
    settings.endpoints.clear();
    settings.endpoints.insert(
        id.into(),
        Endpoint {
            base_url: "https://fixture.invalid".into(),
            api_style: ApiStyle::Chatgpt,
            key_ref: None,
            custom_models: vec![],
            active_model: None,
        },
    );
    let ledger = crate::agent::quota_cap::shared_quota_ledger();
    assert!(ledger.snapshot(id, Default::default(), 0).is_none());
    assert_eq!(
        crate::agent::quota_live::refresh_if_needed(&settings, true).await,
        Some("Unknown")
    );
    assert_eq!(fixture.reads(), 4);
    assert!(ledger.snapshot(id, Default::default(), 0).is_none());
}

#[tokio::test]
async fn expired_passive_grant_does_not_signal_ready() {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("{\"exp\":1}");
    let json = serde_json::to_string(&CodexTokens {
        access_token: format!("fake.{payload}.fake"),
        refresh_token: "synthetic".into(),
        ..Default::default()
    })
    .unwrap();
    assert_passive_entries(Guard::new(Some(json))).await;
}

#[tokio::test]
async fn endpoint_observation_never_uses_interactive_broker_or_migrates() {
    let fixture = Guard::new(None);
    let key = "test.synthetic.no-such-key";
    assert!(crate::secrets::passive_key(key).is_err());
    assert!(crate::commands::models::catalog_key(key.into())
        .await
        .is_err());
    assert_eq!(fixture.reads(), 2);
}

#[tokio::test]
async fn passive_success_keeps_a_valid_grant() {
    let json = serde_json::to_string(&CodexTokens {
        access_token: "synthetic".into(),
        last_refresh: now_secs(),
        ..Default::default()
    })
    .unwrap();
    let fixture = Guard::new(Some(json));
    let (token, _, _) = passive_access_token_snapshot().await.unwrap();
    assert_eq!(token, "synthetic");
    assert_eq!(fixture.reads(), 1);
}

#[test]
fn device_cache_never_keeps_refresh_tokens() {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!(r#"{{"exp":{}}}"#, now_secs() + 3600));
    let mut t = CodexTokens {
        access_token: format!("fake.{payload}.fake"),
        id_token: "synthetic-id".into(),
        refresh_token: "synthetic-refresh".into(),
        ..Default::default()
    };
    let cache = cacheable_access(&serde_json::to_string(&t).unwrap()).unwrap();
    assert!(!cache.contains("synthetic-refresh") && !cache.contains("synthetic-id"));
    t.access_token = "unknown-expiry".into();
    assert!(cacheable_access(&serde_json::to_string(&t).unwrap()).is_none());
    let past = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"exp":1}"#);
    t.access_token = format!("fake.{past}.fake");
    assert!(cacheable_access(&serde_json::to_string(&t).unwrap()).is_none());
}

#[tokio::test]
async fn dot026c_active_chat_uses_valid_access_after_passive_miss() {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        format!(r#"{{"exp":{}}}"#, now_secs() + 3600),
    );
    let token = format!("synthetic.{payload}.fake");
    let json = serde_json::to_string(&CodexTokens {
        access_token: token.clone(),
        account_id: Some("synthetic".into()),
        ..Default::default()
    }).unwrap();
    let fixture = Guard::device_hit(json);
    fixture.while_busy(|| assert!(cached_grant().is_none()));
    assert_eq!(valid_access_token().await.unwrap(), (token, Some("synthetic".into())));
    assert_eq!(fixture.reads(), 0);
}
