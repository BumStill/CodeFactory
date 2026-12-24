// SPDX-License-Identifier: Apache-2.0
use super::update_safety::{current_app_identity, validate_update_identity};
use crate::{errors::AppError, AppState};
use serde_json::{json, Value};
use sqlx::{Sqlite, Transaction};
use std::{
    fs,
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::PathBuf,
};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use uuid::Uuid;

fn statement(name: &str) -> &'static str {
    include_str!("workspace.sql")
        .split("-- @")
        .filter_map(|p| p.trim().split_once('\n'))
        .find(|p| p.0 == name)
        .expect("workspace SQL")
        .1
}
fn denied() -> AppError {
    AppError::Other("workspace unavailable".into())
}
fn invalid() -> sqlx::Error {
    sqlx::Error::Protocol("workspace generation mismatch".into())
}

// Preparation precedes objective creation. Bind only under the verified supervisor claim.
// Generation is private to this process until the receipt commits.
static FIRST_START: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub(super) fn record_first_start(receipt: &str) {
    if let Ok(mut first) = FIRST_START.lock() {
        *first = Some(receipt.to_owned());
    }
}

#[cfg(test)]
pub(super) fn take_first_start_for_test(id: &str) -> bool {
    let mut first = FIRST_START.lock().unwrap();
    if first.as_deref() != Some(id) {
        return false;
    }
    first.take().is_some()
}

// A normal startup can bind a legacy marker to the fresh receipt, but may
// never touch its WebKit CryptoKey. Only an explicit process launch opts in.
fn legacy_decision(
    eligible: bool,
    first: bool,
    deferred: bool,
    requested: bool,
) -> Option<&'static str> {
    if !eligible {
        return None;
    }
    if requested && (first || deferred) {
        return Some("requested");
    }
    first.then_some("defer")
}

static READY: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
// Both components are native random UUIDs, never frontend paths.
pub(super) async fn bind(
    tx: &mut Transaction<'_, Sqlite>,
    receipt: &str,
    v: &str,
    b: &str,
    now: i64,
) -> Result<(), sqlx::Error> {
    let exists: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='update_workspace'",
    )
    .fetch_one(&mut **tx)
    .await?;
    if exists == 0 {
        return Ok(());
    }
    let expired: Option<String> = sqlx::query_scalar(statement("expire"))
        .bind(now)
        .fetch_optional(&mut **tx)
        .await?;
    let ready = READY.lock().map_err(|_| invalid())?.clone();
    if expired.is_some() && expired == ready {
        return Err(invalid());
    }
    let generation: Option<String> = sqlx::query_scalar(
        "SELECT generation FROM update_workspace WHERE phase='prepared' AND version=? AND build=?",
    )
    .bind(v)
    .bind(b)
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(g) = generation {
        if ready.as_deref() != Some(g.as_str()) {
            // A new process must never attach an abandoned generation to a different install.
            if ready.is_some() {
                return Err(invalid());
            }
            sqlx::query(statement("cancel"))
                .bind(g)
                .execute(&mut **tx)
                .await?;
            return Ok(());
        }
        sqlx::query_scalar::<_, String>(statement("bind"))
            .bind(receipt)
            .bind(g)
            .bind(v)
            .bind(b)
            .bind(now)
            .fetch_one(&mut **tx)
            .await?;
    }
    Ok(())
}
fn private(meta: &fs::Metadata, dir: bool) -> bool {
    meta.uid() == unsafe { libc::geteuid() }
        && meta.mode() & 0o7777 == if dir { 0o700 } else { 0o600 }
        && if dir {
            meta.is_dir()
        } else {
            meta.is_file() && meta.nlink() == 1 && meta.len() <= 100000
        }
}
fn root(base: &std::path::Path) -> Result<PathBuf, AppError> {
    if base.canonicalize().map_err(|_| denied())? != base {
        return Err(denied());
    }
    let root = base.join("update-workspace-v2");
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&root) {
        if e.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(denied());
        }
    }
    if !private(&fs::symlink_metadata(&root).map_err(|_| denied())?, true) {
        return Err(denied());
    }
    Ok(root)
}
fn path(base: &std::path::Path, g: &str) -> Result<PathBuf, AppError> {
    let (owner, id) = g.split_once('.').ok_or_else(denied)?;
    for part in [owner, id] {
        if Uuid::parse_str(part).map_err(|_| denied())?.to_string() != part {
            return Err(denied());
        }
    }
    Ok(root(base)?.join(g))
}
fn label(g: &str, v: &str, b: &str) -> Vec<u8> {
    json!(["CodeFactory/update-workspace/v2", g, v, b])
        .to_string()
        .into_bytes()
}
fn load(base: &std::path::Path, g: &str, v: &str, b: &str) -> Result<Value, AppError> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path(base, g)?)
        .map_err(|_| denied())?;
    if !private(&f.metadata().map_err(|_| denied())?, false) {
        return Err(denied());
    }
    let mut bytes = vec![];
    f.take(100001)
        .read_to_end(&mut bytes)
        .map_err(|_| denied())?;
    let n = u32::from_be_bytes(
        bytes
            .get(..4)
            .ok_or_else(denied)?
            .try_into()
            .map_err(|_| denied())?,
    ) as usize;
    if n == 0 || n > 4096 || bytes.len() <= 4 + n {
        return Err(denied());
    }
    let mut blob = bytes[4..4 + n].to_vec();
    let plain = codefactory_device_cache::crypt(&label(g, v, b), &bytes[4 + n..], &mut blob)
        .ok_or_else(denied)?;
    serde_json::from_slice(&plain).map_err(|_| denied())
}
fn seal(base: &std::path::Path, g: &str, v: &str, b: &str, s: &Value) -> Result<(), AppError> {
    let mut blob = vec![];
    let cipher =
        codefactory_device_cache::crypt(&label(g, v, b), s.to_string().as_bytes(), &mut blob)
            .ok_or_else(denied)?;
    let mut f = tempfile::NamedTempFile::new_in(root(base)?).map_err(|_| denied())?;
    if !private(&f.as_file().metadata().map_err(|_| denied())?, false) {
        return Err(denied());
    }
    f.write_all(&(blob.len() as u32).to_be_bytes())
        .and_then(|_| f.write_all(&blob))
        .and_then(|_| f.write_all(&cipher))
        .and_then(|_| f.as_file().sync_all())
        .map_err(|_| denied())?;
    f.persist_noclobber(path(base, g)?).map_err(|_| denied())?;
    fs::File::open(root(base)?)
        .and_then(|d| d.sync_all())
        .map_err(|_| denied())?;
    if load(base, g, v, b)? != *s {
        return Err(denied());
    }
    Ok(())
}
fn fields(s: &Value, keys: &[&str]) -> bool {
    s.as_object()
        .is_some_and(|m| m.keys().all(|k| keys.contains(&k.as_str())))
}
fn allowed(s: &Value) -> bool {
    let d = &s["draft"];
    let i = &s["input"];
    fields(
        s,
        &[
            "id",
            "model",
            "version",
            "build",
            "saved",
            "draft",
            "input",
            "scrollTop",
        ],
    ) && s["id"].is_string()
        && s["model"].is_string()
        && (d.is_null()
            || (fields(
                d,
                &[
                    "id",
                    "cwd",
                    "anonymous",
                    "modelId",
                    "permissionMode",
                    "text",
                    "firstMessageId",
                ],
            ) && d["anonymous"] == false
                && d["id"] == s["id"]))
        && (i.is_null()
            || (fields(i, &["text", "attachments", "secret", "uploading"])
                && i["secret"] != true
                && i["uploading"] != true
                && i["attachments"].as_array().is_some_and(|a| {
                    a.len() <= 128
                        && a.iter()
                            .all(|x| fields(x, &["id", "path", "name", "sizeBytes"]))
                })))
}
#[cfg(test)]
pub(super) async fn fixture_prepare(pool: &sqlx::SqlitePool, v: &str, b: &str) -> String {
    sqlx::raw_sql(statement("schema"))
        .execute(pool)
        .await
        .unwrap();
    let g = format!("{}.{}", Uuid::new_v4(), Uuid::new_v4());
    sqlx::query(statement("reserve"))
        .bind(&g)
        .bind(v)
        .bind(b)
        .bind(86401_i64)
        .execute(pool)
        .await
        .unwrap();
    *READY.lock().unwrap() = Some(g.clone());
    g
}

#[tauri::command]
pub async fn update_workspace(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, AppState>,
    op: String,
    data: Value,
) -> Result<Value, AppError> {
    if !matches!(
        crate::desktop_context::current(),
        crate::desktop_context::DesktopContext::Normal
    ) || window.label() != "main"
        || window
            .url()
            .map_err(|_| denied())?
            .origin()
            .ascii_serialization()
            .starts_with("https://")
    {
        return Err(denied());
    }
    let url = window.url().map_err(|_| denied())?;
    if url.scheme() != "tauri" || url.host_str() != Some("localhost") {
        return Err(denied());
    }
    let base = app.path().app_data_dir().map_err(|_| denied())?;
    let _admission = state.update_restart_admission.lock().await;
    let db = state.db.read().await;
    let now = chrono::Utc::now().timestamp();
    let mut tx = db.begin().await?;
    for ddl in statement("schema")
        .split(';')
        .filter(|s| !s.trim().is_empty())
    {
        sqlx::query(ddl).execute(&mut *tx).await?;
    }
    let generation = data["generation"].as_str().unwrap_or_default();
    let receipt = data["receipt"].as_str().unwrap_or_default();
    let mut cleanup = None;
    let result = match op.as_str() {
        "prepare" => {
            if !allowed(&data) {
                return Err(denied());
            }
            let v = data["version"].as_str().ok_or_else(denied)?;
            let b = data["build"].as_str().ok_or_else(denied)?;
            validate_update_identity(v, b)?;
            if !state.update_download.lock().await.verified_for(v, b) {
                return Err(denied());
            }
            if state
                .update_restart_reserved
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(denied());
            }
            let owner = Uuid::new_v4();
            let g = format!("{owner}.{}", Uuid::new_v4());
            let previous: Option<String> = sqlx::query_scalar(
                "SELECT generation FROM update_workspace WHERE phase='prepared'",
            )
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(old) = previous {
                sqlx::query(statement("cancel"))
                    .bind(&old)
                    .execute(&mut *tx)
                    .await?;
                if READY.lock().map_err(|_| denied())?.as_deref() == Some(old.as_str()) {
                    cleanup = Some(old);
                }
            }
            sqlx::query_scalar::<_, String>(statement("reserve"))
                .bind(&g)
                .bind(v)
                .bind(b)
                .bind(now + 86400)
                .fetch_one(&mut *tx)
                .await?;
            seal(&base, &g, v, b, &data)?;
            json!(g)
        }
        "cancel" => {
            cleanup = sqlx::query_scalar(statement("cancel"))
                .bind(generation)
                .fetch_optional(&mut *tx)
                .await?;
            Value::Null
        }
        "legacy_recovery" => {
            let (v, b) = current_app_identity(&app)?;
            let eligible: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM update_install_receipts WHERE id=? AND status='applied'
                 AND target_version=? AND target_build=? AND created_at BETWEEN ? AND ?
                 AND objective_id IS NOT NULL AND NOT EXISTS
                 (SELECT 1 FROM update_workspace WHERE receipt=update_install_receipts.id)",
            )
            .bind(receipt)
            .bind(v)
            .bind(b)
            .bind((now - 86400) * 1000)
            .bind((now + 1) * 1000)
            .fetch_one(&mut *tx)
            .await?;
            let mut first = FIRST_START.lock().map_err(|_| denied())?;
            let decision = legacy_decision(
                eligible == 1,
                first.as_deref() == Some(receipt),
                data["deferred"].as_bool() == Some(true),
                std::env::args_os()
                    .skip(1)
                    .any(|a| a == "--restore-legacy-workspace"),
            );
            if decision.is_some() && first.as_deref() == Some(receipt) {
                *first = None;
            }
            json!(decision)
        }
        "claim" => {
            let (v, b) = current_app_identity(&app)?;
            let g: Option<String> = sqlx::query_scalar(statement("claim"))
                .bind(receipt)
                .bind(&v)
                .bind(&b)
                .bind(now)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(g) = g {
                let s = load(&base, &g, &v, &b)?;
                if !allowed(&s) {
                    return Err(denied());
                }
                json!({"generation":g,"snapshot":s})
            } else {
                Value::Null
            }
        }
        "ack" => {
            let (v, b) = current_app_identity(&app)?;
            let g: String = sqlx::query_scalar(statement("claim"))
                .bind(receipt)
                .bind(&v)
                .bind(&b)
                .bind(now)
                .fetch_one(&mut *tx)
                .await?;
            if g != generation || load(&base, &g, &v, &b)?["id"] != data["session"] {
                return Err(denied());
            }
            cleanup = Some(
                sqlx::query_scalar(statement("ack"))
                    .bind(receipt)
                    .bind(&g)
                    .fetch_one(&mut *tx)
                    .await?,
            );
            Value::Null
        }
        _ => return Err(denied()),
    };
    tx.commit().await?;
    if op == "prepare" {
        *READY.lock().map_err(|_| denied())? = result.as_str().map(String::from);
    }
    if op == "cancel" && cleanup.is_some() {
        let mut r = READY.lock().map_err(|_| denied())?;
        if *r == cleanup {
            *r = None;
        }
    }
    if let Some(g) = cleanup {
        if let Ok(p) = path(&base, &g) {
            let _ = fs::remove_file(p);
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cf038c_legacy_needs_both_explicit_request_and_bound_receipt() {
        for requested in [false, true] {
            for first in [false, true] {
                for deferred in [false, true] {
                    assert_eq!(legacy_decision(false, first, deferred, requested), None);
                    let result = legacy_decision(true, first, deferred, requested);
                    assert_eq!(
                        result == Some("requested"),
                        requested && (first || deferred)
                    );
                    assert_eq!(result == Some("defer"), !requested && first);
                }
            }
        }
    }

    #[test]
    fn cf038c_private_files_reject_aliases_and_unsafe_directories() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().canonicalize().unwrap();
        let slot = root(&base).unwrap();
        assert_eq!(slot.metadata().unwrap().mode() & 0o777, 0o700);
        assert!(path(&base, "../escaped").is_err());
        let f = tempfile::NamedTempFile::new_in(&slot).unwrap();
        assert!(private(&f.as_file().metadata().unwrap(), false));
        fs::hard_link(f.path(), slot.join("alias")).unwrap();
        assert!(!private(&f.as_file().metadata().unwrap(), false));
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&base, &alias).unwrap();
        assert!(root(&alias).is_err());
    }

    // Hosted macOS runners may have no Secure Enclave. In that case the
    // independent hardware check must be run with the explicit requirement.
    #[test]
    fn cf038c_native_device_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().canonicalize().unwrap();
        let g = format!("{}.{}", Uuid::new_v4(), Uuid::new_v4());
        let (v, b) = ("2.0.0", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let s = json!({"id":"session","model":"fixture","draft":null,"input":{"text":"private-synthetic-message","attachments":[]},"version":v,"build":b,"saved":1});
        assert!(allowed(&s));
        if codefactory_device_cache::crypt(&label(&g, v, b), b"fixture", &mut vec![]).is_none() {
            assert!(seal(&base, &g, v, b, &s).is_err());
            assert!(!path(&base, &g).unwrap().exists());
            assert!(
                std::env::var_os("CF038C_REQUIRE_DEVICE").is_none(),
                "device unavailable"
            );
            eprintln!("device unavailable, only fail-closed behavior verified");
            return;
        }
        seal(&base, &g, v, b, &s).unwrap();
        assert_eq!(load(&base, &g, v, b).unwrap(), s);
        for (version, build) in [("other", b), (v, "other")] {
            assert!(load(&base, &g, version, build).is_err());
        }
        let p = path(&base, &g).unwrap();
        let mut bytes = fs::read(&p).unwrap();
        assert!(!bytes
            .windows(b"private-synthetic-message".len())
            .any(|s| s == b"private-synthetic-message"));
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&p, bytes).unwrap();
        assert!(load(&base, &g, v, b).is_err());
        eprintln!("device roundtrip and negative controls passed");
    }
}
