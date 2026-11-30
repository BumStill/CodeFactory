// SPDX-License-Identifier: Apache-2.0
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use super::{path_sanity, workspace_path, ExecCtx, ToolOutput};
use crate::errors::Result;
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};

#[derive(Deserialize)]
struct Args {
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

const DOCUMENT_DEFAULT_CHARS: usize = 40_000;
const DOCUMENT_MAX_CHARS: usize = 40_000;
const DOCUMENT_TIMEOUT: Duration = Duration::from_secs(20);
const XLSX_SAFE_BYTES: u64 = 80 * 1024 * 1024;

struct DocumentWindow {
    text: String,
    total_chars: usize,
}

fn collect_window_char(ch: char, offset: usize, limit: usize, total: &mut usize, out: &mut String) {
    if *total >= offset && *total < offset.saturating_add(limit) {
        out.push(ch);
    }
    *total += 1;
}

fn collect_window_text(text: &str, offset: usize, limit: usize, total: &mut usize, out: &mut String) {
    for ch in text.chars() {
        collect_window_char(ch, offset, limit, total, out);
    }
}

fn extract_docx_window(path: &Path, offset: usize, limit: usize, started: Instant) -> Result<DocumentWindow> {
    use quick_xml::events::Event;

    let file = std::fs::File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| crate::errors::AppError::Other(format!("Invalid docx zip: {e}")))?;
    let xml = archive
        .by_name("word/document.xml")
        .map_err(|e| crate::errors::AppError::Other(format!("Missing word/document.xml: {e}")))?;
    let mut reader = quick_xml::Reader::from_reader(BufReader::new(xml));
    let mut buf = Vec::new();
    let mut out = String::new();
    let mut total = 0usize;
    let mut needs_space = false;
    loop {
        if started.elapsed() > DOCUMENT_TIMEOUT {
            return Err(crate::errors::AppError::Other("Document read timed out after 20 seconds".into()));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Text(text)) => {
                let decoded = text
                    .decode()
                    .map_err(|e| crate::errors::AppError::Other(format!("Invalid docx XML text: {e}")))?;
                if needs_space && !decoded.trim().is_empty() {
                    collect_window_char(' ', offset, limit, &mut total, &mut out);
                }
                collect_window_text(decoded.trim(), offset, limit, &mut total, &mut out);
                needs_space = !decoded.trim().is_empty();
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => return Err(crate::errors::AppError::Other(format!("Invalid docx XML: {e}"))),
        }
        buf.clear();
    }
    Ok(DocumentWindow { text: out, total_chars: total })
}

fn extract_pptx_window(path: &Path, offset: usize, limit: usize, started: Instant) -> Result<DocumentWindow> {
    let file = std::fs::File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| crate::errors::AppError::Other(format!("Invalid pptx zip: {e}")))?;
    let mut slides = Vec::new();
    for idx in 0..archive.len() {
        let entry = archive.by_index(idx)
            .map_err(|e| crate::errors::AppError::Other(format!("Could not read pptx entry: {e}")))?;
        let name = entry.name().to_string();
        if name.starts_with("ppt/slides/slide") && name.ends_with(".xml") {
            slides.push(name);
        }
    }
    slides.sort_by_key(|name| name.trim_start_matches("ppt/slides/slide").trim_end_matches(".xml").parse::<usize>().unwrap_or(usize::MAX));
    let mut out = String::new();
    let mut total = 0usize;
    for (index, name) in slides.iter().enumerate() {
        if started.elapsed() > DOCUMENT_TIMEOUT {
            return Err(crate::errors::AppError::Other("Document read timed out after 20 seconds".into()));
        }
        let marker = format!("[Slide {}]\n", index + 1);
        collect_window_text(&marker, offset, limit, &mut total, &mut out);
        let entry = archive.by_name(name)
            .map_err(|e| crate::errors::AppError::Other(format!("Could not read pptx slide {name}: {e}")))?;
        let mut reader = quick_xml::Reader::from_reader(BufReader::new(entry));
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(quick_xml::events::Event::Text(text)) => {
                    let decoded = text.decode().map_err(|e| crate::errors::AppError::Other(format!("Invalid pptx XML text: {e}")))?;
                    collect_window_text(decoded.trim(), offset, limit, &mut total, &mut out);
                    collect_window_char(' ', offset, limit, &mut total, &mut out);
                }
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(_) => {}
                Err(e) => return Err(crate::errors::AppError::Other(format!("Invalid pptx XML: {e}"))),
            }
            buf.clear();
        }
    }
    Ok(DocumentWindow { text: out, total_chars: total })
}

fn extract_pdf_window(path: &Path, offset: usize, limit: usize, started: Instant) -> Result<DocumentWindow> {
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut chunk = vec![0_u8; 64 * 1024];
    let mut out = String::new();
    let mut total = 0usize;
    loop {
        if started.elapsed() > DOCUMENT_TIMEOUT {
            return Err(crate::errors::AppError::Other("Document read timed out after 20 seconds".into()));
        }
        let read = reader.read(&mut chunk)?;
        if read == 0 { break; }
        let text = crate::knowledge::pdf_text_from_bytes(&chunk[..read]);
        collect_window_text(&text, offset, limit, &mut total, &mut out);
    }
    Ok(DocumentWindow { text: out, total_chars: total })
}

fn extract_document_window(path: &Path, offset: usize, limit: usize) -> Result<Option<DocumentWindow>> {
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or_default().to_ascii_lowercase();
    let started = Instant::now();
    match extension.as_str() {
        "docx" => extract_docx_window(path, offset, limit, started).map(Some),
        "pptx" => extract_pptx_window(path, offset, limit, started).map(Some),
        "pdf" => extract_pdf_window(path, offset, limit, started).map(Some),
        _ => Ok(None),
    }
}

pub fn definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "read_file".into(),
            description: "Read a file from disk. Returns line-numbered content. For Office \
documents (.docx / .pptx / .pdf), offset and limit are character-based and each call returns \
at most 40,000 characters with continuation parameters. To edit a .pptx while preserving its \
design, use read_pptx + edit_pptx. Large .xlsx files must use read_xlsx.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative path, or an absolute path inside the workspace" },
                    "offset": { "type": "integer", "description": "Start line for plain files (1-based); start character for documents (0-based)" },
                    "limit":  { "type": "integer", "description": "Max lines for plain files (default 2000); max characters for documents (default/max 40000)" }
                },
                "required": ["path"]
            }),
        },
    }
}

pub async fn execute(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    let Ok(a) = serde_json::from_value::<Args>(args) else {
        return Ok(ToolOutput::err("Invalid arguments"));
    };

    let path = match workspace_path::resolve_existing(&ctx.cwd, &a.path) {
        Ok(path) => path,
        Err(err) => {
            if let Some(path) = err.path() {
                if let Some(s) = path_sanity::check(path) {
                    return Ok(ToolOutput::err(path_sanity::format_error(
                        &s,
                        path,
                        "read_file",
                    )));
                }
            }
            return Ok(ToolOutput::err(err.message()));
        }
    };
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or_default().to_ascii_lowercase();
    if extension == "xlsx" {
        let size = std::fs::metadata(&path).map(|metadata| metadata.len()).unwrap_or(0);
        if size >= XLSX_SAFE_BYTES {
            return Ok(ToolOutput::err(format!(
                "大型 XLSX 不通过 read_file 展开：文件为 {} 字节。请改用 read_xlsx，并通过 sheet、start_row、row_limit 按范围读取。",
                size
            )));
        }
    }

    // Document formats are binary containers. Read them through a bounded,
    // streaming window so offset/limit cannot dump the entire document.
    let document_offset = a.offset.unwrap_or(0);
    let document_limit = a.limit.unwrap_or(DOCUMENT_DEFAULT_CHARS).clamp(1, DOCUMENT_MAX_CHARS);
    match extract_document_window(&path, document_offset, document_limit) {
        Ok(Some(window)) => {
            let returned = window.text.chars().count();
            let end = document_offset.saturating_add(returned).min(window.total_chars);
            let body = if window.text.trim().is_empty() {
                "[no extractable text — the document may be image-only or empty]".to_string()
            } else {
                window.text
            };
            let continuation = if end < window.total_chars {
                format!("\n\n[returned characters {document_offset}..{end} of {} total characters; continue with offset={end}, limit={document_limit}]", window.total_chars)
            } else {
                format!("\n\n[returned characters {document_offset}..{end} of {} total characters; end of document]", window.total_chars)
            };
            return Ok(ToolOutput::ok(format!(
                "[extracted text from {}]\n\n{}{}",
                path.display(), body, continuation
            )));
        }
        Ok(None) => {}
        Err(e) => {
            return Ok(ToolOutput::err(format!(
                "Failed to extract text from {}: {e}",
                path.display()
            )));
        }
    }

    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) => {
            // If the path doesn't exist, see if it looks like a typo of a
            // real file and suggest the correction in the error.
            if let Some(s) = path_sanity::check(&path) {
                return Ok(ToolOutput::err(path_sanity::format_error(
                    &s,
                    &path,
                    "read_file",
                )));
            }
            return Ok(ToolOutput::err(format!(
                "Cannot open {}: {e}",
                path.display()
            )));
        }
    };

    let offset = a.offset.unwrap_or(1).saturating_sub(1);
    let limit = a.limit.unwrap_or(2000);

    let mut out = String::new();
    for (i, line) in BufReader::new(file).lines().enumerate() {
        if i < offset {
            continue;
        }
        if i >= offset + limit {
            out.push_str(&format!("\n[truncated after {} lines]", limit));
            break;
        }
        let line = line.map_err(|e| crate::errors::AppError::Io(e))?;
        out.push_str(&format!("{}\t{}\n", i + 1, line));
    }

    Ok(ToolOutput::ok(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use uuid::Uuid;
    use zip::write::SimpleFileOptions;

    fn temp_workspace() -> (std::path::PathBuf, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("codefactory-read-boundary-{}", Uuid::new_v4()));
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        (root, workspace)
    }

    fn write_docx(path: &std::path::Path, paragraphs: &[&str]) {
        let file = std::fs::File::create(path).expect("create docx");
        let mut archive = zip::ZipWriter::new(file);
        archive
            .start_file("word/document.xml", SimpleFileOptions::default())
            .expect("start document xml");
        write!(archive, "<w:document><w:body>").expect("write document start");
        for paragraph in paragraphs {
            write!(archive, "<w:p><w:r><w:t>{paragraph}</w:t></w:r></w:p>")
                .expect("write paragraph");
        }
        write!(archive, "</w:body></w:document>").expect("write document end");
        archive.finish().expect("finish docx");
    }

    fn write_large_zip_document(path: &std::path::Path, entry: &str, prefix: &str, suffix: &str) {
        let file = std::fs::File::create(path).expect("create large office file");
        let mut archive = zip::ZipWriter::new(file);
        archive
            .start_file(entry, SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored))
            .expect("start large office entry");
        archive.write_all(prefix.as_bytes()).expect("write prefix");
        let block = format!("<w:p><w:r><w:t>{}</w:t></w:r></w:p>", "bounded-office-content ".repeat(2048));
        let target = 80 * 1024 * 1024;
        let mut written = prefix.len();
        while written < target {
            archive.write_all(block.as_bytes()).expect("write synthetic block");
            written += block.len();
        }
        archive.write_all(suffix.as_bytes()).expect("write suffix");
        archive.finish().expect("finish large office file");
    }

    fn assert_bounded_page(output: &ToolOutput, limit: usize, next_offset: usize) {
        assert!(!output.is_error, "{}", output.content);
        assert!(output.content.chars().count() <= limit + 500, "returned {} chars", output.content.chars().count());
        assert!(output.content.contains("total characters"), "{}", output.content);
        assert!(output.content.contains(&format!("offset={next_offset}")), "{}", output.content);
    }

    #[tokio::test]
    async fn m299b_80mb_docx_and_pptx_are_bounded_and_continue() {
        let (root, workspace) = temp_workspace();
        write_large_zip_document(
            &workspace.join("large.docx"),
            "word/document.xml",
            "<w:document><w:body>",
            "</w:body></w:document>",
        );
        write_large_zip_document(
            &workspace.join("large.pptx"),
            "ppt/slides/slide1.xml",
            "<p:sld><p:cSld>",
            "</p:cSld></p:sld>",
        );
        for name in ["large.docx", "large.pptx"] {
            let started = std::time::Instant::now();
            let first = execute(
                json!({"path": name, "offset": 0, "limit": 4096}),
                &ExecCtx::new(workspace.clone(), None),
            )
            .await
            .expect("first bounded page");
            assert_bounded_page(&first, 4096, 4096);
            let second = execute(
                json!({"path": name, "offset": 4096, "limit": 4096}),
                &ExecCtx::new(workspace.clone(), None),
            )
            .await
            .expect("second bounded page");
            assert!(!second.is_error, "{}", second.content);
            assert_ne!(first.content, second.content);
            assert!(started.elapsed() < std::time::Duration::from_secs(20), "{name}: {:?}", started.elapsed());
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn m299b_80mb_pdf_is_bounded_and_continue() {
        let (root, workspace) = temp_workspace();
        let mut file = std::fs::File::create(workspace.join("large.pdf")).expect("create pdf");
        file.write_all(b"%PDF-1.4\n").expect("write header");
        let block = format!("({}) Tj\n", "bounded-pdf-content ".repeat(2048));
        let mut written = 9usize;
        while written < 80 * 1024 * 1024 {
            file.write_all(block.as_bytes()).expect("write pdf block");
            written += block.len();
        }
        drop(file);
        let started = std::time::Instant::now();
        let first = execute(
            json!({"path": "large.pdf", "offset": 0, "limit": 4096}),
            &ExecCtx::new(workspace.clone(), None),
        )
        .await
        .expect("first bounded page");
        assert_bounded_page(&first, 4096, 4096);
        let second = execute(
            json!({"path": "large.pdf", "offset": 4096, "limit": 4096}),
            &ExecCtx::new(workspace, None),
        )
        .await
        .expect("second bounded page");
        assert!(!second.is_error, "{}", second.content);
        assert_ne!(first.content, second.content);
        assert!(started.elapsed() < std::time::Duration::from_secs(20), "{:?}", started.elapsed());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn m299b_docx_read_file_paginates_with_offset_and_limit() {
        let (root, workspace) = temp_workspace();
        let path = workspace.join("large.docx");
        let paragraphs = ["FIRST-SEGMENT-AAAA", "SECOND-SEGMENT-BBBB", "THIRD-SEGMENT-CCCC"];
        write_docx(&path, &paragraphs);

        let first = execute(
            json!({"path": "large.docx", "offset": 0, "limit": 24}),
            &ExecCtx::new(workspace.clone(), None),
        )
        .await
        .expect("first page");
        assert!(!first.is_error, "{}", first.content);
        assert!(first.content.contains("FIRST-SEGMENT"), "{}", first.content);
        assert!(!first.content.contains("THIRD-SEGMENT"), "{}", first.content);
        assert!(first.content.contains("offset=24"), "{}", first.content);
        assert!(first.content.contains("total characters"), "{}", first.content);

        let second = execute(
            json!({"path": "large.docx", "offset": 24, "limit": 24}),
            &ExecCtx::new(workspace, None),
        )
        .await
        .expect("second page");
        let _ = std::fs::remove_dir_all(root);
        assert!(!second.is_error, "{}", second.content);
        assert_ne!(first.content, second.content);
        assert!(second.content.contains("SECOND") || second.content.contains("THIRD"), "{}", second.content);
    }

    #[tokio::test]
    async fn m299b_corrupt_document_returns_readable_error() {
        let (root, workspace) = temp_workspace();
        std::fs::write(workspace.join("broken.docx"), b"not a zip").expect("seed corrupt docx");
        let output = execute(
            json!({"path": "broken.docx"}),
            &ExecCtx::new(workspace, None),
        )
        .await
        .expect("tool output");
        let _ = std::fs::remove_dir_all(root);
        assert!(output.is_error);
        assert!(output.content.contains("Failed to extract text"), "{}", output.content);
        assert!(output.content.contains("Invalid docx"), "{}", output.content);
    }

    #[tokio::test]
    async fn m299b_xlsx_via_read_file_has_clear_bounded_reader_guidance() {
        let (root, workspace) = temp_workspace();
        std::fs::write(workspace.join("large.xlsx"), vec![0_u8; 81 * 1024 * 1024])
            .expect("seed oversized xlsx");
        let output = execute(
            json!({"path": "large.xlsx"}),
            &ExecCtx::new(workspace, None),
        )
        .await
        .expect("tool output");
        let _ = std::fs::remove_dir_all(root);
        assert!(output.is_error);
        assert!(output.content.contains("read_xlsx"), "{}", output.content);
        assert!(output.content.contains("大型 XLSX 不通过 read_file 展开"), "{}", output.content);
        assert!(!output.content.contains("memory limit"), "{}", output.content);
    }

    #[tokio::test]
    async fn read_file_rejects_parent_traversal_even_with_full_access() {
        let (root, workspace) = temp_workspace();
        let outside = root.join("outside.txt");
        std::fs::write(&outside, "secret").expect("seed outside file");

        let output = execute(
            json!({
                "path": "../outside.txt",
            }),
            &ExecCtx::new(workspace, None),
        )
        .await
        .expect("tool returns output");

        let _ = std::fs::remove_dir_all(root);

        assert!(output.is_error);
        assert!(output.content.contains("outside the workspace"));
    }
}
