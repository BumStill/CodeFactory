// SPDX-License-Identifier: Apache-2.0
//! Read-only view of successful native writes. The final reply, this view and
//! the OS opener share a receipt. Text in a message is never a file claim.
use std::collections::HashSet;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use futures_util::TryStreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};

use super::{chat_links, turn_directory};
use crate::tools::workspace_path::selected_relative;
use crate::AppState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Page {
    items: Vec<OutputFile>,
    next_cursor: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutputFile {
    id: String,
    session_id: String,
    session_title: String,
    root_turn_id: String,
    tool_call_id: String,
    name: String,
    relative_path: String,
    created_at: i64,
    size_bytes: Option<u64>,
    status: &'static str,
}

#[derive(FromRow)]
struct Receipt {
    seq: i64,
    ordinal: i64,
    session_id: String,
    session_title: String,
    root_turn_id: String,
    tool_call_id: String,
    created_at: i64,
    directory: Option<String>,
    identity: String,
    owner_cwd: Option<String>,
    target: String,
    expected: String,
    requested: String,
}

const UNAVAILABLE: &str = "产出物已失效或无法核验，请刷新后重试。";
const LIST_ERROR: &str = "暂时无法读取产出物记录。";

// tool_calls.arguments is a truncated preview. Get only the output field of
// the matching persisted declaration, never its text, slides or edits. In a
// managed turn the project and execution directories can contain namesakes.
const FIELDS: &str = r#"
SELECT t.rowid seq, CAST(proof.key AS INTEGER) ordinal, s.id session_id, s.title session_title, r.root_turn_id,
       json_extract(decl.value,'$.id') tool_call_id, t.created_at,
       CASE WHEN json_extract(d.content,'$.execution')=json_extract(d.content,'$.source') THEN s.cwd
            ELSE w.worktree_path END directory,
       CASE WHEN json_extract(d.content,'$.execution')=json_extract(d.content,'$.source')
                 OR w.state IN ('active','delivering','cleanup_pending')
            THEN json_extract(d.content,'$.execution') ELSE '' END identity,
       json_extract(t.metadata,'$.write_owner.cwd') owner_cwd,
       json_extract(proof.value,'$.target') target,
       json_extract(proof.value,'$.expected') expected,
       CASE WHEN t.tool_name='bash' THEN json_extract(proof.value,'$.path')
            WHEN t.tool_name IN ('edit_pptx','format_pptx') THEN
           COALESCE(json_extract(args.value,'$.out_path'),json_extract(args.value,'$.path'))
            ELSE json_extract(args.value,'$.path') END requested
FROM tool_calls t"#;
const RECEIPTS: &str = r#"
JOIN messages m ON m.id=t.message_id AND m.role='assistant'
JOIN sessions s ON s.id=m.session_id AND s.kind IN ('project','quick','pm_worker','project_pm')
    AND (s.parent_session_id IS NULL OR s.kind='pm_worker')
JOIN chat_run_controls r ON r.session_id=s.id AND r.run_instance_id=
    CASE WHEN json_valid(t.metadata) THEN json_extract(t.metadata,'$.write_owner.run') END
JOIN messages root ON root.id=r.root_turn_id AND root.session_id=s.id AND root.role='user'
JOIN gate_events d ON d.id='turn-directory:'||r.root_turn_id AND d.session_id=s.id AND d.kind='turn_directory'
    AND r.objective_id=CASE WHEN json_valid(d.content) THEN json_extract(d.content,'$.objective') END
LEFT JOIN execution_workspaces w ON w.objective_id=r.objective_id AND w.session_id=s.id
JOIN json_each(CASE WHEN json_valid(t.metadata) THEN
    CASE WHEN t.tool_name='bash' AND json_type(t.metadata,'$.native_outputs')='array' THEN json_extract(t.metadata,'$.native_outputs')
         ELSE json_array(json_extract(t.metadata,'$.native_file')) END END) proof
    ON CASE WHEN proof.type='object' THEN json_type(proof.value,'$.target')='text'
        AND json_type(proof.value,'$.expected')='text'
        AND (t.tool_name<>'bash' OR json_type(proof.value,'$.path')='text') END
JOIN json_each(CASE WHEN json_valid(m.tool_calls) THEN m.tool_calls END) decl
    ON CASE WHEN decl.type='object' THEN
       json_type(decl.value,'$.id')='text' AND t.id=s.id||':'||json_extract(decl.value,'$.id')
       AND t.tool_name=json_extract(decl.value,'$.function.name') END
JOIN json_each(CASE WHEN decl.type='object' THEN json_array(json_extract(decl.value,'$.function.arguments')) END) args
    ON json_valid(args.value)
WHERE t.status='done' AND COALESCE(t.error,'')=''
  AND t.tool_name IN ('write_pptx','edit_pptx','format_pptx','write_docx','edit_xlsx','write_file','edit_file','bash')
  AND CASE WHEN json_valid(t.metadata) THEN
       COALESCE(json_extract(t.metadata,'$.receipt_replayed'),0)=0
       AND COALESCE(json_type(t.metadata,'$.write_owner.cwd'),'text')='text'
       AND (t.tool_name<>'bash' OR json_type(t.metadata,'$.native_outputs')='array') END
  AND CASE WHEN json_valid(d.content) THEN json_type(d.content,'$.execution')='text'
       AND json_type(d.content,'$.source')='text' END
  AND CASE WHEN json_valid(args.value) THEN (t.tool_name='bash' OR json_type(args.value,'$.path')='text')
       AND (t.tool_name NOT IN ('edit_pptx','format_pptx')
            OR COALESCE(json_type(args.value,'$.out_path'),'null') IN ('null','text')) END
"#;

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn is_digest(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl Receipt {
    fn cursor(&self) -> String {
        format!("{:x}.{:x}", self.seq, self.ordinal)
    }

    fn id(&self) -> String {
        // rowid is an indexed locator only. Reused SQLite slots cannot
        // authorize a different session, tool or revision.
        let key = [
            &self.session_id,
            &self.root_turn_id,
            &self.tool_call_id,
            &self.target,
            &self.expected,
        ];
        format!(
            "{}.{}",
            self.cursor(),
            digest(key.map(String::as_str).join("\0").as_bytes())
        )
    }

    // Do not perform any filesystem I/O while streaming the journal. An
    // absolute hint may only be the exact physical target in the receipt.
    fn path_hint(&self) -> Option<PathBuf> {
        if !is_digest(&self.target) || !is_digest(&self.expected) || self.requested.contains('\0') {
            return None;
        }
        let path = Path::new(&self.requested);
        if path.is_absolute() {
            let root = Path::new(self.directory.as_deref()?);
            if let Some(relative) = selected_relative(root, path) {
                return Self::document_path(relative);
            }
            return (root.is_absolute()
                && !self.identity.is_empty()
                && crate::tools::bash::is_output_document(path)
                && digest(path.as_os_str().as_encoded_bytes()) == self.target)
                .then(|| path.to_owned());
        }
        Self::document_path(path)
    }

    fn relative(&self, hint: PathBuf) -> Option<PathBuf> {
        if !hint.is_absolute() {
            return Some(hint);
        }
        // The selected root can be an alias (or an ordinary Windows path)
        // while the successful tool declared its canonical absolute output.
        // Resolve only that known root, never the requested path.
        let root = Path::new(self.directory.as_deref()?).canonicalize().ok()?;
        Self::document_path(selected_relative(&root, &hint)?)
    }

    fn document_path(path: &Path) -> Option<PathBuf> {
        let mut rel = PathBuf::new();
        for c in path.components() {
            match c {
                Component::CurDir => continue,
                Component::Normal(name) => rel.push(name),
                _ => return None,
            }
        }
        let plain = rel.to_str()?.replace('\\', "/");
        // Never turn the upload directory, a build cache or a code edit
        // into a deliverable. A verified edit of a staged document is an
        // output; the staging operation itself has no native write receipt.
        let staged = plain.starts_with(".codefactory-cache/chat-attachments-");
        if !crate::tools::bash::is_output_document(&rel)
            || plain.split('/').any(|s| {
                (s.starts_with('.') && !(staged && s == ".codefactory-cache"))
                    || matches!(
                        s,
                        "node_modules" | "target" | "__pycache__" | "tmp" | "temp"
                    )
                    || s.starts_with("~$")
            })
        {
            return None;
        }
        Some(rel)
    }
}

async fn lookup(
    db: &SqlitePool,
    session: Option<&str>,
    roots: Option<&[String]>,
    before: Option<(i64, i64)>,
    exact: Option<i64>,
    query: &str,
    count: usize,
) -> Result<Vec<(Receipt, PathBuf)>, String> {
    let mut sql = sqlx::QueryBuilder::<sqlx::Sqlite>::new(FIELDS);
    // Otherwise SQLite can walk *every* session's done index for each
    // chat refresh. This index is part of the normalized tool schema.
    if session.is_some() {
        sql.push(" INDEXED BY idx_tool_calls_message");
    }
    sql.push(RECEIPTS);
    if let Some(session) = session {
        sql.push(" AND m.session_id=").push_bind(session);
    }
    if let Some(roots) = roots {
        if roots.is_empty() {
            return Ok(vec![]);
        }
        if session.is_none() || roots.len() > 1000 {
            return Err(LIST_ERROR.to_owned());
        }
        sql.push(" AND r.root_turn_id IN (");
        let mut values = sql.separated(",");
        for id in roots {
            values.push_bind(id);
        }
        values.push_unseparated(")");
    }
    if let Some(seq) = exact {
        sql.push(" AND t.rowid=").push_bind(seq);
    }
    // Read in journal insertion order. Track the latest revision before
    // the page boundary too, or an old edit can reappear on the next page.
    sql.push(" ORDER BY t.rowid DESC, ordinal ASC");
    let mut rows = sql.build_query_as::<Receipt>().fetch(db);
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    while let Some(row) = rows.try_next().await.map_err(|_| LIST_ERROR)? {
        if !seen.insert((row.session_id.clone(), row.target.clone()))
            || before.is_some_and(|(seq, ordinal)| {
                row.seq > seq || row.seq == seq && row.ordinal <= ordinal
            })
        {
            continue;
        }
        let Some(path) = row.path_hint() else {
            continue;
        };
        if !query.is_empty()
            && !row.session_title.to_lowercase().contains(query)
            && !path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.to_lowercase().contains(query))
        {
            continue;
        }
        candidates.push((row, path));
        if candidates.len() == count {
            break;
        }
    }
    Ok(candidates)
}

fn open_nofollow(root: &Path, relative: &Path) -> io::Result<cap_std::fs::File> {
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use cap_primitives::fs::open_dir_nofollow;
    use cap_std::fs::{Dir, OpenOptions};
    let mut dir = Dir::open_ambient_dir(root, cap_std::ambient_authority())?.into_std_file();
    for part in relative.parent().unwrap_or(Path::new("")).iter() {
        dir = open_dir_nofollow(&dir, Path::new(part))?;
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    Dir::from_std_file(dir).open_with(
        relative.file_name().ok_or(io::ErrorKind::InvalidInput)?,
        &options,
    )
}

fn verify(row: &Receipt, relative: &Path) -> Result<(PathBuf, u64), &'static str> {
    use cap_fs_ext::MetadataExt;
    let root = Path::new(row.directory.as_deref().ok_or("unavailable")?);
    if row.identity.is_empty()
        || !root.is_absolute()
        || row
            .owner_cwd
            .as_ref()
            .is_some_and(|h| digest(root.as_os_str().as_encoded_bytes()) != *h)
        || turn_directory::identity(root).as_deref().ok() != Some(row.identity.as_str())
    {
        return Err("unavailable");
    }
    let file = open_nofollow(root, relative).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            "missing"
        } else {
            "unavailable"
        }
    })?;
    let meta = file.metadata().map_err(|_| "unavailable")?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err("unavailable");
    }
    let path = crate::tools::workspace_path::resolve_existing(
        root,
        relative.to_str().ok_or("unavailable")?,
    )
    .map_err(|_| "unavailable")?;
    if digest(path.as_os_str().as_encoded_bytes()) != row.target {
        return Err("unavailable");
    }
    let mut hash = Sha256::new();
    let n = io::copy(&mut (&file).take(meta.len().saturating_add(1)), &mut hash)
        .map_err(|_| "unavailable")?;
    if n != meta.len() || format!("sha256:{:x}", hash.finalize()) != row.expected {
        return Err("changed");
    }
    // Confirm the binding again after reading. Refuse a rename, reparse
    // point or checkout replacement, even if the filename is unchanged.
    let now = open_nofollow(root, relative)
        .and_then(|f| f.metadata())
        .map_err(|_| "unavailable")?;
    if (
        now.dev(),
        now.ino(),
        now.nlink(),
        now.len(),
        now.modified().ok(),
    ) != (meta.dev(), meta.ino(), 1, meta.len(), meta.modified().ok())
    {
        return Err("changed");
    }
    if turn_directory::identity(root).as_deref().ok() != Some(row.identity.as_str()) {
        return Err("unavailable");
    }
    Ok((path, meta.len()))
}

fn parse_cursor(value: &str) -> Result<(i64, i64), String> {
    let (t, p) = value.split_once('.').ok_or(LIST_ERROR)?;
    let t = i64::from_str_radix(t, 16).map_err(|_| LIST_ERROR)?;
    let p = i64::from_str_radix(p, 16).map_err(|_| LIST_ERROR)?;
    if t <= 0 || p < 0 {
        return Err(LIST_ERROR.into());
    }
    Ok((t, p))
}

async fn list(
    db: &SqlitePool,
    session: Option<&str>,
    roots: Option<&[String]>,
    query: Option<&str>,
    cursor: Option<&str>,
    limit: usize,
) -> Result<Page, String> {
    let limit = limit.clamp(1, 100);
    let query = query.unwrap_or_default().trim().to_lowercase();
    let before = cursor.map(parse_cursor).transpose()?;
    let rows = lookup(db, session, roots, before, None, &query, limit + 1).await?;
    // The journal stream is dropped before any filesystem I/O. Work only
    // on the requested page, off the UI and async runtime threads.
    tokio::task::spawn_blocking(move || {
        let mut items = Vec::new();
        let mut next_cursor = None;
        let mut last = None;
        // A single large document remains accessible, but don't hash
        // another entire page of such files in the same request.
        let mut remaining = 128u64 * 1024 * 1024;
        // Advance by inspected rows, even if an alias resolves into a hidden
        // directory. The extra SQL row only tells us there is another page.
        for (index, (row, hint)) in rows.into_iter().enumerate() {
            if index >= limit || remaining == 0 {
                next_cursor = last;
                break;
            }
            last = Some(row.cursor());
            let Some(rel) = row.relative(hint) else {
                continue;
            };
            let (status, size_bytes) = match verify(&row, &rel) {
                Ok((_, n)) => {
                    remaining = remaining.saturating_sub(n);
                    ("available", Some(n))
                }
                Err(status) => (status, None),
            };
            items.push(OutputFile {
                id: row.id(),
                session_id: row.session_id,
                session_title: row.session_title,
                root_turn_id: row.root_turn_id,
                tool_call_id: row.tool_call_id,
                name: rel
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                relative_path: rel.to_string_lossy().replace('\\', "/"),
                created_at: row.created_at,
                size_bytes,
                status,
            });
        }
        Page { items, next_cursor }
    })
    .await
    .map_err(|_| LIST_ERROR.to_owned())
}

#[tauri::command]
pub(crate) async fn list_output_files(
    state: tauri::State<'_, AppState>,
    session_id: Option<String>,
    root_turn_ids: Option<Vec<String>>,
    query: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
) -> Result<Page, String> {
    let db = state.db.read().await.clone();
    list(
        &db,
        session_id.as_deref(),
        root_turn_ids.as_deref(),
        query.as_deref(),
        cursor.as_deref(),
        limit.unwrap_or(30),
    )
    .await
}

async fn resolve(db: &SqlitePool, id: &str) -> Result<PathBuf, String> {
    let (cursor, _) = id.rsplit_once('.').ok_or(UNAVAILABLE)?;
    let (seq, _) = parse_cursor(cursor).map_err(|_| UNAVAILABLE)?;
    let (row, hint) = lookup(db, None, None, None, Some(seq), "", usize::MAX)
        .await?
        .into_iter()
        .find(|(r, _)| r.id() == id)
        .ok_or(UNAVAILABLE)?;
    tokio::task::spawn_blocking(move || {
        let relative = row.relative(hint).ok_or("unavailable")?;
        verify(&row, &relative).map(|v| v.0)
    })
    .await
    .map_err(|_| UNAVAILABLE)?
    .map_err(|_| UNAVAILABLE.to_owned())
}

#[tauri::command]
pub(crate) async fn open_output_file(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    id: String,
    reveal: Option<bool>,
) -> Result<(), String> {
    let db = state.db.read().await.clone();
    let path = resolve(&db, &id).await?;
    tokio::task::spawn_blocking(move || {
        chat_links::open_local(&app, &path, reveal.unwrap_or(false))
    })
    .await
    .map_err(|_| UNAVAILABLE)?
    .map_err(|_| "无法打开产出物，请在文件夹中查看。".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::db::connect_startup;
    use crate::tools::{pptx, ExecCtx};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use sqlx::SqlitePool;
    use std::{fs, path::Path};

    async fn bind(db: &SqlitePool, session: &str, source: &Path, work: &Path) -> String {
        let root = format!("turn-{session}");
        sqlx::query(
            "INSERT INTO sessions(id,title,cwd,model_id,created_at,updated_at,delivery_mode,kind)
            VALUES (?,?,?,'fixture',1,1,'thin',?)",
        )
        .bind(session)
        .bind(format!("计划 {session}"))
        .bind(source.to_str().unwrap())
        .bind(if work == source { "quick" } else { "project" })
        .execute(db)
        .await
        .unwrap();
        let control = crate::ChatRunControl::pending();
        let admitted = super::super::admit_persisted_chat_turn(
            db,
            &control,
            session,
            Some(&root),
            "生成汇报文件",
        )
        .await
        .unwrap();
        let obj = admitted.objective.id;
        if work != source {
            sqlx::query("INSERT INTO execution_workspaces (id,objective_id,session_id,repo_identity,repo_root,
                git_common_dir,worktree_path,branch_name,base_ref,base_sha,state,created_at,updated_at)
                VALUES (?,?,?,?,'project','git',?,'branch','main','base','active',1,1)")
                .bind(session).bind(&obj).bind(session).bind(session).bind(work.to_str().unwrap())
                .execute(db).await.unwrap();
        }
        let directory = json!({
            "objective": obj,
            "source": super::super::turn_directory::identity(source).unwrap(),
            "execution": super::super::turn_directory::identity(work).unwrap()
        });
        sqlx::query("INSERT INTO gate_events(id,session_id,kind,content,created_at) VALUES (?,?,'turn_directory',?,1)")
            .bind(format!("turn-directory:{root}")).bind(session).bind(directory.to_string()).execute(db).await.unwrap();
        super::super::settle_chat_run_control(db, &control.run_instance_id)
            .await
            .unwrap();
        control.run_instance_id.clone()
    }

    async fn record(
        db: &SqlitePool,
        session: &str,
        run: &str,
        cwd: &Path,
        call: &str,
        tool: &str,
        args: serde_json::Value,
    ) {
        let path = cwd
            .join(
                args["out_path"]
                    .as_str()
                    .unwrap_or(args["path"].as_str().unwrap()),
            )
            .canonicalize()
            .unwrap();
        let digest = |data: &[u8]| format!("sha256:{:x}", Sha256::digest(data));
        let meta = json!({
            "native_file": {"target":digest(path.as_os_str().as_encoded_bytes()),"expected":digest(&fs::read(path).unwrap())},
            "write_owner": {"run":run,"cwd":digest(cwd.as_os_str().as_encoded_bytes()),"attempt":call}
        });
        insert(db, session, call, tool, args, meta).await;
    }

    async fn insert(
        db: &SqlitePool,
        session: &str,
        call: &str,
        tool: &str,
        args: serde_json::Value,
        meta: serde_json::Value,
    ) {
        let calls = json!([{"id":call,"function":{"name":tool,"arguments":args.to_string()}}]);
        let key = crate::trajectory::trace_record_id(session, call);
        sqlx::query("INSERT INTO messages(id,session_id,role,content,created_at,tool_calls) VALUES (?,?,'assistant','',2,?)")
            .bind(&key).bind(session).bind(calls.to_string()).execute(db).await.unwrap();
        sqlx::query(
            "INSERT INTO tool_calls(id,message_id,tool_name,arguments,status,created_at,metadata)
                    VALUES (?,?,?,'{}','done',2,?)",
        )
        .bind(&key)
        .bind(&key)
        .bind(tool)
        .bind(meta.to_string())
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dot049_output_accepts_the_selected_and_physical_workspace_spellings() {
        let tmp = tempfile::tempdir().unwrap();
        let db = connect_startup(tmp.path().join("state.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let real = tmp.path().join("项目 (1)");
        fs::create_dir(&real).unwrap();
        let physical = real.canonicalize().unwrap();
        #[cfg(unix)]
        let selected = {
            let alias = tmp.path().join("selected");
            std::os::unix::fs::symlink(&physical, &alias).unwrap();
            alias
        };
        #[cfg(windows)]
        let selected = PathBuf::from(physical.to_str().unwrap().strip_prefix(r"\\?\").unwrap());
        let run = bind(&db, "s", &selected, &selected).await;
        let ctx = ExecCtx::new(selected.clone(), None);
        for (id, root) in [("logical", &selected), ("canonical", &physical)] {
            let args = json!({"path":root.join(format!("报告/{id}.txt")), "content":id});
            let result = crate::tools::write::execute(args.clone(), &ctx)
                .await
                .unwrap();
            assert!(!result.is_error, "{}", result.content);
            let mut meta = result.metadata.unwrap();
            meta["write_owner"] = json!({"run":run, "attempt":id, "cwd":digest(selected.as_os_str().as_encoded_bytes())});
            insert(&db, "s", id, "write_file", args, meta).await;
        }
        let items = list(&db, Some("s"), None, None, None, 10)
            .await
            .unwrap()
            .items;
        assert_eq!(items.len(), 2, "both native writes must have links");
        for item in items {
            assert_eq!(item.status, "available");
            assert_eq!(
                item.relative_path,
                format!("报告/{}.txt", item.tool_call_id)
            );
            let opened = resolve(&db, &item.id).await.unwrap();
            assert_eq!(opened, physical.join("报告").join(item.name));
            assert_eq!(fs::read_to_string(opened).unwrap(), item.tool_call_id);
        }
        // A canonical alias may only be recognized as private once the
        // selected root is resolved, after the bounded SQL query returns.
        let hidden = physical.join(".private").join("draft.txt");
        fs::create_dir(hidden.parent().unwrap()).unwrap();
        fs::write(&hidden, "draft").unwrap();
        record(
            &db,
            "s",
            &run,
            &selected,
            "hidden",
            "write_file",
            json!({"path":hidden}),
        )
        .await;
        let mut cursor = None;
        let mut names = Vec::new();
        for _ in 0..4 {
            let page = list(&db, Some("s"), None, None, cursor.as_deref(), 1)
                .await
                .unwrap();
            names.extend(page.items.into_iter().map(|item| item.name));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(names, ["canonical.txt", "logical.txt"]);
        assert!(cursor.is_none());
        #[cfg(unix)]
        {
            let other = tmp.path().join("other");
            fs::create_dir_all(other.join("报告")).unwrap();
            fs::write(other.join("报告/logical.txt"), "logical").unwrap();
            fs::remove_file(&selected).unwrap();
            std::os::unix::fs::symlink(other, &selected).unwrap();
            let items = list(&db, Some("s"), None, None, None, 10)
                .await
                .unwrap()
                .items;
            assert!(!items.is_empty());
            for item in items {
                assert_eq!(item.status, "unavailable");
                assert!(resolve(&db, &item.id).await.is_err());
            }
        }
        db.close().await;
    }

    #[tokio::test]
    async fn dot049_exact_pptx_after_restart_never_uses_project_namesake() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let work = tmp.path().join("work (1)");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&work).unwrap();
        let path = tmp.path().join("state.sqlite");
        let db = connect_startup(path.to_str().unwrap()).await.unwrap();
        let run = bind(&db, "s", &source, &work).await;
        let name = "汇报 (1).pptx";
        fs::write(source.join(name), "other").unwrap();
        let args = json!({"path":name,"slides":[{"title":"本轮成果"}]});
        let output = pptx::execute(args.clone(), &ExecCtx::new(work.clone(), None))
            .await
            .unwrap();
        assert!(!output.is_error, "{}", output.content);
        record(&db, "s", &run, &work, "create", "write_pptx", args).await;
        db.close().await;
        let db = connect_startup(path.to_str().unwrap()).await.unwrap();
        let page = list(&db, Some("s"), None, None, None, 10).await.unwrap();
        assert_eq!(page.items.len(), 1);
        let item = &page.items[0];
        assert_eq!(item.root_turn_id, "turn-s");
        assert_eq!(item.tool_call_id, "create");
        assert_eq!(item.name, name);
        assert_eq!(item.status, "available");
        assert_eq!(
            resolve(&db, &item.id).await.unwrap(),
            work.join(name).canonicalize().unwrap()
        );
        sqlx::query("UPDATE execution_workspaces SET state='closed'")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            list(&db, None, None, None, None, 10).await.unwrap().items[0].status,
            "unavailable"
        );
        assert!(resolve(&db, &item.id).await.is_err());
        sqlx::query("UPDATE execution_workspaces SET state='active'")
            .execute(&db)
            .await
            .unwrap();
        fs::write(work.join(name), "changed").unwrap();
        assert!(resolve(&db, &item.id).await.is_err());
        assert_eq!(
            list(&db, None, None, None, None, 10).await.unwrap().items[0].status,
            "changed"
        );
        fs::remove_file(work.join(name)).unwrap();
        assert!(resolve(&db, &item.id).await.is_err());
        assert_eq!(
            list(&db, None, None, None, None, 10).await.unwrap().items[0].status,
            "missing"
        );
        assert_eq!(fs::read(source.join(name)).unwrap(), b"other");
        db.close().await;
    }

    #[tokio::test]
    async fn dot049_quick_task_search_pages_and_distinguishes_new_output_from_input() {
        let tmp = tempfile::tempdir().unwrap();
        let db = connect_startup(tmp.path().join("state.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let cwd = tmp.path();
        let run = bind(&db, "first", cwd, cwd).await;
        let second = bind(&db, "second", cwd, cwd).await;
        fs::create_dir(cwd.join("报告")).unwrap();
        fs::create_dir(cwd.join("另一份")).unwrap();
        let source = "原件.pptx";
        let output = "报告/结果.pptx";
        let other = "另一份/结果.pptx";
        fs::write(cwd.join(source), "source").unwrap();
        fs::write(cwd.join(output), "one").unwrap();
        fs::write(cwd.join(other), "two").unwrap();
        for (call, tool, path, out) in [
            ("create", "write_pptx", output, None),
            ("edit", "edit_pptx", source, Some(output)),
            ("format", "format_pptx", source, Some(other)),
        ] {
            record(
                &db,
                "first",
                &run,
                cwd,
                call,
                tool,
                json!({"path":path,"out_path":out}),
            )
            .await;
        }
        record(
            &db,
            "second",
            &second,
            cwd,
            "edit",
            "write_pptx",
            json!({"path":output}),
        )
        .await;
        let page = list(&db, None, None, Some("结果.PPTX"), None, 2)
            .await
            .unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].session_id, "second");
        assert_eq!(page.items[1].relative_path, other);
        let next = page.next_cursor.as_deref().unwrap();
        let tail = list(&db, None, None, Some("结果.PPTX"), Some(next), 2)
            .await
            .unwrap();
        assert_eq!(tail.items.len(), 1);
        assert_eq!(tail.items[0].tool_call_id, "edit");
        assert_eq!(tail.items[0].relative_path, output);
        assert!(tail.next_cursor.is_none());
        assert_eq!(
            resolve(&db, &tail.items[0].id).await.unwrap(),
            cwd.join(output).canonicalize().unwrap()
        );
        assert_eq!(
            list(&db, None, None, Some("计划 FIRST"), None, 20)
                .await
                .unwrap()
                .items
                .len(),
            2
        );
        let roots = ["turn-first".to_owned()];
        for (s, expected) in [("first", 2), ("second", 0)] {
            assert_eq!(
                list(&db, Some(s), Some(&roots), None, None, 10)
                    .await
                    .unwrap()
                    .items
                    .len(),
                expected
            );
        }
        assert!(list(&db, Some("first"), Some(&[]), None, None, 10)
            .await
            .unwrap()
            .items
            .is_empty());
        assert!(list(&db, None, None, None, Some("bad cursor"), 10)
            .await
            .is_err());
        db.close().await;
    }

    #[tokio::test]
    async fn dot049_files_are_not_guessed_from_text_or_invalid_history() {
        let tmp = tempfile::tempdir().unwrap();
        let db = connect_startup(tmp.path().join("state.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let cwd = tmp.path();
        let run = bind(&db, "s", cwd, cwd).await;
        for name in [
            "not-a-document.rs",
            ".private.txt",
            "read.txt",
            "failed.txt",
            "fake.txt",
            "other.txt",
            "replay.txt",
            "good.txt",
            "malformed.txt",
        ] {
            fs::write(cwd.join(name), name).unwrap();
            record(
                &db,
                "s",
                &run,
                cwd,
                name,
                if name == "read.txt" {
                    "read_file"
                } else {
                    "write_file"
                },
                json!({"path":name}),
            )
            .await;
        }
        sqlx::raw_sql("UPDATE tool_calls SET status='error' WHERE id='s:failed.txt';
            UPDATE tool_calls SET metadata='{}' WHERE id='s:fake.txt';
            UPDATE tool_calls SET metadata='{' WHERE id='s:malformed.txt';
            UPDATE tool_calls SET metadata=json_set(metadata,'$.receipt_replayed',1) WHERE id='s:replay.txt';
            UPDATE tool_calls SET metadata=json_set(metadata,'$.write_owner.run','other') WHERE id='s:other.txt';")
            .execute(&db).await.unwrap();
        let page = list(&db, None, None, None, None, 100).await.unwrap();
        assert_eq!(page.items.len(), 1);
        let item = &page.items[0];
        assert_eq!(item.name, "good.txt");
        assert!(resolve(&db, "good.txt").await.is_err());
        assert!(resolve(&db, &format!("{}0", item.id)).await.is_err());
        sqlx::query("UPDATE tool_calls SET metadata=json_set(metadata,'$.write_owner.cwd','other') WHERE id='s:good.txt'")
            .execute(&db).await.unwrap();
        assert!(resolve(&db, &item.id).await.is_err());
        for kind in ["anonymous", "project_pm_archived"] {
            sqlx::query("UPDATE sessions SET kind=? WHERE id='s'")
                .bind(kind)
                .execute(&db)
                .await
                .unwrap();
            assert!(list(&db, None, None, None, None, 10)
                .await
                .unwrap()
                .items
                .is_empty());
            assert!(resolve(&db, &item.id).await.is_err());
        }
        sqlx::query("DELETE FROM sessions WHERE id='s'")
            .execute(&db)
            .await
            .unwrap();
        assert!(list(&db, None, None, None, None, 10)
            .await
            .unwrap()
            .items
            .is_empty());
        assert!(resolve(&db, &item.id).await.is_err());
        db.close().await;
    }

    #[tokio::test]
    async fn dot049_script_receipts_page_within_a_single_call_and_recheck_each_file() {
        let tmp = tempfile::tempdir().unwrap();
        let db = connect_startup(tmp.path().join("state.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let cwd = tmp.path();
        let run = bind(&db, "q", cwd, cwd).await;
        let files = [
            "简报.pdf",
            "书稿.docx",
            "分析.xlsx",
            "网页.html",
            "合辑.zip",
            "图像.png",
            "名单.csv",
            "记录.md",
        ];
        let mut proofs = Vec::new();
        for name in files {
            fs::write(cwd.join(name), name).unwrap();
            let path = cwd.join(name).canonicalize().unwrap();
            proofs.push(json!({"path":name,"expected":digest(name.as_bytes()),"target":digest(path.as_os_str().as_encoded_bytes())}));
        }
        let args = json!({"command":"python make.py"});
        let meta = json!({"native_outputs":proofs,"write_owner":{"run":run,"cwd":digest(cwd.as_os_str().as_encoded_bytes())}});
        insert(&db, "q", "build", "bash", args.clone(), meta).await;
        insert(
            &db,
            "q",
            "printed",
            "bash",
            args,
            json!({"write_owner":{"run":run}}),
        )
        .await;
        sqlx::query("UPDATE tool_calls SET result='Wrote fake.pptx' WHERE id='q:printed'")
            .execute(&db)
            .await
            .unwrap();
        let mut next = None;
        let mut results = Vec::new();
        for _ in 0..5 {
            let page = list(&db, None, None, None, next.as_deref(), 3)
                .await
                .unwrap();
            results.extend(page.items);
            next = page.next_cursor;
            if next.is_none() {
                break;
            }
        }
        assert!(next.is_none());
        assert_eq!(results.len(), files.len());
        for (result, name) in results.iter().zip(files) {
            assert_eq!(result.tool_call_id, "build");
            assert_eq!(result.name, name);
            assert_eq!(
                resolve(&db, &result.id).await.unwrap(),
                cwd.join(name).canonicalize().unwrap()
            );
        }
        let target = cwd.join(files[0]);
        fs::remove_file(&target).unwrap();
        fs::hard_link(cwd.join(files[1]), &target).unwrap();
        assert!(resolve(&db, &results[0].id).await.is_err());
        fs::remove_file(&target).unwrap();
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir().unwrap();
            let outside = elsewhere.path().join(files[0]);
            fs::write(&outside, files[0]).unwrap();
            std::os::unix::fs::symlink(outside, &target).unwrap();
            assert!(resolve(&db, &results[0].id).await.is_err());
        }
        db.close().await;
    }
}
