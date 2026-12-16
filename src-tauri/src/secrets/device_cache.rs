// SPDX-License-Identifier: Apache-2.0
//! macOS device-bound credential cache. All callers hold FALLBACK_FILE_LOCK.
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::{
    fs,
    io::{self, Read, Write},
};

const MAX: usize = 64 * 1024;
pub(crate) const API: &str = "codefactory.endpoint.openai";
const OAUTH: &str = crate::codex_auth::SECRET_REF;

struct Entry {
    key: PathBuf,
    data: PathBuf,
    context: Vec<u8>,
}
impl Entry {
    fn at(root: &Path, account: &str) -> Option<Self> {
        let label = match account {
            API => "openai",
            OAUTH => "chatgpt",
            _ => return None,
        };
        Some(Self {
            key: root.join("wrapped").join(label),
            data: root.join("cipher").join(label),
            context: format!(
                "v1\0{}\0{}\0{}",
                super::KEYRING_SERVICE,
                account,
                if account == API {
                    "https://api.openai.com/v1"
                } else {
                    crate::codex_auth::CHATGPT_BASE_URL
                }
            )
            .into_bytes(),
        })
    }

    fn retrieve(&self) -> Option<String> {
        let mut blob = read(&self.key)?;
        let data = read(&self.data)?;
        String::from_utf8(codefactory_device_cache::crypt(
            &self.context,
            &data,
            &mut blob,
        )?)
        .ok()
    }
    fn persist(&self, secret: &str) -> Option<()> {
        let mut blob = Vec::new();
        let data = codefactory_device_cache::crypt(&self.context, secret.as_bytes(), &mut blob)?;
        // Every write uses a fresh hardware key. A torn pair fails AEAD verification.
        write(&self.data, &data)?;
        write(&self.key, &blob)?;
        (self.retrieve()?.as_str() == secret).then_some(())
    }
}

fn private(meta: &fs::Metadata, dir: bool) -> bool {
    meta.uid() == unsafe { libc::geteuid() }
        && meta.mode() & 0o077 == 0
        && if dir {
            meta.is_dir()
        } else {
            meta.is_file() && meta.nlink() == 1
        }
}

fn safe_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| private(&m, true))
}

fn read(path: &Path) -> Option<Vec<u8>> {
    if !safe_dir(path.parent()?) {
        return None;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !private(&file.metadata().ok()?, false) {
        return None;
    }
    let mut data = Vec::new();
    file.take(MAX as u64 + 1).read_to_end(&mut data).ok()?;
    (!data.is_empty() && data.len() <= MAX).then_some(data)
}

fn write(path: &Path, bytes: &[u8]) -> Option<()> {
    let dir = path.parent()?;
    if !safe_dir(dir) {
        return None;
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir).ok()?;
    temp.write_all(bytes).ok()?;
    temp.as_file().sync_all().ok()?;
    temp.persist(path).ok()?;
    Some(())
}

fn root() -> io::Result<Option<PathBuf>> {
    let config = dirs::config_dir().ok_or(io::ErrorKind::NotFound)?;
    checked_root(&config.join(if cfg!(debug_assertions) {
        "CodeFactoryDev"
    } else {
        "CodeFactory"
    }))
}

fn checked_root(parent: &Path) -> io::Result<Option<PathBuf>> {
    let meta = match fs::symlink_metadata(parent) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(Some(parent.join("secure-cache-v1")))
}

fn bound(account: &str) -> Option<Entry> {
    use std::ffi::CString;
    let root = root().ok()??;
    let mut item = Entry::at(&root, account)?;
    if !safe_dir(&root) || read(&root.join("enabled"))?.as_slice() != b"v1\n" {
        return None;
    }
    let account = CString::new(account).ok()?;
    let service = CString::new(super::KEYRING_SERVICE).ok()?;
    let fingerprint = super::quiet::without_ui(|| {
        codefactory_device_cache::binding(&service, &account).ok_or(())
    })
    .ok()?;
    item.context.extend_from_slice(&fingerprint);
    Some(item)
}

pub(super) fn lookup(account: &str) -> Option<String> {
    bound(account)?.retrieve()
}

pub(super) fn remember(account: &str, value: &str) {
    let Some(entry) = bound(account) else { return };
    let projected;
    let value = match account {
        API if !value.trim().is_empty() => value,
        OAUTH => {
            let Some(v) = crate::codex_auth::cacheable_access(value) else {
                return;
            };
            projected = v;
            &projected
        }
        _ => return,
    };
    if entry.persist(value).is_none() {
        tracing::warn!("encrypted device cache unavailable; retaining verified OS storage");
    }
}

// Revoke before a credential is replaced or removed, including after opt-out.
// Never follow a symlink when deleting, and never ignore an inaccessible cache.
pub(super) fn invalidate(account: &str) -> io::Result<()> {
    if !matches!(account, API | OAUTH) {
        return Ok(());
    }
    let Some(root) = root()? else { return Ok(()) };
    let Some(entry) = Entry::at(&root, account) else {
        return Ok(());
    };
    if !root.try_exists()? {
        return Ok(());
    }
    if !safe_dir(&root) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    for path in [&entry.key, &entry.data] {
        let parent = path.parent().unwrap();
        if !parent.try_exists()? {
            continue;
        }
        if !safe_dir(parent) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match fs::remove_file(path) {
            Ok(()) => fs::File::open(parent)?.sync_all()?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    #[test]
    fn inaccessible_cache_parent_is_not_a_missing_cache() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("profile");
        assert!(checked_root(&parent).unwrap().is_none());
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            matches!(checked_root(&parent),Err(e) if e.kind()==io::ErrorKind::PermissionDenied)
        );
    }
    #[test]
    fn encrypted_cache_roundtrip_invalidation_and_isolation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for sub in ["", "wrapped", "cipher"] {
            let path = root.join(sub);
            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert!(Entry::at(root, "unrelated").is_none());
        let mut api = Entry::at(root, API).unwrap();
        assert!(api.retrieve().is_none());
        let sample = "synthetic-fixture-not-an-api-key";
        api.persist(sample).unwrap();
        assert_eq!(api.retrieve().as_deref(), Some(sample));
        let first = fs::read(&api.data).unwrap();
        for file in [&api.data, &api.key] {
            let bytes = fs::read(file).unwrap();
            assert!(!bytes.windows(sample.len()).any(|w| w == sample.as_bytes()));
            assert_eq!(fs::metadata(file).unwrap().mode() & 0o777, 0o600);
        }
        api.context.push(1);
        assert!(api.retrieve().is_none());
        api.context.pop();
        api.persist("synthetic-replacement").unwrap();
        fs::write(&api.data, &first).unwrap();
        assert!(api.retrieve().is_none());
        api.persist(sample).unwrap();
        fs::remove_file(&api.key).unwrap();
        assert!(api.retrieve().is_none());
        symlink(&api.data, &api.key).unwrap();
        assert!(api.retrieve().is_none());
    }
}
