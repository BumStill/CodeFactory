// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::agent::auth_recovery::{AuthCapabilityProbe, AuthObservationSource};

fn synthetic(exp: i64) -> CodexTokens {
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{{\"exp\":{exp}}}"));
    CodexTokens { access_token: format!("fake.{payload}.fake"), ..Default::default() }
}

fn reply(session: &str) -> bool { retry_login_save(session.into(), "重试".into()) }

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
        conversation(session, None, |s| notices.push(s.to_string()), || async {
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
    assert!(!retry_login_save("a".into(), "请重试".into()));
    let (observation, _) = tokio::join!(observe_chatgpt_auth_capability(&pool, AuthObservationSource::Callback, AuthCapabilityProbe::Ready { identity_material: b"synthetic" }), async {
        assert!(reply("a"));
        assert!(reply("a"));
    });
    assert_eq!(observation.unwrap().queued_objectives, 0);
    assert_eq!(a.await.unwrap(), [FAILED, "重试", SAVED]);
    assert!(!b.is_finished());
    assert!(!reply("a"));
    assert!(reply("b"));
    assert_eq!(b.await.unwrap(), [FAILED, "重试", SAVED]);
}

#[tokio::test]
async fn bounds_rejected_writes_and_preserves_cancel_and_expiry() {
    for (id, outcome, count) in [("bound", Outcome::Failed, 3), ("expired", Outcome::Expired, 1)] {
        let mut calls = 0;
        let mut saved = None;
        let mut notices = vec![];
        let run = conversation(id, None, |s| {
            notices.push(s.to_owned());
            if s == FAILED { reply(id); }
        }, || {
            calls += 1;
            std::future::ready((if outcome == Outcome::Expired { Outcome::Expired } else { Outcome::Failed }, None))
        }, &mut saved).await;
        assert!(run.is_err() && saved.is_none() && !reply(id));
        assert_eq!(calls, count);
        assert!(!notices.iter().any(|s| s == SAVED));
        if count == 1 { assert_eq!(notices.last().unwrap(), RELOGIN); }
    }
    let mut saved = None;
    assert!(conversation("cancel", Some(&AtomicBool::new(true)), |_| {}, || async { panic!() }, &mut saved).await.is_err());
    assert!(!reply("cancel"));
}
