// SPDX-License-Identifier: Apache-2.0
//! OS credential store backed secrets.
//!
//! Older CodeFactory builds wrote API keys to `CodeFactory/keys.json`.
//! That file is now treated as a legacy import source only: reads migrate
//! matching entries into the OS credential store and then remove the
//! plaintext legacy entry.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use once_cell::sync::Lazy;

#[cfg(not(debug_assertions))]
const KEYRING_SERVICE: &str = "com.codefactory.app";
#[cfg(debug_assertions)]
const KEYRING_SERVICE: &str = "com.codefactory.app.dev";

static FALLBACK_FILE_LOCK: Lazy<Mutex<()>> = Lazy::new(|| Mutex::new(()));

fn secret_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(if cfg!(debug_assertions) {
            "CodeFactoryDev"
        } else {
            "CodeFactory"
        })
}

fn legacy_keys_path() -> PathBuf {
    secret_config_dir().join("keys.json")
}

fn fallback_keys_path() -> PathBuf {
    secret_config_dir().join("credentials-fallback.json")
}

fn load_map(path: &Path) -> crate::errors::Result<HashMap<String, String>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(error) => Err(error.into()),
    }
}

fn save_map(path: &std::path::Path, map: &HashMap<String, String>) -> crate::errors::Result<()> {
    if map.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        return Ok(());
    }

    std::fs::create_dir_all(path.parent().unwrap())?;
    let parent = path.parent().unwrap();
    let mut temporary = tempfile::Builder::new()
        .prefix(".credentials-fallback.json.tmp.")
        .tempfile_in(parent)?;
    temporary.write_all(&serde_json::to_vec(map)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn remove_from_map(path: &Path, account: &str) -> crate::errors::Result<()> {
    let mut map = load_map(path)?;
    if map.remove(account).is_some() {
        save_map(path, &map)?;
    }
    Ok(())
}

// The recovery file may contain a rotated key newer than the OS copy. Import
// it before consulting the OS; only remove it after verified persistence.
fn import_key(
    fallback: &Path,
    legacy: &Path,
    account: &str,
    allow_fallback: bool,
    write_verified: impl FnOnce(&str, &str) -> crate::errors::Result<()>,
) -> crate::errors::Result<Option<String>> {
    let recovery = load_map(fallback)?.remove(account);
    let value = match recovery {
        Some(value) => value,
        None => match load_map(legacy)?.remove(account) {
            Some(value) => value,
            None => return Ok(None),
        },
    };
    match write_verified(account, &value) {
        Ok(()) => {
            // Clean the older source first, so cleanup failure cannot expose
            // an older value on the next lookup.
            remove_from_map(legacy, account)?;
            remove_from_map(fallback, account)?;
        }
        Err(_) if allow_fallback => {}
        Err(error) => return Err(error),
    }
    Ok(Some(value))
}

fn store_key(
    fallback: &Path,
    legacy: &Path,
    account: &str,
    value: &str,
    allow_fallback: bool,
    write_verified: impl FnOnce(&str, &str) -> crate::errors::Result<()>,
) -> crate::errors::Result<()> {
    match write_verified(account, value) {
        Ok(()) => {
            remove_from_map(legacy, account)?;
            remove_from_map(fallback, account)
        }
        Err(_) if allow_fallback => {
            let mut map = load_map(fallback)?;
            map.insert(account.to_owned(), value.to_owned());
            save_map(fallback, &map)?;
            remove_from_map(legacy, account)
        }
        Err(error) => Err(error),
    }
}

fn entry(account: &str) -> crate::errors::Result<keyring::Entry> {
    #[cfg(all(test, target_os = "macos"))]
    quiet_fixture::assert_no_real_io();
    keyring::Entry::new(KEYRING_SERVICE, account).map_err(|e| {
        crate::errors::AppError::Other(format!(
            "Could not open OS credential entry for key_ref '{}': {}",
            account, e
        ))
    })
}

fn get_os_key(account: &str) -> crate::errors::Result<Option<String>> {
    match entry(account)?.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(crate::errors::AppError::Other(format!(
            "Could not read OS credential for key_ref '{}': {}",
            account, e
        ))),
    }
}

fn set_os_key(account: &str, value: &str) -> crate::errors::Result<()> {
    entry(account)?.set_password(value).map_err(|e| {
        crate::errors::AppError::Other(format!(
            "Could not save OS credential for key_ref '{}': {}",
            account, e
        ))
    })
}

fn delete_os_key(account: &str) -> crate::errors::Result<()> {
    match entry(account)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(crate::errors::AppError::Other(format!(
            "Could not delete OS credential for key_ref '{}': {}",
            account, e
        ))),
    }
}

#[cfg(target_os = "macos")]
mod quiet;
#[cfg(target_os = "macos")]
mod device_cache;

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod quiet_fixture {
    use std::cell::{Cell, RefCell};

    thread_local! {
        pub(super) static INPUT: RefCell<Option<Option<String>>> = const { RefCell::new(None) };
        pub(super) static DEVICE: RefCell<Option<String>> = const { RefCell::new(None) };
        pub(super) static READS: Cell<usize> = const { Cell::new(0) };
    }

    // Scope to a current-thread async test; never affect other tests or production.
    pub(crate) struct Guard(std::marker::PhantomData<std::rc::Rc<()>>);
    impl Guard {
        pub(crate) fn new(json: Option<String>) -> Self {
            INPUT.with(|input| assert!(input.replace(Some(json)).is_none()));
            READS.set(0);
            Self(std::marker::PhantomData)
        }
        pub(crate) fn device_hit(value: String) -> Self {
            let guard = Self::new(None);
            DEVICE.with(|slot| assert!(slot.replace(Some(value)).is_none()));
            guard
        }
        pub(crate) fn while_busy(&self, probe: impl FnOnce()) {
            let _guard = super::FALLBACK_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            probe();
        }
        pub(crate) fn reads(&self) -> usize { READS.get() }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            INPUT.with(|input| input.replace(None));
            DEVICE.with(|slot| slot.replace(None));
        }
    }
    pub(crate) fn assert_no_real_io() {
        INPUT.with(|input| assert!(input.borrow().is_none(), "unexpected real I/O in credential fixture"));
    }
}

/// Background lookups must never migrate credentials or share a cached denial
/// with the interactive sender. Non-Apple backends keep their existing path.
#[cfg(not(target_os = "macos"))]
pub(crate) fn passive_key(account: &str) -> crate::errors::Result<Option<String>> {
    get_key(account)
}

#[cfg(target_os = "macos")]
pub(crate) fn passive_key(account: &str) -> crate::errors::Result<Option<String>> {
    #[cfg(test)]
    if let Some(json) = quiet_fixture::INPUT.with(|input| input.borrow().clone()) {
        quiet_fixture::READS.with(|reads| reads.set(reads.get() + 1));
        return json.map(Some).ok_or_else(|| crate::errors::AppError::Other("CREDENTIAL_PROBE_UNKNOWN".into()));
    }
    crate::desktop_context::read_secret(|| {
        // Never wait behind an active login/keychain dialog. Interactive reads,
        // mutations and passive reads must not overlap the legacy UI policy.
        let _guard = FALLBACK_FILE_LOCK.try_lock()
            .map_err(|_| crate::errors::AppError::Other("CREDENTIAL_PROBE_UNKNOWN".into()))?;
        quiet::read(KEYRING_SERVICE, account)
            .map_err(|_| crate::errors::AppError::Other("CREDENTIAL_PROBE_UNKNOWN".into()))
    })
}

// Keep cached bearer values out of token rotation and all unbound endpoints.
#[cfg(target_os = "macos")]
pub(crate) fn cached_access(account: &str) -> Option<String> {
    crate::desktop_context::read_secret(|| {
        let Ok(_guard) = FALLBACK_FILE_LOCK.try_lock() else { return Ok(None); };
        Ok(cache_locked(account))
    }).ok().flatten()
}

// Call only after acquiring FALLBACK_FILE_LOCK. A competing passive read
// cannot cause a sender to skip its cache and open an interactive OS dialog.
#[cfg(target_os = "macos")]
fn cache_locked(account: &str) -> Option<String> {
    #[cfg(test)]
    if quiet_fixture::INPUT.with(|input| input.borrow().is_some()) {
        return quiet_fixture::DEVICE.with(|slot| slot.borrow().clone());
    }
    device_cache::lookup(account)
}

pub(crate) fn save_rotation(account: &str, value: &str) -> LoginSave {
    #[cfg(not(target_os = "macos"))]
    { save_login(account, value) }
    #[cfg(target_os = "macos")]
    {
        #[cfg(test)]
        quiet_fixture::assert_no_real_io();
        let mut outcome = LoginSave::Rejected;
        let _ = crate::desktop_context::write_secret(|| {
            let Ok(_guard) = FALLBACK_FILE_LOCK.try_lock() else { return Ok(()) };
            device_cache::invalidate(account)?;
            // Record acceptance before restoring UI policy: a restore error
            // must never cause an already accepted write to be replayed.
            let _ = quiet::without_ui(|| {
                outcome = save_login_with(&fallback_keys_path(), &legacy_keys_path(), account, value, set_os_key, get_os_key);
                Ok(())
            });
            if outcome == LoginSave::Verified { device_cache::remember(account, value); }
            Ok(())
        });
        outcome
    }
}

pub(crate) fn is_official_openai(endpoint: &str, base: &str, account: &str) -> bool {
    cfg!(target_os = "macos") && endpoint == "openai" && base.trim_end_matches('/') == "https://api.openai.com/v1"
        && account == "codefactory.endpoint.openai"
}

#[cfg(all(test,target_os="macos"))]
#[test]
fn encrypted_key_only_binds_to_the_official_preset() {
    let key = device_cache::API;
    assert!(is_official_openai("openai", "https://api.openai.com/v1", key));
    assert!(!is_official_openai("openai", "https://example.invalid/v1", key));
    assert!(!is_official_openai("openai", "https://api.openai.com.example.invalid/v1", key));
    assert!(!is_official_openai("other", "https://api.openai.com/v1", key));
    assert!(!is_official_openai("openai", "https://api.openai.com/v1", "other"));
    assert!(!allow_plaintext(key) && !allow_plaintext(crate::codex_auth::SECRET_REF));
}

pub(crate) fn cached_openai(endpoint: &str, base: &str, account: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    if is_official_openai(endpoint, base, account) {
        return cached_access(account);
    }
    let _ = (endpoint, base, account);
    None
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn dot026c_active_api_rechecks_after_passive_lock_miss() {
    let fixture = quiet_fixture::Guard::device_hit("bound-fixture".to_owned());
    let key = device_cache::API;
    fixture.while_busy(|| {
        assert_eq!(cached_openai("openai", "https://api.openai.com/v1", key), None);
    });
    assert_eq!(get_scoped_key(key, true).unwrap().as_deref(), Some("bound-fixture"));
    assert_eq!(fixture.reads(), 0);
}

fn allow_plaintext(account: &str) -> bool {
    #[cfg(target_os = "macos")]
    if matches!(account, device_cache::API | crate::codex_auth::SECRET_REF) { return false; }
    let _ = account;
    crate::config::settings::plaintext_key_fallback_enabled()
}

pub fn get_key(account: &str) -> crate::errors::Result<Option<String>> {
    crate::desktop_context::read_secret(|| get_key_normal(account, false))
}

pub(crate) fn get_scoped_key(account: &str, official: bool) -> crate::errors::Result<Option<String>> {
    crate::desktop_context::read_secret(|| get_key_normal(account, official))
}

fn get_key_normal(account: &str, _official: bool) -> crate::errors::Result<Option<String>> {
    let _guard = FALLBACK_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(target_os = "macos")]
    if _official && account == device_cache::API {
        if let Some(secret) = cache_locked(account) {
            return Ok(Some(secret));
        }
    }
    #[cfg(all(test, target_os = "macos"))]
    quiet_fixture::assert_no_real_io();
    if let Some(value) = import_key(
        &fallback_keys_path(), &legacy_keys_path(), account,
        allow_plaintext(account), write_verified,
    )? {
        #[cfg(target_os = "macos")]
        if _official && account == device_cache::API {
            device_cache::remember(account, &value);
        }
        return Ok(Some(value));
    }
    let value = get_os_key(account)?;
    #[cfg(target_os = "macos")]
    if account == crate::codex_auth::SECRET_REF || (_official && account == device_cache::API) {
        if let Some(secret) = &value { device_cache::remember(account, secret); }
    }
    Ok(value)
}

pub fn set_key(account: &str, value: &str) -> crate::errors::Result<()> {
    crate::desktop_context::write_secret(|| set_key_normal(account, value, false))
}

pub(crate) fn set_scoped_key(account: &str, value: &str, official: bool) -> crate::errors::Result<()> {
    crate::desktop_context::write_secret(|| set_key_normal(account, value, official))
}

fn set_key_normal(account: &str, value: &str, _official: bool) -> crate::errors::Result<()> {
    #[cfg(all(test, target_os = "macos"))]
    quiet_fixture::assert_no_real_io();
    let _guard = FALLBACK_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let stored = store_key(
        &fallback_keys_path(), &legacy_keys_path(), account, value,
        allow_plaintext(account), write_verified,
    );
    #[cfg(target_os = "macos")]
    cache_saved_api(&stored, account, _official, || device_cache::remember(account, value));
    stored
}

#[cfg(target_os = "macos")]
fn cache_saved_api(
    stored: &crate::errors::Result<()>,
    account: &str,
    official: bool,
    remember: impl FnOnce(),
) {
    // Plaintext fallback is forbidden for this account. Success includes
    // verified OS persistence and cleanup of both legacy maps.
    if stored.is_ok() && official && account == device_cache::API {
        remember();
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn dot026c_only_successful_official_api_writes_warm_the_cache() {
    let key = device_cache::API;
    let rejected = Err(crate::errors::AppError::Other("rejected".into()));
    cache_saved_api(&rejected, key, true, || panic!("unverified"));
    cache_saved_api(&Ok(()), key, false, || panic!("unbound"));
    cache_saved_api(&Ok(()), crate::codex_auth::SECRET_REF, true, || panic!("login"));
    let mut cached = false;
    cache_saved_api(&Ok(()), key, true, || cached = true);
    assert!(cached);
}

fn write_verified(account: &str, value: &str) -> crate::errors::Result<()> {
    #[cfg(target_os = "macos")]
    device_cache::invalidate(account)?;
    set_os_key(account, value)?;
    if get_os_key(account)?.as_deref() != Some(value) {
        return Err(crate::errors::AppError::Other(format!(
            "OS credential read-back mismatch for key_ref '{account}'"
        )));
    }
    Ok(())
}

/// ChatGPT rotation never consults the optional plaintext setting. Only a
/// rejected write is retryable; an accepted but unreadable write is unknown.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LoginSave { Rejected, Unknown, Verified }

fn save_login_with(
    fallback: &Path, legacy: &Path, account: &str, value: &str,
    write: impl FnOnce(&str, &str) -> crate::errors::Result<()>,
    read: impl FnOnce(&str) -> crate::errors::Result<Option<String>>,
) -> LoginSave {
    if write(account, value).is_err() { return LoginSave::Rejected; }
    if !matches!(read(account), Ok(Some(saved)) if saved == value)
        || remove_from_map(legacy, account).is_err()
        || remove_from_map(fallback, account).is_err() {
        return LoginSave::Unknown;
    }
    LoginSave::Verified
}

pub(crate) fn save_login(account: &str, value: &str) -> LoginSave {
    #[cfg(all(test, target_os = "macos"))]
    quiet_fixture::assert_no_real_io();
    let mut outcome = LoginSave::Unknown;
    let result = crate::desktop_context::write_secret(|| {
        let _guard = FALLBACK_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(target_os = "macos")]
        device_cache::invalidate(account)?;
        outcome = save_login_with(&fallback_keys_path(), &legacy_keys_path(), account, value, set_os_key, get_os_key);
        #[cfg(target_os = "macos")]
        if outcome == LoginSave::Verified { device_cache::remember(account, value); }
        Ok(())
    });
    if result.is_err() { LoginSave::Unknown } else { outcome }
}

pub(crate) fn read_login_os(account: &str) -> crate::errors::Result<Option<String>> {
    crate::desktop_context::read_secret(|| {
        let _guard = FALLBACK_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        get_os_key(account)
    })
}

#[test]
fn login_write_failure_is_not_unknown_or_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("keys.json");
    let fallback = dir.path().join("credentials-fallback.json");
    let err = || crate::errors::AppError::Other("synthetic".into());
    let run = |write, read| save_login_with(&fallback, &legacy, "login", "fake", |_, _| write, |_| read);
    assert_eq!(run(Err(err()), Ok(None)), LoginSave::Rejected);
    assert_eq!(run(Ok(()), Err(err())), LoginSave::Unknown);
    assert_eq!(run(Ok(()), Ok(Some("old".into()))), LoginSave::Unknown);
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    assert_eq!(run(Ok(()), Ok(Some("fake".into()))), LoginSave::Verified);
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

pub fn delete_key(account: &str) -> crate::errors::Result<()> {
    crate::desktop_context::write_secret(|| delete_key_normal(account))
}

fn delete_key_normal(account: &str) -> crate::errors::Result<()> {
    let _guard = FALLBACK_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(target_os = "macos")]
    device_cache::invalidate(account)?;
    delete_os_key(account)?;
    remove_from_map(&legacy_keys_path(), account)?;
    remove_from_map(&fallback_keys_path(), account)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn h2_default_settings_disable_plaintext_fallback() {
        let settings = crate::config::settings::Settings::default();
        let mut old = serde_json::to_value(&settings).unwrap();
        old.as_object_mut().unwrap().remove("plaintext_key_fallback");
        assert!(!settings.plaintext_key_fallback);
        assert!(!serde_json::from_value::<crate::config::settings::Settings>(old)
            .unwrap()
            .plaintext_key_fallback);
    }

    #[test]
    fn h2_default_write_does_not_create_plaintext_on_store_failure() {
        let root = tempfile::tempdir().unwrap();
        let fallback = root.path().join("fallback.json");
        let legacy = root.path().join("legacy.json");
        let fail = |_: &str, _: &str| Err(crate::errors::AppError::Other("locked".into()));
        assert!(store_key(&fallback, &legacy, "account", "fixture", false, fail).is_err());
        assert!(!fallback.exists());
        store_key(&fallback, &legacy, "account", "fixture", true, fail).unwrap();
        assert_eq!(load_map(&fallback).unwrap()["account"], "fixture");
    }

    #[test]
    fn h2_upgrade_migrates_usable_credentials_and_preserves_failed_accounts() {
        let root = tempfile::tempdir().unwrap();
        let fallback = root.path().join("fallback.json");
        let legacy = root.path().join("legacy.json");
        save_map(&fallback, &HashMap::from([
            ("working".into(), "current".into()), ("locked".into(), "keep".into()),
        ])).unwrap();
        let mut os = HashMap::from([("working".to_owned(), "stale".to_owned())]);
        for (account, expected) in [("working", "current"), ("locked", "keep")] {
            let migrated = import_key(&fallback, &legacy, account, false, |key, value| {
                if key == "locked" {
                    return Err(crate::errors::AppError::Other("locked".into()));
                }
                os.insert(key.to_owned(), value.to_owned());
                Ok(())
            });
            if account == "locked" {
                assert!(migrated.is_err());
                assert_eq!(load_map(&fallback).unwrap()[account], expected);
            } else {
                assert_eq!(migrated.unwrap().as_deref(), Some(expected));
                assert_eq!(os[account], expected);
                assert!(!load_map(&fallback).unwrap().contains_key(account));
            }
        }
    }

    #[test]
    fn fallback_map_round_trips_with_user_only_permissions() {
        let root = std::env::temp_dir().join(format!("codefactory-secret-test-{}", Uuid::new_v4()));
        let path = root.join("credentials.json");
        let mut map = HashMap::new();
        map.insert("account".to_string(), "secret".to_string());

        save_map(&path, &map).unwrap();
        map.insert("account".to_string(), "updated-secret".to_string());
        save_map(&path, &map).unwrap();

        assert_eq!(
            load_map(&path).unwrap().get("account").map(String::as_str),
            Some("updated-secret")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn empty_fallback_map_removes_the_file() {
        let root = std::env::temp_dir().join(format!("codefactory-secret-test-{}", Uuid::new_v4()));
        let path = root.join("credentials.json");
        save_map(&path, &HashMap::from([("account".into(), "secret".into())])).unwrap();

        save_map(&path, &HashMap::new()).unwrap();

        assert!(!path.exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
