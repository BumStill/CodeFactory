// SPDX-License-Identifier: Apache-2.0
//! Advisory presentation receipts only. An explicit declaration and an observed
//! new file are not proof of the writer PID. Never use these for permissions,
//! mutation recovery, replay suppression or sending file contents to a model.
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, Metadata, OpenOptions};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{self, Read};
use std::ops::RangeInclusive;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

pub(super) const LIMIT: usize = 8;
const TOTAL_BYTES: u64 = 256 * 1024 * 1024;

type Identity = (u64, u64, Option<SystemTime>);

fn identity(meta: &Metadata) -> Identity {
    // On Windows dev/ino must come from a handle, not a path lookup.
    (meta.dev(), meta.ino(), meta.created().ok().map(|t| t.into_std()))
}

fn timestamps_match(
    window: &RangeInclusive<SystemTime>,
    created: Option<SystemTime>,
    modified: SystemTime,
) -> bool {
    // Filesystem timestamps can round down by one clock tick. Only allow
    // slack at start: a timestamp past process exit must never earn a link.
    let earliest = window
        .start()
        .checked_sub(Duration::from_millis(20))
        .unwrap_or(*window.start());
    let allowed = earliest..=*window.end();
    !window.is_empty() && allowed.contains(&modified) && created.is_none_or(|t| allowed.contains(&t))
}

fn relative(raw: &str) -> Option<String> {
    if raw.len() > 1024
        || raw
            .chars()
            .any(|c| c.is_control() || matches!(c, ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return None;
    }
    #[cfg(not(windows))]
    if raw.contains('\\') {
        return None;
    }
    let normalized = raw.replace('\\', "/");
    let path = normalized.strip_prefix("./").unwrap_or(&normalized);
    if path.split('/').any(|s| {
        s.is_empty()
            || s.starts_with('.')
            || s.starts_with("~$")
            || s.ends_with([' ', '.'])
            || matches!(
                s.to_ascii_lowercase().as_str(),
                "node_modules" | "target" | "__pycache__" | "tmp" | "temp"
            )
    }) || !super::is_output_document(Path::new(path))
    {
        return None;
    }
    Some(path.to_owned())
}

// Require a real, already existing parent. Reopen every component without
// following links and compare its identity again once the command has ended.
fn parent(root: &Path, relative: &Path) -> Option<(Dir, Vec<Identity>)> {
    let mut dir = Dir::open_ambient_dir(root, cap_std::ambient_authority()).ok()?;
    let mut ids = vec![identity(&dir.dir_metadata().ok()?)];
    for part in relative.parent()?.components() {
        let Component::Normal(name) = part else {
            return None;
        };
        let child = cap_primitives::fs::open_dir_nofollow(&dir.into_std_file(), Path::new(name)).ok()?;
        dir = Dir::from_std_file(child);
        ids.push(identity(&dir.dir_metadata().ok()?));
    }
    Some((dir, ids))
}

pub(super) struct Declared {
    cwd: PathBuf,
    root: PathBuf,
    relative: String,
    parents: Vec<Identity>,
}

impl Declared {
    fn before(cwd: &Path, relative: String) -> Option<Self> {
        let root = cwd.canonicalize().ok()?;
        let path = Path::new(&relative);
        let (dir, parents) = parent(&root, path)?;
        if dir.symlink_metadata(path.file_name()?).err()?.kind() != io::ErrorKind::NotFound {
            return None;
        }
        Some(Self {
            cwd: cwd.to_owned(),
            root,
            relative,
            parents,
        })
    }

    fn open(&self) -> Option<File> {
        let path = Path::new(&self.relative);
        if self.cwd.canonicalize().ok()? != self.root {
            return None;
        }
        let (dir, ids) = parent(&self.root, path)?;
        if ids != self.parents {
            return None;
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        dir.open_with(path.file_name()?, &options).ok()
    }

    fn receipt(&self, window: &RangeInclusive<SystemTime>, left: &mut u64) -> Option<Value> {
        let file = self.open()?;
        let stamp = |f: &File| {
            let m = f.metadata().ok()?;
            if !m.is_file() || m.nlink() != 1 || m.len() == 0 {
                return None;
            }
            Some((identity(&m), m.len(), m.modified().ok()?.into_std()))
        };
        let before @ ((_, _, created), size, modified) = stamp(&file)?;
        if size > crate::clipboard_attachments::MAX_ATTACHMENT_BYTES as u64
            || !timestamps_match(window, created, modified)
        {
            return None;
        }
        *left = left.checked_sub(size)?;
        let mut hash = Sha256::new();
        let mut stream = (&file).take(size + 1);
        if io::copy(&mut stream, &mut hash).ok()? != size || stamp(&file)? != before {
            return None;
        }
        let target = super::super::workspace_path::resolve_existing(&self.root, &self.relative).ok()?;
        if target != self.root.join(&self.relative) || stamp(&self.open()?)? != before {
            return None;
        }
        Some(json!({
            "path": self.relative,
            "target": format!("sha256:{:x}", Sha256::digest(target.as_os_str().as_encoded_bytes())),
            "expected": format!("sha256:{:x}", hash.finalize())
        }))
    }
}

pub(super) async fn prepare(cwd: &Path, paths: Option<&Value>) -> Vec<Declared> {
    let Some(raw) = paths
        .and_then(Value::as_array)
        .filter(|p| !p.is_empty() && p.len() <= LIMIT)
    else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let names: Vec<_> = raw
        .iter()
        .filter_map(|p| relative(p.as_str()?))
        .filter(|s| seen.insert(s.clone()))
        .collect();
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        names
            .into_iter()
            .filter_map(|p| Declared::before(&cwd, p))
            .collect()
    })
    .await
    .unwrap_or_default()
}

pub(super) async fn finish(declared: Vec<Declared>, window: RangeInclusive<SystemTime>) -> Option<Value> {
    tokio::task::spawn_blocking(move || {
        let mut left = TOTAL_BYTES;
        let mut outputs = Vec::new();
        let mut chars = 32;
        for d in declared {
            if let Some(proof) = d.receipt(&window, &mut left) {
                // Do not trigger trajectory's oversize fallback and lose all outputs.
                chars += proof.to_string().chars().count() + 1;
                if chars > crate::trajectory::MAX_RESULT_CHARS {
                    break;
                }
                outputs.push(proof);
            }
        }
        (!outputs.is_empty()).then(|| json!({ "native_outputs": outputs }))
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn dot049l_missing_creation_time_still_requires_fresh_modification_and_strict_cutoff() {
        let opened = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let closed = opened + Duration::from_millis(5);
        let window = opened..=closed;
        let rounded = opened - Duration::from_millis(20);
        let stale = opened - Duration::from_millis(21);
        let later = closed + Duration::from_millis(1);
        assert!(timestamps_match(&window, None, opened));
        assert!(timestamps_match(&window, None, rounded));
        assert!(timestamps_match(&window, Some(rounded), closed));
        for invalid in [stale, later] {
            assert!(!timestamps_match(&window, None, invalid));
            assert!(!timestamps_match(&window, Some(opened), invalid));
            assert!(!timestamps_match(&window, Some(invalid), closed));
        }
        assert!(!timestamps_match(&(closed..=opened), None, opened));
    }

    #[test]
    fn dot049l_receipt_accepts_a_rounded_down_clock_only_for_new_files() {
        let tmp = tempfile::tempdir().unwrap();
        let name = "report.pdf";
        let pending = Declared::before(tmp.path(), name.into()).unwrap();
        fs::write(tmp.path().join(name), b"report").unwrap();
        assert!(Declared::before(tmp.path(), name.into()).is_none());

        // Fix the command window relative to the actual file, without sleeps
        // or depending on the precision of the volume running this test.
        let meta = pending.open().unwrap().metadata().unwrap();
        let modified = meta.modified().unwrap().into_std();
        let created = identity(&meta).2.unwrap_or(modified);
        let first = created.min(modified);
        let last = created.max(modified);
        let opened = first + Duration::from_millis(16);
        let mut left = 128;
        let receipt = pending.receipt(&(opened..=opened.max(last)), &mut left).unwrap();
        assert_eq!(receipt["path"], name);
        assert_eq!(
            receipt["expected"],
            format!("sha256:{:x}", Sha256::digest(b"report"))
        );
        let stale = last + Duration::from_secs(1);
        assert!(pending.receipt(&(stale..=stale), &mut left).is_none());
        let before = first - Duration::from_millis(1);
        assert!(pending.receipt(&(before..=before), &mut left).is_none());
    }

    #[tokio::test]
    async fn dot049l_no_probes_for_undeclared_invalid_or_oversized_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        assert!(prepare(cwd, None).await.is_empty());
        assert!(prepare(cwd, Some(&json!(vec!["note.txt"; LIMIT + 1])))
            .await
            .is_empty());
        for bad in [
            "",
            "tmp/result.pdf",
            "a/.git/doc.md",
            "target/a.csv",
            "a/../outside.doc",
            "/result.md",
            "C:/result.md",
            "out.md:data.txt",
            "node_modules/out.md",
            "program.exe",
            "~$temp.pptx",
            ".codefactory-cache/foo.pdf",
            "x\nb.md",
        ] {
            assert_eq!(relative(bad), None, "{bad:?}");
        }
        assert_eq!(relative("./report.PPTX").as_deref(), Some("report.PPTX"));
        assert!(!cwd.join("missing").exists());
        assert!(prepare(cwd, Some(&json!(["missing/report.pdf"])))
            .await
            .is_empty());
        assert!(!cwd.join("missing").exists());
    }

    #[tokio::test]
    async fn dot049l_rejects_changed_parent_links_oversize_and_late_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path();
        fs::create_dir(cwd.join("out")).unwrap();
        let names = json!([
            "out/deck.pptx",
            "copy.pdf",
            "late.pdf",
            "empty.txt",
            "gone.md",
            "large.csv",
            "link.md"
        ]);
        let pending = prepare(cwd, Some(&names)).await;
        assert_eq!(pending.len(), 7);
        fs::rename(cwd.join("out"), cwd.join("saved")).unwrap();
        fs::create_dir(cwd.join("out")).unwrap();
        fs::write(cwd.join("out/deck.pptx"), "replaced").unwrap();
        fs::write(cwd.join("old"), "old").unwrap();
        fs::hard_link(cwd.join("old"), cwd.join("copy.pdf")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(cwd.join("old"), cwd.join("link.md")).unwrap();
        fs::write(cwd.join("empty.txt"), "").unwrap();
        fs::write(cwd.join("gone.md"), "gone").unwrap();
        fs::remove_file(cwd.join("gone.md")).unwrap();
        fs::write(cwd.join("large.csv"), "four").unwrap();
        let window = SystemTime::UNIX_EPOCH..=SystemTime::now();
        assert!(pending[5].receipt(&window, &mut 3).is_none());
        fs::remove_file(cwd.join("large.csv")).unwrap();
        fs::write(cwd.join("late.pdf"), "post-command").unwrap();
        // A coarse filesystem clock may use the same timestamp for both files.
        let past = SystemTime::UNIX_EPOCH..=SystemTime::UNIX_EPOCH;
        assert!(pending[2].receipt(&past, &mut 128).is_none());
        fs::remove_file(cwd.join("late.pdf")).unwrap();
        assert!(finish(pending, window).await.is_none());
        assert_eq!(fs::read(cwd.join("old")).unwrap(), b"old");
    }
}
