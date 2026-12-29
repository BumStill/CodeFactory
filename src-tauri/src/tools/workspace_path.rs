// SPDX-License-Identifier: Apache-2.0
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub enum WorkspacePathError {
    Outside {
        requested: String,
        workspace: PathBuf,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl WorkspacePathError {
    pub fn message(&self) -> String {
        match self {
            Self::Outside {
                requested,
                workspace,
            } => format!(
                "Path '{}' is outside the workspace '{}'",
                requested,
                workspace.display()
            ),
            Self::Io { path, source } => format!("Cannot access {}: {source}", path.display()),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Io { path, .. } => Some(path),
            Self::Outside { .. } => None,
        }
    }
}

pub fn resolve_existing(cwd: &Path, requested: &str) -> Result<PathBuf, WorkspacePathError> {
    let workspace = canonicalize_workspace(cwd)?;
    let candidate = candidate_path(cwd, &workspace, requested);

    if !is_inside_workspace(&candidate, &workspace) {
        return Err(outside(requested, workspace));
    }

    let canonical = candidate
        .canonicalize()
        .map_err(|source| WorkspacePathError::Io {
            path: candidate.clone(),
            source,
        })?;

    if !is_inside_workspace(&canonical, &workspace) {
        return Err(outside(requested, workspace));
    }

    Ok(canonical)
}

pub fn resolve_writable(cwd: &Path, requested: &str) -> Result<PathBuf, WorkspacePathError> {
    let workspace = canonicalize_workspace(cwd)?;
    let candidate = candidate_path(cwd, &workspace, requested);

    if !is_inside_workspace(&candidate, &workspace) {
        return Err(outside(requested, workspace));
    }

    if candidate.exists() {
        let canonical = candidate
            .canonicalize()
            .map_err(|source| WorkspacePathError::Io {
                path: candidate.clone(),
                source,
            })?;
        if !is_inside_workspace(&canonical, &workspace) {
            return Err(outside(requested, workspace));
        }
        return Ok(canonical);
    }

    let mut ancestor = candidate.parent().map(Path::to_path_buf);
    while let Some(path) = ancestor {
        if path.exists() {
            let canonical = path
                .canonicalize()
                .map_err(|source| WorkspacePathError::Io {
                    path: path.clone(),
                    source,
                })?;
            if !is_inside_workspace(&canonical, &workspace) {
                return Err(outside(requested, workspace));
            }
            return Ok(candidate);
        }
        ancestor = path.parent().map(Path::to_path_buf);
    }

    Err(WorkspacePathError::Io {
        path: candidate,
        source: io::Error::new(io::ErrorKind::NotFound, "no existing parent directory"),
    })
}

fn canonicalize_workspace(cwd: &Path) -> Result<PathBuf, WorkspacePathError> {
    cwd.canonicalize().map_err(|source| WorkspacePathError::Io {
        path: cwd.to_path_buf(),
        source,
    })
}

// Only map alternate spellings of the already selected root. Never probe an
// arbitrary outside path to decide whether it might alias an allowed target.
// Callers still verify the physical target or its existing parent.
pub(crate) fn selected_relative<'a>(root: &Path, requested: &'a Path) -> Option<&'a Path> {
    if !root.is_absolute() || !requested.is_absolute() {
        return None;
    }
    let suffix = |dir: &Path| {
        requested
            .strip_prefix(dir)
            .ok()
            .filter(|path| path.components().all(|c| matches!(c, Component::Normal(_))))
    };
    let relative = suffix(root);
    // Windows canonicalize() returns a verbatim root. A model can pass
    // the ordinary drive/UNC spelling even if cwd was already canonical.
    #[cfg(windows)]
    let relative = relative.or_else(|| ordinary_root(root).as_deref().and_then(suffix));
    relative
}

fn candidate_path(cwd: &Path, workspace: &Path, requested: &str) -> PathBuf {
    let requested = Path::new(requested);
    let absolute = if requested.is_absolute() {
        if let Some(relative) =
            selected_relative(cwd, requested).or_else(|| selected_relative(workspace, requested))
        {
            return workspace.join(relative);
        }
        requested.to_path_buf()
    } else {
        workspace.join(requested)
    };
    normalize_lexically(&absolute)
}

#[cfg(windows)]
fn ordinary_root(workspace: &Path) -> Option<PathBuf> {
    use std::path::Prefix;
    let Component::Prefix(root) = workspace.components().next()? else {
        return None;
    };
    let path = workspace.to_str()?.strip_prefix(r"\\?\")?;
    match root.kind() {
        Prefix::VerbatimDisk(_) => Some(PathBuf::from(path)),
        Prefix::VerbatimUNC(..) => {
            Some(PathBuf::from(format!(r"\\{}", path.strip_prefix(r"UNC\")?)))
        }
        _ => None,
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

fn is_inside_workspace(path: &Path, workspace: &Path) -> bool {
    path.starts_with(workspace)
}

fn outside(requested: &str, workspace: PathBuf) -> WorkspacePathError {
    WorkspacePathError::Outside {
        requested: requested.to_string(),
        workspace,
    }
}

#[cfg(all(test, windows))]
#[test]
fn dot049_verbatim_workspace_accepts_only_its_ordinary_drive_or_share() {
    for (root, plain) in [
        (r"\\?\C:\项目", r"C:\项目"),
        (r"\\?\UNC\host\share\项目", r"\\host\share\项目"),
    ] {
        let root = Path::new(root);
        let name = Path::new(r"文档\报告.pptx");
        assert_eq!(
            selected_relative(root, &Path::new(plain).join(name)),
            Some(name)
        );
        for outside in [
            format!(r"{plain}\..\报告.pptx"),
            format!(r"{plain}副本\报告.pptx"),
            r"D:\项目\报告.pptx".into(),
            r"\\host\other\项目\报告.pptx".into(),
        ] {
            assert!(selected_relative(root, Path::new(&outside)).is_none());
        }
    }
}
