// SPDX-License-Identifier: Apache-2.0
use super::*;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tokio::sync::{Mutex, Notify};

pub(super) static CATALOG_FLIGHT: Mutex<()> = Mutex::const_new(());
static MODEL_ERROR: Notify = Notify::const_new();

pub(crate) fn signal_model_error(message: &str) {
    let text = message.to_ascii_lowercase();
    if [
        "model_not_found",
        "unsupported_model",
        "model_not_supported",
        "unknown_model",
        "unknown model",
        "unsupported model",
        "model not found",
        "no such model",
    ]
    .iter()
    .any(|s| text.contains(s))
        || (text.contains("model")
            && (text.contains("does not exist") || text.contains("model is not supported")))
    {
        MODEL_ERROR.notify_one();
    }
}

pub(crate) fn start_catalog_refresh(app: tauri::AppHandle) {
    tauri::async_runtime::spawn(async move {
        loop {
            // On macOS the passive snapshot itself checks the grant. Avoid a
            // second Keychain lookup for the same background catalog refresh.
            if cfg!(target_os = "macos") || !matches!(current_account(), Ok(None)) {
                let _ = refresh_catalog_for(&app, RefreshOrigin::Background).await;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(6 * 3600)) => {},
                _ = MODEL_ERROR.notified() => {},
            }
        }
    });
}

fn commit_catalog(
    current: &mut Settings,
    fetched: Result<Vec<CustomModel>>,
    save: impl FnOnce(&Settings) -> Result<()>,
) -> Result<Value> {
    let models = fetched?;
    if models.is_empty() {
        return Err(AppError::Other("Empty catalog".into()));
    }
    let before: BTreeSet<_> = current
        .endpoints
        .get(CHATGPT_ENDPOINT_KEY)
        .into_iter()
        .flat_map(|ep| &ep.custom_models)
        .map(|m| &m.id)
        .collect();
    let after: BTreeSet<_> = models.iter().map(|m| &m.id).collect();
    let diff = json!({"added": after.difference(&before).collect::<Vec<_>>(), "removed": before.difference(&after).collect::<Vec<_>>()});
    let mut next = current.clone();
    apply_codex_models_to_settings(&mut next, models);
    save(&next)?;
    *current = next;
    Ok(diff)
}

enum RefreshOrigin { Background, Explicit }

pub(crate) async fn refresh_catalog(app: &tauri::AppHandle) -> Result<Value> {
    refresh_catalog_for(app, RefreshOrigin::Explicit).await
}

async fn refresh_catalog_for(app: &tauri::AppHandle, origin: RefreshOrigin) -> Result<Value> {
    let _flight = CATALOG_FLIGHT
        .try_lock()
        .map_err(|_| AppError::Other("Catalog refresh in progress".into()))?;
    let result = async {
        let state = app
            .try_state::<AppState>()
            .ok_or_else(|| AppError::Other("App starting".into()))?;
        let (token, account, revision) = match origin {
            RefreshOrigin::Background => passive_access_token_snapshot().await?,
            RefreshOrigin::Explicit => valid_access_token_snapshot().await?,
        };
        let models =
            fetch_codex_models(&reqwest::Client::new(), &token, account.as_deref()).await?;
        let _auth = AUTH_MUTATION_LOCK.lock().await;
        if revision != AUTH_REVISION.load(Ordering::SeqCst) {
            return Err(auth_expired_error());
        }
        let mut current = state.settings.write().await;
        let snapshot = CatalogFetch {
            auth_revision: revision,
            models: models.clone(),
        };
        let diff = commit_catalog(&mut current, Ok(models), settings_config::save)?;
        *LAST_CATALOG_FETCH.lock().await = Some(snapshot);
        Ok(diff)
    }
    .await;
    if result.is_err() {
        tracing::warn!("ChatGPT catalog refresh failed; retaining previous catalog");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn m334_catalog_commits_only_success_and_preserves_selection() {
        let model = |slug| {
            parse_codex_models(
                &json!({"models":[{"slug":slug,"visibility":"list","supported_in_api":true}]})
                    .to_string(),
            )
            .unwrap()
            .remove(0)
        };
        let mut settings = Settings::default();
        apply_codex_models_to_settings(&mut settings, vec![model("keep"), model("old")]);
        let before = serde_json::to_value(&settings).unwrap();
        assert!(commit_catalog(
            &mut settings,
            Err(AppError::Other("network".into())),
            |_| panic!()
        )
        .is_err());
        assert!(
            commit_catalog(&mut settings, Ok(vec![model("other")]), |_| Err(
                AppError::Other("disk".into())
            ))
            .is_err()
        );
        assert_eq!(serde_json::to_value(&settings).unwrap(), before);
        let diff = commit_catalog(&mut settings, Ok(vec![model("new"), model("keep")]), |_| {
            Ok(())
        })
        .unwrap();
        assert_eq!(diff, json!({"added":["new"],"removed":["old"]}));
        assert_eq!(settings.default_model, "keep");
        assert_eq!(
            settings.endpoints[CHATGPT_ENDPOINT_KEY]
                .active_model
                .as_deref(),
            Some("keep")
        );
    }
}
