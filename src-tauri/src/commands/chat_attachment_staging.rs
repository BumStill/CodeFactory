// SPDX-License-Identifier: Apache-2.0
use super::turn_directory;
use crate::agent::thin_restart::{restart_file_proofs, RestartFiles};
use crate::storage::Message;
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const UPLOAD_PATH_LABEL: &str = " — 本地路径: ";

// Match the composer’s document records, not inline paths, image links, or
// arbitrary markdown supplied by the model. The raw path is authoritative;
// verify the paired link using the composer’s escaping, without URL parsing
// that would reinterpret Windows backslashes or the verbatim prefix.
fn document_record(line: &str) -> Option<(&str, &str)> {
    let (prefix, path) = line.rsplit_once(UPLOAD_PATH_LABEL)?;
    let (stem, details) = prefix.rsplit_once("](")?;
    if !stem.starts_with("- [") {
        return None;
    }
    // The composer uses encodeURIComponent, which leaves parentheses
    // unescaped. Also accept old records with the paired %28/%29 escapes.
    // Compare the complete destination; never decode the raw filesystem path.
    let url = format!("file://{path}").replace('<', "%3C").replace('>', "%3E");
    let url = if url.chars().any(char::is_whitespace) {
        format!("<{url}>")
    } else {
        url
    };
    let (destination, size) = details.strip_suffix(')')?.rsplit_once(") (")?;
    if destination != url && destination != url.replace('(', "%28").replace(')', "%29") {
        return None;
    }
    let (amount, unit) = size.split_once(' ')?;
    if !matches!(unit, "KB" | "MB") || amount.parse::<f64>().is_err() {
        return None;
    }
    Some((stem, path))
}

// This only classifies M319 records. Import still requires the exact project
// directory and a no-follow handle. Do not use source existence to decide
// whether an interrupted turn had an attachment.
fn project_record(line: &str) -> Option<(&str, PathBuf)> {
    let (stem, raw) = document_record(line)?;
    let path = native_upload_path(raw);
    let parent = path.parent()?;
    (path.is_absolute()
        && parent.file_name()?.to_str()?.eq_ignore_ascii_case("attachments")
        && parent.parent()?.file_name()?.to_str()?.eq_ignore_ascii_case(".codefactory"))
        .then_some((stem, path))
}

pub(crate) fn has_document_records(content: &str) -> bool {
    content.contains(UPLOAD_PATH_LABEL) && content.lines().any(|line| project_record(line).is_some())
}

fn native_upload_path(raw: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = if raw.starts_with('/') && raw.as_bytes().get(2) == Some(&b':') {
            &raw[1..]
        } else {
            raw
        };
        PathBuf::from(raw.replace('/', "\\"))
    }
    #[cfg(not(windows))]
    PathBuf::from(raw)
}

// The composer path is only a selector. Open the selected file relative to
// the project's upload directory and validate the handle we actually read.
fn open_document(source: &Path, name: &str) -> io::Result<cap_std::fs::File> {
    open_file(source, ".codefactory", "attachments", name)
}

fn open_file(source: &Path, top: &str, sub: &str, name: &str) -> io::Result<cap_std::fs::File> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use cap_primitives::fs::open_dir_nofollow;
    use cap_std::fs::{Dir, OpenOptions};

    let root = Dir::open_ambient_dir(source, cap_std::ambient_authority())?.into_std_file();
    let data = open_dir_nofollow(&root, Path::new(top))?;
    let uploads = Dir::from_std_file(open_dir_nofollow(&data, Path::new(sub))?);
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    uploads.open_with(name, &options)
}

// The persisted descriptor never holds a source path, display name or file bytes.
#[derive(serde::Serialize, serde::Deserialize)]
struct Part {
    nonce: String,
    size: u64,
    digest: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Batch {
    binding: String,
    directory: String,
    parts: Vec<Part>,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unverified document handoff")
}

fn transfer_with(
    mut input: cap_std::fs::File,
    open: impl FnOnce() -> io::Result<Option<fs::File>>,
) -> io::Result<(u64, String)> {
    use cap_fs_ext::MetadataExt;
    use io::Read;

    let before = input.metadata()?;
    if !before.is_file() || before.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a single-link attachment"));
    }
    if before.len() > crate::clipboard_attachments::MAX_ATTACHMENT_BYTES as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "attachment exceeds upload limit"));
    }
    let mut output = open()?;
    let mut hash = Sha256::new();
    let mut remaining = before.len();
    let mut buf = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let len = remaining.min(buf.len() as u64) as usize;
        input.read_exact(&mut buf[..len])?;
        hash.update(&buf[..len]);
        if let Some(file) = output.as_mut() {
            io::Write::write_all(file, &buf[..len])?;
        }
        remaining -= len as u64;
    }
    let after = input.metadata()?;
    if after.len() != before.len() || after.nlink() != 1
        || after.modified().ok() != before.modified().ok()
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "attachment changed while copying"));
    }
    if let Some(file) = output {
        file.set_permissions(before.permissions().into_std(&file)?)?;
    }
    Ok((before.len(), format!("{:x}", hash.finalize())))
}

fn transfer(input: cap_std::fs::File, dest: Option<&Path>) -> io::Result<(u64, String)> {
    transfer_with(input, || {
        // The surrounding TempDir is kept only after the entire message succeeds.
        // Never truncate an existing object or copy beyond the checked length.
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Do not expose partial bytes before restoring the original mode.
            options.mode(0o000);
        }
        dest.map(|path| options.open(path)).transpose()
    })
}

fn copy_document(input: cap_std::fs::File, dest: &Path) -> io::Result<(u64, String)> {
    transfer(input, Some(dest))
}

// Drafts may switch projects after the picker returns. Until submission their
// files belong to the session's application upload directory. Bind only the
// selected upload records; chat text cannot request this copy.
#[tauri::command]
pub(crate) async fn bind_draft_documents(
    app: tauri::AppHandle,
    session_id: String,
    cwd: Option<PathBuf>,
    paths: Vec<PathBuf>,
) -> Result<Vec<PathBuf>, String> {
    use tauri::Manager;
    let data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let home = dirs::home_dir().ok_or_else(|| "home dir not resolvable".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        bind_documents(&data, &home, &session_id, cwd.as_deref(), &paths)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("附件准备失败：{e}"))
}

pub(super) fn create_scoped_dir(root: &Path, components: &[&str]) -> io::Result<cap_std::fs::Dir> {
    use cap_std::fs::Dir;
    let mut dir = Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    for &component in components {
        if let Err(error) = dir.create_dir(component) {
            if error.kind() != io::ErrorKind::AlreadyExists { return Err(error); }
        }
        dir = Dir::from_std_file(cap_primitives::fs::open_dir_nofollow(
            &dir.into_std_file(), Path::new(component),
        )?);
    }
    Ok(dir)
}

fn bind_documents(
    data: &Path, home: &Path, session: &str, cwd: Option<&Path>, paths: &[PathBuf],
) -> io::Result<Vec<PathBuf>> {
    if !uuid::Uuid::parse_str(session).is_ok_and(|id| id.to_string() == session)
        || paths.is_empty() || cwd.is_some_and(|dir| !dir.is_absolute()) {
        return Err(invalid());
    }
    let uploads = data.join("attachments").join(session);
    let selected = paths.iter().map(|path| {
        let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(invalid)?;
        let (timestamp, suffix) = name.split_once('-').ok_or_else(invalid)?;
        let (tag, ext) = suffix.split_once('.').ok_or_else(invalid)?;
        if path.parent() != Some(uploads.as_path())
            || timestamp.is_empty() || !timestamp.bytes().all(|b| b.is_ascii_digit())
            || tag.len() != 8 || !tag.bytes().all(|b| b.is_ascii_hexdigit())
            || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(invalid());
        }
        Ok((ext, open_file(data, "attachments", session, name)?))
    }).collect::<io::Result<Vec<_>>>()?;

    // Same private scratch directory as materialize_draft_session.
    let subdirs: &[&str] = if cwd.is_none() {
        &[".codefactory", "quick", session, ".codefactory", "attachments"]
    } else {
        &[".codefactory", "attachments"]
    };
    let root = cwd.unwrap_or(home);
    let dir = create_scoped_dir(root, subdirs)?;
    let dest = root.join(subdirs.iter().collect::<PathBuf>());
    let mut copied: Vec<PathBuf> = Vec::new();
    for (ext, input) in selected {
        // Never overwrite an existing upload. A retry must not pick up a
        // previous unverified copy merely because its filename matches.
        let file = format!("{}.{}", uuid::Uuid::new_v4().simple(), ext);
        let result = transfer_with(input, || {
            let mut options = cap_std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt;
                options.mode(0o000);
            }
            let out = dir.open_with(&file, &options)?.into_std();
            copied.push(dest.join(&file));
            Ok(Some(out))
        });
        if let Err(error) = result {
            for prior in &copied {
                if let Some(file) = prior.file_name() { let _ = dir.remove_file(file); }
            }
            return Err(error);
        }
    }
    Ok(copied)
}

fn stage_batch(content: &str, source: &Path, workspace: &Path, binding: String)
    -> io::Result<(tempfile::TempDir, Batch)>
{
    let source = source.canonicalize()?;
    let upload_root = source.join(".codefactory/attachments");
    let cache = workspace.canonicalize()?.join(".codefactory-cache");
    if upload_root.canonicalize()? != upload_root {
        return Err(invalid());
    }
    match fs::create_dir(&cache) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if cache.canonicalize()? != cache {
        return Err(invalid());
    }
    let dir = tempfile::Builder::new().prefix("chat-attachments-").tempdir_in(cache)?;
    fs::write(dir.path().join(".gitignore"), "*\n")?;
    let mut batch = Batch {
        binding,
        directory: dir.path().file_name().and_then(|n| n.to_str()).ok_or_else(invalid)?.into(),
        parts: Vec::new(),
    };
    for (_, path) in content.lines().filter_map(project_record) {
        if path.parent().ok_or_else(invalid)?.canonicalize()? != upload_root
            || !fs::symlink_metadata(&path)?.is_file()
            || path.canonicalize()?.parent() != Some(upload_root.as_path())
        {
            return Err(invalid());
        }
        let name = path.file_name().and_then(|name| name.to_str()).ok_or_else(invalid)?;
        let input = open_document(&source, name)?;
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let (size, digest) = copy_document(input, &dir.path().join(format!("{nonce}-{name}")))?;
        batch.parts.push(Part { nonce, size, digest });
    }
    Ok((dir, batch))
}

// Keep the exact original message in SQLite. A resumed turn can only refer
// to the batch it admitted, even if uploads have been replaced or deleted.
fn render(content: &str, workspace: &Path, receipt: Option<&Batch>, outputs: &RestartFiles) -> io::Result<String> {
    let mut rewritten = String::with_capacity(content.len());
    let mut index = 0;
    for segment in content.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\r', '\n']);
        if let Some((stem, path)) = project_record(line) {
            if let Some(batch) = receipt {
                let dir = &batch.directory;
                let part = batch.parts.get(index).ok_or_else(invalid)?;
                if !dir.strip_prefix("chat-attachments-").is_some_and(|s|
                    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
                    || part.nonce.len() != 32 || !part.nonce.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(invalid());
                }
                let original = path.file_name().and_then(|n| n.to_str()).ok_or_else(invalid)?;
                let name = format!("{}-{original}", part.nonce);
                let input = open_file(workspace, ".codefactory-cache", dir, &name)?;
                let (size, digest) = transfer(input, None)?;
                let relative = format!(".codefactory-cache/{dir}/{name}");
                // A verified, in-place native edit supersedes the upload (even
                // if someone has since restored the initial bytes). Still read
                // the same bounded, single-link handle, never a receipt path.
                let target = workspace.canonicalize()?.join(&relative);
                let valid = match outputs.get(&target) {
                    Some(expected) => expected == &format!("sha256:{digest}"),
                    None => size == part.size && digest == part.digest,
                };
                if !valid {
                    return Err(invalid());
                }
                let link = relative.replace('<', "%3C").replace('>', "%3E").replace('(', "%28").replace(')', "%29");
                rewritten.push_str(&format!("{stem}(<{link}>){UPLOAD_PATH_LABEL}{relative}"));
                index += 1;
            } else {
                rewritten.push_str("[历史附件未在当前工作区核验，不能使用]");
            }
            rewritten.push_str(&segment[line.len()..]);
        } else {
            rewritten.push_str(segment);
        }
    }
    if receipt.is_some_and(|b| index != b.parts.len()) {
        return Err(invalid());
    }
    Ok(rewritten)
}

pub(crate) const UNVERIFIED: &str = "无法核验本轮原始附件，已停止执行，请重新上传";
pub(crate) const LEGACY_STEER_REJECTED: &str = "unverified_steer_document";

fn receipt_id(session: &str, objective: &str, id: &str, source: &str, workspace: &str)
    -> serde_json::Result<String>
{
    Ok(format!("chat-documents:{:x}", Sha256::digest(serde_json::to_vec(&(
        session, objective, id, source, workspace,
    ))?)))
}

fn message_binding(key: &str, message: &Message) -> serde_json::Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&(
        key, message.seq, message.revision, &message.content,
    ))?)))
}

// A durable steer is a new message in the live root, not a new root. Keep
// its staged files temporary until its existing queue claim commits.
pub(crate) struct SteerBatch {
    staged: SteerInput,
    capability: crate::agent::TurnCapability,
    directory: String,
    source: String,
    legacy_worktree: Option<String>,
}

enum SteerInput {
    Text,
    Failed,
    Document(tempfile::TempDir, Batch, String),
}

pub(crate) enum PublishedSteer {
    Text,
    Failed,
    Document(tempfile::TempDir, String),
}

pub(crate) fn steer_marker(capability: crate::agent::TurnCapability) -> &'static str {
    use crate::agent::TurnCapability::{StrictReadOnly, ReviewOnly, Implement, Deliver};
    match capability {
        StrictReadOnly | ReviewOnly => "applied_steer_review",
        Implement => "applied_steer_local",
        Deliver => "applied_steer_delivery",
    }
}

impl SteerBatch {
    pub(crate) async fn prepare(
        db: &sqlx::SqlitePool, session: &str, root: &str, run: &str, queue: &str,
        content: &str, cwd: &Path, capability: crate::agent::TurnCapability,
    ) -> anyhow::Result<Option<Self>> {
        let (source, mode): (String, String) = sqlx::query_as("SELECT cwd,delivery_mode FROM sessions WHERE id=?")
            .bind(session).fetch_one(db).await?;
        // A queued correction in the same managed legacy turn can change
        // the ceiling even when the instruction itself has no documents.
        let text_only = !has_document_records(content);
        if text_only && (mode != "legacy" || !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM chat_run_controls r JOIN execution_workspaces w
               ON w.objective_id=r.objective_id AND w.session_id=r.session_id
             JOIN gate_events d ON d.id='turn-directory:'||r.root_turn_id AND d.session_id=r.session_id
             WHERE r.session_id=? AND r.run_instance_id=? AND r.root_turn_id=?)"
        ).bind(session).bind(run).bind(root).fetch_one(db).await?) {
            return Ok(None);
        }
        // Older text-only sessions may have neither a turn binding nor a
        // workspace. A bound executor must never fall back to that route.
        if !text_only && mode == "legacy" && !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM gate_events WHERE id='turn-directory:'||?)
                 OR EXISTS(SELECT 1 FROM chat_run_controls r JOIN execution_workspaces w
                           ON w.objective_id=r.objective_id WHERE r.session_id=? AND r.run_instance_id=?)"
        ).bind(root).bind(session).bind(run).fetch_one(db).await? {
            anyhow::ensure!(Path::new(&source) == cwd);
            return Ok(None);
        }
        let (directory, pending): (String, bool) = sqlx::query_as(
            "SELECT d.content, q.status='pending'
             FROM chat_run_controls r JOIN chat_turn_state t USING(session_id,root_turn_id,objective_id)
             JOIN gate_events d ON d.id='turn-directory:'||r.root_turn_id AND d.session_id=r.session_id
             JOIN pending_steer_messages q ON q.session_id=r.session_id AND q.id=? AND q.content=?
             WHERE r.session_id=? AND r.root_turn_id=? AND r.run_instance_id=? AND d.kind='turn_directory'
               AND json_extract(d.content,'$.objective')=r.objective_id AND r.created_process_instance=?
               AND r.status='active' AND r.cancel_requested_at IS NULL AND r.settled_at IS NULL
               AND t.completed_at IS NULL AND t.terminal_reason IS NULL"
        ).bind(queue).bind(content).bind(session).bind(root).bind(run)
         .bind(crate::agent::objective::current_process_instance()).fetch_one(db).await?;
        let binding: turn_directory::Binding = serde_json::from_str(&directory)?;
        let src = PathBuf::from(&source);
        anyhow::ensure!(turn_directory::identity(&src)? == binding.source);
        anyhow::ensure!(turn_directory::identity(cwd)? == binding.execution);
        if !pending || src == cwd {
            return Ok(None);
        }
        let legacy_worktree = if mode == "legacy" {
            let path: String = sqlx::query_scalar(
                "SELECT worktree_path FROM execution_workspaces WHERE objective_id=? AND session_id=?
                 AND state IN ('active','delivering')"
            ).bind(&binding.objective).bind(session).fetch_one(db).await?;
            anyhow::ensure!(turn_directory::identity(Path::new(&path))? == binding.execution);
            Some(path)
        } else {
            None
        };
        if text_only || capability.is_read_only() {
            // A fresh message has no receipt of its own. Never borrow an
            // older message's copy by path or open a new upload in review.
            // Keep the verified owner for the atomic rejection transaction.
            let staged = if text_only { SteerInput::Text } else { SteerInput::Failed };
            return Ok(Some(Self { staged, capability, directory, source, legacy_worktree }));
        }
        let dst = cwd.to_owned();
        let text = content.to_owned();
        let staged = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let (temp, batch) = stage_batch(&text, &src, &dst, String::new())?;
            let model = render(&text, &dst, Some(&batch), &RestartFiles::new())?;
            Ok((temp, batch, model))
        }).await?;
        // Only a file failure belongs to the accepted instruction. A lost
        // workspace, owner, task or DB transaction must never consume it.
        anyhow::ensure!(turn_directory::identity(Path::new(&source))? == binding.source);
        anyhow::ensure!(turn_directory::identity(cwd)? == binding.execution);
        let staged = match staged {
            Ok((temp,batch,model)) => SteerInput::Document(temp,batch,model),
            Err(_) => SteerInput::Failed,
        };
        Ok(Some(Self { staged, capability, directory, source, legacy_worktree }))
    }

    pub(crate) async fn publish(self, tx: &mut sqlx::SqliteConnection, id: &str)
        -> anyhow::Result<PublishedSteer>
    {
        // The capability marker inserted by persist_steer is authoritative.
        // Recheck its directory, current grant and cancellation after copying.
        let message: Message = sqlx::query_as(
            "SELECT m.* FROM messages m JOIN sessions s ON s.id=m.session_id
             JOIN gate_events e ON e.session_id=m.session_id AND e.message_id=m.id
             JOIN chat_run_controls r ON r.run_instance_id=e.content AND r.session_id=m.session_id
             JOIN objectives o ON o.id=r.objective_id AND o.session_id=r.session_id
             JOIN chat_turn_state t ON t.root_turn_id=r.root_turn_id AND t.session_id=m.session_id
             JOIN gate_events d ON d.id='turn-directory:'||r.root_turn_id AND d.session_id=r.session_id
             JOIN messages root ON root.session_id=m.session_id AND root.id=r.root_turn_id
             WHERE m.id=? AND m.role='user' AND m.seq>root.seq AND s.cwd=? AND d.content=?
               AND ((s.delivery_mode!='legacy' AND ?4 IS NULL) OR
                    (s.delivery_mode='legacy' AND COALESCE(NULLIF(o.resume_cursor,''),o.root_turn_id)=r.root_turn_id
                     AND EXISTS(SELECT 1 FROM execution_workspaces w WHERE w.objective_id=o.id
                        AND w.session_id=s.id AND w.state IN ('active','delivering') AND w.worktree_path=?4)))
               AND d.kind='turn_directory' AND json_extract(d.content,'$.objective')=o.id
               AND e.kind=?5 AND o.revision=r.objective_revision
               AND o.status IN ('active','waiting_system') AND t.terminal_revision IS NULL
               AND t.visible_final_message_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM chat_turn_state n WHERE n.session_id=m.session_id AND n.rowid>t.rowid)
               AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents c
                               WHERE c.session_id=r.session_id AND c.status='requested')"
        ).bind(id).bind(&self.source).bind(&self.directory).bind(&self.legacy_worktree)
            .bind(steer_marker(self.capability)).fetch_one(&mut *tx).await?;
        let (temp, mut batch, model) = match self.staged {
            SteerInput::Text => return Ok(PublishedSteer::Text),
            SteerInput::Failed => return Ok(PublishedSteer::Failed),
            SteerInput::Document(temp,batch,model) => (temp,batch,model),
        };
        let binding: turn_directory::Binding = serde_json::from_str(&self.directory)?;
        let key = receipt_id(&message.session_id, &binding.objective, id, &binding.source, &binding.execution)?;
        batch.binding = message_binding(&key, &message)?;
        sqlx::query("INSERT INTO gate_events(id,session_id,kind,message_id,content,created_at)
                     VALUES (?,?,'chat_documents',?,?,?)")
            .bind(key).bind(&message.session_id).bind(id).bind(serde_json::to_string(&batch)?)
            .bind(message.created_at).execute(tx).await?;
        Ok(PublishedSteer::Document(temp, model))
    }
}

pub(super) struct Handoff<'a> {
    pub db: &'a sqlx::SqlitePool,
    pub turn: turn_directory::Turn<'a>,
    pub run: &'a str,
    pub entry: turn_directory::Entry,
    pub outputs: Option<&'a RestartFiles>,
}

impl Handoff<'_> {
    pub async fn stage(&self, message: &Message, source: &Path, workspace: &Path, historical: bool)
        -> anyhow::Result<String>
    {
        let root = self.turn.root;
        let session = self.turn.session;
        let steer = !historical && message.id != root;
        anyhow::ensure!(message.session_id == session && (!historical || message.id != root));
        if steer {
            anyhow::ensure!(self.entry == turn_directory::Entry::Resume
                && message.completion_state.as_deref() == Some("applied_steer"));
        }
        // Scope the key to the receiving task and both directory identities.
        // A different worktree cannot reuse caches from an earlier task.
        let key = receipt_id(session, self.turn.objective, &message.id,
            &turn_directory::identity(source)?, &turn_directory::identity(workspace)?)?;
        let lookup = || async {
            sqlx::query_as::<_,(String,String,Option<String>,String)>(
                "SELECT session_id, kind, message_id, content FROM gate_events WHERE id=?"
            ).bind(&key).fetch_optional(self.db).await
        };
        let mut stored = lookup().await?;
        // An edited row cannot be accepted as another first send.
        let binding = message_binding(&key, message)?;
        if !historical && stored.is_none() {
            anyhow::ensure!(message.id == root && self.entry == turn_directory::Entry::FirstAdmission);
            let (text, src, dst, stamp) = (message.content.clone(), source.to_owned(), workspace.to_owned(), binding.clone());
            let (temp, batch) = tokio::task::spawn_blocking(move || stage_batch(&text, &src, &dst, stamp)).await??;
            // Never hold a database writer while copying. A competing attempt
            // cannot publish over a winner or keep its losing temp directory.
            let written = sqlx::query(
                "INSERT INTO gate_events(id, session_id, kind, message_id, content, created_at)
                 SELECT ?, m.session_id, 'chat_documents', m.id, ?, ?
                 FROM messages m JOIN chat_run_controls r ON r.session_id=m.session_id AND r.root_turn_id=m.id
                 JOIN chat_turn_state t USING(session_id,root_turn_id,objective_id)
                 WHERE m.id=? AND m.session_id=? AND m.role='user' AND m.revision=? AND m.content=?
                   AND r.run_instance_id=? AND r.objective_id=? AND r.status='active'
                   AND r.cancel_requested_at IS NULL AND r.settled_at IS NULL AND t.completed_at IS NULL
                   AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents c WHERE c.session_id=m.session_id AND c.status='requested')
                 ON CONFLICT(id) DO NOTHING"
            ).bind(&key).bind(serde_json::to_string(&batch)?).bind(chrono::Utc::now().timestamp_millis())
             .bind(root).bind(session).bind(message.revision).bind(&message.content)
             .bind(self.run).bind(self.turn.objective).execute(self.db).await?;
            if written.rows_affected() == 1 {
                let _ = temp.keep();
            }
            stored = lookup().await?;
        }
        // A malformed or misbound *receipt* proves nothing. Only a prior,
        // settled message may be replaced with path-free placeholders. The
        // live run and message identities are checked below even in that case.
        let batch = stored
            .filter(|(owner, kind, id, _)| {
                owner == session && kind == "chat_documents" && id.as_deref() == Some(message.id.as_str())
            })
            .and_then(|(_, _, _, data)| serde_json::from_str::<Batch>(&data).ok())
            .filter(|batch| batch.binding == binding);
        anyhow::ensure!(historical || batch.is_some());
        let outputs = if !historical && self.entry == turn_directory::Entry::Resume {
            match self.outputs {
                Some(checked) => checked.clone(),
                None => restart_file_proofs(self.db, session, root, self.run, workspace).await?.ok_or_else(invalid)?,
            }
        } else {
            RestartFiles::new()
        };
        let text = message.content.clone();
        let dst = workspace.to_owned();
        let rendered = tokio::task::spawn_blocking(move || {
            match render(&text, &dst, batch.as_ref(), &outputs) {
                Err(_) if historical => render(&text, &dst, None, &outputs),
                result => result,
            }
        }).await??;
        // Copying or checking a large batch may outlive the run. The winner
        // of the insert and any concurrent reader must still own dispatch.
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM chat_run_controls r
             JOIN chat_turn_state t USING(session_id,root_turn_id,objective_id)
             JOIN objectives o ON o.id=r.objective_id AND o.session_id=r.session_id
             JOIN messages m ON m.session_id=r.session_id
             JOIN messages root ON root.session_id=r.session_id AND root.id=r.root_turn_id AND root.role='user'
             WHERE r.session_id=? AND r.root_turn_id=? AND r.run_instance_id=? AND r.objective_id=?
               AND r.status='active' AND r.settled_at IS NULL AND r.cancel_requested_at IS NULL
               AND t.completed_at IS NULL AND o.revision=r.objective_revision
               AND m.id=? AND m.revision=? AND m.role='user' AND m.content=? AND m.seq IS ?
               AND (m.id=root.id OR (? AND m.seq>root.seq AND 1=(
                 SELECT count(*) FROM gate_events e JOIN chat_run_controls prior ON prior.run_instance_id=e.content
                 WHERE e.session_id=m.session_id AND e.message_id=m.id AND prior.session_id=r.session_id
                   AND e.kind IN ('applied_steer_local','applied_steer_delivery')
                   AND prior.root_turn_id=r.root_turn_id AND prior.objective_id=r.objective_id AND prior.rowid<r.rowid
                   AND prior.status='completed' AND prior.settled_at IS NOT NULL AND prior.cancel_requested_at IS NULL
                   AND prior.objective_revision<=o.revision))
                 OR (m.seq<root.seq
                 AND NOT EXISTS (SELECT 1 FROM chat_turn_state prior
                                 WHERE prior.session_id=m.session_id AND prior.root_turn_id=m.id
                                   AND prior.completed_at IS NULL)
                 AND NOT EXISTS (SELECT 1 FROM chat_run_controls old
                                 WHERE old.session_id=m.session_id AND old.root_turn_id=m.id
                                   AND (old.settled_at IS NULL OR old.status IN ('active','cancel_requested')))))
               AND NOT EXISTS (SELECT 1 FROM chat_session_cancel_intents c
                               WHERE c.session_id=r.session_id AND c.status='requested'))"
        ).bind(session).bind(root).bind(self.run).bind(self.turn.objective)
         .bind(&message.id).bind(message.revision).bind(&message.content).bind(message.seq).bind(steer)
         .fetch_one(self.db).await?;
        anyhow::ensure!(current);
        Ok(rendered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{read, xlsx, ExecCtx};
    use crate::util::no_window::NoWindow;
    use serde_json::json;
    use std::io::Write;

    fn office_fixture(path: &Path, parts: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, content) in parts {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn document_line(path: &str) -> String {
        format!("- [附件 文件](<file://{path}>) (0.1 KB) — 本地路径: {path}")
    }

    #[tokio::test]
    async fn dot010r_restart_uses_original_bytes_after_equal_length_replacement() {
        restart_document(true).await;
    }

    #[tokio::test]
    async fn dot010r_restart_reuses_the_only_staged_copy() {
        restart_document(false).await;
    }

    async fn restart_document(replace: bool) {
        use crate::agent::TurnCapability::Implement;
        use crate::storage::{db::connect_startup, load_agent_history};
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let uploads = source.join(".codefactory/attachments");
        let workspace = tmp.path().join("work");
        fs::create_dir_all(&uploads).unwrap();
        fs::create_dir(&workspace).unwrap();
        let input = uploads.join("fixture document.txt");
        fs::write(&input, "original").unwrap();
        let line = document_line(input.to_str().unwrap());
        let path = tmp.path().join("state.sqlite");
        let url = path.to_str().unwrap();
        let db = connect_startup(url).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','fixture',?,'fixture',1,1)")
            .bind(source.to_str().unwrap()).execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let admitted = super::super::admit_persisted_chat_turn(&db, &control, "s", Some("root"), &line)
            .await.unwrap();
        let turn = turn_directory::Turn { session: "s", root: "root", objective: &admitted.objective.id };
        let first = super::super::stage_chat_documents(
            load_agent_history(&db, "s").await.unwrap(), source.to_str().unwrap(), &workspace, Implement,
            Handoff { outputs: None, db: &db, turn, run: &control.run_instance_id, entry: admitted.directory_entry },
        ).await.unwrap();
        let initial = first[0].content.split_once(UPLOAD_PATH_LABEL).unwrap().1;
        assert!(Path::new(initial).is_relative());
        assert_eq!(fs::read(workspace.join(initial)).unwrap(), b"original");
        db.close().await;
        if replace {
            let other = uploads.join("later.txt");
            fs::write(&other, "replaced").unwrap();
            fs::rename(other, &input).unwrap();
        }
        let db = connect_startup(url).await.unwrap();
        let history = load_agent_history(&db, "s").await.unwrap();
        assert_eq!(history[0].content, line);
        let second = super::super::stage_chat_documents(
            history, source.to_str().unwrap(), &workspace, Implement,
            Handoff { outputs: None, db: &db, turn, run: &control.run_instance_id, entry: turn_directory::Entry::Resume },
        ).await.unwrap();
        let resumed = second[0].content.split_once(UPLOAD_PATH_LABEL).unwrap().1;
        let result = read::execute(json!({"path": resumed}), &ExecCtx::new(workspace.clone(), None)).await.unwrap();
        assert!(!result.is_error && result.content.contains("original"), "resumed with different bytes");
        assert_eq!(fs::read_dir(workspace.join(".codefactory-cache")).unwrap().count(), 1);
        assert_eq!(resumed, initial);
        db.close().await;
    }

    #[tokio::test]
    async fn dot010r_restart_accepts_only_the_latest_proven_edit_of_the_original_target() {
        use crate::storage::{db::connect_startup, load_agent_history};
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("project");
        let work = tmp.path().join("work");
        let uploads = source.join(".codefactory/attachments");
        fs::create_dir_all(&uploads).unwrap();
        fs::create_dir(&work).unwrap();
        let input = uploads.join("fixture sheet.xlsx");
        let mut book = rust_xlsxwriter::Workbook::new();
        book.add_worksheet().write_string(0, 0, "before").unwrap();
        book.save(&input).unwrap();
        let line = document_line(input.to_str().unwrap());
        let db = connect_startup(tmp.path().join("state.sqlite").to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                     VALUES ('s','fixture',?,'fixture',1,1,'thin')")
            .bind(source.to_str().unwrap()).execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let admission = super::super::admit_persisted_chat_turn(&db, &control, "s", Some("r"), &line).await.unwrap();
        let turn = turn_directory::Turn { session: "s", root: "r", objective: &admission.objective.id };
        let first = Handoff { outputs: None, db: &db, turn, run: &control.run_instance_id, entry: admission.directory_entry };
        let msg = &load_agent_history(&db, "s").await.unwrap()[0];
        let rendered = first.stage(msg, &source, &work, false).await.unwrap();
        let rel = rendered.split_once(UPLOAD_PATH_LABEL).unwrap().1;
        let target = work.join(rel).canonicalize().unwrap();
        #[cfg(windows)]
        {
            let workspace = work.canonicalize().unwrap();
            let proof = crate::tools::workspace_path::resolve_existing(&workspace, rel).unwrap();
            // The link uses '/', but the native proof hashes the exact canonical path bytes.
            assert!(rel.contains('/'));
            assert_eq!(workspace.join(rel).as_os_str(), proof.as_os_str());
            assert_eq!(proof.as_os_str(), target.as_os_str());
        }
        let ctx = ExecCtx::new(work.clone(), None);
        let args = json!({"path":rel,"edits":[{"cell":"A1","value":"after"}]});
        let edited = xlsx::execute_edit(args.clone(), &ctx).await.unwrap();
        assert!(!edited.is_error, "{}", edited.content);
        let bytes = fs::read(&target).unwrap();
        let digest = |data: &[u8]| format!("sha256:{:x}", Sha256::digest(data));
        let meta = json!({
            "native_file":{"target":digest(target.as_os_str().as_encoded_bytes()),"expected":digest(&bytes)},
            "write_owner":{"run":control.run_instance_id,"cwd":digest(work.as_os_str().as_encoded_bytes())}
        });
        super::super::settle_chat_run_control(&db, &control.run_instance_id).await.unwrap();
        sqlx::query("INSERT INTO chat_run_controls(run_instance_id,session_id,root_turn_id,objective_id,
                     objective_revision,status,created_process_instance,created_at,updated_at)
                     SELECT 'now',session_id,root_turn_id,objective_id,objective_revision,'active','fixture',2,2
                     FROM chat_run_controls WHERE run_instance_id=?")
            .bind(&control.run_instance_id).execute(&db).await.unwrap();
        let resume = Handoff { run: "now", entry: turn_directory::Entry::Resume, ..first };
        let check = || resume.stage(msg, &source, &work, false);
        let all_outputs = || crate::agent::thin_restart::restart_files_current(&db, "s", "r", "now", &work);
        assert!(all_outputs().await.unwrap() && check().await.is_err(), "empty proof");
        let calls = json!([{"id":"c","function":{"name":"edit_xlsx","arguments":args.to_string()}}]);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at,seq,tool_calls)
                     VALUES ('edit','s','assistant','',2,2,?)").bind(calls.to_string()).execute(&db).await.unwrap();
        sqlx::query("INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at,metadata)
                     VALUES ('s:c','edit','edit_xlsx','{}','done',2,?)").bind(meta.to_string()).execute(&db).await.unwrap();
        assert!(all_outputs().await.unwrap());
        assert_eq!(check().await.expect("048-C verified the in-place edit"), rendered);
        assert!(xlsx::execute_read(json!({"path":rel}), &ctx).await.unwrap().content.contains("after"));
        for (key, value) in [("$.native_file.target", "wrong path"), ("$.native_file.expected", "stale"),
                             ("$.write_owner.run", "other run"), ("$.receipt_replayed", "1")] {
            sqlx::query("UPDATE tool_calls SET metadata=json_set(?,?,?)")
                .bind(meta.to_string()).bind(key).bind(value).execute(&db).await.unwrap();
            assert!(check().await.is_err(), "{key}");
        }
        sqlx::query("UPDATE tool_calls SET metadata=?").bind(meta.to_string()).execute(&db).await.unwrap();
        fs::copy(&input, &target).unwrap();
        assert!(check().await.is_err(), "the initial digest cannot override a later output");
        assert_eq!(fs::read_dir(work.join(".codefactory-cache")).unwrap().count(), 1);
        db.close().await;
    }

    #[tokio::test]
    async fn dot010r_stopped_history_missing_file_allows_an_explicit_resend() {
        stopped_history("missing").await;
    }

    #[tokio::test]
    async fn dot010r_stopped_history_changed_file_allows_an_explicit_resend() {
        stopped_history("changed").await;
    }

    #[tokio::test]
    async fn dot010r_stopped_history_broken_receipt_allows_an_explicit_resend() {
        stopped_history("broken").await;
    }

    #[tokio::test]
    async fn dot010r_stopped_history_missing_receipt_allows_an_explicit_resend() {
        stopped_history("no-receipt").await;
    }

    #[tokio::test]
    async fn dot010r_only_a_settled_older_turn_can_discard_mismatched_receipts() {
        for fault in ["binding", "owner", "kind", "id"] {
            stopped_history(fault).await;
        }
    }

    async fn stopped_history(fault: &str) {
        use super::super::{admit_persisted_chat_turn, settle_chat_run_control, stage_chat_documents};
        use crate::agent::{thin_state, TurnCapability::Implement};
        use crate::storage::{db, load_agent_history};
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("project");
        let work = tmp.path().join("work");
        let uploads = source.join(".codefactory/attachments");
        fs::create_dir_all(&uploads).unwrap();
        fs::create_dir(&work).unwrap();
        let input = uploads.join("upload A.txt");
        let line = document_line(input.to_str().unwrap());
        fs::write(&input, "first").unwrap();
        let pool = db::connect_startup(tmp.path().join("sessions.db").to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode)
                     VALUES ('s','fixture',?,'fixture',1,1,'thin')")
            .bind(source.to_str().unwrap()).execute(&pool).await.unwrap();
        thin_state::ensure(&pool).await.unwrap();
        let mut task = None;
        for (root, text) in [("old", format!("旧材料\n{line}")), ("resend", format!("主动重发\n{line}")),
                             ("next", "后续无附件".to_owned())] {
            let control = crate::ChatRunControl::pending();
            let admission = admit_persisted_chat_turn(&pool, &control, "s", Some(root), &text).await.unwrap();
            assert_eq!(&admission.objective.id, task.get_or_insert(admission.objective.id.clone()));
            let turn = turn_directory::Turn { session: "s", root, objective: &admission.objective.id };
            let current = Handoff { outputs: None, db: &pool, turn, run: &control.run_instance_id, entry: admission.directory_entry };
            let history = load_agent_history(&pool, "s").await.unwrap();
            let output = stage_chat_documents(history.clone(), source.to_str().unwrap(), &work, Implement, current).await
                .expect("an unusable attachment from a stopped turn blocked a new request");
            let body = |id: &str| output.iter().find(|m| m.id == id).unwrap().content.as_str();
            let path = |id: &str| work.join(body(id).split_once(UPLOAD_PATH_LABEL).unwrap().1);
            if root == "old" {
                let cached = path("old");
                assert_eq!(fs::read(&cached).unwrap(), b"first");
                match fault {
                    "missing" => fs::remove_file(cached).unwrap(),
                    "changed" => fs::write(cached, "other").unwrap(),
                    "no-receipt" => { sqlx::query("DELETE FROM gate_events WHERE kind='chat_documents'")
                        .execute(&pool).await.unwrap(); }
                    _ => {
                        let update = match fault {
                            "binding" => "UPDATE gate_events SET content=json_set(content,'$.binding',hex(zeroblob(32)))",
                            "owner" => "UPDATE gate_events SET session_id='other'",
                            "kind" => "UPDATE gate_events SET kind='other'",
                            "id" => "UPDATE gate_events SET message_id='other'",
                            "broken" => "UPDATE gate_events SET content='broken'",
                            _ => unreachable!(),
                        };
                        assert_eq!(sqlx::query(&format!("{update} WHERE kind='chat_documents'"))
                            .execute(&pool).await.unwrap().rows_affected(), 1);
                    }
                }
                fs::write(&input, "later").unwrap();
                let resume = Handoff { outputs: None, db: &pool, turn, run: &control.run_instance_id, entry: turn_directory::Entry::Resume };
                assert!(stage_chat_documents(history, source.to_str().unwrap(), &work, Implement, resume).await.is_err());
            } else {
                assert!(body("old").contains("旧材料") && body("old").contains("不能使用"));
                assert!(!body("old").contains("file://") && !body("old").contains("upload A"));
                assert_eq!(fs::read(path("resend")).unwrap(), b"later");
                if root == "next" {
                    assert_eq!(body(root), text);
                }
                let stale = Handoff { outputs: None, db: &pool, turn, run: "lost-owner", entry: turn_directory::Entry::Resume };
                assert!(stale.stage(&history[0], &source, &work, true).await.is_err());
                if root == "resend" && fault == "binding" {
                    let active = Handoff { run: &control.run_instance_id, ..stale };
                    for (invalidate, restore) in [
                        ("UPDATE chat_turn_state SET completed_at=NULL WHERE root_turn_id='old'",
                         "UPDATE chat_turn_state SET completed_at=1 WHERE root_turn_id='old'"),
                        ("UPDATE chat_run_controls SET cancel_requested_at=1 WHERE root_turn_id='resend'",
                         "UPDATE chat_run_controls SET cancel_requested_at=NULL WHERE root_turn_id='resend'"),
                    ] {
                        sqlx::query(invalidate).execute(&pool).await.unwrap();
                        assert!(active.stage(&history[0], &source, &work, true).await.is_err());
                        sqlx::query(restore).execute(&pool).await.unwrap();
                    }
                }
            }
            thin_state::stop_interrupted_restart(&pool, db::begin_write(&pool).await.unwrap(), "s", root, "fixture stopped").await.unwrap();
            settle_chat_run_control(&pool, &control.run_instance_id).await.unwrap();
            assert!(sqlx::query_scalar::<_, bool>(
                "SELECT t.completed_at IS NOT NULL AND o.status='active' FROM chat_turn_state t
                 JOIN objectives o ON o.id=t.objective_id WHERE t.root_turn_id=?"
            ).bind(root).fetch_one(&pool).await.unwrap());
        }
        assert_eq!(fs::read_dir(work.join(".codefactory-cache")).unwrap().count(), 2);
        pool.close().await;
    }

    #[tokio::test]
    async fn dot010r_concurrent_publish_and_replay_verify_the_whole_batch() {
        use crate::storage::{db::connect_startup, load_agent_history};
        use turn_directory::Entry::{FirstAdmission, Resume};
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let uploads = source.join(".codefactory/attachments");
        let work = tmp.path().join("work");
        fs::create_dir_all(&uploads).unwrap();
        fs::create_dir(&work).unwrap();
        let first = uploads.join("private A.txt");
        let second = uploads.join("private B.txt");
        fs::write(&first, "original").unwrap();
        fs::write(&second, "another").unwrap();
        let line = format!("{}\n{}", document_line(first.to_str().unwrap()), document_line(second.to_str().unwrap()));
        let db = connect_startup(tmp.path().join("state.sqlite").to_str().unwrap()).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at) VALUES ('s','fixture',?,'fixture',1,1)")
            .bind(source.to_str().unwrap()).execute(&db).await.unwrap();
        let control = crate::ChatRunControl::pending();
        let admitted = super::super::admit_persisted_chat_turn(&db, &control, "s", Some("root"), &line)
            .await.unwrap();
        let turn = turn_directory::Turn { session: "s", root: "root", objective: &admitted.objective.id };
        let history = load_agent_history(&db, "s").await.unwrap();
        let msg = &history[0];
        let staging = Handoff { outputs: None, db: &db, turn, run: &control.run_instance_id, entry: FirstAdmission };
        let resume = Handoff { entry: Resume, ..staging };
        assert!(resume.stage(msg, &source, &work, false).await.is_err());
        assert!(resume.stage(msg, &source, &work, true).await.is_err());
        let (a, b) = tokio::join!(staging.stage(msg, &source, &work, false), staging.stage(msg, &source, &work, false));
        let rendered = a.unwrap();
        assert_eq!(rendered, b.unwrap());
        assert_eq!(fs::read_dir(work.join(".codefactory-cache")).unwrap().count(), 1);
        let rows: Vec<String> = sqlx::query_scalar("SELECT content FROM gate_events WHERE kind='chat_documents'")
            .fetch_all(&db).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].contains("private") && !rows[0].contains("original") && !rows[0].contains("file://"));
        fs::remove_file(first).unwrap();
        fs::remove_file(second).unwrap();
        assert_eq!(resume.stage(msg, &source, &work, false).await.unwrap(), rendered);
        let stale = Handoff { run: "expired", ..resume };
        assert!(stale.stage(msg, &source, &work, false).await.is_err());
        let mut edited = msg.clone();
        edited.revision += 1;
        assert!(resume.stage(&edited, &source, &work, false).await.is_err());
        let last = rendered.lines().last().unwrap().split_once(UPLOAD_PATH_LABEL).unwrap().1;
        let copy = work.join(last);
        fs::write(&copy, "tampered").unwrap();
        assert!(resume.stage(msg, &source, &work, false).await.is_err());
        fs::remove_file(&copy).unwrap();
        assert!(resume.stage(msg, &source, &work, false).await.is_err());
        sqlx::query("UPDATE gate_events SET content='broken' WHERE kind='chat_documents'")
            .execute(&db).await.unwrap();
        assert!(resume.stage(msg, &source, &work, false).await.is_err());
        assert_eq!(fs::read_dir(work.join(".codefactory-cache")).unwrap().count(), 1);
        db.close().await;
    }

    #[test]
    fn dot010r_other_session_files_and_images_are_not_project_uploads() {
        let outside = document_line("/data/attachments/session/fixture note.txt");
        assert!(!has_document_records(&outside));
        assert!(!has_document_records("![image](file:///project/.codefactory/attachments/file.png)"));
    }

    fn prepare_document_attachments(message: &mut String, source: &Path, work: &Path) -> io::Result<()> {
        let (temp, batch) = stage_batch(message, source, work, "fixture".into())?;
        *message = render(message, work, Some(&batch), &RestartFiles::new())?;
        let _ = temp.keep();
        Ok(())
    }

    #[test]
    fn dot010r_integrity_rejects_aliased_upload_and_rolls_back_the_batch() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let uploads = source.join(".codefactory/attachments");
        let work = temp.path().join("isolated");
        fs::create_dir_all(&uploads).unwrap();
        fs::create_dir(&work).unwrap();
        let first = uploads.join("first document.txt");
        let second = uploads.join("second document.txt");
        let unrelated = source.join("unrelated.txt");
        fs::write(&first, "first").unwrap();
        fs::write(&unrelated, "unrelated").unwrap();
        fs::hard_link(&unrelated, &second).unwrap();
        let original = [first, second]
            .iter()
            .map(|path| document_line(path.to_str().unwrap()))
            .collect::<Vec<_>>()
            .join("\n");
        let mut message = original.clone();
        let result = prepare_document_attachments(&mut message, &source, &work);
        let cache = work.join(".codefactory-cache");
        let staged = fs::read_dir(&cache).unwrap().count();
        assert!(
            result.is_err() && staged == 0 && message == original,
            "unexpected staging: result={result:?}, staged_dirs={staged}, rewritten={}",
            message != original,
        );
        assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
    }

    #[test]
    fn dot010r_integrity_keeps_existing_destination_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let uploads = temp.path().join(".codefactory/attachments");
        fs::create_dir_all(&uploads).unwrap();
        fs::write(uploads.join("note.txt"), "content").unwrap();
        let dest = temp.path().join("existing");
        fs::write(&dest, "keep").unwrap();
        let opened = open_document(temp.path(), "note.txt").unwrap();
        let err = copy_document(opened, &dest).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(dest).unwrap(), b"keep");
    }

    #[test]
    fn dot010r_integrity_checks_the_open_file_limit_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let uploads = temp.path().join(".codefactory/attachments");
        fs::create_dir_all(&uploads).unwrap();
        let path = uploads.join("note.txt");
        fs::File::create(&path).unwrap()
            .set_len(crate::clipboard_attachments::MAX_ATTACHMENT_BYTES as u64 + 1).unwrap();
        let dest = temp.path().join("copy");
        let opened = open_document(temp.path(), "note.txt").unwrap();
        let err = copy_document(opened, &dest).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!dest.exists());
    }

    #[cfg(unix)]
    #[test]
    fn dot010r_integrity_preserves_restricted_attachment_mode() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let uploads = temp.path().join(".codefactory/attachments");
        fs::create_dir_all(&uploads).unwrap();
        let path = uploads.join("note.txt");
        fs::write(&path, "restricted").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        let dest = temp.path().join("copy");
        copy_document(open_document(temp.path(), "note.txt").unwrap(), &dest).unwrap();
        assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o400);
        assert_eq!(fs::read(dest).unwrap(), b"restricted");
    }

    #[cfg(unix)]
    #[test]
    fn dot010r_integrity_rejects_link_substitution_at_open() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let uploads = temp.path().join(".codefactory/attachments");
        fs::create_dir_all(&uploads).unwrap();
        let path = uploads.join("note.txt");
        fs::write(&path, "original").unwrap();
        let other = temp.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("note.txt"), "other").unwrap();

        // Simulate a directory entry changing between path validation and open.
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        fs::remove_file(&path).unwrap();
        symlink(other.join("note.txt"), &path).unwrap();
        assert!(open_document(temp.path(), "note.txt").is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&uploads).unwrap();
        symlink(&other, &uploads).unwrap();
        assert!(open_document(temp.path(), "note.txt").is_err());
    }

    #[tokio::test]
    async fn dot010w_draft_files_follow_the_final_working_directory_only() {
        let tmp = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let home = tmp.path().join("home");
        let data = tmp.path().join("data");
        let upload = super::super::chat_links::attachment_dir(&data, None, Some(&id)).unwrap();
        let project = tmp.path().join("中文 (1)");
        fs::create_dir_all(&upload).unwrap();
        fs::create_dir(&home).unwrap();
        fs::create_dir(&project).unwrap();
        let file = upload.join("1734000000000-a1234567.txt");
        let other = upload.join("1734000000001-b1234567.txt");
        fs::write(&file, "正文甲").unwrap();
        fs::write(&other, "正文乙").unwrap();
        let quick = home.join(".codefactory/quick").join(&id);
        for (cwd, work) in [(None, quick), (Some(project.as_path()), project.clone())] {
            let paths = bind_documents(&data, &home, &id, cwd, std::slice::from_ref(&file)).unwrap();
            fs::create_dir_all(&work).unwrap(); // actual session materialization
            let ctx = ExecCtx::new(work, None);
            let direct = read::execute(json!({"path": file}), &ctx).await.unwrap();
            assert!(direct.is_error && direct.content.contains("outside the workspace"));
            assert_eq!(paths.len(), 1);
            let result = read::execute(json!({"path": paths[0]}), &ctx).await.unwrap();
            assert!(!result.is_error && result.content.contains("正文甲"), "{}", result.content);
            assert!(read::execute(json!({"path": other}), &ctx).await.unwrap().is_error);
            assert_eq!(fs::read_to_string(&file).unwrap(), "正文甲");
        }
        let bad = |session: &str, input: &Path| {
            assert!(bind_documents(&data, &home, session, Some(&project), &[input.into()]).is_err());
        };
        bad("../other", &file);
        bad(&uuid::Uuid::new_v4().to_string(), &file);
        bad(&id, &other.with_file_name("untrusted.txt"));
        bad(&id, &upload.join("..").join(&id).join(file.file_name().unwrap()));
        let outside = tmp.path().join("other");
        fs::hard_link(&other, &outside).unwrap();
        assert!(bind_documents(&data, &home, &id, Some(&project), &[file, other]).is_err());
        assert_eq!(fs::read_dir(project.join(".codefactory/attachments")).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn dot010w_draft_rejects_redirects_on_both_sides() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let upload = tmp.path().join("attachments").join(&id);
        let project = tmp.path().join("project");
        let outside = tmp.path().join("outside");
        for dir in [&upload, &project, &outside] { fs::create_dir_all(dir).unwrap(); }
        let path = upload.join("1734000000000-11111111.txt");
        fs::write(tmp.path().join("file"), "unselected").unwrap();
        symlink(tmp.path().join("file"), &path).unwrap();
        let bind = || bind_documents(tmp.path(), tmp.path(), &id, Some(&project), std::slice::from_ref(&path));
        assert!(bind().is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "selected").unwrap();
        let nested = project.join(".codefactory");
        if nested.exists() { fs::remove_dir_all(&nested).unwrap(); }
        symlink(&outside, &nested).unwrap();
        assert!(bind().is_err());
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn dot010w_composer_parentheses_resolve_inside_the_real_execution_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("项目 (1)");
        let work = tmp.path().join("work");
        let uploads = source.join(".codefactory/attachments");
        fs::create_dir_all(&uploads).unwrap();
        fs::create_dir(&work).unwrap();
        let path = uploads.join("123-a.txt");
        fs::write(&path, "文件正文").unwrap();
        let raw = path.to_str().unwrap();
        let original = document_line(raw);
        let encoded = original.replacen("(1)", "%281%29", 1);
        for mut line in [original, encoded] {
            prepare_document_attachments(&mut line, &source, &work).unwrap();
            let (_, rel) = line.split_once(UPLOAD_PATH_LABEL).unwrap();
            assert!(rel.starts_with(".codefactory-cache/chat-attachments-"), "{line}");
            let ctx = ExecCtx::new(work.clone(), None);
            let result = read::execute(json!({"path": rel}), &ctx).await.unwrap();
            assert!(!result.is_error && result.content.contains("文件正文"));
            assert!(read::execute(json!({"path": raw}), &ctx).await.unwrap().is_error);
        }
        let windows = document_line(r"\\?\C:\项目 (1)\.codefactory\attachments\123-a.txt");
        assert!(document_record(&windows).is_some());
        assert!(document_record(&windows.replacen("(1)", "(2)", 1)).is_none());
    }

    #[tokio::test]
    async fn m319_managed_workspace_tools_read_uploaded_documents() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("项目 A");
        let uploads = source.join(".codefactory/attachments");
        let worktree = temp.path().join("execution-workspaces/repo/turn");
        std::fs::create_dir_all(&uploads).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        // The user's repository intentionally has no root .gitignore.
        assert!(std::process::Command::new("git")
            .no_window()
            .args(["init", "-q"])
            .current_dir(&worktree)
            .status()
            .unwrap()
            .success());

        let word = uploads.join("会议 纪要.docx");
        office_fixture(&word, &[("word/document.xml", r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:r><w:t>合成会议内容</w:t></w:r></w:p></w:body></w:document>"#)]);
        let excel = uploads.join("财务 表格.xlsx");
        office_fixture(&excel, &[
            ("xl/workbook.xml", r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="数据" sheetId="1" r:id="rId1"/></sheets></workbook>"#),
            ("xl/_rels/workbook.xml.rels", r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet"/></Relationships>"#),
            ("xl/worksheets/sheet1.xml", r#"<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>合成表格值</t></is></c></row></sheetData></worksheet>"#),
        ]);
        let text = uploads.join("中文 空格.txt");
        std::fs::write(&text, "合成纯文本").unwrap();
        let outside = source.join("外部 文件.txt");
        std::fs::write(&outside, "not an upload").unwrap();
        let lines: Vec<_> = [&word, &excel, &text, &outside]
            .into_iter()
            .enumerate()
            .map(|(_index, path)| {
                let raw = path.to_str().unwrap().to_owned();
                #[cfg(windows)]
                let raw = {
                    let absolute = path.canonicalize().unwrap();
                    let verbatim = absolute.to_str().unwrap();
                    let drive_path = verbatim.strip_prefix(r"\\?\").unwrap();
                    match _index {
                        0 => format!("{}{}", drive_path[..1].to_ascii_lowercase(), &drive_path[1..]),
                        1 => verbatim.to_owned(),
                        2 => drive_path.replace('\\', "/"),
                        _ => raw,
                    }
                };
                document_line(&raw)
            })
            .collect();
        let image = format!("![图片](<file://{}>)", uploads.join("图片 示例.png").display());
        let mut message = format!("总结附件\n{image}\n{}", lines.join("\n"));
        let ctx = ExecCtx::new(worktree.clone(), None);
        for file in [&word, &excel, &text, &outside] {
            let output = read::execute(json!({"path": file}), &ctx).await.unwrap();
            assert!(output.is_error && output.content.contains("outside the workspace"), "{}", output.content);
        }

        prepare_document_attachments(&mut message, &source, &worktree).unwrap();
        for (line, (expected, spreadsheet)) in message.lines().skip(2).zip([
            ("合成会议内容", false), ("合成表格值", true), ("合成纯文本", false),
        ]) {
            let (_, path) = line.split_once(" — 本地路径: ").unwrap();
            let output = if spreadsheet {
                xlsx::execute_read(json!({"path": path, "sheet": "数据"}), &ctx).await.unwrap()
            } else {
                read::execute(json!({"path": path}), &ctx).await.unwrap()
            };
            assert!(!output.is_error && output.content.contains(expected), "{}", output.content);
            assert!(Path::new(path).is_relative() && worktree.join(path).is_file());
            assert!(std::process::Command::new("git")
                .no_window()
                .args(["check-ignore", "-q", "--", path])
                .current_dir(&worktree)
                .status()
                .unwrap()
                .success());
        }
        assert!(message.contains(&image));
        assert!(message.ends_with(&lines[3]));
    }
}
