// SPDX-License-Identifier: Apache-2.0
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    file_lock, path_sanity, test_path, unified_diff_for_path, workspace_path, ExecCtx, ToolOutput,
};
use crate::errors::Result;
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};

#[derive(Deserialize)]
struct Args {
    path: String,
    content: String,
}

pub fn definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "write_file".into(),
            description: "Create or overwrite a file with the given content.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path":    { "type": "string", "description": "Workspace-relative path, or an absolute path inside the workspace" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        },
    }
}

pub async fn execute(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    // Validate required strings before deserialisation so null and absent
    // fields identify the exact repair, without echoing potentially private content.
    for field in ["path", "content"] {
        if args.get(field).and_then(Value::as_str).is_none() {
            return Ok(ToolOutput::err(format!(
                "Invalid arguments for write_file: field `{field}` expected string (not null or missing). Re-issue write_file with both path and content as JSON strings."
            )));
        }
    }
    let a: Args = match serde_json::from_value(args.clone()) {
        Ok(v) => v,
        Err(e) => {
            return Ok(ToolOutput::err(format!(
                "Invalid arguments for write_file: {e}. Received: {}",
                serde_json::to_string(&args)
                    .unwrap_or_else(|_| "<unprintable>".into())
                    .chars()
                    .take(300)
                    .collect::<String>(),
            )))
        }
    };

    let path = match workspace_path::resolve_writable(&ctx.cwd, &a.path) {
        Ok(path) => path,
        Err(err) => {
            if let Some(refusal) =
                crate::agent::recovery_file_refusal(ctx, std::path::Path::new(&a.path), None).await?
            {
                return Ok(refusal);
            }
            return Ok(ToolOutput::err(err.message()));
        }
    };

    // Hallucinated-path guard: catch obvious typos against existing siblings
    // before any IO. Returns a corrective suggestion so the model can retry
    // with the right path on the next turn. Genuine new directories with
    // distinct names (no near-neighbour) sail through.
    if let Some(s) = path_sanity::check(&path) {
        if let Some(refusal) = crate::agent::recovery_file_refusal(ctx, &path, None).await? {
            return Ok(refusal);
        }
        return Ok(ToolOutput::err(path_sanity::format_error(
            &s,
            &path,
            "write_file",
        )));
    }

    // Serialise read+write per-file so a parallel edit on the same file can't
    // race with us. Different files still run fully in parallel.
    let _guard = file_lock::acquire(&path).await;

    let original = tokio::fs::read_to_string(&path).await.unwrap_or_default();

    // atomic_write handles mkdir, write to temp file, and atomic rename with
    // Windows sharing-violation retry.
    let expected_bytes = a.content.as_bytes();
    if let Some(refusal) = crate::agent::recovery_file_refusal(ctx, &path, Some(expected_bytes)).await? {
        return Ok(refusal);
    }
    file_lock::atomic_write(&path, expected_bytes).await?;

    // Read back and verify byte-for-byte. The user reported a class of bugs
    // where write_file appeared to succeed but the on-disk content was
    // missing characters / had stray edits. Most root causes were upstream
    // (SSE chunk truncation, since fixed), but a post-write hash check is
    // cheap insurance and produces an actionable error instead of silent
    // corruption when it does happen.
    let actual = tokio::fs::read(&path).await?;
    if actual != expected_bytes {
        return Ok(ToolOutput::err(format!(
            "write_file integrity check failed for {}: expected {} bytes, found {} bytes on disk. \
             This usually means the upstream tool-call arguments arrived corrupted. \
             Re-issue the write with the exact content.",
            path.display(),
            expected_bytes.len(),
            actual.len(),
        )));
    }

    let diff = unified_diff_for_path(&a.path, &original, &a.content);
    let mut body = format!(
        "Written {} bytes to {}\n\n```diff\n{diff}```",
        a.content.len(),
        path.display()
    );
    // If we just touched a test file, prepend the discipline banner so the
    // model sees it in its own context and is obliged (by the system
    // prompt) to justify the change.
    if test_path::is_test_path(&std::path::Path::new(&a.path)) {
        body = format!("{}\n{}", test_path::TEST_MODIFIED_BANNER, body);
    }
    Ok(verified_output(body, &path, &actual))
}

/// Both native writers call this while holding the file lock, after the
/// read-back matched. Do not predict an edit from a second, unlocked read.
pub(super) fn verified_output(body: String, path: &std::path::Path, actual: &[u8]) -> ToolOutput {
    use sha2::{Digest, Sha256};
    let digest = |data: &[u8]| format!("sha256:{:x}", Sha256::digest(data));
    let target = path.canonicalize().ok()
        .map(|p| digest(p.as_os_str().as_encoded_bytes()));
    ToolOutput::ok(body).with_metadata(json!({
        "native_file": { "target": target, "expected": digest(actual) }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("codefactory-write-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[tokio::test]
    async fn dot010w_only_rebase_the_selected_workspace_spelling() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("项目 (1)");
        std::fs::create_dir(&real).unwrap();
        #[cfg(unix)]
        let selected = {
            let alias = root.path().join("selected");
            std::os::unix::fs::symlink(&real, &alias).unwrap();
            alias
        };
        #[cfg(windows)]
        let selected = {
            let canonical = real.canonicalize().unwrap();
            let raw = canonical.to_str().unwrap();
            std::path::PathBuf::from(raw.strip_prefix(r"\\?\").unwrap_or(raw))
        };
        let ctx = ExecCtx::new(selected.clone(), None);
        let target = selected.join("out").join("结果.txt");
        for body in ["一", "二"] {
            let out = execute(json!({"path":target, "content":body}), &ctx).await.unwrap();
            assert!(!out.is_error, "{}", out.content);
            let path = workspace_path::resolve_existing(&ctx.cwd, target.to_str().unwrap()).unwrap();
            assert_eq!(path, real.join("out/结果.txt").canonicalize().unwrap());
            assert_eq!(std::fs::read_to_string(path).unwrap(), body);
        }
        let outside = root.path().join("outside.txt");
        let bad = selected.join("../outside.txt");
        for path in [&bad, &outside] {
            let out = execute(json!({"path":path, "content":"no"}), &ctx).await.unwrap();
            assert!(out.is_error && out.content.contains("outside the workspace"));
        }
        assert!(!outside.exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path(), real.join("escape")).unwrap();
            let path = selected.join("escape/outside.txt");
            let out = execute(json!({"path":path, "content":"no"}), &ctx).await.unwrap();
            assert!(out.is_error && out.content.contains("outside the workspace"));
            assert!(!outside.exists());
        }
        #[cfg(windows)]
        {
            let canonical = real.canonicalize().unwrap();
            let slashes = target.to_str().unwrap().replace('\\', "/");
            assert_eq!(
                workspace_path::resolve_existing(&canonical, &slashes).unwrap(),
                target.canonicalize().unwrap()
            );
            let nested = selected.join("new/report.pptx");
            assert_eq!(
                workspace_path::resolve_writable(&canonical, nested.to_str().unwrap()).unwrap(),
                canonical.join("new/report.pptx")
            );
        }
    }

    #[tokio::test]
    async fn m144_write_file_invalid_fields_are_actionable_tool_results() {
        let cwd = temp_dir();
        for args in [json!({"path":"a.txt", "content":null}), json!({"path":"a.txt"}), json!({"path":null,"content":"ok"}), json!(null)] {
            let output = execute(args, &ExecCtx::new(cwd.clone(), None)).await.unwrap();
            assert!(output.is_error);
            assert!(output.content.contains("expected string"), "{}", output.content);
            assert!(output.content.contains("path") || output.content.contains("content"));
            assert!(!output.content.contains("Received:"), "must not echo payload");
        }
        assert!(!cwd.join("a.txt").exists());
        std::fs::remove_dir_all(cwd).unwrap();
    }

    #[tokio::test]
    async fn write_file_result_includes_unified_diff_for_changed_file() {
        let cwd = temp_dir();
        let file_path = cwd.join("notes.txt");
        std::fs::write(&file_path, "alpha\nold\n").expect("seed file");

        let output = execute(
            json!({
                "path": "notes.txt",
                "content": "alpha\nnew\n"
            }),
            &ExecCtx::new(cwd.clone(), None),
        )
        .await
        .expect("write succeeds");

        let _ = std::fs::remove_dir_all(cwd);

        assert!(!output.is_error);
        assert!(output.content.contains("Written 10 bytes to"));
        assert!(output.content.contains("--- a/notes.txt"));
        assert!(output.content.contains("+++ b/notes.txt"));
        assert!(output.content.contains("@@ -1,2 +1,2 @@"));
        assert!(output.content.contains(" alpha"));
        assert!(output.content.contains("-old"));
        assert!(output.content.contains("+new"));
    }

    #[tokio::test]
    async fn write_file_rejects_parent_traversal_outside_workspace() {
        let root = temp_dir();
        let cwd = root.join("workspace");
        std::fs::create_dir_all(&cwd).expect("create workspace");
        let outside = root.join("owned.txt");

        let output = execute(
            json!({
                "path": "../owned.txt",
                "content": "owned"
            }),
            &ExecCtx::new(cwd, None),
        )
        .await
        .expect("tool returns output");

        let outside_exists = outside.exists();
        let _ = std::fs::remove_dir_all(root);

        assert!(output.is_error);
        assert!(output.content.contains("outside the workspace"));
        assert!(!outside_exists);
    }
}
