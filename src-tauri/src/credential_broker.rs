// SPDX-License-Identifier: Apache-2.0
//! Process-wide, lazy credential access.
//!
//! A Keychain read can outlive an async caller (for example while macOS waits
//! for user authorization). The broker keeps that one blocking read alive,
//! shares it across callers, and caches the typed result so a timeout or denial
//! cannot create a prompt loop on the next turn.

use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, Mutex};

const DEFAULT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialErrorKind {
    Unavailable,
    Store,
}

#[derive(Clone, Debug)]
pub struct CredentialError {
    pub kind: CredentialErrorKind,
    pub message: String,
}

type CredentialResult = Result<Option<String>, CredentialError>;
type Reader = Arc<dyn Fn(&str, bool) -> CredentialResult + Send + Sync>;

enum CredentialSlot {
    Loading(Arc<()>, Vec<oneshot::Sender<CredentialResult>>),
    Ready(CredentialResult),
}

pub struct CredentialBroker {
    slots: Arc<Mutex<HashMap<(String, bool), CredentialSlot>>>,
    reader: Reader,
    timeout: Duration,
    fallback_policy: Option<fn() -> bool>,
    last_fallback_policy: Mutex<Option<bool>>,
}

static GLOBAL: Lazy<Arc<CredentialBroker>> = Lazy::new(|| {
    Arc::new(CredentialBroker {
        fallback_policy: Some(crate::config::settings::plaintext_key_fallback_enabled),
        ..CredentialBroker::new(
        Arc::new(|key_ref, official| {
            crate::secrets::get_scoped_key(key_ref, official).map_err(|error| CredentialError {
                kind: CredentialErrorKind::Store,
                message: error.to_string(),
            })
        }),
        DEFAULT_LOOKUP_TIMEOUT,
        )
    })
});

impl CredentialBroker {
    fn new(reader: Reader, timeout: Duration) -> Self {
        Self {
            slots: Arc::new(Mutex::new(HashMap::new())),
            reader,
            timeout,
            fallback_policy: None,
            last_fallback_policy: Mutex::new(None),
        }
    }

    pub fn global() -> Arc<Self> {
        GLOBAL.clone()
    }

    pub async fn for_endpoint(&self, endpoint: &str, base: &str, key_ref: &str) -> CredentialResult {
        if let Some(value) = crate::secrets::cached_openai(endpoint, base, key_ref) {
            return Ok(Some(value));
        }
        self.get_scoped(key_ref, crate::secrets::is_official_openai(endpoint,base,key_ref)).await
    }

    pub async fn get(&self, key_ref: &str) -> CredentialResult {
        self.get_scoped(key_ref, false).await
    }

    async fn get_scoped(&self, key_ref: &str, official: bool) -> CredentialResult {
        for _ in 0..2 {
            let policy = self.fallback_policy.map(|read| read());
            let result = self.get_under_policy(key_ref, policy, official).await;
            if self.fallback_policy.map(|read| read()) == policy {
                return result;
            }
        }
        Err(CredentialError {
            kind: CredentialErrorKind::Unavailable,
            message: "凭据存储设置正在切换".into(),
        })
    }

    async fn get_under_policy(&self, key_ref: &str, policy: Option<bool>, official: bool) -> CredentialResult {
        // Never share an in-flight, device-bound value with an unbound route.
        let slot_key = (key_ref.to_owned(), official);
        let (receiver, launch) = {
            let mut slots = self.slots.lock().await;
            if let Some(enabled) = policy {
                let mut previous = self.last_fallback_policy.lock().await;
                if previous.replace(enabled).is_some_and(|old| old != enabled) {
                    slots.clear();
                }
            }
            match slots.get_mut(&slot_key) {
                Some(CredentialSlot::Ready(result)) => return result.clone(),
                Some(CredentialSlot::Loading(_, waiters)) => {
                    let (sender, receiver) = oneshot::channel();
                    waiters.push(sender);
                    (receiver, None)
                }
                None => {
                    let (sender, receiver) = oneshot::channel();
                    let lookup = Arc::new(());
                    slots.insert(slot_key.clone(), CredentialSlot::Loading(lookup.clone(), vec![sender]));
                    (receiver, Some(lookup))
                }
            }
        };

        if let Some(lookup) = launch {
            let slots = self.slots.clone();
            let reader = self.reader.clone();
            let lookup_ref = slot_key;
            tokio::spawn(async move {
                let blocking_ref = lookup_ref.0.clone();
                let result = tokio::task::spawn_blocking(move || reader(&blocking_ref, official))
                    .await
                    .unwrap_or_else(|error| {
                        Err(CredentialError {
                            kind: CredentialErrorKind::Store,
                            message: format!("凭据读取任务异常：{error}"),
                        })
                    });
                let waiters = {
                    let mut slots = slots.lock().await;
                    match slots.get_mut(&lookup_ref) {
                        Some(CredentialSlot::Loading(active, waiters)) if Arc::ptr_eq(active, &lookup) => {
                            let waiters = std::mem::take(waiters);
                            // A changed/deleted Keychain item must not be served
                            // from an old Ready slot after its device binding failed.
                            if cfg!(target_os="macos") && lookup_ref.0=="codefactory.endpoint.openai" && result.is_ok() {
                                slots.remove(&lookup_ref);
                            } else {
                                slots.insert(lookup_ref, CredentialSlot::Ready(result.clone()));
                            }
                            waiters
                        }
                        _ => Vec::new(),
                    }
                };
                for waiter in waiters {
                    let _ = waiter.send(result.clone());
                }
            });
        }

        match tokio::time::timeout(self.timeout, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(CredentialError {
                kind: CredentialErrorKind::Store,
                message: "凭据读取任务提前结束".into(),
            }),
            Err(_) => Err(CredentialError {
                kind: CredentialErrorKind::Unavailable,
                message: "凭据读取仍在等待系统授权".into(),
            }),
        }
    }

    pub async fn put(&self, key_ref: &str, value: &str, official: bool) -> Result<(), CredentialError> {
        let write_ref = key_ref.to_string();
        let write_value = value.to_string();
        tokio::task::spawn_blocking(move || crate::secrets::set_scoped_key(&write_ref, &write_value, official))
            .await
            .map_err(|error| CredentialError {
                kind: CredentialErrorKind::Store,
                message: format!("凭据保存任务异常：{error}"),
            })?
            .map_err(|error| CredentialError {
                kind: CredentialErrorKind::Store,
                message: error.to_string(),
            })?;
        self.invalidate(key_ref).await;
        Ok(())
    }

    pub async fn delete(&self, key_ref: &str) -> Result<(), CredentialError> {
        let delete_ref = key_ref.to_string();
        tokio::task::spawn_blocking(move || crate::secrets::delete_key(&delete_ref))
            .await
            .map_err(|error| CredentialError {
                kind: CredentialErrorKind::Store,
                message: format!("凭据删除任务异常：{error}"),
            })?
            .map_err(|error| CredentialError {
                kind: CredentialErrorKind::Store,
                message: error.to_string(),
            })?;
        self.invalidate(key_ref).await;
        Ok(())
    }

    #[allow(dead_code)]
    pub async fn invalidate(&self, key_ref: &str) {
        self.slots.lock().await.retain(|(name, _), _| name != key_ref);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn dot026c_scoped_results_never_fill_unscoped_slots() {
        let broker = CredentialBroker::new(
            Arc::new(|_, official| Ok(official.then(|| "bound-fixture".to_owned()))),
            Duration::from_secs(1),
        );
        let key = "codefactory.endpoint.openai";
        let (official, other) = tokio::join!(biased; broker.get_scoped(key, true), broker.get(key));
        assert_eq!(official.unwrap().as_deref(), Some("bound-fixture"));
        assert_eq!(other.unwrap(), None);
        broker.invalidate(key).await;
        let (other, official) = tokio::join!(biased; broker.get(key), broker.get_scoped(key, true));
        assert_eq!(other.unwrap(), None);
        assert_eq!(official.unwrap().as_deref(), Some("bound-fixture"));
    }

    #[tokio::test]
    async fn concurrent_and_later_reads_share_one_store_lookup() {
        let calls = Arc::new(AtomicUsize::new(0));
        let reader_calls = calls.clone();
        let broker = Arc::new(CredentialBroker::new(
            Arc::new(move |_, _| {
                reader_calls.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(25));
                Ok(Some("secret".into()))
            }),
            Duration::from_secs(1),
        ));
        let mut tasks = Vec::new();
        for _ in 0..20 {
            let broker = broker.clone();
            tasks.push(tokio::spawn(async move { broker.get("deepseek").await }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap().unwrap().as_deref(), Some("secret"));
        }
        assert_eq!(
            broker.get("deepseek").await.unwrap().as_deref(),
            Some("secret")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn timeout_keeps_the_single_lookup_alive_for_the_next_turn() {
        let calls = Arc::new(AtomicUsize::new(0));
        let reader_calls = calls.clone();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let broker = CredentialBroker::new(
            Arc::new(move |_, _| {
                if reader_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    release_rx.lock().unwrap().recv().expect("release fake lookup");
                }
                Ok(Some("secret".into()))
            }),
            Duration::from_millis(10),
        );
        let first = broker.get("deepseek").await;
        release_tx.send(()).expect("fake lookup still owns its receiver");
        assert_eq!(first.unwrap_err().kind, CredentialErrorKind::Unavailable);
        // Wait for the broker to publish completion, not for an assumed
        // amount of wall-clock time to pass on the blocking pool.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(broker.slots.lock().await.get(&("deepseek".to_owned(), false)), Some(CredentialSlot::Ready(_))) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed-out lookup must still publish its result");
        assert_eq!(
            broker.get("deepseek").await.unwrap().as_deref(),
            Some("secret")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[cfg(all(test, target_os = "macos"))]
#[tokio::test]
async fn external_openai_deletion_cannot_reuse_a_ready_secret() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let deleted = AtomicBool::new(false);
    let broker = CredentialBroker::new(Arc::new(move |_, _| {
        Ok((!deleted.swap(true, Ordering::SeqCst)).then(|| "synthetic".to_owned()))
    }), Duration::from_secs(2));
    let account = "codefactory.endpoint.openai";
    assert!(broker.get(account).await.unwrap().is_some());
    assert!(broker.get(account).await.unwrap().is_none());
}
