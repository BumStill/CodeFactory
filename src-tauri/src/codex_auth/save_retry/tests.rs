// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::agent::auth_recovery::{AuthCapabilityProbe, AuthObservationSource};

fn synthetic(exp: i64) -> CodexTokens {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{exp}}}"));
    CodexTokens { access_token: format!("fake.{payload}.fake"), ..Default::default() }
}

fn reply_with(session: &str, id: Option<&str>) -> bool {
    retry_login_save(session.into(), "重试".into(), id.map(str::to_owned))
}
fn reply(session: &str) -> bool {
    let id = REPLIES.lock().unwrap().get(session).map(|slot| slot.prompt_id.clone());
    reply_with(session, id.as_deref())
}

#[tokio::test]
async fn delayed_reply_cannot_consume_replacement_wait() {
    let session = "synthetic-rearmed";
    let mut prompts = 0;
    let mut attempts = 0;
    let mut saved = None;
    let mut resumed = 0;
    let mut previous = None;
    conversation(session, None, |message, id| {
        if message == SAVED { resumed += 1; }
        if message != FAILED { assert!(id.is_none()); return; }
        prompts += 1;
        let current = id.unwrap();
        assert!(!reply_with(session, None));
        assert!(!reply_with(session, Some("")));
        if let Some(old) = previous.replace(current.to_owned()) {
            assert_ne!(old, current);
            assert!(!reply_with(session, Some(&old)), "delayed copy of first IPC consumed second wait");
        }
        assert!(reply_with(session, id));
        assert!(!reply_with(session, id));
    }, || {
        attempts += 1;
        std::future::ready(if attempts == 1 { (Outcome::Failed, None) }
            else { (Outcome::Ready, Some(synthetic(now_secs() + 3600))) })
    }, &mut saved).await.unwrap();
    assert!(saved.is_some());
    assert_eq!((prompts, attempts, resumed), (2, 2, 1));
    assert!(!reply_with(session, previous.as_deref()));
    let mut next = None;
    conversation(session, None, |message, id| {
        if message == FAILED {
            assert!(!reply_with(session, previous.as_deref()));
            assert!(reply_with(session, id));
        }
    }, || std::future::ready((Outcome::Ready, Some(synthetic(now_secs() + 3600)))), &mut next).await.unwrap();
    assert!(next.is_some());
}

#[test]
fn fresh_read_after_unknown_never_rewrites_or_assumes_success() {
    let mut r = Rotation { grant: synthetic(now_secs() + 3600), rejected: true, revision: 1 };
    let json = serde_json::to_string(&r.grant).unwrap();
    assert_eq!(verify(&mut r, |_| LoginSave::Rejected, || panic!()), Outcome::Failed);
    assert_eq!(verify(&mut r, |_| LoginSave::Unknown, || panic!()), Outcome::Unknown);
    assert_eq!(verify(&mut r, |_| panic!(), || Err(AppError::Other("fake".into()))), Outcome::Unknown);
    assert_eq!(verify(&mut r, |_| panic!(), || Ok(Some("other".into()))), Outcome::Unknown);
    assert_eq!(verify(&mut r, |_| panic!(), || Ok(Some(json))), Outcome::Ready);
    assert_eq!(verify(&mut r, |_| panic!(), || Ok(None)), Outcome::Expired);
    r.grant = synthetic(now_secs() - 1);
    assert_eq!(verify(&mut r, |_| panic!(), || panic!()), Outcome::Expired);
}

#[tokio::test]
async fn two_waiters_only_one_resumes_even_with_old_observer_and_duplicates() {
    use crate::agent::objective::{CreateObjective, ObjectiveKind, ObjectiveStore, RecoveryDomain};
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    crate::agent::objective::ensure_schema(&pool).await.unwrap();
    let store = ObjectiveStore::new(pool.clone());
    for id in ["a", "b"] {
        store.create(CreateObjective { id:id.into(), kind:ObjectiveKind::Informational, session_id:Some(id.into()), root_turn_id:Some(format!("root-{id}")), domain:RecoveryDomain::Chat, requested_acceptance:"continue".into(), created_surface:"test".into() }).await.unwrap();
    }
    let start = |session: &'static str| tokio::spawn(async move {
        let mut notices = Vec::new();
        let mut saved = None;
        conversation(session, None, |s, _| notices.push(s.to_string()), || async {
            tokio::task::yield_now().await;
            (Outcome::Ready, Some(synthetic(now_secs() + 3600)))
        }, &mut saved).await.unwrap();
        assert!(saved.is_some());
        notices
    });
    let a = start("a");
    let b = start("b");
    tokio::task::yield_now().await;
    assert!(!reply("normal"));
    let a_id = REPLIES.lock().unwrap()["a"].prompt_id.clone();
    assert!(!reply_with("b", Some(&a_id)));
    assert!(!retry_login_save("a".into(), "请重试".into(), Some(a_id)));
    let (observation, _) = tokio::join!(observe_chatgpt_auth_capability(&pool, AuthObservationSource::Callback, AuthCapabilityProbe::Ready { identity_material: b"synthetic" }), async {
        assert!(reply("a"));
        assert!(!reply("a"));
    });
    assert_eq!(observation.unwrap().queued_objectives, 0);
    assert_eq!(a.await.unwrap(), [FAILED, "重试", SAVED]);
    assert!(!b.is_finished());
    assert!(!reply("a"));
    assert!(reply("b"));
    assert_eq!(b.await.unwrap(), [FAILED, "重试", SAVED]);
}

#[tokio::test]
async fn unknown_returns_normal_error_without_another_wait() {
    let id = "unknown-readback";
    let mut notices = Vec::new();
    let mut saved = None;
    let result = conversation(id, None, |s, _| {
        notices.push(s.to_owned());
        if s == FAILED { assert!(reply(id)); }
    }, || std::future::ready((Outcome::Unknown, None)), &mut saved).await;
    assert!(matches!(result, Err(AppError::Other(ref e)) if e == UNKNOWN));
    assert_eq!(notices, [FAILED, "重试"]);
    assert!(saved.is_none() && !reply(id));
}

#[tokio::test]
async fn bounds_rejected_writes_and_preserves_cancel_and_expiry() {
    for (id, outcome, count) in [("bound", Outcome::Failed, 3), ("expired", Outcome::Expired, 1)] {
        let mut calls = 0;
        let mut saved = None;
        let mut notices = vec![];
        let run = conversation(id, None, |s, _| {
            notices.push(s.to_owned());
            if s == FAILED { reply(id); }
        }, || {
            calls += 1;
            std::future::ready((if outcome == Outcome::Expired { Outcome::Expired } else { Outcome::Failed }, None))
        }, &mut saved).await;
        assert!(run.is_err() && saved.is_none() && !reply(id));
        assert_eq!(calls, count);
        assert!(!notices.iter().any(|s| s == SAVED));
        assert_eq!(notices, [FAILED, "重试"].repeat(count));
        if count == 1 { assert_eq!(run.unwrap_err().to_string(), auth_expired_error().to_string()); }
    }
    let mut saved = None;
    assert!(conversation("cancel", Some(&AtomicBool::new(true)), |_, _| {}, || async { panic!() }, &mut saved).await.is_err());
    assert!(!reply("cancel"));
}
