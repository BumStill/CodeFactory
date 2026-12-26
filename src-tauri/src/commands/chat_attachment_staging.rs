// SPDX-License-Identifier: Apache-2.0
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
    let url = format!("file://{path}")
        .replace('<', "%3C")
        .replace('>', "%3E")
        .replace('(', "%28")
        .replace(')', "%29");
    let url = if url.chars().any(char::is_whitespace) {
        format!("<{url}>")
    } else {
        url
    };
    let size = details.strip_prefix(&url)?.strip_prefix(") (")?.strip_suffix(')')?;
    let (amount, unit) = size.split_once(' ')?;
    if !matches!(unit, "KB" | "MB") || amount.parse::<f64>().is_err() {
        return None;
    }
    Some((stem, path))
}

pub(super) fn has_document_records(content: &str) -> bool {
    content.contains(UPLOAD_PATH_LABEL) && content.lines().any(|line| document_record(line).is_some())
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
    use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
    use cap_primitives::fs::open_dir_nofollow;
    use cap_std::fs::{Dir, OpenOptions};

    let root = Dir::open_ambient_dir(source, cap_std::ambient_authority())?.into_std_file();
    let data = open_dir_nofollow(&root, Path::new(".codefactory"))?;
    let uploads = Dir::from_std_file(open_dir_nofollow(&data, Path::new("attachments"))?);
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    uploads.open_with(name, &options)
}

fn copy_document(mut input: cap_std::fs::File, dest: &Path) -> io::Result<()> {
    use cap_fs_ext::MetadataExt;
    use io::Read;

    let before = input.metadata()?;
    if !before.is_file() || before.nlink() != 1 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a single-link attachment"));
    }
    if before.len() > crate::clipboard_attachments::MAX_ATTACHMENT_BYTES as u64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "attachment exceeds upload limit"));
    }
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
    let mut output = options.open(dest)?;
    let written = io::copy(&mut (&mut input).take(before.len()), &mut output)?;
    let after = input.metadata()?;
    if written != before.len() || after.len() != before.len() || after.nlink() != 1
        || after.modified().ok() != before.modified().ok()
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "attachment changed while copying"));
    }
    output.set_permissions(before.permissions().into_std(&output)?)
}

pub(super) fn prepare_document_attachments(
    content: &mut String,
    source_cwd: &Path,
    execution_cwd: &Path,
) -> io::Result<()> {
    if !content.contains(UPLOAD_PATH_LABEL) || source_cwd == execution_cwd {
        return Ok(());
    }
    let source = source_cwd.canonicalize()?;
    let workspace = execution_cwd.canonicalize()?;
    if source == workspace {
        return Ok(());
    }
    let upload_root = source.join(".codefactory").join("attachments");
    // Do not treat a relocated attachment directory as authority to import
    // files from any other path on the machine.
    match upload_root.canonicalize() {
        Ok(root) if root == upload_root => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }

    let mut staging: Option<tempfile::TempDir> = None;
    let mut rewritten = String::with_capacity(content.len());
    for segment in content.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\r', '\n']);
        let Some((stem, raw)) = document_record(line) else {
            rewritten.push_str(segment);
            continue;
        };
        let path = native_upload_path(raw);
        if !path.is_absolute()
            || path.parent().and_then(|parent| parent.canonicalize().ok()).as_ref() != Some(&upload_root)
        {
            rewritten.push_str(segment);
            continue;
        }
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || path.canonicalize()?.parent() != Some(upload_root.as_path()) {
            rewritten.push_str(segment);
            continue;
        }
        if metadata.len() > crate::clipboard_attachments::MAX_ATTACHMENT_BYTES as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "attachment exceeds upload limit"));
        }
        let name = path.file_name().and_then(|name| name.to_str()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid attachment filename")
        })?;
        let dir = match &staging {
            Some(dir) => dir,
            None => {
                let cache = workspace.join(".codefactory-cache");
                match fs::create_dir(&cache) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                if cache.canonicalize()? != cache {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "attachment cache resolves outside its expected path"));
                }
                let dir = tempfile::Builder::new().prefix("chat-attachments-").tempdir_in(cache)?;
                // User repositories need not ignore CodeFactory's cache.
                fs::write(dir.path().join(".gitignore"), "*\n")?;
                staging.insert(dir)
            }
        };
        let input = open_document(&source, name)?;
        let name = format!("{}-{name}", uuid::Uuid::new_v4().simple());
        copy_document(input, &dir.path().join(&name))?;
        let dir_name = dir.path().file_name().and_then(|name| name.to_str()).expect("generated directory name");
        let relative = format!(".codefactory-cache/{dir_name}/{name}");
        let link = relative.replace('<', "%3C").replace('>', "%3E").replace('(', "%28").replace(')', "%29");
        rewritten.push_str(&format!("{stem}(<{link}>){UPLOAD_PATH_LABEL}{relative}"));
        rewritten.push_str(&segment[line.len()..]);
    }
    if let Some(dir) = staging {
        let _ = dir.keep();
        *content = rewritten;
    }
    Ok(())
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
