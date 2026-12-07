// SPDX-License-Identifier: Apache-2.0
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tauri::{Manager, State};

use crate::config::settings::{ApiStyle, Endpoint};
use crate::errors::AppError;
use crate::openrouter::types::ModelInfo;
use crate::AppState;

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedCatalog {
    fetched_at_ms: i64,
    models: Vec<ModelInfo>,
}

fn catalog_path(root: &Path, name: &str, endpoint: &Endpoint) -> PathBuf {
    // Do not reuse a catalog when an endpoint name is reassigned to a different
    // provider, and never use endpoint names or URLs as filesystem components.
    let mut hash = Sha256::new();
    for part in [
        name,
        endpoint.base_url.trim_end_matches('/'),
        endpoint.key_ref.as_deref().unwrap_or(""),
    ] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.update([endpoint.api_style.clone() as u8]);
    root.join(format!("{:x}.json", hash.finalize()))
}

async fn read_catalog(path: Option<&Path>) -> Vec<ModelInfo> {
    let Some(path) = path else { return Vec::new() };
    match tokio::fs::read(path).await {
        Ok(bytes) => match serde_json::from_slice::<CachedCatalog>(&bytes) {
            Ok(cached) => cached.models,
            Err(_) => {
                tracing::warn!("Ignoring unreadable model catalog cache");
                Vec::new()
            }
        },
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("Could not read model catalog cache: {:?}", error.kind());
            }
            Vec::new()
        }
    }
}

fn write_catalog(path: &Path, models: Vec<ModelInfo>) -> Result<(), AppError> {
    let root = path
        .parent()
        .expect("catalog files are inside the cache directory");
    std::fs::create_dir_all(root)?;
    let mut temp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(
        &mut temp,
        &CachedCatalog {
            fetched_at_ms: now_ms(),
            models,
        },
    )?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn merge_models(mut custom: Vec<ModelInfo>, remote: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let custom_ids: HashSet<String> = custom.iter().map(|model| model.id.clone()).collect();
    let mut remote: Vec<ModelInfo> = remote
        .into_iter()
        .filter(|model| !custom_ids.contains(&model.id))
        .map(|mut model| {
            if model.pricing.is_none() && model.id.starts_with("gpt-") {
                let rate = crate::agent::openai_api::rate_for_model(&model.id);
                model.pricing = Some(crate::openrouter::types::ModelPricing {
                    prompt: rate.input_usd_per_mtok.to_string(),
                    completion: rate.output_usd_per_mtok.to_string(),
                });
            }
            ModelInfo {
                is_custom: false,
                ..model
            }
        })
        .collect();
    remote.sort_by(|left, right| left.id.cmp(&right.id));
    custom.extend(remote);
    custom
}
pub(crate) fn preferred_openai_model(models: &[ModelInfo], family: &str) -> Option<(String, bool)> {
    let family = family.trim().to_ascii_lowercase();
    let preferred = if family.is_empty() {
        "terra"
    } else {
        family.as_str()
    };
    let mut candidates = models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>();
    candidates.sort_by(|a, b| natural_model_cmp(b, a));
    if let Some(model) = candidates
        .iter()
        .find(|id| id.to_ascii_lowercase().contains(preferred))
    {
        return Some(((*model).to_string(), false));
    }
    for fallback in ["terra", "sol", "gpt-6", "gpt-5.6", "gpt-5"] {
        if let Some(model) = candidates
            .iter()
            .find(|id| id.to_ascii_lowercase().contains(fallback))
        {
            return Some(((*model).to_string(), true));
        }
    }
    candidates.first().map(|id| ((*id).to_string(), true))
}

fn natural_model_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let numeric = |value: &str| {
        value
            .split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .filter_map(|p| p.parse::<u64>().ok())
            .collect::<Vec<_>>()
    };
    numeric(left)
        .cmp(&numeric(right))
        .then_with(|| left.cmp(right))
}

/// Reorder the OpenAI catalog so the preferred family pick comes first (R2).
fn reorder_openai_default(models: &mut Vec<ModelInfo>, family: &str) {
    if let Some((pick, _)) = preferred_openai_model(models, family) {
        if let Some(pos) = models.iter().position(|m| m.id == pick) {
            let model = models.remove(pos);
            models.insert(0, model);
        }
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub enum ModelList {
    Legacy(Vec<ModelInfo>),
    Catalog(ModelCatalog),
}

#[derive(serde::Serialize)]
pub struct ModelCatalog {
    models: Vec<ModelInfo>,
    warning: Option<&'static str>,
}

#[tauri::command]
pub async fn list_models(
    endpoint_name: String,
    cached_only: Option<bool>,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<ModelList, AppError> {
    let (endpoint, family) = {
        let settings = state.settings.read().await;
        let endpoint = settings
            .endpoints
            .get(&endpoint_name)
            .cloned()
            .ok_or_else(|| AppError::Other(format!("Unknown endpoint: {endpoint_name}")))?;
        (endpoint, settings.openai_model_family.clone())
    };
    let cache = app
        .path()
        .app_data_dir()
        .ok()
        .map(|root| catalog_path(&root.join("model-catalog-v1"), &endpoint_name, &endpoint));
    let catalog = list_endpoint_models(
        &endpoint_name,
        &endpoint,
        &family,
        cache.as_deref(),
        cached_only.unwrap_or(false),
        |key_ref| async move {
            crate::credential_broker::CredentialBroker::global()
                .get(&key_ref)
                .await
        },
    )
    .await;
    // Existing desktop dispatch clients consume a plain array.
    Ok(if cached_only.is_some() {
        ModelList::Catalog(catalog)
    } else {
        ModelList::Legacy(catalog.models)
    })
}

async fn list_endpoint_models<F>(
    endpoint_name: &str,
    endpoint: &Endpoint,
    openai_model_family: &str,
    cache: Option<&Path>,
    cached_only: bool,
    get_key: impl FnOnce(String) -> F,
) -> ModelCatalog
where
    F: std::future::Future<
        Output = Result<Option<String>, crate::credential_broker::CredentialError>,
    >,
{
    let configured = endpoint
        .custom_models
        .iter()
        .map(|m| ModelInfo {
            id: m.id.clone(),
            name: m.name.clone().unwrap_or_else(|| m.id.clone()),
            context_length: m.context_length.unwrap_or(0),
            pricing: None,
            supported_parameters: None,
            is_custom: true,
        })
        .collect();

    let (remote, warning) = if endpoint.api_style == ApiStyle::Chatgpt {
        // The OAuth catalog is managed separately and exposed as custom models.
        (Vec::new(), None)
    } else if cached_only {
        (read_catalog(cache).await, None)
    } else {
        match tokio::time::timeout(Duration::from_secs(12), async {
            let key_ref = endpoint
                .key_ref
                .clone()
                .unwrap_or_else(|| format!("codefactory.endpoint.{endpoint_name}"));
            let key = get_key(key_ref)
                .await
                .map_err(|_| "无法读取端点密钥，请检查系统钥匙串或凭据管理器")?
                .unwrap_or_default();
            let client = crate::openrouter::OpenRouterClient::new(&endpoint.base_url, key);
            client.list_models().await.map_err(catalog_failure_reason)
        })
        .await
        {
            Ok(Ok(remote)) => {
                if let Some(path) = cache {
                    let path = path.to_path_buf();
                    let copy = remote.clone();
                    if !matches!(
                        tokio::task::spawn_blocking(move || write_catalog(&path, copy)).await,
                        Ok(Ok(()))
                    ) {
                        tracing::warn!("Could not persist model catalog cache");
                    }
                }
                (remote, None)
            }
            Ok(Err(reason)) => (read_catalog(cache).await, Some(reason)),
            Err(_) => (
                read_catalog(cache).await,
                Some("读取模型目录超时，请检查网络或代理"),
            ),
        }
    };
    let mut models = merge_models(configured, remote);
    if let Some(id) = endpoint
        .active_model
        .as_ref()
        .filter(|id| !id.trim().is_empty())
    {
        if !models.iter().any(|model| &model.id == id) {
            models.push(ModelInfo {
                id: id.clone(),
                name: id.clone(),
                context_length: 0,
                pricing: None,
                supported_parameters: None,
                is_custom: false,
            });
        }
    }
    if endpoint_name == "openai" {
        reorder_openai_default(&mut models, openai_model_family);
    }
    ModelCatalog { models, warning }
}

fn catalog_failure_reason(error: AppError) -> &'static str {
    // Render only local messages, not arbitrary provider bodies or URLs.
    match error {
        AppError::Http(error) => match error.status().map(|status| status.as_u16()) {
            Some(401 | 403) => "API 密钥无效或无权读取目录",
            Some(402) => "模型服务余额不足",
            Some(404 | 405) => "此端点未提供模型目录",
            Some(429) => "模型服务暂时限流",
            Some(_) => "模型服务暂时无法返回目录",
            None => "无法连接模型服务，请检查网络或代理",
        },
        _ => "模型服务返回了无法读取的目录",
    }
}
#[cfg(test)]
mod m286_tests {
    use super::*;
    fn model(id: &str, is_custom: bool) -> ModelInfo {
        ModelInfo {
            id: id.into(),
            name: id.into(),
            context_length: 0,
            pricing: None,
            supported_parameters: None,
            is_custom,
        }
    }

    fn m321_endpoint(base_url: String) -> crate::config::settings::Endpoint {
        serde_json::from_value(serde_json::json!({
            "base_url": base_url,
            "active_model": "selected-model",
            "custom_models": [{"id": "configured-model", "context_length": 32768}]
        }))
        .unwrap()
    }

    async fn m321_models_fixture(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<tokio::net::TcpListener>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            assert!(request.starts_with(b"GET /v1/models HTTP/1.1\r\n"));
            let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.write_all(response.as_bytes()).await.unwrap();
            listener
        });
        (url, server)
    }

    fn m321_assert_configured(models: &[ModelInfo]) {
        assert_eq!(
            models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["configured-model", "selected-model"]
        );
        assert_eq!(models[0].context_length, 32768);
    }

    #[tokio::test]
    async fn m321_remote_failure_without_cache_keeps_configured_models() {
        let (url, server) = m321_models_fixture("401 Unauthorized", r#"{"error":{"message":"Invalid API key","type":"invalid_request_error","code":"invalid_api_key"}}"#).await;
        let result = list_endpoint_models(
            "m321-invalid-key",
            &m321_endpoint(url),
            "terra",
            None,
            false,
            |_| async { Ok(Some("synthetic-invalid-key".into())) },
        )
        .await;
        server.await.unwrap();
        m321_assert_configured(&result.models);
        assert_eq!(result.warning, Some("API 密钥无效或无权读取目录"));
    }

    #[tokio::test]
    async fn m321_key_lookup_failure_keeps_configured_models() {
        let result = list_endpoint_models(
            "m321-unavailable-keychain",
            &m321_endpoint("http://127.0.0.1:1/v1".into()),
            "terra",
            None,
            false,
            |_| async {
                Err(crate::credential_broker::CredentialError {
                    kind: crate::credential_broker::CredentialErrorKind::Unavailable,
                    message: "Synthetic credential store outage".into(),
                })
            },
        )
        .await;
        m321_assert_configured(&result.models);
        assert!(result.warning.unwrap().contains("凭据管理器"));
    }

    #[tokio::test]
    async fn m321_endpoint_without_models_route_keeps_only_configured_models() {
        let (url, server) =
            m321_models_fixture("404 Not Found", r#"{"error":"page not found"}"#).await;
        let result = list_endpoint_models(
            "m321-ollama",
            &m321_endpoint(url),
            "terra",
            None,
            false,
            |_| async { Ok(None) },
        )
        .await;
        server.await.unwrap();
        m321_assert_configured(&result.models);
        assert_eq!(result.warning, Some("此端点未提供模型目录"));
    }

    #[tokio::test]
    async fn m321_next_launch_reads_disk_before_refresh_and_keeps_it_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (url, server) = m321_models_fixture("200 OK", r#"{"object":"list","data":[{"id":"vendor/remote-model","name":"Remote Model","context_length":65536,"pricing":{"prompt":"0.000001","completion":"0.000002"}}]}"#).await;
        let endpoint = m321_endpoint(url);
        let path = catalog_path(dir.path(), "fixture", &endpoint);
        let fresh = list_endpoint_models(
            "fixture",
            &endpoint,
            "terra",
            Some(&path),
            false,
            |_| async { Ok(None) },
        )
        .await;
        let listener = server.await.unwrap();
        assert!(fresh.warning.is_none());
        let persisted: CachedCatalog =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(persisted.fetched_at_ms > 0);
        assert_eq!(persisted.models.len(), 1);
        drop(fresh);

        // No process-local catalog state: a newly resolved cache path suffices.
        let path = catalog_path(dir.path(), "fixture", &endpoint);
        let snapshot = list_endpoint_models(
            "fixture",
            &endpoint,
            "terra",
            Some(&path),
            true,
            |_| async {
                panic!("cached snapshot must not access credentials");
            },
        )
        .await;
        assert_eq!(
            snapshot
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            ["configured-model", "vendor/remote-model", "selected-model"]
        );
        assert_eq!(snapshot.models[1].context_length, 65536);
        let unavailable = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let offline = list_endpoint_models(
            "fixture",
            &endpoint,
            "terra",
            Some(&path),
            false,
            |_| async { Ok(None) },
        )
        .await;
        unavailable.await.unwrap();
        assert_eq!(offline.warning, Some("模型服务暂时无法返回目录"));
        assert_eq!(offline.models.len(), 3);
        assert_eq!(offline.models[1].id, "vendor/remote-model");
        let changed = m321_endpoint("https://another-provider.invalid/v1".into());
        assert_ne!(path, catalog_path(dir.path(), "fixture", &changed));
    }

    #[test]
    fn m286_balanced_prefers_latest_terra_and_falls_back_explicitly() {
        let catalog = vec![
            model("gpt-6.0-terra", false),
            model("gpt-6.1-terra", false),
            model("gpt-6.2-sol", false),
        ];
        assert_eq!(
            preferred_openai_model(&catalog, "terra"),
            Some(("gpt-6.1-terra".into(), false))
        );
        let no_terra = vec![model("gpt-6.1-sol", false), model("gpt-6.2-sol", false)];
        assert_eq!(
            preferred_openai_model(&no_terra, "terra"),
            Some(("gpt-6.2-sol".into(), true))
        );
    }

    #[test]
    fn m286_missing_current_model_repairs_to_catalog_choice() {
        let catalog = vec![model("gpt-6.1-terra", false), model("gpt-6.2-sol", false)];
        let current = "gpt-5";
        let repaired = if catalog.iter().any(|model| model.id == current) {
            (current.to_string(), false)
        } else {
            preferred_openai_model(&catalog, "terra").unwrap()
        };
        assert_eq!(repaired, ("gpt-6.1-terra".into(), false));
    }
}
