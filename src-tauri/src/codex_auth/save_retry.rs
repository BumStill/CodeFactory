// SPDX-License-Identifier: Apache-2.0
//! A reply releases the existing future, never a new turn or provider request.
use super::*;
use crate::secrets::LoginSave;
use std::sync::Mutex;
use std::collections::HashMap;
use tokio::sync::oneshot;

#[cfg(test)]
mod tests;

const FAILED: &str = "这次没能保存 ChatGPT 登录信息。如果 Mac 已锁定，先解锁，再在这里回复『重试』。";
const SAVED: &str = "登录信息已保存，刚才的任务继续处理。";
pub(super) const UNKNOWN: &str = "ChatGPT 验证失败，请重试";
const MAX_REPLIES: usize = 3;

// There is just one OS account. Keep a rotated grant in memory only, never
// refresh the obsolete OS copy while a write is unresolved. No Debug/serde.
struct Rotation {
    grant: CodexTokens,
    revision: u64,
    rejected: bool,
}
static ROTATION: Mutex<Option<Rotation>> = Mutex::new(None);

fn usable(grant: &CodexTokens) -> bool {
    !grant.access_token.trim().is_empty() && jwt_exp(&grant.access_token).is_some_and(|exp| exp > now_secs())
}

pub(super) fn clear() {
    *ROTATION.lock().unwrap() = None;
}

pub(super) fn persist(grant: CodexTokens) -> Result<CodexTokens> {
    let json = serde_json::to_string(&grant)?;
    let mut slot = ROTATION.lock().unwrap();
    let result = crate::secrets::save_rotation(SECRET_REF, &json);
    if result == LoginSave::Verified { return Ok(grant); }
    if !usable(&grant) { return Err(auth_expired_error()); }
    let revision = AUTH_REVISION.load(Ordering::SeqCst);
    *slot = Some(Rotation { grant, revision, rejected: result == LoginSave::Rejected });
    drop(slot);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(600)).await;
        let mut slot = ROTATION.lock().unwrap();
        if slot.as_ref().is_some_and(|r| r.revision == revision && r.grant.last_refresh <= now_secs() - 600) { *slot = None; }
    });
    Err(AppError::Other(UNKNOWN.into()))
}

#[cfg(target_os = "macos")]
pub(super) fn check_pending_passive() -> Result<()> {
    if ROTATION.try_lock().map_err(|_| super::probe_unknown())?.is_some() {
        return Err(super::probe_unknown());
    }
    Ok(())
}

pub(super) fn check_pending() -> Result<()> {
    let mut slot = ROTATION.try_lock().map_err(|_| AppError::Other(UNKNOWN.into()))?;
    let Some(rotation) = slot.as_mut() else { return Ok(()); };
    if !usable(&rotation.grant) { return Err(auth_expired_error()); }
    if !rotation.rejected && verify(rotation, |_| unreachable!(), || {
        #[cfg(target_os = "macos")]
        { crate::secrets::passive_key(SECRET_REF) }
        #[cfg(not(target_os = "macos"))]
        { crate::secrets::read_login_os(SECRET_REF) }
    }) == Outcome::Ready {
        *slot = None;
        return Ok(());
    }
    Err(AppError::Other(UNKNOWN.into()))
}

// Lock only during a single probe. The user wait never holds the auth lock.
// Another session may already have persisted this rotation: verify the same
// grant afresh instead of rewriting it or accepting a different login.
fn probe(revision: u64, expected: &[u8]) -> (Outcome, Option<CodexTokens>) {
    use sha2::{Digest, Sha256};
    let mut slot = ROTATION.lock().unwrap();
    if AUTH_REVISION.load(Ordering::SeqCst) != revision { return (Outcome::Expired, None); }
    if let Some(rotation) = slot.as_mut() {
        if Sha256::digest(&rotation.grant.access_token).as_slice() != expected { return (Outcome::Expired, None); }
        let result = verify(rotation, |json| crate::secrets::save_login(SECRET_REF, json), || crate::secrets::read_login_os(SECRET_REF));
        if result != Outcome::Ready { return (result, None); }
        if !usable(&rotation.grant) { return (Outcome::Expired, None); }
        return (Outcome::Ready, slot.take().map(|r| r.grant));
    }
    match crate::secrets::read_login_os(SECRET_REF) {
        Err(_) => (Outcome::Unknown, None),
        Ok(value) => match value.and_then(|v| serde_json::from_str::<CodexTokens>(&v).ok()) {
            Some(grant) if usable(&grant) && Sha256::digest(&grant.access_token).as_slice() == expected => (Outcome::Ready, Some(grant)),
            _ => (Outcome::Expired, None),
        }
    }
}

pub(crate) async fn for_chat(session: &str, cancel: Option<&AtomicBool>, report: impl FnMut(&str, Option<&str>)) -> Result<(String, Option<String>)> {
    use sha2::{Digest, Sha256};
    let (revision, expected) = {
        let _guard = AUTH_MUTATION_LOCK.lock().await;
        match valid_tokens_locked().await {
            Ok(grant) => return Ok((grant.access_token, grant.account_id)),
            Err(e) => {
                let slot = ROTATION.lock().unwrap();
                let Some(r) = slot.as_ref().filter(|r| r.rejected && usable(&r.grant)) else { return Err(e); };
                (r.revision, Sha256::digest(&r.grant.access_token))
            }
        }
    };
    let mut saved = None;
    conversation(session, cancel, report, || async {
        let _guard = AUTH_MUTATION_LOCK.lock().await;
        probe(revision, &expected)
    }, &mut saved).await?;
    let grant = saved.ok_or_else(auth_expired_error)?;
    Ok((grant.access_token, grant.account_id))
}

#[derive(Debug, PartialEq)]
enum Outcome { Ready, Failed, Unknown, Expired }

fn verify(rotation: &mut Rotation, save: impl FnOnce(&str) -> LoginSave,
          read: impl FnOnce() -> Result<Option<String>>) -> Outcome {
    if !usable(&rotation.grant) { return Outcome::Expired; }
    let Ok(json) = serde_json::to_string(&rotation.grant) else { return Outcome::Unknown; };
    if rotation.rejected {
        match save(&json) {
            LoginSave::Rejected => return Outcome::Failed,
            LoginSave::Verified => return Outcome::Ready,
            LoginSave::Unknown => { rotation.rejected = false; return Outcome::Unknown; }
        }
    }
    match read() {
        Ok(Some(value)) if value == json => Outcome::Ready,
        Ok(None) => Outcome::Expired,
        _ => Outcome::Unknown,
    }
}

struct ReplySlot {
    prompt_id: String,
    sender: Option<oneshot::Sender<()>>,
}
impl ReplySlot {
    fn new() -> (Self, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        (Self { prompt_id: uuid::Uuid::new_v4().to_string(), sender: Some(tx) }, rx)
    }
}
type Replies = HashMap<String, ReplySlot>;
static REPLIES: Lazy<Mutex<Replies>> = Lazy::new(Default::default);
struct Waiting<'a>(&'a str);
impl Drop for Waiting<'_> {
    fn drop(&mut self) { REPLIES.lock().unwrap().remove(self.0); }
}

#[tauri::command]
pub(crate) fn retry_login_save(session_id: String, text: String, prompt_id: Option<String>) -> bool {
    if text != "重试" { return false; }
    let mut replies = REPLIES.lock().unwrap();
    let Some(slot) = replies.get_mut(&session_id) else { return false; };
    if prompt_id.as_deref() != Some(slot.prompt_id.as_str()) { return false; }
    slot.sender.take().is_some_and(|tx| tx.send(()).is_ok())
}

async fn wait_for_reply(cancel: Option<&AtomicBool>, mut rx: oneshot::Receiver<()>) -> Result<()> {
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) { return Err(AppError::Other("cancelled".into())); }
        tokio::select! {
            result = &mut rx => return result.map_err(|_| auth_expired_error()),
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
}

async fn conversation<F: std::future::Future<Output = (Outcome, Option<CodexTokens>)> + Send>(session: &str, cancel: Option<&AtomicBool>, mut report: impl FnMut(&str, Option<&str>),
    mut attempt: impl FnMut() -> F, saved: &mut Option<CodexTokens>) -> Result<()> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) { return Err(AppError::Other("cancelled".into())); }
    let (mut slot, mut receiver) = ReplySlot::new();
    let mut prompt_id = slot.prompt_id.clone();
    {
        let mut replies = REPLIES.lock().unwrap();
        if replies.contains_key(session) { return Err(AppError::Other(UNKNOWN.into())); }
        replies.insert(session.into(), slot);
    }
    let _registration = Waiting(session);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    report(FAILED, Some(&prompt_id));
    for n in 1..=MAX_REPLIES {
        match tokio::time::timeout_at(deadline, wait_for_reply(cancel, receiver)).await {
            Ok(result) => result?,
            Err(_) => return Err(auth_expired_error()),
        }
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) { return Err(AppError::Other("cancelled".into())); }
        report("重试", None);
        let (outcome, grant) = attempt().await;
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) { return Err(AppError::Other("cancelled".into())); }
        match outcome {
            Outcome::Ready => {
                *saved = Some(grant.filter(usable).ok_or_else(auth_expired_error)?);
                report(SAVED, None); return Ok(());
            }
            Outcome::Expired => return Err(auth_expired_error()),
            Outcome::Failed if n < MAX_REPLIES && tokio::time::Instant::now() < deadline => {}
            Outcome::Failed | Outcome::Unknown => return Err(AppError::Other(UNKNOWN.into())),
        }
        (slot, receiver) = ReplySlot::new();
        prompt_id = slot.prompt_id.clone();
        REPLIES.lock().unwrap().insert(session.into(), slot);
        report(FAILED, Some(&prompt_id));
    }
    unreachable!()
}
