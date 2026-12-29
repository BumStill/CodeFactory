// SPDX-License-Identifier: Apache-2.0
//! `read_pptx` + `edit_pptx` — structured, **style-preserving** editing of an
//! existing PowerPoint deck.
//!
//! Why this exists: `write_pptx` builds a fresh deck from scratch using bare
//! Office defaults. When a user uploads their own .pptx and asks us to
//! "enrich it into a new version", regenerating from scratch would throw away
//! their theme, colors, images, fonts and layout. These two tools instead
//! edit the original package *in place*:
//!
//!   1. `read_pptx` returns a structured outline. Every text paragraph is
//!      addressed by an `sN.F.P` locator (slide N, text-frame F, paragraph P).
//!   2. `edit_pptx` takes those locators + new text and rewrites only the
//!      `<a:t>` runs, keeping each paragraph's `<a:pPr>` / first-run `<a:rPr>`.
//!      All other zip parts (theme, media, slideMasters, layouts) are copied
//!      over byte-for-byte via `raw_copy_file`, so the deck's design survives.
//!
//! ## Parsing approach (no XML DOM dependency)
//!
//! The relevant OOXML elements — `p:txBody`, `a:p`, `a:r`, `a:t`, `a:pPr`,
//! `a:rPr` — never nest inside another element of the *same* name. That makes
//! a flat "find the next `<tag …>` then its matching `</tag>`" scan correct,
//! and lets us avoid pulling in a full XML parser just for this feature. We
//! only ever read text and splice strings at element boundaries; the bytes we
//! don't touch are preserved exactly.

use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Seek, Write};
use std::path::Path;

use super::{workspace_path, ExecCtx, ToolOutput};
use crate::errors::Result;
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};

// ─────────────────────────────────────────────────────────────────────────────
// read_pptx
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    /// When true, prefix each paragraph with its current formatting
    /// (`[font=… sz=… b color=… algn=…]`) so inconsistencies are visible before
    /// calling format_pptx.
    #[serde(default)]
    with_format: bool,
    /// When true, estimate whether each text box overflows its frame and append
    /// warnings. Use before/after format_pptx to catch text that won't fit.
    #[serde(default)]
    check_overflow: bool,
    /// Read one slide's geometry directly from OOXML. Do not start Office,
    /// invoke a shell, load linked media or send document bytes off-device.
    #[serde(default)]
    preview_page: Option<usize>,
    /// First slide to read (1-based). Defaults to 1.
    #[serde(default)]
    start_slide: Option<usize>,
    /// Maximum slides returned per call. Defaults to 50, capped at 100.
    #[serde(default)]
    slide_limit: Option<usize>,
}

pub fn read_definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "read_pptx".into(),
            description: "Read an existing .pptx as a structured, editable outline. Every text \
paragraph is addressed by a locator `sN.F.P` = slide N, text-frame F, paragraph P (all the \
indices edit_pptx needs). Pair with edit_pptx to rewrite or expand the text while preserving \
the deck's theme, colors, images, fonts and layout. Use this — NOT write_pptx — when the user \
uploaded a deck and wants an enriched new version of it."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Workspace-relative or absolute path to an existing .pptx." },
                    "with_format": { "type": "boolean", "description": "Also report each paragraph's current font/size/color/bold/alignment — use before format_pptx to spot inconsistencies." },
                    "check_overflow": { "type": "boolean", "description": "Also estimate whether any text box overflows its frame (font too big / too much text) and warn. Approximate — there's no render engine." },
                    "preview_page": { "type": "integer", "minimum": 1, "description": "Inspect one slide by 1-based presentation order with text formatting, object bounds and estimated overflow. Local structural check only. Does not render, write an image or start PowerPoint. Replaces start_slide and slide_limit for this call." },
                    "start_slide": { "type": "integer", "minimum": 1, "description": "First slide to read (1-based; default 1)." },
                    "slide_limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Maximum slides to return (default 50)." }
                },
                "required": ["path"]
            }),
        },
    }
}

pub async fn execute_read(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    let Ok(a) = serde_json::from_value::<ReadArgs>(args) else {
        return Ok(ToolOutput::err("Invalid arguments for read_pptx"));
    };
    let path = match workspace_path::resolve_existing(&ctx.cwd, &a.path) {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutput::err(e.message())),
    };
    if !path.to_string_lossy().to_lowercase().ends_with(".pptx") {
        return Ok(ToolOutput::err("read_pptx path must end with .pptx"));
    }

    let file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(e) => return Ok(ToolOutput::err(format!("Cannot open {}: {e}", path.display()))),
    };
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(a) => a,
        Err(e) => return Ok(ToolOutput::err(format!("Invalid .pptx (not a zip): {e}"))),
    };

    let mut slide_nos: Vec<usize> = archive.file_names().filter_map(slide_no_from_name).collect();
    slide_nos.sort_unstable();
    if slide_nos.is_empty() {
        return Ok(ToolOutput::err("No slides found in deck (ppt/slides/slideN.xml missing)"));
    }

    let total_slides = slide_nos.len();
    let start_slide = a.start_slide.unwrap_or(1).max(1);
    let slide_limit = a.slide_limit.unwrap_or(50).clamp(1, 100);
    let selected: Vec<usize> = match a.preview_page {
        Some(page) => match preview_slide_no(&mut archive, &slide_nos, page) {
            Some(n) => vec![n],
            None => return Ok(ToolOutput::err("preview_page must identify an existing slide (1-based)")),
        },
        None => slide_nos.into_iter().filter(|n| *n >= start_slide).take(slide_limit).collect(),
    };

    let mut out = String::new();
    out.push_str(&format!(
        "Deck: {} ({} slides)\nLocator legend: sN.F.P = slide N, text-frame F, paragraph P (use these as edit_pptx slide/frame/para).\n",
        rel_for_display(&path, ctx),
        total_slides
    ));
    let mut overflow_hits = 0usize;
    for n in selected.iter().copied() {
        let name = format!("ppt/slides/slide{n}.xml");
        let mut xml = String::new();
        if archive
            .by_name(&name)
            .and_then(|mut f| f.read_to_string(&mut xml).map_err(zip::result::ZipError::from))
            .is_err()
        {
            if a.preview_page.is_some() {
                return Ok(ToolOutput::err("Cannot inspect the requested slide XML"));
            }
            continue;
        }
        if let Some(page) = a.preview_page {
            out.push_str(&format!("展示顺序第 {page} 页，编辑定位符 s{n}。\n"));
            describe_layout(&xml, &mut out);
        }
        outline_for_slide(&xml, n, a.with_format || a.preview_page.is_some(), &mut out);
        if a.check_overflow || a.preview_page.is_some() {
            let geom = resolve_layout_geometry(&mut archive, n);
            let reports = slide_overflow_reports(&xml, &geom);
            overflow_hits += reports.len();
            out.push_str(&render_overflow(n, &reports));
        }
    }
    if let Some(last) = selected.last().filter(|_| a.preview_page.is_none()) {
        let remaining = total_slides.saturating_sub(*last);
        if remaining > 0 {
            out.push_str(&format!("\n还有 {remaining} 张幻灯片，可用 start_slide={} 继续读。\n", last + 1));
        }
    }
    if (a.check_overflow || a.preview_page.is_some()) && overflow_hits == 0 {
        out.push_str("\nNo text-overflow risk detected (estimated — no render engine).\n");
    }
    Ok(ToolOutput::ok(out))
}

fn describe_layout(xml: &str, out: &mut String) {
    out.push_str("\n本页为结构检查，未渲染图片。坐标来自文档，组合内为局部坐标，缺少尺寸的对象无法估算溢出。\n");
    for (tag, label) in [("p:sp", "形状"), ("p:pic", "图片"), ("p:graphicFrame", "图表或表格")] {
        let shapes = find_simple_elements(xml, tag, (0, xml.len()));
        for (i, shape) in shapes.iter().take(100).enumerate() {
            let Some(inner) = shape.inner else { continue };
            let offset = find_simple_elements(xml, "a:off", inner).first().and_then(|el| {
                let attr = &xml[el.outer.0..el.outer.1];
                let x: f64 = attr_value(attr, "x")?.parse().ok()?;
                let y: f64 = attr_value(attr, "y")?.parse().ok()?;
                Some(format!("({:.2}, {:.2}) cm", x / EMU_PER_CM, y / EMU_PER_CM))
            });
            let size = shape_ext(xml, inner)
                .map(|(w,h)| format!("{:.2} × {:.2} cm", w / EMU_PER_CM, h / EMU_PER_CM));
            out.push_str(&format!("{label} {i}  位置 {}  尺寸 {}\n",
                offset.as_deref().unwrap_or("未知"), size.as_deref().unwrap_or("未知")));
        }
        if shapes.len() > 100 {
            out.push_str(&format!("另有 {} 个{label}未列出。\n", shapes.len() - 100));
        }
    }
}

fn outline_for_slide(xml: &str, slide_no: usize, with_format: bool, out: &mut String) {
    let frames = find_simple_elements(xml, "p:txBody", (0, xml.len()));
    out.push_str(&format!("\n# Slide {slide_no}\n"));
    if frames.is_empty() {
        out.push_str("(no text frames)\n");
        return;
    }
    for (fi, frame) in frames.iter().enumerate() {
        let hint = placeholder_hint(xml, frame.outer.0);
        match hint {
            Some(h) => out.push_str(&format!("frame {fi} ({h}):\n")),
            None => out.push_str(&format!("frame {fi}:\n")),
        }
        if let Some(inner) = frame.inner {
            let paras = find_simple_elements(xml, "a:p", inner);
            for (pi, para) in paras.iter().enumerate() {
                let text = paragraph_text(xml, para);
                let shown = if text.is_empty() { "(empty)" } else { &text };
                let fmt = if with_format { format_summary(xml, para) } else { String::new() };
                out.push_str(&format!("  s{slide_no}.{fi}.{pi}: {fmt}{shown}\n"));
            }
        }
    }
}

/// A compact `[font=… sz=… b color=… algn=…]` summary of a paragraph's current
/// formatting (paragraph `algn` + the first run's `rPr`). Empty when nothing of
/// note is set. Drives the `with_format` audit before format_pptx.
fn format_summary(xml: &str, para: &ElemSpan) -> String {
    let Some(inner) = para.inner else { return String::new() };
    let mut parts: Vec<String> = Vec::new();

    if let Some(p) = find_simple_elements(xml, "a:pPr", inner).into_iter().next() {
        let open_end = p.inner.map(|i| i.0).unwrap_or(p.outer.1);
        let open = &xml[p.outer.0..open_end];
        if let Some(a) = attr_value(open, "algn") {
            parts.push(format!("algn={a}"));
        }
    }

    if let Some(r) = find_simple_elements(xml, "a:r", inner).into_iter().next() {
        if let Some(rin) = r.inner {
            if let Some(rp) = find_simple_elements(xml, "a:rPr", rin).into_iter().next() {
                let open_end = rp.inner.map(|i| i.0).unwrap_or(rp.outer.1);
                let open = &xml[rp.outer.0..open_end];
                if let Some(sz) = attr_value(open, "sz") {
                    match sz.parse::<i64>() {
                        Ok(v) => parts.push(format!("sz={}", v / 100)),
                        Err(_) => parts.push(format!("sz={sz}")),
                    }
                }
                if attr_value(open, "b").as_deref() == Some("1") {
                    parts.push("b".into());
                }
                if attr_value(open, "i").as_deref() == Some("1") {
                    parts.push("i".into());
                }
                if let Some(rpi) = rp.inner {
                    if let Some(l) = find_simple_elements(xml, "a:latin", rpi).into_iter().next() {
                        if let Some(tf) = attr_value(&xml[l.outer.0..l.outer.1], "typeface") {
                            parts.push(format!("font={tf}"));
                        }
                    }
                    if let Some(sf) = find_simple_elements(xml, "a:solidFill", rpi).into_iter().next() {
                        if let Some(si) = sf.inner {
                            if let Some(c) = find_simple_elements(xml, "a:srgbClr", si).into_iter().next() {
                                if let Some(v) = attr_value(&xml[c.outer.0..c.outer.1], "val") {
                                    parts.push(format!("color={v}"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if parts.is_empty() {
        String::new()
    } else {
        format!("[{}] ", parts.join(" "))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// edit_pptx
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Debug, Default, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum EditOp {
    /// Rewrite the target paragraph's text, keeping its formatting.
    #[default]
    Replace,
    /// Insert one or more new paragraphs *after* the target, cloning the
    /// target's bullet + run formatting so they blend in.
    InsertAfter,
}

#[derive(Deserialize, Debug)]
struct Edit {
    #[serde(default)]
    op: EditOp,
    /// 1-based slide number (the N in sN.F.P).
    slide: usize,
    /// 0-based text-frame index (the F).
    frame: usize,
    /// 0-based paragraph index (the P).
    para: usize,
    /// New text for a `replace`, or the single new paragraph for an
    /// `insert_after` when `texts` is absent.
    #[serde(default)]
    text: Option<String>,
    /// New paragraphs for an `insert_after` (one entry per new paragraph).
    #[serde(default)]
    texts: Option<Vec<String>>,
}

impl Edit {
    fn insert_texts(&self) -> Vec<String> {
        if let Some(v) = &self.texts {
            return v.iter().filter(|s| !s.trim().is_empty()).cloned().collect();
        }
        match &self.text {
            Some(t) if !t.trim().is_empty() => vec![t.clone()],
            _ => Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct EditArgs {
    path: String,
    #[serde(default)]
    out_path: Option<String>,
    edits: Vec<Edit>,
}

pub fn edit_definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "edit_pptx".into(),
            description: "Edit text in an existing .pptx IN PLACE, preserving the deck's theme, \
colors, images, fonts and layout. Address paragraphs with the sN.F.P locators from read_pptx. \
op 'replace' rewrites a paragraph's text (keeps its formatting); op 'insert_after' adds new \
paragraphs after one, cloning its bullet/run style. Writes to out_path (defaults to overwriting \
path). This is the way to produce an enriched new version of an uploaded deck — call read_pptx \
first to get locators, kb_search to pull supporting content, then edit_pptx."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Existing source .pptx (workspace-relative or absolute)." },
                    "out_path": { "type": "string", "description": "Where to write the result (.pptx). Omit to overwrite the source." },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": { "type": "string", "enum": ["replace", "insert_after"], "description": "'replace' (default) rewrites the paragraph; 'insert_after' adds new paragraphs after it." },
                                "slide": { "type": "integer", "description": "1-based slide number (N in sN.F.P)." },
                                "frame": { "type": "integer", "description": "0-based text-frame index (F)." },
                                "para":  { "type": "integer", "description": "0-based paragraph index (P)." },
                                "text":  { "type": "string", "description": "New text for replace, or the single paragraph for insert_after." },
                                "texts": { "type": "array", "items": { "type": "string" }, "description": "For insert_after: one entry per new paragraph." }
                            },
                            "required": ["slide", "frame", "para"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }),
        },
    }
}

pub async fn execute_edit(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    let a: EditArgs = match serde_json::from_value(args.clone()) {
        Ok(v) => v,
        Err(e) => {
            return Ok(ToolOutput::err(format!(
                "Invalid arguments for edit_pptx: {e}. Received: {}",
                serde_json::to_string(&args).unwrap_or_default()
            )));
        }
    };
    if a.edits.is_empty() {
        return Ok(ToolOutput::err("edit_pptx requires at least one edit"));
    }

    let src = match workspace_path::resolve_existing(&ctx.cwd, &a.path) {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutput::err(e.message())),
    };
    if !src.to_string_lossy().to_lowercase().ends_with(".pptx") {
        return Ok(ToolOutput::err("edit_pptx path must end with .pptx"));
    }

    let out_request = a.out_path.clone().unwrap_or_else(|| a.path.clone());
    let out_path = match workspace_path::resolve_writable(&ctx.cwd, &out_request) {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutput::err(e.message())),
    };
    if !out_path.to_string_lossy().to_lowercase().ends_with(".pptx") {
        return Ok(ToolOutput::err("edit_pptx out_path must end with .pptx"));
    }

    // Group edits by slide so we parse each targeted slide once.
    let mut by_slide: HashMap<usize, Vec<&Edit>> = HashMap::new();
    for e in &a.edits {
        by_slide.entry(e.slide).or_default().push(e);
    }

    // Read just the targeted slides' XML.
    let file = match std::fs::File::open(&src) {
        Ok(f) => f,
        Err(e) => return Ok(ToolOutput::err(format!("Cannot open {}: {e}", src.display()))),
    };
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(a) => a,
        Err(e) => return Ok(ToolOutput::err(format!("Invalid .pptx (not a zip): {e}"))),
    };

    let mut modified: HashMap<String, Vec<u8>> = HashMap::new();
    let mut applied = 0usize;
    for (slide_no, edits) in &by_slide {
        let name = format!("ppt/slides/slide{slide_no}.xml");
        let mut xml = String::new();
        if archive
            .by_name(&name)
            .and_then(|mut f| f.read_to_string(&mut xml).map_err(zip::result::ZipError::from))
            .is_err()
        {
            return Ok(ToolOutput::err(format!(
                "slide {slide_no} not found in deck ({name})"
            )));
        }
        match apply_edits_to_slide(&xml, edits) {
            Ok(new_xml) => {
                modified.insert(name, new_xml.into_bytes());
                applied += edits.len();
            }
            Err(msg) => return Ok(ToolOutput::err(msg)),
        }
    }
    drop(archive);

    let bytes = match repackage(&src, &modified) {
        Ok(b) => b,
        Err(e) => return Ok(ToolOutput::err(format!("repackage failed: {e}"))),
    };

    if let Some(parent) = out_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Ok(ToolOutput::err(format!("mkdir failed: {e}")));
        }
    }
    if let Err(e) = super::file_lock::atomic_write(&out_path, &bytes).await {
        return Ok(ToolOutput::err(format!("write failed: {e}")));
    }

    Ok(ToolOutput::ok(format!(
        "Applied {applied} edit(s) across {} slide(s) → {} ({} bytes). Theme, images and layout preserved.",
        by_slide.len(),
        rel_for_display(&out_path, ctx),
        bytes.len()
    )))
}

/// Apply every edit targeting one slide. Edits are resolved against the
/// ORIGINAL parse, then spliced right-to-left so byte offsets stay valid.
fn apply_edits_to_slide(xml: &str, edits: &[&Edit]) -> std::result::Result<String, String> {
    let frames = find_simple_elements(xml, "p:txBody", (0, xml.len()));
    let mut splices: Vec<(usize, usize, String)> = Vec::new();

    for e in edits {
        let frame = frames.get(e.frame).ok_or_else(|| {
            format!(
                "slide {} has no frame index {} (found {} frame(s)) — re-check read_pptx",
                e.slide,
                e.frame,
                frames.len()
            )
        })?;
        let frame_inner = frame
            .inner
            .ok_or_else(|| format!("slide {} frame {} has no body", e.slide, e.frame))?;
        let paras = find_simple_elements(xml, "a:p", frame_inner);
        let para = paras.get(e.para).ok_or_else(|| {
            format!(
                "slide {} frame {} has no paragraph index {} (found {})",
                e.slide,
                e.frame,
                e.para,
                paras.len()
            )
        })?;

        match e.op {
            EditOp::Replace => {
                let text = e.text.as_deref().ok_or_else(|| {
                    format!("replace edit for s{}.{}.{} requires `text`", e.slide, e.frame, e.para)
                })?;
                let rebuilt = rebuild_paragraph(xml, para, text);
                splices.push((para.outer.0, para.outer.1, rebuilt));
            }
            EditOp::InsertAfter => {
                let texts = e.insert_texts();
                if texts.is_empty() {
                    return Err(format!(
                        "insert_after edit for s{}.{}.{} requires non-empty `texts` (or `text`)",
                        e.slide, e.frame, e.para
                    ));
                }
                let mut ins = String::new();
                for t in &texts {
                    ins.push_str(&rebuild_paragraph(xml, para, t));
                }
                // Zero-width splice at the end of the target paragraph.
                splices.push((para.outer.1, para.outer.1, ins));
            }
        }
    }

    // Right-to-left, and reject overlapping targets (same paragraph twice).
    splices.sort_by_key(|s| std::cmp::Reverse(s.0));
    for w in splices.windows(2) {
        // w[0] has the larger start (applied first). It must not overlap w[1].
        if w[1].1 > w[0].0 {
            return Err("overlapping edits target the same paragraph; issue one edit per paragraph".into());
        }
    }

    let mut out = xml.to_string();
    for (s, e, rep) in splices {
        out.replace_range(s..e, &rep);
    }
    Ok(out)
}

/// Rebuild a single `<a:p>…</a:p>` with `new_text`, preserving the original
/// paragraph's open tag, its `<a:pPr>`, the first run's `<a:rPr>`, and any
/// `<a:endParaRPr>`. Subsequent runs are dropped (their text is folded into
/// the single rebuilt run). Returns a full `<a:p>…</a:p>` string.
fn rebuild_paragraph(xml: &str, para: &ElemSpan, new_text: &str) -> String {
    let Some((inner_s, inner_e)) = para.inner else {
        // Self-closing/empty paragraph: synthesize a minimal run.
        return format!(
            "<a:p><a:r><a:rPr lang=\"en-US\" dirty=\"0\"/><a:t>{}</a:t></a:r></a:p>",
            xml_escape(new_text)
        );
    };
    let open_tag = &xml[para.outer.0..inner_s]; // includes the trailing '>'

    let ppr = find_simple_elements(xml, "a:pPr", (inner_s, inner_e))
        .into_iter()
        .next()
        .map(|e| &xml[e.outer.0..e.outer.1])
        .unwrap_or("");

    let rpr = find_simple_elements(xml, "a:r", (inner_s, inner_e))
        .into_iter()
        .next()
        .and_then(|r| r.inner)
        .and_then(|(rs, re)| find_simple_elements(xml, "a:rPr", (rs, re)).into_iter().next())
        .map(|e| xml[e.outer.0..e.outer.1].to_string())
        .unwrap_or_default();

    let end_pr = find_simple_elements(xml, "a:endParaRPr", (inner_s, inner_e))
        .into_iter()
        .next()
        .map(|e| xml[e.outer.0..e.outer.1].to_string())
        .unwrap_or_default();

    format!(
        "{open_tag}{ppr}<a:r>{rpr}<a:t>{}</a:t></a:r>{end_pr}</a:p>",
        xml_escape(new_text)
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// Zip repackaging — modified parts replaced, everything else copied verbatim.
// ─────────────────────────────────────────────────────────────────────────────

fn repackage(
    src: &Path,
    modified: &HashMap<String, Vec<u8>>,
) -> std::result::Result<Vec<u8>, String> {
    let file = std::fs::File::open(src).map_err(|e| format!("open {}: {e}", src.display()))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("read zip: {e}"))?;
    let buf = std::io::Cursor::new(Vec::<u8>::new());
    let mut zip = zip::ZipWriter::new(buf);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);

    for i in 0..archive.len() {
        let name = archive
            .by_index(i)
            .map_err(|e| format!("index {i}: {e}"))?
            .name()
            .to_string();
        if let Some(bytes) = modified.get(&name) {
            zip.start_file::<_, ()>(&name, opts)
                .map_err(|e| format!("start_file {name}: {e}"))?;
            zip.write_all(bytes)
                .map_err(|e| format!("write {name}: {e}"))?;
        } else {
            let raw = archive
                .by_index_raw(i)
                .map_err(|e| format!("raw index {i}: {e}"))?;
            zip.raw_copy_file(raw)
                .map_err(|e| format!("copy {name}: {e}"))?;
        }
    }
    let cursor = zip.finish().map_err(|e| format!("finish: {e}"))?;
    Ok(cursor.into_inner())
}

// ─────────────────────────────────────────────────────────────────────────────
// format_pptx — deep typographic beautification (font / size / color / weight /
// alignment / spacing), applied in place so theme, images and layout survive.
//
// Scope: we only rewrite *text* properties (`<a:rPr>` on every run + the
// paragraph's `<a:pPr>`). We deliberately do NOT move or resize shapes —
// nudging geometry blind is how decks get broken. So "deep beautification" here
// means consistent typography and rhythm, not re-layout. To make up for not
// touching geometry, we *estimate* text overflow afterwards (see the overflow
// section) and warn when a frame's text likely won't fit, so the caller can
// dial the size back or trim content instead of shipping a clipped slide.
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Scope {
    /// Every paragraph in every text frame.
    #[default]
    All,
    /// Title / subtitle placeholders only.
    Title,
    /// Everything that isn't a title (body placeholders + plain text boxes).
    Body,
}

/// One formatting rule. Any field left unset is not touched, so rules compose:
/// a deck-wide `scope: "all"` font rule plus a `scope: "title"` size rule both
/// apply, with later rules winning on overlapping fields.
#[derive(Deserialize, Debug, Default, Clone)]
struct Rule {
    #[serde(default)]
    scope: Scope,
    /// Restrict this rule to one 1-based slide.
    #[serde(default)]
    slide: Option<usize>,
    /// Restrict this rule to one 0-based text-frame (requires `slide`).
    #[serde(default)]
    frame: Option<usize>,
    font: Option<String>,
    /// Font size in points.
    size: Option<f64>,
    bold: Option<bool>,
    italic: Option<bool>,
    /// Hex color, `RRGGBB` or `#RRGGBB`.
    color: Option<String>,
    /// `left` | `center` | `right` | `justify`.
    align: Option<String>,
    /// Line spacing as a percentage (100 = single, 150 = 1.5×).
    line_spacing: Option<f64>,
    /// Space before the paragraph, in points.
    space_before: Option<f64>,
    /// Space after the paragraph, in points.
    space_after: Option<f64>,
}

impl Rule {
    fn matches(&self, slide: usize, frame: usize, is_title: bool) -> bool {
        if self.slide.is_some_and(|s| s != slide) {
            return false;
        }
        if self.frame.is_some_and(|f| f != frame) {
            return false;
        }
        match self.scope {
            Scope::All => true,
            Scope::Title => is_title,
            Scope::Body => !is_title,
        }
    }
}

/// The merged, validated formatting to apply to one paragraph.
#[derive(Default, Clone)]
struct Fmt {
    font: Option<String>,
    size: Option<f64>,
    bold: Option<bool>,
    italic: Option<bool>,
    color: Option<String>,
    align: Option<String>,
    line_spacing: Option<f64>,
    space_before: Option<f64>,
    space_after: Option<f64>,
}

impl Fmt {
    fn merge(&mut self, r: &Rule) {
        if r.font.is_some() {
            self.font = r.font.clone();
        }
        if r.size.is_some() {
            self.size = r.size;
        }
        if r.bold.is_some() {
            self.bold = r.bold;
        }
        if r.italic.is_some() {
            self.italic = r.italic;
        }
        if r.color.is_some() {
            self.color = r.color.clone();
        }
        if r.align.is_some() {
            self.align = r.align.clone();
        }
        if r.line_spacing.is_some() {
            self.line_spacing = r.line_spacing;
        }
        if r.space_before.is_some() {
            self.space_before = r.space_before;
        }
        if r.space_after.is_some() {
            self.space_after = r.space_after;
        }
    }
    /// Run-level properties (live on `<a:rPr>`).
    fn has_run(&self) -> bool {
        self.font.is_some()
            || self.size.is_some()
            || self.bold.is_some()
            || self.italic.is_some()
            || self.color.is_some()
    }
    /// Paragraph-level properties (live on `<a:pPr>`).
    fn has_para(&self) -> bool {
        self.align.is_some()
            || self.line_spacing.is_some()
            || self.space_before.is_some()
            || self.space_after.is_some()
    }
}

#[derive(Deserialize)]
struct FormatArgs {
    path: String,
    #[serde(default)]
    out_path: Option<String>,
    rules: Vec<Rule>,
}

pub fn format_definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "format_pptx".into(),
            description: "Beautify/normalize the typography of an existing .pptx IN PLACE — unify \
fonts, sizes, colors, weight, alignment and paragraph spacing across the deck while keeping its \
theme, images and layout. Apply a list of `rules`; each targets paragraphs by `scope` ('all' | \
'title' | 'body', optionally narrowed to one `slide`/`frame`) and sets any of: font, size (pt), \
bold, italic, color (hex), align, line_spacing (%), space_before/space_after (pt). Unset fields \
are left untouched, so rules compose (e.g. one 'all' font rule + one 'title' size rule). Tip: call \
read_pptx with with_format:true first to see current inconsistencies. NOTE: this only rewrites \
text formatting — it never moves or resizes shapes. It does, however, ESTIMATE text overflow after \
applying your rules and warns when a frame's text likely won't fit its box, so you can lower the \
size or trim content."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Existing source .pptx (workspace-relative or absolute)." },
                    "out_path": { "type": "string", "description": "Where to write the result (.pptx). Omit to overwrite the source." },
                    "rules": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "scope": { "type": "string", "enum": ["all", "title", "body"], "description": "Which paragraphs this rule hits. Default 'all'." },
                                "slide": { "type": "integer", "description": "Optional: restrict to one 1-based slide." },
                                "frame": { "type": "integer", "description": "Optional: restrict to one 0-based text-frame (needs slide)." },
                                "font":  { "type": "string", "description": "Typeface, e.g. 'Calibri' or 'Microsoft YaHei' (set on latin/ea/cs)." },
                                "size":  { "type": "number", "description": "Font size in points." },
                                "bold":  { "type": "boolean" },
                                "italic": { "type": "boolean" },
                                "color": { "type": "string", "description": "Hex color RRGGBB or #RRGGBB." },
                                "align": { "type": "string", "enum": ["left", "center", "right", "justify"], "description": "Paragraph alignment." },
                                "line_spacing": { "type": "number", "description": "Line spacing percentage (100 = single, 150 = 1.5x)." },
                                "space_before": { "type": "number", "description": "Space before paragraph, in points." },
                                "space_after": { "type": "number", "description": "Space after paragraph, in points." }
                            }
                        }
                    }
                },
                "required": ["path", "rules"]
            }),
        },
    }
}

pub async fn execute_format(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    let mut a: FormatArgs = match serde_json::from_value(args.clone()) {
        Ok(v) => v,
        Err(e) => {
            return Ok(ToolOutput::err(format!(
                "Invalid arguments for format_pptx: {e}. Received: {}",
                serde_json::to_string(&args).unwrap_or_default()
            )));
        }
    };
    if a.rules.is_empty() {
        return Ok(ToolOutput::err("format_pptx requires at least one rule"));
    }
    if let Err(msg) = normalize_rules(&mut a.rules) {
        return Ok(ToolOutput::err(msg));
    }

    let src = match workspace_path::resolve_existing(&ctx.cwd, &a.path) {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutput::err(e.message())),
    };
    if !src.to_string_lossy().to_lowercase().ends_with(".pptx") {
        return Ok(ToolOutput::err("format_pptx path must end with .pptx"));
    }
    let out_request = a.out_path.clone().unwrap_or_else(|| a.path.clone());
    let out_path = match workspace_path::resolve_writable(&ctx.cwd, &out_request) {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutput::err(e.message())),
    };
    if !out_path.to_string_lossy().to_lowercase().ends_with(".pptx") {
        return Ok(ToolOutput::err("format_pptx out_path must end with .pptx"));
    }

    let file = match std::fs::File::open(&src) {
        Ok(f) => f,
        Err(e) => return Ok(ToolOutput::err(format!("Cannot open {}: {e}", src.display()))),
    };
    let mut archive = match zip::ZipArchive::new(file) {
        Ok(a) => a,
        Err(e) => return Ok(ToolOutput::err(format!("Invalid .pptx (not a zip): {e}"))),
    };

    let mut slide_nos: Vec<usize> = archive.file_names().filter_map(slide_no_from_name).collect();
    slide_nos.sort_unstable();
    if slide_nos.is_empty() {
        return Ok(ToolOutput::err("No slides found in deck (ppt/slides/slideN.xml missing)"));
    }

    let mut modified: HashMap<String, Vec<u8>> = HashMap::new();
    let mut total_paras = 0usize;
    let mut overflow = String::new();
    for n in &slide_nos {
        let name = format!("ppt/slides/slide{n}.xml");
        let mut xml = String::new();
        if archive
            .by_name(&name)
            .and_then(|mut f| f.read_to_string(&mut xml).map_err(zip::result::ZipError::from))
            .is_err()
        {
            continue;
        }
        match format_slide(&xml, *n, &a.rules) {
            Ok((new_xml, changed)) if changed > 0 => {
                // Estimate overflow on the *formatted* XML so we catch sizes our
                // own rules just pushed past the edge of the box.
                let geom = resolve_layout_geometry(&mut archive, *n);
                let reports = slide_overflow_reports(&new_xml, &geom);
                overflow.push_str(&render_overflow(*n, &reports));
                modified.insert(name, new_xml.into_bytes());
                total_paras += changed;
            }
            Ok(_) => {}
            Err(msg) => return Ok(ToolOutput::err(msg)),
        }
    }
    drop(archive);

    if modified.is_empty() {
        return Ok(ToolOutput::ok(
            "No paragraphs matched the rules — nothing changed. Re-check scope/slide/frame against read_pptx.",
        ));
    }

    let bytes = match repackage(&src, &modified) {
        Ok(b) => b,
        Err(e) => return Ok(ToolOutput::err(format!("repackage failed: {e}"))),
    };
    if let Some(parent) = out_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Ok(ToolOutput::err(format!("mkdir failed: {e}")));
        }
    }
    if let Err(e) = super::file_lock::atomic_write(&out_path, &bytes).await {
        return Ok(ToolOutput::err(format!("write failed: {e}")));
    }

    let overflow_section = if overflow.is_empty() {
        "\nNo text-overflow risk detected after formatting (estimated — no render engine).".to_string()
    } else {
        format!("\n⚠ Overflow risk (estimated — no render engine):\n{}Lower the font size, shorten the text, or enlarge the box to resolve.", overflow.trim_end_matches('\n'))
    };
    Ok(ToolOutput::ok(format!(
        "Formatted {total_paras} paragraph(s) across {} slide(s) → {} ({} bytes). Theme, images and layout preserved.{overflow_section}",
        modified.len(),
        rel_for_display(&out_path, ctx),
        bytes.len()
    )))
}

/// Validate + canonicalize rule values up front so a bad color/align fails fast
/// with a clear message instead of producing a broken deck.
fn normalize_rules(rules: &mut [Rule]) -> std::result::Result<(), String> {
    for (i, r) in rules.iter_mut().enumerate() {
        if let Some(c) = &r.color {
            r.color = Some(norm_color(c).ok_or_else(|| {
                format!("rule {i}: invalid color {c:?} — use hex RRGGBB (e.g. \"1F2937\")")
            })?);
        }
        if let Some(al) = &r.align {
            r.align = Some(norm_align(al).ok_or_else(|| {
                format!("rule {i}: invalid align {al:?} — use left/center/right/justify")
            })?);
        }
        if r.size.is_some_and(|s| !(1.0..=400.0).contains(&s)) {
            return Err(format!("rule {i}: size must be between 1 and 400 points"));
        }
        if r.line_spacing.is_some_and(|s| s <= 0.0) {
            return Err(format!("rule {i}: line_spacing must be a positive percentage"));
        }
        if r.space_before.is_some_and(|s| s < 0.0) || r.space_after.is_some_and(|s| s < 0.0) {
            return Err(format!("rule {i}: space_before/space_after must be >= 0"));
        }
        if r.frame.is_some() && r.slide.is_none() {
            return Err(format!("rule {i}: `frame` requires `slide`"));
        }
    }
    Ok(())
}

fn norm_align(s: &str) -> Option<String> {
    match s.trim().to_lowercase().as_str() {
        "l" | "left" => Some("l".into()),
        "ctr" | "center" | "centre" | "middle" => Some("ctr".into()),
        "r" | "right" => Some("r".into()),
        "just" | "justify" | "justified" => Some("just".into()),
        _ => None,
    }
}

fn norm_color(s: &str) -> Option<String> {
    let t = s.trim().trim_start_matches('#');
    (t.len() == 6 && t.chars().all(|c| c.is_ascii_hexdigit())).then(|| t.to_uppercase())
}

/// Apply the matching rules to every paragraph on one slide. Returns the new
/// slide XML and the count of paragraphs touched. Splices are gathered against
/// the original parse and applied right-to-left so byte offsets stay valid.
fn format_slide(
    xml: &str,
    slide_no: usize,
    rules: &[Rule],
) -> std::result::Result<(String, usize), String> {
    let frames = find_simple_elements(xml, "p:txBody", (0, xml.len()));
    let mut splices: Vec<(usize, usize, String)> = Vec::new();
    let mut changed = 0usize;

    for (fi, frame) in frames.iter().enumerate() {
        let Some(finner) = frame.inner else { continue };
        let hint = placeholder_hint(xml, frame.outer.0);
        let is_title = hint
            .as_deref()
            .is_some_and(|h| matches!(h, "title" | "ctrTitle" | "subTitle"));

        for para in find_simple_elements(xml, "a:p", finner) {
            let mut fmt = Fmt::default();
            for r in rules {
                if r.matches(slide_no, fi, is_title) {
                    fmt.merge(r);
                }
            }
            let Some(pinner) = para.inner else { continue };
            let (run_fmt, para_fmt) = (fmt.has_run(), fmt.has_para());
            if !run_fmt && !para_fmt {
                continue;
            }

            if para_fmt {
                match find_simple_elements(xml, "a:pPr", pinner).into_iter().next() {
                    Some(p) => splices.push((p.outer.0, p.outer.1, rewrite_props(xml, p, ElemKind::PPr, &fmt))),
                    None => splices.push((pinner.0, pinner.0, new_props("a:pPr", ElemKind::PPr, &fmt))),
                }
            }
            if run_fmt {
                for run in find_simple_elements(xml, "a:r", pinner) {
                    let Some(rinner) = run.inner else { continue };
                    match find_simple_elements(xml, "a:rPr", rinner).into_iter().next() {
                        Some(rp) => splices.push((rp.outer.0, rp.outer.1, rewrite_props(xml, rp, ElemKind::RPr, &fmt))),
                        None => splices.push((rinner.0, rinner.0, new_props("a:rPr", ElemKind::RPr, &fmt))),
                    }
                }
                // The paragraph mark's run properties, so empty/trailing lines match too.
                if let Some(ep) = find_simple_elements(xml, "a:endParaRPr", pinner).into_iter().next() {
                    splices.push((ep.outer.0, ep.outer.1, rewrite_props(xml, ep, ElemKind::RPr, &fmt)));
                }
            }
            changed += 1;
        }
    }

    splices.sort_by_key(|s| std::cmp::Reverse(s.0));
    for w in splices.windows(2) {
        if w[1].1 > w[0].0 {
            return Err(format!("internal: overlapping format splices on slide {slide_no}"));
        }
    }
    let mut out = xml.to_string();
    for (s, e, rep) in splices {
        out.replace_range(s..e, &rep);
    }
    Ok((out, changed))
}

/// Re-serialize an existing `<a:rPr>` / `<a:pPr>` / `<a:endParaRPr>` element with
/// `fmt` merged in, keeping unmanaged attributes and children.
fn rewrite_props(xml: &str, span: ElemSpan, kind: ElemKind, fmt: &Fmt) -> String {
    let s = &xml[span.outer.0..span.outer.1];
    let mut el = Element::parse(s).unwrap_or_else(|| Element {
        prefixed: if matches!(kind, ElemKind::PPr) { "a:pPr".into() } else { "a:rPr".into() },
        attrs: Vec::new(),
        children: Vec::new(),
    });
    apply_fmt(&mut el, kind, fmt);
    el.serialize(kind)
}

/// Build a fresh `<a:rPr>` / `<a:pPr>` element from `fmt` (used when the target
/// run/paragraph had no property element yet).
fn new_props(prefixed: &str, kind: ElemKind, fmt: &Fmt) -> String {
    let mut el = Element { prefixed: prefixed.into(), attrs: Vec::new(), children: Vec::new() };
    apply_fmt(&mut el, kind, fmt);
    el.serialize(kind)
}

fn apply_fmt(el: &mut Element, kind: ElemKind, f: &Fmt) {
    match kind {
        ElemKind::RPr => {
            if let Some(sz) = f.size {
                el.set_attr("sz", ((sz * 100.0).round() as i64).to_string());
            }
            if let Some(b) = f.bold {
                el.set_attr("b", if b { "1" } else { "0" }.into());
            }
            if let Some(it) = f.italic {
                el.set_attr("i", if it { "1" } else { "0" }.into());
            }
            if let Some(c) = &f.color {
                el.set_child("a:solidFill", format!("<a:solidFill><a:srgbClr val=\"{c}\"/></a:solidFill>"));
            }
            if let Some(font) = &f.font {
                let esc = xml_escape(font);
                el.set_child("a:latin", format!("<a:latin typeface=\"{esc}\"/>"));
                el.set_child("a:ea", format!("<a:ea typeface=\"{esc}\"/>"));
                el.set_child("a:cs", format!("<a:cs typeface=\"{esc}\"/>"));
            }
        }
        ElemKind::PPr => {
            if let Some(a) = &f.align {
                el.set_attr("algn", a.clone());
            }
            if let Some(ls) = f.line_spacing {
                el.set_child("a:lnSpc", format!("<a:lnSpc><a:spcPct val=\"{}\"/></a:lnSpc>", (ls * 1000.0).round() as i64));
            }
            if let Some(sb) = f.space_before {
                el.set_child("a:spcBef", format!("<a:spcBef><a:spcPts val=\"{}\"/></a:spcBef>", (sb * 100.0).round() as i64));
            }
            if let Some(sa) = f.space_after {
                el.set_child("a:spcAft", format!("<a:spcAft><a:spcPts val=\"{}\"/></a:spcAft>", (sa * 100.0).round() as i64));
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Minimal OOXML property-element model (a:rPr / a:pPr) with schema-correct child
// ordering. We only ever touch a handful of attributes/children; everything else
// on the element is parsed, preserved and re-emitted unchanged.
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum ElemKind {
    RPr,
    PPr,
}

struct Element {
    prefixed: String,
    attrs: Vec<(String, String)>,
    children: Vec<(String, String)>, // (prefixed name, full serialized text)
}

impl Element {
    fn parse(s: &str) -> Option<Element> {
        let b = s.as_bytes();
        if b.first() != Some(&b'<') {
            return None;
        }
        let mut j = 1;
        while j < b.len() && !matches!(b[j], b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
            j += 1;
        }
        let prefixed = s[1..j].to_string();
        let gt = s[j..].find('>').map(|r| j + r)?;
        let self_closing = gt > 0 && b[gt - 1] == b'/';
        let attr_end = if self_closing { gt - 1 } else { gt };
        let attrs = parse_attrs(&s[j..attr_end]);
        let children = if self_closing {
            Vec::new()
        } else {
            let close = format!("</{prefixed}>");
            let inner_end = s.len().checked_sub(close.len())?;
            if inner_end < gt + 1 {
                Vec::new()
            } else {
                split_children(&s[gt + 1..inner_end])
            }
        };
        Some(Element { prefixed, attrs, children })
    }

    fn set_attr(&mut self, name: &str, val: String) {
        for a in &mut self.attrs {
            if a.0 == name {
                a.1 = val;
                return;
            }
        }
        self.attrs.push((name.to_string(), val));
    }

    fn set_child(&mut self, prefixed: &str, text: String) {
        self.children.retain(|c| c.0 != prefixed);
        self.children.push((prefixed.to_string(), text));
    }

    fn serialize(&self, kind: ElemKind) -> String {
        let mut s = String::new();
        s.push('<');
        s.push_str(&self.prefixed);
        for (k, v) in &self.attrs {
            s.push(' ');
            s.push_str(k);
            s.push_str("=\"");
            s.push_str(v);
            s.push('"');
        }
        if self.children.is_empty() {
            s.push_str("/>");
            return s;
        }
        s.push('>');
        let mut kids = self.children.clone();
        kids.sort_by_key(|c| child_ordinal(kind, local_name(&c.0)));
        for (_, t) in kids {
            s.push_str(&t);
        }
        s.push_str("</");
        s.push_str(&self.prefixed);
        s.push('>');
        s
    }
}

fn parse_attrs(region: &str) -> Vec<(String, String)> {
    let b = region.as_bytes();
    let n = b.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < n {
        while i < n && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        if i >= n {
            break;
        }
        let name_start = i;
        while i < n && b[i] != b'=' && !b[i].is_ascii_whitespace() {
            i += 1;
        }
        let name = &region[name_start..i];
        while i < n && b[i] != b'=' {
            i += 1;
        }
        if i >= n {
            break;
        }
        i += 1; // past '='
        while i < n && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        let quote = b[i];
        if quote != b'"' && quote != b'\'' {
            break;
        }
        i += 1;
        let val_start = i;
        while i < n && b[i] != quote {
            i += 1;
        }
        let val = &region[val_start..i.min(n)];
        i += 1; // past closing quote
        if !name.is_empty() {
            out.push((name.to_string(), val.to_string()));
        }
    }
    out
}

/// Split the inner content of a property element into its top-level child
/// elements. Correct for OOXML property children, which never self-nest.
fn split_children(inner: &str) -> Vec<(String, String)> {
    let b = inner.as_bytes();
    let n = b.len();
    let mut i = 0;
    let mut out = Vec::new();
    while i < n {
        while i < n && b[i] != b'<' {
            i += 1;
        }
        if i >= n {
            break;
        }
        let start = i;
        let mut j = i + 1;
        while j < n && !matches!(b[j], b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
            j += 1;
        }
        let prefixed = inner[i + 1..j].to_string();
        let mut k = j;
        while k < n && b[k] != b'>' {
            k += 1;
        }
        if k >= n {
            break;
        }
        if b[k - 1] == b'/' {
            out.push((prefixed, inner[start..k + 1].to_string()));
            i = k + 1;
        } else {
            let close = format!("</{prefixed}>");
            match inner[k + 1..].find(&close) {
                Some(rel) => {
                    let end = k + 1 + rel + close.len();
                    out.push((prefixed, inner[start..end].to_string()));
                    i = end;
                }
                None => break,
            }
        }
    }
    out
}

fn local_name(prefixed: &str) -> &str {
    prefixed.rsplit(':').next().unwrap_or(prefixed)
}

/// Schema child ordering for CT_TextCharacterProperties (rPr) and
/// CT_TextParagraphProperties (pPr). Emitting children out of order makes
/// PowerPoint reject the part, so managed and preserved children alike are
/// sorted by these ranks. Unknown children sort late (but before extLst).
fn child_ordinal(kind: ElemKind, local: &str) -> u32 {
    match kind {
        ElemKind::RPr => match local {
            "ln" => 0,
            "noFill" | "solidFill" | "gradFill" | "blipFill" | "pattFill" | "grpFill" => 1,
            "effectLst" | "effectDag" => 2,
            "highlight" => 3,
            "uLnTx" | "uLn" => 4,
            "uFillTx" | "uFill" => 5,
            "latin" => 6,
            "ea" => 7,
            "cs" => 8,
            "sym" => 9,
            "hlinkClick" => 10,
            "hlinkMouseOver" => 11,
            "rtl" => 12,
            "extLst" => 100,
            _ => 99,
        },
        ElemKind::PPr => match local {
            "lnSpc" => 0,
            "spcBef" => 1,
            "spcAft" => 2,
            "buClrTx" | "buClr" => 3,
            "buSzTx" | "buSzPct" | "buSzPts" => 4,
            "buFontTx" | "buFont" => 5,
            "buNone" | "buAutoNum" | "buChar" => 6,
            "tabLst" => 7,
            "defRPr" => 8,
            "extLst" => 100,
            _ => 99,
        },
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Flat OOXML element scanner (see module docs for why a DOM isn't needed).
// ─────────────────────────────────────────────────────────────────────────────

/// A located element. `outer` is the byte span of the whole element including
/// its tags; `inner` is the content between `>` and `</…>` (None when the
/// element is self-closing, e.g. `<a:pPr/>`).
#[derive(Debug, Clone, Copy)]
struct ElemSpan {
    outer: (usize, usize),
    inner: Option<(usize, usize)>,
}

/// Find every non-nesting element named `tag` (e.g. `"a:p"`) within
/// `xml[region.0..region.1]`, in document order. Correct only for element
/// types that never contain another element of the same name — true for all
/// the OOXML tags we touch.
fn find_simple_elements(xml: &str, tag: &str, region: (usize, usize)) -> Vec<ElemSpan> {
    let bytes = xml.as_bytes();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let mut out = Vec::new();
    let hi = region.1.min(xml.len());
    let mut i = region.0;

    while i < hi {
        let Some(rel) = xml[i..hi].find(&open_pat) else { break };
        let open_start = i + rel;
        let name_end = open_start + open_pat.len();
        // The char after the tag name must delimit it, else this is a longer
        // tag that merely shares the prefix (e.g. `<a:pPr` when tag is `a:p`).
        let is_boundary = matches!(
            bytes.get(name_end),
            Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\r') | Some(b'\n') | Some(b'/')
        );
        if !is_boundary {
            i = name_end;
            continue;
        }
        let Some(gt_rel) = xml[name_end..hi].find('>') else { break };
        let open_tag_end = name_end + gt_rel + 1; // just past '>'
        if open_tag_end >= 2 && bytes[open_tag_end - 2] == b'/' {
            out.push(ElemSpan { outer: (open_start, open_tag_end), inner: None });
            i = open_tag_end;
            continue;
        }
        let Some(close_rel) = xml[open_tag_end..hi].find(&close_pat) else { break };
        let inner_start = open_tag_end;
        let inner_end = open_tag_end + close_rel;
        let outer_end = inner_end + close_pat.len();
        out.push(ElemSpan {
            outer: (open_start, outer_end),
            inner: Some((inner_start, inner_end)),
        });
        i = outer_end;
    }
    out
}

/// Concatenated visible text of a paragraph (all its `<a:t>` runs, unescaped).
fn paragraph_text(xml: &str, para: &ElemSpan) -> String {
    let Some(inner) = para.inner else { return String::new() };
    let mut s = String::new();
    for t in find_simple_elements(xml, "a:t", inner) {
        if let Some((a, b)) = t.inner {
            s.push_str(&xml_unescape(&xml[a..b]));
        }
    }
    s.trim().to_string()
}

/// Best-effort placeholder hint for a text frame: the `type` (or `idx`) of the
/// nearest `<p:ph …>` preceding the frame. Helps the model tell a title from a
/// body. Returns None when the frame isn't a placeholder.
fn placeholder_hint(xml: &str, before: usize) -> Option<String> {
    let region = &xml[..before.min(xml.len())];
    let idx = region.rfind("<p:ph")?;
    let tag_end = region[idx..].find('>').map(|r| idx + r)?;
    let tag = &region[idx..tag_end];
    if let Some(t) = attr_value(tag, "type") {
        return Some(t);
    }
    attr_value(tag, "idx").map(|i| format!("body idx {i}"))
}

fn attr_value(tag: &str, attr: &str) -> Option<String> {
    let pat = format!("{attr}=\"");
    let s = tag.find(&pat)? + pat.len();
    let e = tag[s..].find('"').map(|r| s + r)?;
    Some(tag[s..e].to_string())
}

fn slide_no_from_name(name: &str) -> Option<usize> {
    name.strip_prefix("ppt/slides/slide")?
        .strip_suffix(".xml")?
        .parse()
        .ok()
}

fn rel_for_display(p: &Path, ctx: &ExecCtx) -> String {
    p.strip_prefix(&ctx.cwd)
        .map(|r| r.to_string_lossy().to_string())
        .unwrap_or_else(|_| p.to_string_lossy().to_string())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Reverse of `xml_escape`. `&amp;` is decoded last so that doubly-escaped
/// sequences like `&amp;lt;` round-trip to the literal `&lt;`.
fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

// ─────────────────────────────────────────────────────────────────────────────
// Overflow estimation (heuristic — there is no render engine here)
//
// We can't lay out glyphs, so we *estimate* whether a text frame's content fits
// its box: take the box geometry (explicit on the shape, else inherited from the
// slide layout placeholder), subtract insets, then sum an estimated wrapped-text
// height paragraph-by-paragraph and compare. Conservative thresholds keep false
// positives down; frames whose geometry we can't resolve are skipped rather than
// guessed at, so we never emit a confidently-wrong warning.
// ─────────────────────────────────────────────────────────────────────────────

const EMU_PER_PT: f64 = 12_700.0;
const EMU_PER_CM: f64 = 360_000.0;
/// Default text-frame insets (OOXML defaults): 0.1in left/right, 0.05in top/bottom.
const DEFAULT_LR_INS_EMU: f64 = 91_440.0;
const DEFAULT_TB_INS_EMU: f64 = 45_720.0;
const DEFAULT_LINE_SPACING: f64 = 1.2;
const DEFAULT_BODY_PT: f64 = 18.0;
const DEFAULT_TITLE_PT: f64 = 44.0;
/// How far past the box a clip/shrink frame may go before we warn (8% slack
/// absorbs our estimation error so ordinary decks stay quiet).
const OVERFLOW_MARGIN: f64 = 1.08;
/// Looser threshold for grow-with-text shapes: the box itself expands, so only a
/// big overrun risks spilling past the slide edge.
const GROW_MARGIN: f64 = 1.20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Autofit {
    /// `<a:noAutofit/>` or none — text keeps its size and clips/spills.
    Clip,
    /// `<a:normAutofit>` — PowerPoint shrinks the text to fit.
    Shrink,
    /// `<a:spAutoFit/>` — the shape grows to fit the text.
    GrowShape,
}

#[derive(Debug)]
struct OverflowReport {
    frame: usize,
    hint: Option<String>,
    needed_pt: f64,
    inner_pt: f64,
    autofit: Autofit,
}

impl OverflowReport {
    fn ratio(&self) -> f64 {
        if self.inner_pt <= 0.0 {
            0.0
        } else {
            self.needed_pt / self.inner_pt
        }
    }
}

/// Approximate advance width of a glyph in em units: CJK / full-width forms take
/// a full em, everything else ~half. Crude but enough to tell "fits" from
/// "doesn't" for mixed Latin/Chinese decks.
fn glyph_em(c: char) -> f64 {
    let u = c as u32;
    let wide = matches!(u,
        0x1100..=0x115F   // Hangul Jamo
        | 0x2E80..=0x303E // CJK radicals .. punctuation
        | 0x3041..=0x33FF // Hiragana/Katakana .. CJK compat
        | 0x3400..=0x4DBF // CJK Ext A
        | 0x4E00..=0x9FFF // CJK Unified
        | 0xA000..=0xA4CF // Yi
        | 0xAC00..=0xD7A3 // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compat Ideographs
        | 0xFE30..=0xFE4F // CJK Compat Forms
        | 0xFF00..=0xFF60 // Fullwidth forms
        | 0xFFE0..=0xFFE6
    );
    if wide {
        1.0
    } else {
        0.5
    }
}

fn text_em_width(s: &str) -> f64 {
    s.chars().map(glyph_em).sum()
}

/// `(cx, cy)` of a shape's `<a:xfrm><a:ext>` in EMU, if it sets one explicitly.
fn shape_ext(xml: &str, sp_inner: (usize, usize)) -> Option<(f64, f64)> {
    let xfrm = find_simple_elements(xml, "a:xfrm", sp_inner)
        .into_iter()
        .next()?;
    let region = xfrm.inner?;
    let ext = find_simple_elements(xml, "a:ext", region).into_iter().next()?;
    let tag = &xml[ext.outer.0..ext.outer.1];
    let cx = attr_value(tag, "cx")?.parse::<f64>().ok()?;
    let cy = attr_value(tag, "cy")?.parse::<f64>().ok()?;
    Some((cx, cy))
}

struct BodyPr {
    l: f64,
    t: f64,
    r: f64,
    b: f64,
    autofit: Autofit,
}

/// Read a text frame's `<a:bodyPr>` insets + autofit mode. Missing attrs fall
/// back to OOXML defaults; a missing/`noAutofit` body is treated as Clip.
fn body_pr(xml: &str, frame_inner: (usize, usize)) -> BodyPr {
    let mut bp = BodyPr {
        l: DEFAULT_LR_INS_EMU,
        t: DEFAULT_TB_INS_EMU,
        r: DEFAULT_LR_INS_EMU,
        b: DEFAULT_TB_INS_EMU,
        autofit: Autofit::Clip,
    };
    let Some(body) = find_simple_elements(xml, "a:bodyPr", frame_inner)
        .into_iter()
        .next()
    else {
        return bp;
    };
    let open_end = body.inner.map(|i| i.0).unwrap_or(body.outer.1);
    let open = &xml[body.outer.0..open_end];
    if let Some(v) = attr_value(open, "lIns").and_then(|s| s.parse().ok()) {
        bp.l = v;
    }
    if let Some(v) = attr_value(open, "tIns").and_then(|s| s.parse().ok()) {
        bp.t = v;
    }
    if let Some(v) = attr_value(open, "rIns").and_then(|s| s.parse().ok()) {
        bp.r = v;
    }
    if let Some(v) = attr_value(open, "bIns").and_then(|s| s.parse().ok()) {
        bp.b = v;
    }
    if let Some(inner) = body.inner {
        let seg = &xml[inner.0..inner.1];
        if seg.contains("<a:spAutoFit") {
            bp.autofit = Autofit::GrowShape;
        } else if seg.contains("<a:normAutofit") {
            bp.autofit = Autofit::Shrink;
        }
    }
    bp
}

/// `(type, idx)` of a shape's `<p:ph>` placeholder, if any.
fn shape_ph(xml: &str, sp_inner: (usize, usize)) -> (Option<String>, Option<String>) {
    let seg = &xml[sp_inner.0..sp_inner.1];
    if let Some(rel) = seg.find("<p:ph") {
        let start = sp_inner.0 + rel;
        if let Some(gt) = xml[start..sp_inner.1].find('>') {
            let tag = &xml[start..start + gt];
            return (attr_value(tag, "type"), attr_value(tag, "idx"));
        }
    }
    (None, None)
}

/// Stable key matching a slide placeholder to its layout placeholder. Title
/// variants collapse together; bodies are keyed by `idx` (default 0).
fn ph_key(ty: Option<&str>, idx: Option<&str>) -> String {
    match ty {
        Some("title") | Some("ctrTitle") => "title".to_string(),
        Some("subTitle") => "subTitle".to_string(),
        _ => format!("idx:{}", idx.unwrap_or("0")),
    }
}

/// Largest run font size (pt) in a paragraph; falls back to `endParaRPr`, then a
/// type-appropriate default.
fn para_font_pt(xml: &str, para_inner: (usize, usize), is_title: bool) -> f64 {
    let mut max_sz: Option<f64> = None;
    for r in find_simple_elements(xml, "a:rPr", para_inner) {
        let open_end = r.inner.map(|i| i.0).unwrap_or(r.outer.1);
        let open = &xml[r.outer.0..open_end];
        if let Some(pt) = attr_value(open, "sz").and_then(|s| s.parse::<f64>().ok()) {
            let pt = pt / 100.0;
            max_sz = Some(max_sz.map_or(pt, |m: f64| m.max(pt)));
        }
    }
    if let Some(pt) = max_sz {
        return pt;
    }
    for e in find_simple_elements(xml, "a:endParaRPr", para_inner) {
        let open_end = e.inner.map(|i| i.0).unwrap_or(e.outer.1);
        let open = &xml[e.outer.0..open_end];
        if let Some(pt) = attr_value(open, "sz").and_then(|s| s.parse::<f64>().ok()) {
            return pt / 100.0;
        }
    }
    if is_title {
        DEFAULT_TITLE_PT
    } else {
        DEFAULT_BODY_PT
    }
}

enum LineHeight {
    Factor(f64),
    AbsolutePt(f64),
}

/// A paragraph's line spacing from `<a:pPr><a:lnSpc>` — percent (factor) or
/// absolute points. Defaults to 1.2× when unset.
fn para_line_height(xml: &str, para_inner: (usize, usize)) -> LineHeight {
    if let Some(ppr) = find_simple_elements(xml, "a:pPr", para_inner)
        .into_iter()
        .next()
    {
        if let Some(inner) = ppr.inner {
            if let Some(ln) = find_simple_elements(xml, "a:lnSpc", inner).into_iter().next() {
                if let Some(lin) = ln.inner {
                    if let Some(pct) = find_simple_elements(xml, "a:spcPct", lin).into_iter().next()
                    {
                        if let Some(v) = attr_value(&xml[pct.outer.0..pct.outer.1], "val")
                            .and_then(|s| s.parse::<f64>().ok())
                        {
                            return LineHeight::Factor(v / 100_000.0);
                        }
                    }
                    if let Some(pts) = find_simple_elements(xml, "a:spcPts", lin).into_iter().next()
                    {
                        if let Some(v) = attr_value(&xml[pts.outer.0..pts.outer.1], "val")
                            .and_then(|s| s.parse::<f64>().ok())
                        {
                            return LineHeight::AbsolutePt(v / 100.0);
                        }
                    }
                }
            }
        }
    }
    LineHeight::Factor(DEFAULT_LINE_SPACING)
}

/// Space before/after a paragraph in points (`<a:spcBef>` / `<a:spcAft>`).
/// `which` is "before" or "after"; percent values are taken relative to `font_pt`.
fn para_space(xml: &str, para_inner: (usize, usize), which: &str, font_pt: f64) -> f64 {
    let tag = if which == "before" {
        "a:spcBef"
    } else {
        "a:spcAft"
    };
    if let Some(ppr) = find_simple_elements(xml, "a:pPr", para_inner)
        .into_iter()
        .next()
    {
        if let Some(inner) = ppr.inner {
            if let Some(sp) = find_simple_elements(xml, tag, inner).into_iter().next() {
                if let Some(spin) = sp.inner {
                    if let Some(pts) = find_simple_elements(xml, "a:spcPts", spin).into_iter().next()
                    {
                        if let Some(v) = attr_value(&xml[pts.outer.0..pts.outer.1], "val")
                            .and_then(|s| s.parse::<f64>().ok())
                        {
                            return v / 100.0;
                        }
                    }
                    if let Some(pct) = find_simple_elements(xml, "a:spcPct", spin).into_iter().next()
                    {
                        if let Some(v) = attr_value(&xml[pct.outer.0..pct.outer.1], "val")
                            .and_then(|s| s.parse::<f64>().ok())
                        {
                            return (v / 100_000.0) * font_pt;
                        }
                    }
                }
            }
        }
    }
    0.0
}

/// Estimated total text height (pt) for a frame: each paragraph wraps to
/// `ceil(width / line_width)` lines, times its line height, plus before/after
/// spacing.
fn estimate_text_height_pt(
    xml: &str,
    frame_inner: (usize, usize),
    is_title: bool,
    inner_w_pt: f64,
) -> f64 {
    let paras = find_simple_elements(xml, "a:p", frame_inner);
    let mut total = 0.0;
    for para in &paras {
        let default_pt = if is_title {
            DEFAULT_TITLE_PT
        } else {
            DEFAULT_BODY_PT
        };
        let Some(inner) = para.inner else {
            total += default_pt * DEFAULT_LINE_SPACING;
            continue;
        };
        let font_pt = para_font_pt(xml, inner, is_title);
        let em = text_em_width(&paragraph_text(xml, para));
        // chars-per-line in em units (1 em ≈ font_pt wide)
        let line_w_em = if inner_w_pt > 0.0 {
            inner_w_pt / font_pt
        } else {
            0.0
        };
        let lines = if em <= 0.0 || line_w_em <= 0.0 {
            1.0
        } else {
            (em / line_w_em).ceil().max(1.0)
        };
        let line_h = match para_line_height(xml, inner) {
            LineHeight::Factor(f) => font_pt * f,
            LineHeight::AbsolutePt(p) => p,
        };
        let before = para_space(xml, inner, "before", font_pt);
        let after = para_space(xml, inner, "after", font_pt);
        total += lines * line_h + before + after;
    }
    total
}

/// Per-slide overflow estimate. `layout_geom` supplies inherited placeholder
/// geometry (ph_key → (cx, cy) EMU) for shapes that don't set their own.
fn slide_overflow_reports(
    xml: &str,
    layout_geom: &HashMap<String, (f64, f64)>,
) -> Vec<OverflowReport> {
    let frames = find_simple_elements(xml, "p:txBody", (0, xml.len()));
    let shapes = find_simple_elements(xml, "p:sp", (0, xml.len()));
    let mut reports = Vec::new();

    for (fi, frame) in frames.iter().enumerate() {
        let Some(frame_inner) = frame.inner else {
            continue;
        };
        // Owner = smallest p:sp enclosing this frame. Frames outside any p:sp
        // (e.g. table/graphicFrame cells) have no simple box — skip them.
        let Some(owner) = shapes
            .iter()
            .filter(|s| s.outer.0 <= frame.outer.0 && frame.outer.1 <= s.outer.1)
            .min_by_key(|s| s.outer.1 - s.outer.0)
        else {
            continue;
        };
        let Some(owner_inner) = owner.inner else {
            continue;
        };

        let (ty, idx) = shape_ph(xml, owner_inner);
        let key = ph_key(ty.as_deref(), idx.as_deref());
        let is_title = key == "title";

        // Explicit shape geometry wins; else inherit from the layout placeholder.
        // Unknown geometry → skip (better silent than confidently wrong).
        let Some((cx, cy)) = shape_ext(xml, owner_inner).or_else(|| layout_geom.get(&key).copied())
        else {
            continue;
        };

        let bp = body_pr(xml, frame_inner);
        let inner_w_pt = (cx - bp.l - bp.r).max(0.0) / EMU_PER_PT;
        let inner_h_pt = (cy - bp.t - bp.b).max(0.0) / EMU_PER_PT;
        if inner_w_pt <= 0.0 || inner_h_pt <= 0.0 {
            continue;
        }

        let needed_pt = estimate_text_height_pt(xml, frame_inner, is_title, inner_w_pt);
        let margin = match bp.autofit {
            Autofit::GrowShape => GROW_MARGIN,
            _ => OVERFLOW_MARGIN,
        };
        if needed_pt > inner_h_pt * margin {
            reports.push(OverflowReport {
                frame: fi,
                hint: placeholder_hint(xml, frame.outer.0),
                needed_pt,
                inner_pt: inner_h_pt,
                autofit: bp.autofit,
            });
        }
    }
    reports
}

/// Human-readable warnings for a slide's overflow reports. Empty string when the
/// slide is clean (so callers can concatenate freely).
fn render_overflow(slide_no: usize, reports: &[OverflowReport]) -> String {
    let mut s = String::new();
    for r in reports {
        let need_cm = r.needed_pt * EMU_PER_PT / EMU_PER_CM;
        let box_cm = r.inner_pt * EMU_PER_PT / EMU_PER_CM;
        let pct = (r.ratio() * 100.0).round() as i64;
        let hint = match &r.hint {
            Some(h) => format!(" ({h})"),
            None => String::new(),
        };
        let advice = match r.autofit {
            Autofit::Clip => "text will clip — reduce the font size or trim content",
            Autofit::Shrink => {
                "PowerPoint will auto-shrink the text to fit (it may get quite small) — \
                 trim content or enlarge the box"
            }
            Autofit::GrowShape => {
                "the box grows with text, so it may extend past the slide edge — \
                 check placement or trim content"
            }
        };
        s.push_str(&format!(
            "  ⚠ s{slide_no} frame {}{}: text needs ≈{:.1}cm but box is ≈{:.1}cm (~{}%); {}.\n",
            r.frame, hint, need_cm, box_cm, pct, advice
        ));
    }
    s
}

/// A slide's part number is an edit locator, not its display position.
/// Resolve only the package's own slide relationship. Never open a target
/// supplied by the XML as a path or URL.
fn preview_slide_no<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    slide_nos: &[usize],
    page: usize,
) -> Option<usize> {
    use quick_xml::{
        events::{BytesStart, Event},
        name::ResolveResult::Bound,
        NsReader,
    };

    const DOC: &str = "ppt/presentation.xml";
    const RELS: &str = "ppt/_rels/presentation.xml.rels";
    const PRESENTATION: &[&[u8]] = &[
        b"http://schemas.openxmlformats.org/presentationml/2006/main",
        b"http://purl.oclc.org/ooxml/presentationml/main",
    ];
    const OFFICE: &[&[u8]] = &[
        b"http://schemas.openxmlformats.org/officeDocument/2006/relationships",
        b"http://purl.oclc.org/ooxml/officeDocument/relationships",
    ];
    const PACKAGE: &[&[u8]] = &[b"http://schemas.openxmlformats.org/package/2006/relationships"];

    // Only visit direct descendants on the specified path. Extension data
    // may itself contain slide references, which must not affect page order.
    fn visit<'a>(
        xml: &'a str,
        path: &[&[u8]],
        namespaces: &[&[u8]],
        mut each: impl FnMut(&NsReader<&'a [u8]>, &BytesStart<'a>) -> Option<()>,
    ) -> Option<()> {
        let mut reader = NsReader::from_str(xml);
        reader.config_mut().expand_empty_elements = true;
        let (mut depth, mut matched, mut root) = (0usize, 0usize, false);
        loop {
            match reader.read_event().ok()? {
                Event::Start(tag) => {
                    let (namespace, name) = reader.resolver().resolve_element(tag.name());
                    if depth == matched
                        && path.get(depth).copied() == Some(name.as_ref())
                        && matches!(namespace, Bound(ns) if namespaces.contains(&ns.as_ref()))
                    {
                        matched += 1;
                        if matched == path.len() {
                            each(&reader, &tag)?;
                        }
                    }
                    if depth == 0 {
                        if root || matched == 0 {
                            return None;
                        }
                        root = true;
                    }
                    depth += 1;
                }
                Event::End(_) => {
                    depth = depth.checked_sub(1)?;
                    matched = matched.min(depth);
                }
                Event::DocType(_) => return None,
                Event::Eof => return (root && depth == 0).then_some(()),
                _ => {}
            }
        }
    }

    if page == 0 || page > slide_nos.len() {
        return None;
    }
    // Legacy single-part decks have no presentation metadata. Never guess
    // if a manifest is broken or if the display order could be ambiguous.
    if archive.index_for_name(DOC).is_none() && archive.index_for_name(RELS).is_none() {
        return (slide_nos == [1] && archive.index_for_name("ppt/slides/slide1.xml").is_some()).then_some(1);
    }
    let mut metadata = |name: &str| {
        const LIMIT: u64 = 2 * 1024 * 1024;
        let mut xml = String::new();
        archive.by_name(name).ok()?.take(LIMIT + 1).read_to_string(&mut xml).ok()?;
        (xml.len() <= LIMIT as usize).then_some(xml)
    };
    let mut position = 0;
    let mut wanted = None;
    visit(&metadata(DOC)?, &[b"presentation", b"sldIdLst", b"sldId"], PRESENTATION, |xml, tag| {
        position += 1;
        if position == page {
            for attr in tag.attributes() {
                let attr = attr.ok()?;
                let (namespace, name) = xml.resolver().resolve_attribute(attr.key);
                if name.as_ref() == b"id" && matches!(namespace, Bound(ns) if OFFICE.contains(&ns.as_ref())) {
                    let id = attr.decode_and_unescape_value(xml.decoder()).ok()?.into_owned();
                    if id.is_empty() || wanted.replace(id).is_some() {
                        return None;
                    }
                }
            }
        }
        Some(())
    })?;
    let wanted = wanted?;
    let mut physical = None;
    visit(&metadata(RELS)?, &[b"Relationships", b"Relationship"], PACKAGE, |xml, tag| {
        let mut fields = HashMap::new();
        for attr in tag.attributes() {
            let attr = attr.ok()?;
            fields.insert(attr.key.0, attr.decode_and_unescape_value(xml.decoder()).ok()?);
        }
        if fields.get(b"Id".as_slice())?.as_ref() != wanted {
            return Some(());
        }
        let kind = fields.get(b"Type".as_slice())?.strip_suffix("/slide")?;
        if !OFFICE.contains(&kind.as_bytes())
            || fields.get(b"TargetMode".as_slice()).is_some_and(|mode| mode != "Internal")
        {
            return None;
        }
        let target = fields.get(b"Target".as_slice())?;
        let part = target.strip_prefix("/ppt/").unwrap_or(target);
        let n = slide_no_from_name(&format!("ppt/{part}"))?;
        if n == 0
            || part != format!("slides/slide{n}.xml")
            || !slide_nos.contains(&n)
            || physical.replace(n).is_some()
        {
            return None;
        }
        Some(())
    })?;
    physical.filter(|n| archive.index_for_name(&format!("ppt/slides/slide{n}.xml")).is_some())
}

/// Build `ph_key → (cx, cy)` geometry from slide N's layout placeholders, so a
/// slide placeholder that omits its own `<a:xfrm>` can inherit the box. Returns
/// an empty map (→ those frames are skipped) if rels/layout can't be read.
fn resolve_layout_geometry<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    slide_no: usize,
) -> HashMap<String, (f64, f64)> {
    let mut map = HashMap::new();
    let rels_name = format!("ppt/slides/_rels/slide{slide_no}.xml.rels");
    let mut rels = String::new();
    if archive
        .by_name(&rels_name)
        .and_then(|mut f| f.read_to_string(&mut rels).map_err(zip::result::ZipError::from))
        .is_err()
    {
        return map;
    }
    let Some(target) = layout_target(&rels) else {
        return map;
    };
    let layout_name = normalize_ppt_part(&target);
    let mut layout = String::new();
    if archive
        .by_name(&layout_name)
        .and_then(|mut f| f.read_to_string(&mut layout).map_err(zip::result::ZipError::from))
        .is_err()
    {
        return map;
    }
    for sp in find_simple_elements(&layout, "p:sp", (0, layout.len())) {
        let Some(inner) = sp.inner else { continue };
        let (ty, idx) = shape_ph(&layout, inner);
        if ty.is_none() && idx.is_none() {
            continue; // not a placeholder
        }
        if let Some(ext) = shape_ext(&layout, inner) {
            map.entry(ph_key(ty.as_deref(), idx.as_deref()))
                .or_insert(ext);
        }
    }
    map
}

/// Target of the (first) slideLayout relationship in a slide's `.rels`.
fn layout_target(rels_xml: &str) -> Option<String> {
    for r in find_simple_elements(rels_xml, "Relationship", (0, rels_xml.len())) {
        let tag = &rels_xml[r.outer.0..r.outer.1];
        if attr_value(tag, "Type").is_some_and(|t| t.ends_with("slideLayout")) {
            return attr_value(tag, "Target");
        }
    }
    None
}

/// Resolve a slide-relative rels Target (e.g. `../slideLayouts/slideLayout1.xml`)
/// to a package path (`ppt/slideLayouts/slideLayout1.xml`).
fn normalize_ppt_part(target: &str) -> String {
    let t = target.trim_start_matches('/');
    if let Some(rest) = t.strip_prefix("../") {
        format!("ppt/{rest}")
    } else if t.starts_with("ppt/") {
        t.to_string()
    } else {
        format!("ppt/slides/{t}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipArchive, ZipWriter};

    const SLIDE1: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://a" xmlns:r="http://r" xmlns:p="http://p">
<p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Title"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
<p:txBody><a:bodyPr/><a:p><a:pPr algn="ctr"/><a:r><a:rPr lang="en-US" sz="4000" b="1"/><a:t>Original Title</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3" name="Content"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr>
<p:txBody><a:bodyPr/><a:p><a:pPr marL="342900" indent="-342900"><a:buChar char="•"/></a:pPr><a:r><a:rPr lang="en-US" sz="2400"/><a:t>First </a:t></a:r><a:r><a:rPr lang="en-US" sz="2400" b="1"/><a:t>bullet</a:t></a:r></a:p><a:p><a:pPr marL="342900" indent="-342900"><a:buChar char="•"/></a:pPr><a:r><a:rPr lang="en-US" sz="2400"/><a:t>Second bullet</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sld>"#;

    fn make_deck(slide1: &str) -> Vec<u8> {
        let buf = Cursor::new(Vec::<u8>::new());
        let mut zip = ZipWriter::new(buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        // A media part we must NOT disturb.
        zip.start_file::<_, ()>("ppt/media/image1.png", opts).unwrap();
        zip.write_all(b"\x89PNG\r\n\x1a\nFAKEIMAGE").unwrap();
        zip.start_file::<_, ()>("ppt/theme/theme1.xml", opts).unwrap();
        zip.write_all(b"<theme>accent1=ABC123</theme>").unwrap();
        zip.start_file::<_, ()>("ppt/slides/slide1.xml", opts).unwrap();
        zip.write_all(slide1.as_bytes()).unwrap();
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn finds_frames_and_paragraphs() {
        let frames = find_simple_elements(SLIDE1, "p:txBody", (0, SLIDE1.len()));
        assert_eq!(frames.len(), 2, "expected title + content frames");
        let paras = find_simple_elements(SLIDE1, "a:p", frames[1].inner.unwrap());
        assert_eq!(paras.len(), 2, "content frame has two bullets");
    }

    #[test]
    fn paragraph_text_joins_runs() {
        let frames = find_simple_elements(SLIDE1, "p:txBody", (0, SLIDE1.len()));
        let paras = find_simple_elements(SLIDE1, "a:p", frames[1].inner.unwrap());
        // "First " + "bullet" across two runs.
        assert_eq!(paragraph_text(SLIDE1, &paras[0]), "First bullet");
    }

    #[test]
    fn scanner_does_not_confuse_ppr_with_p() {
        // `a:p` scan must skip `a:pPr`.
        let frames = find_simple_elements(SLIDE1, "p:txBody", (0, SLIDE1.len()));
        let paras = find_simple_elements(SLIDE1, "a:p", frames[0].inner.unwrap());
        assert_eq!(paras.len(), 1);
        assert_eq!(paragraph_text(SLIDE1, &paras[0]), "Original Title");
    }

    #[test]
    fn replace_preserves_first_run_formatting_and_drops_extra_runs() {
        let frames = find_simple_elements(SLIDE1, "p:txBody", (0, SLIDE1.len()));
        let paras = find_simple_elements(SLIDE1, "a:p", frames[1].inner.unwrap());
        let rebuilt = rebuild_paragraph(SLIDE1, &paras[0], "Much richer first bullet");
        // First run's rPr (sz="2400") preserved; pPr (bullet) preserved.
        assert!(rebuilt.contains("sz=\"2400\""), "first run rPr lost: {rebuilt}");
        assert!(rebuilt.contains("buChar"), "paragraph bullet props lost: {rebuilt}");
        assert!(rebuilt.contains("<a:t>Much richer first bullet</a:t>"));
        // The second run's bold text must be gone (folded into one run).
        assert!(!rebuilt.contains("bullet</a:t>") || rebuilt.matches("<a:t>").count() == 1,
            "expected a single run after replace: {rebuilt}");
        assert_eq!(rebuilt.matches("<a:t>").count(), 1, "expected exactly one text run");
    }

    #[test]
    fn replace_escapes_special_chars() {
        let frames = find_simple_elements(SLIDE1, "p:txBody", (0, SLIDE1.len()));
        let paras = find_simple_elements(SLIDE1, "a:p", frames[0].inner.unwrap());
        let rebuilt = rebuild_paragraph(SLIDE1, &paras[0], "A < B & \"C\"");
        assert!(rebuilt.contains("A &lt; B &amp; &quot;C&quot;"), "got: {rebuilt}");
    }

    #[test]
    fn apply_replace_and_insert_after_in_one_slide() {
        let edits = vec![
            Edit { op: EditOp::Replace, slide: 1, frame: 0, para: 0, text: Some("New Title".into()), texts: None },
            Edit { op: EditOp::InsertAfter, slide: 1, frame: 1, para: 1, text: None, texts: Some(vec!["Third bullet".into(), "Fourth bullet".into()]) },
        ];
        let refs: Vec<&Edit> = edits.iter().collect();
        let new_xml = apply_edits_to_slide(SLIDE1, &refs).unwrap();
        assert!(new_xml.contains("<a:t>New Title</a:t>"), "title not replaced");
        assert!(new_xml.contains("<a:t>Third bullet</a:t>"), "insert missing");
        assert!(new_xml.contains("<a:t>Fourth bullet</a:t>"), "second insert missing");
        // Inserted bullets cloned the bullet formatting.
        let content = find_simple_elements(&new_xml, "p:txBody", (0, new_xml.len()));
        let paras = find_simple_elements(&new_xml, "a:p", content[1].inner.unwrap());
        assert_eq!(paras.len(), 4, "content frame should now have four bullets");
    }

    #[test]
    fn missing_locator_errors_clearly() {
        let edits = vec![Edit { op: EditOp::Replace, slide: 1, frame: 9, para: 0, text: Some("x".into()), texts: None }];
        let refs: Vec<&Edit> = edits.iter().collect();
        let err = apply_edits_to_slide(SLIDE1, &refs).unwrap_err();
        assert!(err.contains("no frame index 9"), "got: {err}");
    }

    #[tokio::test]
    async fn end_to_end_read_then_edit_via_tool_entrypoints() {
        let deck = make_deck(SLIDE1);
        let cwd = std::env::temp_dir().join(format!("cf-pptx-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("deck.pptx"), &deck).unwrap();
        let ctx = ExecCtx::new(cwd.clone(), None);

        // read_pptx surfaces the locators + current text.
        let read = execute_read(json!({ "path": "deck.pptx" }), &ctx).await.unwrap();
        assert!(!read.is_error, "read_pptx errored: {}", read.content);
        assert!(read.content.contains("s1.0.0"), "missing title locator: {}", read.content);
        assert!(read.content.contains("Original Title"));
        assert!(read.content.contains("title"), "placeholder hint missing: {}", read.content);

        // edit_pptx rewrites the title and appends a KB-derived bullet.
        let edit = execute_edit(
            json!({
                "path": "deck.pptx",
                "out_path": "deck-enriched.pptx",
                "edits": [
                    { "op": "replace", "slide": 1, "frame": 0, "para": 0, "text": "Enriched Title" },
                    { "op": "insert_after", "slide": 1, "frame": 1, "para": 1, "texts": ["KB-derived bullet"] }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!edit.is_error, "edit_pptx errored: {}", edit.content);

        // Output is a valid zip, enriched, with theme/media intact and the
        // source deck untouched.
        let out_bytes = std::fs::read(cwd.join("deck-enriched.pptx")).unwrap();
        let mut zip = ZipArchive::new(Cursor::new(out_bytes)).unwrap();
        let mut slide = String::new();
        zip.by_name("ppt/slides/slide1.xml").unwrap().read_to_string(&mut slide).unwrap();
        assert!(slide.contains("Enriched Title"), "title not enriched");
        assert!(slide.contains("KB-derived bullet"), "bullet not appended");
        let mut img = Vec::new();
        zip.by_name("ppt/media/image1.png").unwrap().read_to_end(&mut img).unwrap();
        assert_eq!(img, b"\x89PNG\r\n\x1a\nFAKEIMAGE", "media must survive the edit");
        assert!(std::fs::read(cwd.join("deck.pptx")).unwrap() == deck, "source deck must be untouched");

        std::fs::remove_dir_all(&cwd).ok();
    }

    // ── format_pptx ─────────────────────────────────────────────────────────

    fn fmt_all(rule: serde_json::Value) -> Vec<Rule> {
        let mut rules: Vec<Rule> = vec![serde_json::from_value(rule).unwrap()];
        normalize_rules(&mut rules).unwrap();
        rules
    }

    #[test]
    fn format_sets_font_size_color_on_existing_rpr() {
        let rules = fmt_all(json!({ "scope": "all", "font": "Calibri", "size": 18, "color": "#1F2937" }));
        let (out, changed) = format_slide(SLIDE1, 1, &rules).unwrap();
        assert!(changed >= 3, "expected title + two bullets touched, got {changed}");
        assert!(out.contains("<a:latin typeface=\"Calibri\"/>"), "font not set: {out}");
        assert!(out.contains("<a:ea typeface=\"Calibri\"/>"));
        assert!(out.contains("<a:cs typeface=\"Calibri\"/>"));
        assert!(out.contains("sz=\"1800\""), "size not converted to hundredths: {out}");
        assert!(out.contains("<a:srgbClr val=\"1F2937\"/>"), "color not set: {out}");
        // The original bold run keeps its b="1" (we didn't set bold).
        assert!(out.contains("b=\"1\""), "unrelated bold attribute dropped");
    }

    #[test]
    fn format_creates_rpr_and_ppr_when_absent() {
        // A run with no rPr and a paragraph with no pPr.
        let xml = r#"<p:sld xmlns:a="http://a"><p:cSld><p:spTree><p:sp><p:txBody><a:bodyPr/><a:p><a:r><a:t>bare</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let rules = fmt_all(json!({ "scope": "all", "size": 20, "align": "center" }));
        let (out, changed) = format_slide(xml, 1, &rules).unwrap();
        assert_eq!(changed, 1);
        assert!(out.contains("<a:rPr sz=\"2000\"/>"), "rPr not created: {out}");
        assert!(out.contains("<a:pPr algn=\"ctr\">") || out.contains("algn=\"ctr\""), "pPr not created: {out}");
        // rPr must sit before the text run content, pPr before the runs.
        assert!(out.find("<a:pPr").unwrap() < out.find("<a:r>").unwrap(), "pPr must precede runs");
        assert!(out.find("<a:rPr").unwrap() < out.find("<a:t>").unwrap(), "rPr must precede a:t");
    }

    #[test]
    fn format_emits_children_in_schema_order() {
        // Setting color + font on an rPr: solidFill (rank 1) must precede latin (6).
        let rules = fmt_all(json!({ "scope": "title", "font": "Arial", "color": "ABCDEF" }));
        let (out, _) = format_slide(SLIDE1, 1, &rules).unwrap();
        let fill = out.find("<a:solidFill>").expect("solidFill present");
        let latin = out.find("<a:latin").expect("latin present");
        assert!(fill < latin, "solidFill must precede latin in rPr: {out}");

        // pPr: lnSpc (0) before spcBef (1) before spcAft (2).
        let rules = fmt_all(json!({ "scope": "body", "line_spacing": 150, "space_before": 6, "space_after": 12 }));
        let (out, _) = format_slide(SLIDE1, 1, &rules).unwrap();
        let ln = out.find("<a:lnSpc>").expect("lnSpc");
        let bef = out.find("<a:spcBef>").expect("spcBef");
        let aft = out.find("<a:spcAft>").expect("spcAft");
        assert!(ln < bef && bef < aft, "pPr spacing children out of order: {out}");
        assert!(out.contains("<a:spcPct val=\"150000\"/>"), "line spacing units: {out}");
        assert!(out.contains("<a:spcBef><a:spcPts val=\"600\"/></a:spcBef>"), "space_before units: {out}");
        assert!(out.contains("<a:spcAft><a:spcPts val=\"1200\"/></a:spcAft>"), "space_after units: {out}");
        // Existing bullet props (buChar, rank 6) survive.
        assert!(out.contains("buChar"), "bullet props dropped: {out}");
    }

    #[test]
    fn format_title_scope_leaves_body_untouched() {
        let rules = fmt_all(json!({ "scope": "title", "size": 54 }));
        let (out, _) = format_slide(SLIDE1, 1, &rules).unwrap();
        // Title size becomes 5400; the body bullets keep their 2400.
        assert!(out.contains("sz=\"5400\""), "title not resized: {out}");
        assert!(out.contains("sz=\"2400\""), "body size should be untouched: {out}");
    }

    #[test]
    fn format_preserves_run_text() {
        let rules = fmt_all(json!({ "scope": "all", "font": "Calibri" }));
        let (out, _) = format_slide(SLIDE1, 1, &rules).unwrap();
        // Reformatting must not disturb the visible text in any run.
        assert!(out.contains("<a:t>Original Title</a:t>"));
        assert!(out.contains("<a:t>First </a:t>"));
        assert!(out.contains("<a:t>bullet</a:t>"));
        assert!(out.contains("<a:t>Second bullet</a:t>"));
    }

    #[test]
    fn invalid_color_rejected() {
        let mut rules: Vec<Rule> = vec![serde_json::from_value(json!({ "color": "not-a-color" })).unwrap()];
        let err = normalize_rules(&mut rules).unwrap_err();
        assert!(err.contains("invalid color"), "got: {err}");
    }

    #[test]
    fn frame_without_slide_rejected() {
        let mut rules: Vec<Rule> = vec![serde_json::from_value(json!({ "frame": 0, "size": 18 })).unwrap()];
        let err = normalize_rules(&mut rules).unwrap_err();
        assert!(err.contains("`frame` requires `slide`"), "got: {err}");
    }

    #[test]
    fn element_roundtrips_unmanaged_content() {
        let src = r#"<a:rPr lang="en-US" sz="2400" b="1"><a:hlinkClick r:id="rId3"/></a:rPr>"#;
        let mut el = Element::parse(src).unwrap();
        // Touch only the font; lang/b/hlinkClick must survive, hlinkClick stays last.
        el.set_child("a:latin", "<a:latin typeface=\"Calibri\"/>".into());
        let out = el.serialize(ElemKind::RPr);
        assert!(out.contains("lang=\"en-US\""));
        assert!(out.contains("b=\"1\""));
        assert!(out.contains("<a:hlinkClick r:id=\"rId3\"/>"));
        assert!(out.find("<a:latin").unwrap() < out.find("<a:hlinkClick").unwrap(), "latin(6) must precede hlinkClick(10): {out}");
    }

    #[tokio::test]
    async fn format_pptx_via_entrypoint_preserves_media() {
        let deck = make_deck(SLIDE1);
        let cwd = std::env::temp_dir().join(format!("cf-pptx-fmt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("deck.pptx"), &deck).unwrap();
        let ctx = ExecCtx::new(cwd.clone(), None);

        let res = execute_format(
            json!({
                "path": "deck.pptx",
                "out_path": "deck-pretty.pptx",
                "rules": [
                    { "scope": "all", "font": "Calibri", "color": "374151" },
                    { "scope": "title", "size": 40, "align": "left" },
                    { "scope": "body", "size": 18, "line_spacing": 120 }
                ]
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!res.is_error, "format_pptx errored: {}", res.content);

        let out_bytes = std::fs::read(cwd.join("deck-pretty.pptx")).unwrap();
        let mut zip = ZipArchive::new(Cursor::new(out_bytes)).unwrap();
        let mut slide = String::new();
        zip.by_name("ppt/slides/slide1.xml").unwrap().read_to_string(&mut slide).unwrap();
        assert!(slide.contains("<a:latin typeface=\"Calibri\"/>"), "font missing: {slide}");
        assert!(slide.contains("sz=\"4000\""), "title size missing");
        assert!(slide.contains("sz=\"1800\""), "body size missing");
        assert!(slide.contains("<a:spcPct val=\"120000\"/>"), "line spacing missing");
        assert!(slide.contains("<a:t>Original Title</a:t>"), "text mangled");
        // Media survives; source untouched.
        let mut img = Vec::new();
        zip.by_name("ppt/media/image1.png").unwrap().read_to_end(&mut img).unwrap();
        assert_eq!(img, b"\x89PNG\r\n\x1a\nFAKEIMAGE");
        assert!(std::fs::read(cwd.join("deck.pptx")).unwrap() == deck, "source deck must be untouched");

        std::fs::remove_dir_all(&cwd).ok();
    }

    #[tokio::test]
    async fn read_with_format_reports_props() {
        let deck = make_deck(SLIDE1);
        let cwd = std::env::temp_dir().join(format!("cf-pptx-rf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("deck.pptx"), &deck).unwrap();
        let ctx = ExecCtx::new(cwd.clone(), None);

        let read = execute_read(json!({ "path": "deck.pptx", "with_format": true }), &ctx).await.unwrap();
        assert!(!read.is_error, "read errored: {}", read.content);
        // Title run is 40pt bold, centered.
        assert!(read.content.contains("sz=40"), "size summary missing: {}", read.content);
        assert!(read.content.contains("algn=ctr"), "align summary missing: {}", read.content);
        assert!(read.content.contains("b]") || read.content.contains("b "), "bold summary missing: {}", read.content);

        std::fs::remove_dir_all(&cwd).ok();
    }

    #[test]
    fn repackage_preserves_untouched_parts() {
        let deck = make_deck(SLIDE1);
        let dir = std::env::temp_dir().join(format!("cf-pptxedit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("deck.pptx");
        std::fs::write(&src, &deck).unwrap();

        let mut modified = HashMap::new();
        let new_slide = SLIDE1.replace("Original Title", "Brand New Title");
        modified.insert("ppt/slides/slide1.xml".to_string(), new_slide.into_bytes());

        let bytes = repackage(&src, &modified).unwrap();
        let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();

        // Media + theme bytes unchanged.
        let mut img = Vec::new();
        zip.by_name("ppt/media/image1.png").unwrap().read_to_end(&mut img).unwrap();
        assert_eq!(img, b"\x89PNG\r\n\x1a\nFAKEIMAGE");
        let mut theme = String::new();
        zip.by_name("ppt/theme/theme1.xml").unwrap().read_to_string(&mut theme).unwrap();
        assert_eq!(theme, "<theme>accent1=ABC123</theme>");
        // Slide updated.
        let mut s = String::new();
        zip.by_name("ppt/slides/slide1.xml").unwrap().read_to_string(&mut s).unwrap();
        assert!(s.contains("Brand New Title"));

        std::fs::remove_dir_all(&dir).ok();
    }

    // ── overflow estimation ─────────────────────────────────────────────────

    /// A 5cm × 1.27cm box (explicit geometry, noAutofit) holding a long 40pt line
    /// — guaranteed to overflow many times over.
    const SLIDE_TIGHT: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<p:sld xmlns:a="http://a" xmlns:r="http://r" xmlns:p="http://p">
<p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2" name="Box"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
<p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="457200"/></a:xfrm></p:spPr>
<p:txBody><a:bodyPr lIns="91440" tIns="45720" rIns="91440" bIns="45720"><a:noAutofit/></a:bodyPr><a:p><a:r><a:rPr lang="en-US" sz="4000"/><a:t>This is a very long line of text that will definitely wrap many times and overflow the tiny box</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sld>"#;

    fn empty_geom() -> HashMap<String, (f64, f64)> {
        HashMap::new()
    }

    fn zip_with(parts: &[(&str, &[u8])]) -> Vec<u8> {
        let buf = Cursor::new(Vec::<u8>::new());
        let mut zip = ZipWriter::new(buf);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in parts {
            zip.start_file::<_, ()>(*name, opts).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn glyph_widths_split_cjk_from_latin() {
        assert_eq!(glyph_em('A'), 0.5);
        assert_eq!(glyph_em(' '), 0.5);
        assert_eq!(glyph_em('中'), 1.0);
        assert_eq!(glyph_em('日'), 1.0);
        assert_eq!(text_em_width("AB中"), 2.0); // 0.5 + 0.5 + 1.0
    }

    #[test]
    fn ph_key_collapses_titles_and_keys_bodies_by_idx() {
        assert_eq!(ph_key(Some("title"), None), "title");
        assert_eq!(ph_key(Some("ctrTitle"), None), "title");
        assert_eq!(ph_key(Some("subTitle"), None), "subTitle");
        assert_eq!(ph_key(Some("body"), Some("1")), "idx:1");
        assert_eq!(ph_key(None, Some("2")), "idx:2");
        assert_eq!(ph_key(None, None), "idx:0");
    }

    #[test]
    fn overflow_flagged_when_text_exceeds_box() {
        let reports = slide_overflow_reports(SLIDE_TIGHT, &empty_geom());
        assert_eq!(reports.len(), 1, "tiny box with long text should overflow");
        assert_eq!(reports[0].frame, 0);
        assert_eq!(reports[0].autofit, Autofit::Clip);
        assert!(
            reports[0].ratio() > 1.08,
            "ratio {} should exceed margin",
            reports[0].ratio()
        );
        let rendered = render_overflow(1, &reports);
        assert!(rendered.contains("⚠ s1 frame 0"), "render: {rendered}");
        assert!(rendered.contains("clip"), "clip advice missing: {rendered}");
    }

    #[test]
    fn no_overflow_when_text_fits() {
        let slide = r#"<p:sld xmlns:a="http://a" xmlns:p="http://p"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
<p:spPr><a:xfrm><a:ext cx="8000000" cy="4000000"/></a:xfrm></p:spPr>
<p:txBody><a:bodyPr><a:noAutofit/></a:bodyPr><a:p><a:r><a:rPr sz="1800"/><a:t>Short</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sld>"#;
        let reports = slide_overflow_reports(slide, &empty_geom());
        assert!(reports.is_empty(), "roomy box should not overflow: {reports:?}");
    }

    #[test]
    fn normautofit_reports_shrink() {
        let slide = SLIDE_TIGHT.replace("<a:noAutofit/>", "<a:normAutofit/>");
        let reports = slide_overflow_reports(&slide, &empty_geom());
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].autofit, Autofit::Shrink);
        let rendered = render_overflow(1, &reports);
        assert!(rendered.contains("auto-shrink"), "shrink advice missing: {rendered}");
    }

    #[test]
    fn unresolvable_geometry_is_skipped() {
        // SLIDE1 frames are placeholders with no <a:xfrm>; with no layout geometry
        // we must skip them rather than warn on a guess.
        let reports = slide_overflow_reports(SLIDE1, &empty_geom());
        assert!(
            reports.is_empty(),
            "frames without resolvable geometry must be skipped"
        );
    }

    #[test]
    fn inherited_geometry_from_layout_enables_overflow() {
        let slide = r#"<p:sld xmlns:a="http://a" xmlns:p="http://p"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="3"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr>
<p:spPr/><p:txBody><a:bodyPr><a:noAutofit/></a:bodyPr><a:p><a:r><a:rPr sz="4000"/><a:t>Long long long long long long long long long long long text here</a:t></a:r></a:p></p:txBody></p:sp>
</p:spTree></p:cSld></p:sld>"#;
        // Without layout geometry → skipped (the shape has no <a:xfrm>).
        assert!(slide_overflow_reports(slide, &empty_geom()).is_empty());
        // With the placeholder box inherited from the layout → flagged.
        let mut geom = HashMap::new();
        geom.insert("idx:1".to_string(), (1828800.0, 457200.0));
        let reports = slide_overflow_reports(slide, &geom);
        assert_eq!(
            reports.len(),
            1,
            "inherited geometry should let us detect overflow"
        );
    }

    #[test]
    fn layout_target_and_part_normalization() {
        let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://x">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout3.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>
</Relationships>"#;
        assert_eq!(
            layout_target(rels).as_deref(),
            Some("../slideLayouts/slideLayout3.xml")
        );
        assert_eq!(
            normalize_ppt_part("../slideLayouts/slideLayout3.xml"),
            "ppt/slideLayouts/slideLayout3.xml"
        );
        assert_eq!(
            normalize_ppt_part("ppt/slideLayouts/slideLayout3.xml"),
            "ppt/slideLayouts/slideLayout3.xml"
        );
        assert_eq!(
            normalize_ppt_part("/ppt/slideLayouts/slideLayout3.xml"),
            "ppt/slideLayouts/slideLayout3.xml"
        );
    }

    #[test]
    fn resolve_layout_geometry_reads_layout() {
        let rels = r#"<?xml version="1.0"?><Relationships xmlns="http://x"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout" Target="../slideLayouts/slideLayout1.xml"/></Relationships>"#;
        let layout = r#"<p:sldLayout xmlns:a="http://a" xmlns:p="http://p"><p:cSld><p:spTree>
<p:sp><p:nvSpPr><p:cNvPr id="2"/><p:cNvSpPr/><p:nvPr><p:ph idx="1"/></p:nvPr></p:nvSpPr>
<p:spPr><a:xfrm><a:ext cx="1828800" cy="457200"/></a:xfrm></p:spPr><p:txBody><a:bodyPr/><a:p/></p:txBody></p:sp>
<p:sp><p:nvSpPr><p:cNvPr id="3"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
<p:spPr><a:xfrm><a:ext cx="8000000" cy="900000"/></a:xfrm></p:spPr><p:txBody><a:bodyPr/><a:p/></p:txBody></p:sp>
</p:spTree></p:cSld></p:sldLayout>"#;
        let zip_bytes = zip_with(&[
            ("ppt/slides/_rels/slide1.xml.rels", rels.as_bytes()),
            ("ppt/slideLayouts/slideLayout1.xml", layout.as_bytes()),
        ]);
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let geom = resolve_layout_geometry(&mut archive, 1);
        assert_eq!(geom.get("idx:1").copied(), Some((1828800.0, 457200.0)));
        assert_eq!(geom.get("title").copied(), Some((8000000.0, 900000.0)));
    }

    #[tokio::test]
    async fn dot049_check_rejects_out_of_bounds_preview_and_preserves_source() {
        let deck = make_deck(SLIDE_TIGHT);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deck.pptx");
        std::fs::write(&file, &deck).unwrap();
        let ctx = ExecCtx::new(dir.path().to_owned(), None);
        for page in [0, 2] {
            let result = execute_read(json!({"path":"deck.pptx", "preview_page":page}),&ctx).await.unwrap();
            assert!(result.is_error && result.content.contains("preview_page"));
        }
        let preview = execute_read(json!({"path":"deck.pptx", "preview_page":1}), &ctx).await.unwrap();
        assert!(!preview.is_error);
        for expected in ["未渲染图片", "5.08 × 1.27 cm", "very long line", "overflow"] {
            assert!(preview.content.contains(expected), "{}", preview.content);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let bad = execute_read(json!({"path":"../deck.pptx", "preview_page":1}),&ctx).await.unwrap();
        assert!(bad.is_error);
        assert_eq!(std::fs::read(file).unwrap(), deck);
        for native in [true, false] {
            let defs = crate::tools::definitions_for_capability(native);
            let read = defs.iter().find(|d| d.function.name=="read_pptx").unwrap();
            assert!(read.function.parameters["properties"]["preview_page"].is_object());
        }
    }

    #[tokio::test]
    async fn read_pptx_check_overflow_flags_tight_box() {
        let deck = make_deck(SLIDE_TIGHT);
        let cwd = std::env::temp_dir().join(format!("cf-pptx-ovf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("deck.pptx"), &deck).unwrap();
        let ctx = ExecCtx::new(cwd.clone(), None);

        let res = execute_read(json!({ "path": "deck.pptx", "check_overflow": true }), &ctx)
            .await
            .unwrap();
        assert!(!res.is_error, "read errored: {}", res.content);
        assert!(res.content.contains("⚠"), "overflow warning missing: {}", res.content);
        assert!(res.content.contains("frame 0"), "frame locator missing: {}", res.content);

        std::fs::remove_dir_all(&cwd).ok();
    }

    #[tokio::test]
    async fn read_pptx_check_overflow_clean_when_no_geometry() {
        let deck = make_deck(SLIDE1); // placeholders, no resolvable geometry
        let cwd = std::env::temp_dir().join(format!("cf-pptx-ovf2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("deck.pptx"), &deck).unwrap();
        let ctx = ExecCtx::new(cwd.clone(), None);

        let res = execute_read(json!({ "path": "deck.pptx", "check_overflow": true }), &ctx)
            .await
            .unwrap();
        assert!(!res.is_error);
        assert!(
            res.content.contains("No text-overflow risk detected"),
            "expected clean message: {}",
            res.content
        );

        std::fs::remove_dir_all(&cwd).ok();
    }

    #[tokio::test]
    async fn format_pptx_warns_on_overflow() {
        let deck = make_deck(SLIDE_TIGHT);
        let cwd = std::env::temp_dir().join(format!("cf-pptx-fmtovf-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join("deck.pptx"), &deck).unwrap();
        let ctx = ExecCtx::new(cwd.clone(), None);

        let res = execute_format(
            json!({
                "path": "deck.pptx",
                "out_path": "deck-big.pptx",
                "rules": [ { "scope": "all", "size": 80 } ]
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!res.is_error, "format errored: {}", res.content);
        assert!(
            res.content.contains("Overflow risk"),
            "expected overflow warning: {}",
            res.content
        );
        assert!(
            res.content.contains("⚠ s1 frame 0"),
            "expected frame locator: {}",
            res.content
        );

        std::fs::remove_dir_all(&cwd).ok();
    }

    async fn dense_synthetic_deck(ctx: &ExecCtx) -> Vec<u8> {
        let written = super::super::pptx::execute(json!({
            "path":"dense.pptx", "slides":[{"title":"Synthetic dense single-slide planning board","bullets":[]}],
        }), ctx).await.unwrap();
        assert!(!written.is_error, "{}", written.content);
        let original = std::fs::read(ctx.cwd.join("dense.pptx")).unwrap();
        let mut archive = ZipArchive::new(Cursor::new(original)).unwrap();
        let mut output = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).unwrap();
            let name = entry.name().to_string();
            let mut bytes = Vec::new(); entry.read_to_end(&mut bytes).unwrap();
            if name == "ppt/slides/slide1.xml" {
                let mut shapes = String::new();
                // 120 individually editable text-bearing rectangles, 40 editable
                // ellipse graphics and 39 native connectors: one page, not a bitmap.
                for n in 0..160 {
                    let id = n + 100;
                    let x = 300_000 + (n % 12) * 950_000;
                    let y = 1_000_000 + (n / 12) * 350_000;
                    let preset = if n < 120 { "rect" } else { "ellipse" };
                    let text = if n < 120 { format!("CELL-{n:03} owner / milestone / evidence") } else { format!("GRAPH-{n:03}") };
                    shapes.push_str(&format!(r#"<p:sp><p:nvSpPr><p:cNvPr id="{id}" name="Dense-{n:03}"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="900000" cy="300000"/></a:xfrm><a:prstGeom prst="{preset}"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="E6F0FA"/></a:solidFill><a:ln w="6350"><a:solidFill><a:srgbClr val="224466"/></a:solidFill></a:ln></p:spPr><p:txBody><a:bodyPr wrap="square"/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US" sz="650"/><a:t>{text}</a:t></a:r></a:p></p:txBody></p:sp>"#));
                }
                for n in 0..39 {
                    let id = 300+n; let x=300_000+(n%12)*950_000; let y=1_300_000+(n/12)*350_000;
                    shapes.push_str(&format!(r#"<p:cxnSp><p:nvCxnSpPr><p:cNvPr id="{id}" name="Connector-{n}"/><p:cNvCxnSpPr/><p:nvPr/></p:nvCxnSpPr><p:spPr><a:xfrm><a:off x="{x}" y="{y}"/><a:ext cx="950000" cy="350000"/></a:xfrm><a:prstGeom prst="line"><a:avLst/></a:prstGeom><a:ln w="6350"><a:solidFill><a:srgbClr val="335577"/></a:solidFill><a:tailEnd type="triangle"/></a:ln></p:spPr></p:cxnSp>"#));
                }
                let xml = String::from_utf8(bytes).unwrap();
                assert!(xml.contains("</p:spTree>"));
                bytes = xml.replace("</p:spTree>", &(shapes+"</p:spTree>")).into_bytes();
            }
            output.start_file::<_, ()>(name, options).unwrap(); output.write_all(&bytes).unwrap();
        }
        let source = output.finish().unwrap().into_inner();
        std::fs::write(ctx.cwd.join("dense.pptx"), &source).unwrap();
        let mut archive = ZipArchive::new(Cursor::new(&source)).unwrap();
        assert_eq!(archive.file_names().filter(|n| slide_no_from_name(n).is_some()).count(),1);
        let mut xml=String::new();archive.by_name("ppt/slides/slide1.xml").unwrap().read_to_string(&mut xml).unwrap();
        assert_eq!(xml.matches("<p:cxnSp>").count(),39);
        assert_eq!(xml.matches("name=\"Dense-").count(),160);
        assert!(xml.contains("x=\"300000\" y=\"1000000\""));
        source
    }

    #[tokio::test]
    async fn dense_pptx_structure_reread_and_copy_edit_preserve_source() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = ExecCtx::new(temp.path().to_path_buf(), None);
        let source = dense_synthetic_deck(&ctx).await;
        let args = json!({"path":"dense.pptx", "with_format":true});
        let first = execute_read(args.clone(), &ctx).await.unwrap();
        assert!(!first.is_error, "{}", first.content);
        assert!(first.content.contains("(1 slides)"));
        for n in 0..120 { assert!(first.content.contains(&format!("CELL-{n:03}"))); }
        for n in 120..160 { assert!(first.content.contains(&format!("GRAPH-{n:03}"))); }
        let second = execute_read(args, &ctx).await.unwrap();
        assert_eq!(first.content, second.content, "a second structure read must be complete and stable");
        let edit = execute_edit(json!({
            "path":"dense.pptx", "out_path":"dense-reviewed.pptx",
            "edits":[{"op":"replace", "slide":1,"frame":0,"para":0,"text":"Synthetic reviewed title"}]
        }), &ctx).await.unwrap();
        assert!(!edit.is_error, "{}", edit.content);
        let edited = execute_read(json!({"path":"dense-reviewed.pptx"}), &ctx).await.unwrap();
        assert!(edited.content.contains("Synthetic reviewed title"));
        assert!(edited.content.contains("CELL-119"));
        assert_eq!(std::fs::read(ctx.cwd.join("dense.pptx")).unwrap(), source);
    }

    // Supplemental native acceptance: real OOXML -> production renderer ->
    // exact rendered PNG over production provider transport -> SQLite cache ->
    // real structure reread. The provider is deliberately synthetic localhost;
    // this is not evidence of authentication, model quality, or desktop UI.
    #[tokio::test]
    #[ignore = "requires official LibreOffice and poppler runtime; run explicitly for PPT acceptance"]
    async fn dense_pptx_real_render_truncation_then_structure_reread() {
        dense_native_render_and_tool_loop(false, false).await;
    }

    #[tokio::test]
    #[ignore = "requires official LibreOffice and poppler runtime; run explicitly for PPT acceptance"]
    async fn dense_pptx_real_render_complete_description_then_structure_reread() {
        dense_native_render_and_tool_loop(true, false).await;
    }

    #[tokio::test]
    #[ignore = "requires official LibreOffice and poppler runtime; run explicitly for PPT acceptance"]
    async fn dense_pptx_real_render_empty_final_round_surfaces_error() {
        dense_native_render_and_tool_loop(false, true).await;
    }

    async fn dense_native_render_and_tool_loop(complete: bool, empty_final_round: bool) {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use crate::vision::{self, ImageInput};
        let temp = tempfile::tempdir().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        let ctx = ExecCtx::new(temp.path().to_path_buf(), Some(pool.clone()));
        let original_fixture = std::env::var_os("CODEFACTORY_PPT_FIXTURE_PATH")
            .map(std::path::PathBuf::from);
        let source = if let Some(path) = original_fixture.as_ref() {
            let bytes = std::fs::read(path).expect("saved dense fixture must be readable");
            std::fs::write(ctx.cwd.join("dense.pptx"), &bytes).unwrap();
            bytes
        } else {
            dense_synthetic_deck(&ctx).await
        };
        // Reused fixtures must still be the one-page native 201-element deck.
        // These are structural facts, not an assessment of model understanding.
        let mut archive = ZipArchive::new(Cursor::new(&source)).unwrap();
        assert_eq!(archive.file_names().filter(|n| slide_no_from_name(n).is_some()).count(), 1);
        let mut xml = String::new();
        archive.by_name("ppt/slides/slide1.xml").unwrap().read_to_string(&mut xml).unwrap();
        assert_eq!(xml.matches("<p:cxnSp>").count(), 39);
        assert_eq!(xml.matches("name=\"Dense-").count(), 160);
        assert_eq!(xml.matches("<p:sp>").count() + xml.matches("<p:cxnSp>").count(), 201);
        let args = json!({"path":"dense.pptx","with_format":true});
        let first = execute_read(args.clone(), &ctx).await.unwrap();
        assert!(!first.is_error);
        for index in 0..120 {
            let label = format!("CELL-{index:03} owner / milestone / evidence");
            assert!(first.content.contains(&label), "missing structure label {label}");
        }
        for index in 120..160 {
            let label = format!("GRAPH-{index:03}");
            assert!(first.content.contains(&label), "missing structure label {label}");
        }
        let rendered = tokio::time::timeout(std::time::Duration::from_secs(90),
            vision::render::render_page(&ctx.cwd.join("dense.pptx"), 1, &ctx.cwd.join("rendered")))
            .await.expect("native renderer must be bounded").expect("official rendering runtime required");
        let png = std::fs::read(&rendered.png_path).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.len() > 5_000, "dense document must render actual content");
        let image = ImageInput::new(png, "image/png", "dense.pptx page 1 synthetic acceptance");
        let expected_image = image.data_url();
        const COMPLETE_END: &str = "DENSE_COMPLETE_END_201_NATIVE_ELEMENTS";
        // Deliberately supplied oracle text, not a real provider's semantics.
        let complete_description = complete.then(|| {
            let mut text = String::from("Synthetic complete single-slide description.\n");
            for n in 0..160 {
                let label = if n < 120 { format!("CELL-{n:03}") } else { format!("GRAPH-{n:03}") };
                text.push_str(&format!("{label} x={} y={} editable.\n",
                    300_000 + (n % 12) * 950_000, 1_000_000 + (n / 12) * 350_000));
            }
            text.push_str("39 native connectors; original title and body remain native objects.\n");
            text.push_str(COMPLETE_END);
            assert!(text.chars().count() > 5_000, "exercise a long description including its tail");
            text
        });
        let response_text = complete_description.clone()
            .unwrap_or_else(|| "Partial synthetic description that must never be cached".into());
        let finish_reason = if complete { "stop" } else { "length" };
        let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for (text, reason) in [(response_text, finish_reason)] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let body_offset;
                loop {
                    let mut chunk = [0u8; 16384];
                    let size = socket.read(&mut chunk).await.unwrap();
                    assert!(size > 0, "request ended before body");
                    bytes.extend_from_slice(&chunk[..size]);
                    assert!(bytes.len() < 12 * 1024 * 1024, "bounded test request");
                    if let Some(offset) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = std::str::from_utf8(&bytes[..offset]).unwrap();
                        let len = headers.lines().find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length").then(||value.trim().parse::<usize>().unwrap())
                        }).unwrap();
                        if bytes.len() >= offset + 4 + len { body_offset = offset + 4; break; }
                    }
                }
                sink.lock().unwrap().push(serde_json::from_slice(&bytes[body_offset..]).unwrap());
                let frame = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":reason}],
                    "usage":{"prompt_tokens":321,"completion_tokens":1800,"total_tokens":2121}}).to_string();
                let body = format!("data: {frame}\n\ndata: [DONE]\n\n");
                let response = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let route = crate::agent::failover::RouteCandidate {
            endpoint_name:"synthetic-ppt-acceptance".into(),model_id:"synthetic-vision".into(),
            base_url:format!("http://{address}/v1"),credential_ref:None,
            legacy_inline_api_key:Some("synthetic-no-real-credential".into()),supports_vision:true,
            api_style:crate::config::settings::ApiStyle::Openai,
        };
        dense_tool_loop(&ctx, route.clone(), complete_description.as_deref(), empty_final_round)
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(5), server).await.unwrap().unwrap();
        let wire = requests.lock().unwrap();
        assert_eq!(wire.len(), 1, "truncation must not issue an unaccounted second request");
        assert!(wire[0].to_string().contains(&expected_image), "provider receives actual rendered slide bytes");
        drop(wire);
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM vision_descriptions")
            .fetch_one(&pool).await.unwrap();
        if let Some(expected) = complete_description.as_ref() {
            assert_eq!(rows, 1, "a complete stop response must enter SQLite exactly once");
            let (cached_text, backend, endpoint, model): (String, String, Option<String>, Option<String>) =
                sqlx::query_as("SELECT text,backend,endpoint,model FROM vision_descriptions")
                    .fetch_one(&pool).await.unwrap();
            assert_eq!(&cached_text, expected, "cache must retain the entire response, not a prefix");
            assert!(cached_text.ends_with(COMPLETE_END));
            assert_eq!(backend, "vision_model");
            assert_eq!(endpoint.as_deref(), Some("synthetic-ppt-acceptance"));
            assert_eq!(model.as_deref(), Some("synthetic-vision"));
            // The localhost listener is gone: this must reuse the full cache,
            // with no provider call and therefore no new usage tokens.
            let cached = super::super::view_image::execute_with_test_routes(
                json!({"path":"dense.pptx","page":1,"question":"Summarize this dense slide"}),
                &ctx, vec![route]).await;
            assert!(!cached.is_error);
            assert!(cached.content.contains(expected.as_str()));
            assert!(cached.content.contains(COMPLETE_END));
            let metadata = cached.metadata.as_ref().unwrap();
            assert_eq!(metadata["cache_hit"], true);
            assert_eq!(metadata["backend"], "vision_model");
            assert_eq!(metadata["input_tokens"], 0);
            assert_eq!(metadata["output_tokens"], 0);
            assert_eq!(requests.lock().unwrap().len(), 1);
        } else {
            assert_eq!(rows, 0, "partial answer must not enter SQLite");
        }
        // This acceptance uses NullPersistence and a cache-only SQLite pool.
        // Wire usage and tool metadata above are NOT durable billing evidence.
        let usage_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='model_usage_events'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(usage_tables, 0, "this harness must not claim a persistent usage ledger");
        let second = execute_read(args, &ctx).await.unwrap();
        assert!(!second.is_error);
        assert_eq!(first.content, second.content);
        assert_eq!(std::fs::read(ctx.cwd.join("dense.pptx")).unwrap(), source);
        if let Some(path) = original_fixture.as_ref() {
            assert_eq!(std::fs::read(path).unwrap(), source, "saved source fixture must remain unchanged");
        }
        if let Ok(destination) = std::env::var("CODEFACTORY_PPT_ACCEPTANCE_DIR") {
            let destination = std::path::PathBuf::from(destination);
            std::fs::create_dir_all(&destination).unwrap();
            let deck_output = destination.join("dense-single-slide.pptx");
            let would_overwrite_fixture = original_fixture.as_ref().is_some_and(|original| {
                original.canonicalize().ok().zip(deck_output.canonicalize().ok())
                    .is_some_and(|(original, output)| original == output)
            });
            if !would_overwrite_fixture { std::fs::write(deck_output, &source).unwrap(); }
            std::fs::write(destination.join("dense-single-slide.png"), &image.bytes).unwrap();
            std::fs::write(destination.join("structure.txt"), &first.content).unwrap();
        }
        println!("ppt-native-acceptance: slides=1 native_elements=201 text_shapes=120 graphics=40 connectors=39 renderer={} png_bytes={} image_sha={} requests=1 complete_description={} cached_partial=0 production_view_image_fallback={} source_unchanged=true structure_reread=true synthetic_wire_input_tokens=321 synthetic_wire_output_tokens=1800 durable_usage_verified=false synthetic_provider=true real_gui=false",
            rendered.renderer, image.bytes.len(), image.sha256(), complete, !complete);
    }

    // Actual handlers and shared loop, but a scripted model (no account/provider quality claim).
    async fn dense_tool_loop(
        ctx: &ExecCtx,
        route: crate::agent::failover::RouteCandidate,
        complete_description: Option<&str>,
        empty_final_round: bool,
    ) {
        use codefactory_agent_loop::{events::{CollectingEventSink,EventSink}, journal::{NullBudget,NullPersistence}, run::*, services::*, tool::*, transport::*, types::*};
        use std::sync::{Arc,Mutex};
        struct Backend { cwd: std::path::PathBuf, pool: sqlx::SqlitePool, route: crate::agent::failover::RouteCandidate, calls: Mutex<Vec<String>>, complete_description: Option<String> }
        #[async_trait::async_trait]
        impl ToolBackend for Backend {
            async fn thin_mode(&self, _: &str) -> bool { true }
            async fn list_schemas(&self)->Vec<ToolDefinition> { vec![read_definition(),super::super::view_image::definition()] }
            async fn execute(&self, call:&ToolCall,args:&Value,_:&ToolCtx)->std::result::Result<ToolInvocationResult,ToolError> {
                self.calls.lock().unwrap().push(call.function.name.clone());
                let ctx=ExecCtx::new(self.cwd.clone(),Some(self.pool.clone()));
                let out=match call.function.name.as_str() {
                    "read_pptx" => execute_read(args.clone(),&ctx).await.unwrap(),
                    "view_image" => super::super::view_image::execute_with_test_routes(args.clone(),&ctx,vec![self.route.clone()]).await,
                    other=>panic!("unexpected tool {other}"),
                };
                assert!(!out.is_error);
                if call.function.name=="read_pptx" { assert!(out.content.contains("CELL-119")); }
                else {
                    let metadata = out.metadata.as_ref().expect("view_image usage metadata");
                    if let Some(expected) = self.complete_description.as_ref() {
                        assert!(out.content.contains(expected.as_str()), "complete description tail must reach the tool result");
                        assert!(!out.content.contains("VISION_OUTPUT_TRUNCATED"));
                        assert_eq!(metadata["backend"], "vision_model");
                        assert_eq!(metadata["cache_hit"], false);
                        assert_eq!(metadata["input_tokens"], 321, "synthetic wire usage survives the successful transport");
                        assert_eq!(metadata["output_tokens"], 1800);
                    } else {
                        assert!(out.content.contains("VISION_OUTPUT_TRUNCATED"),"must expose fallback reason: {}",out.content);
                        // The synthetic truncated wire response carried usage,
                        // but fallback metadata does not preserve that usage.
                        // This is an explicit remaining accounting boundary.
                        assert_eq!(metadata["input_tokens"], 0);
                        assert_eq!(metadata["output_tokens"], 0);
                    }
                }
                Ok(ToolInvocationResult { content:out.content,is_error:false,status:ToolExecutionStatus::Done,command:String::new(),kind:codefactory_agent_core::ToolKind::ReadOnly,return_code:Some(0),stdout:String::new(),stderr:String::new(),error:None,metadata:None,next_working_directory:None,duration_ms:0 })
            }
        }
        struct Model {
            round: Mutex<usize>,
            events: Arc<CollectingEventSink>,
            complete_description: Option<String>,
            empty_final_round: bool,
        }
        #[async_trait::async_trait]
        impl ModelTransport for Model {
            async fn complete(&self,messages:&[ChatMessage],_:&[ToolDefinition],_:&RoundOptions)->std::result::Result<ModelResponse,TransportError> {
                let mut round=self.round.lock().unwrap(); let n=*round; *round+=1;
                assert!(n<4,"must not replay tools after final answer");
                if n==2 {
                    let history = serde_json::to_string(messages).unwrap();
                    if let Some(expected) = self.complete_description.as_ref() {
                        assert!(history.contains("DENSE_COMPLETE_END_201_NATIVE_ELEMENTS"));
                        assert!(history.contains("CELL-119"));
                        assert!(messages.iter().any(|message| serde_json::to_value(message).unwrap().to_string().contains(expected.lines().last().unwrap())));
                    } else { assert!(history.contains("VISION_OUTPUT_TRUNCATED")); }
                }
                if n==3 {
                    assert!(serde_json::to_string(messages).unwrap().contains("CELL-119"));
                    if self.empty_final_round {
                        return Ok(ModelResponse::default());
                    }
                    let text = if self.complete_description.is_some() {
                        "完整视觉描述与结构复读已收到：CELL-119；DENSE_COMPLETE_END_201_NATIVE_ELEMENTS；原文件未修改。".to_string()
                    } else {
                        "视觉输出被截断，已重新读取结构：单页含 CELL-119；原文件未修改。".to_string()
                    };
                    self.events.emit(StreamEvent::TextDelta{content:text.clone()});
                    return Ok(ModelResponse{text,..Default::default()});
                }
                let name=if n==1 {"view_image"} else {"read_pptx"};
                let args=if n==1 {json!({"path":"dense.pptx","page":1,"question":"Summarize this dense slide"})} else {json!({"path":"dense.pptx","with_format":true})};
                Ok(ModelResponse{tool_calls:vec![ToolCall{id:format!("ppt-{n}"),r#type:"function".into(),function:FunctionCall{name:name.into(),arguments:args.to_string()}}],..Default::default()})
            }
        }
        struct Context;
        #[async_trait::async_trait]
        impl ContextPolicy for Context {
            async fn context_window(&self,_:u32)->(u32,u32) {(200_000,200_000)}
            async fn supports_vision(&self)->bool {true}
            async fn round_reasoning_effort(&self)->String {String::new()}
        }
        let events=Arc::new(CollectingEventSink::new());
        let model = Arc::new(Model {
            round: Mutex::new(0),
            events: events.clone(),
            complete_description: complete_description.map(str::to_owned),
            empty_final_round,
        });
        let backend=Arc::new(Backend{cwd:ctx.cwd.clone(),pool:ctx.db.clone().unwrap(),route,calls:Mutex::new(vec![]),complete_description:complete_description.map(str::to_owned)});
        let input=LoopInputs{messages:vec![ChatMessage{role:"user".into(),content:MessageContent::Text("读取这张密集 PPT 并给出结果".into()),tool_calls:None,tool_call_id:None,name:None,reasoning_content:None}],system_prompt:"synthetic acceptance".into(),tool_defs:backend.list_schemas().await,completion_instruction:"读取这张密集 PPT 并给出结果".into(),fact_check_instruction:String::new(),audit_session_id:"synthetic-ppt".into(),root_turn_id:Some("synthetic-root".into()),mutation_permit:None,knowledge_library_ids:None,cancel:None};
        let services=LoopServices{transport:model.clone(),tools:backend.clone(),persistence:Arc::new(NullPersistence),events:events.clone(),budget:Arc::new(NullBudget),compactor:Arc::new(DefaultCompressor),context_compaction_gate:Arc::new(AllowAllContextCompaction),permission:Arc::new(AllowAllPermissions),hooks:Arc::new(NoOpHooks),context_policy:Arc::new(Context),fact_checker:Arc::new(NoOpFactChecker),steer:Arc::new(NoSteering)};
        let config = RunConfig {
            finalization: FinalizationPolicy::ReleaseWithWarning,
            turn_capability: TurnCapability::Implement,
            gate_benchmark: false,
            progress_window: 8,
            recovery_limit: 0,
            max_iterations: 6,
            wall_budget_applies: false,
            context_compression: true,
            overload_backoff: false,
            overload_retry_delays: [
                std::time::Duration::from_secs(20),
                std::time::Duration::from_secs(40),
            ],
            inspection_budget: false,
            replay_rejected_draft: false,
            tool_heartbeat_interval: None,
            long_tool_wait_threshold: std::time::Duration::from_secs(60),
            tool_amplification_threshold: None,
            session_id: "session".into(),
            endpoint_name: "test".into(),
            model_id: "model".into(),
            base_url: "http://example.invalid".into(),
            usage_run_id: "run".into(),
            surface: "interactive".into(),
            task_id: None,
            anonymous: false,
            is_chatgpt: false,
            cwd: ctx.cwd.clone(),
        };
        let outcome=run_agent_loop(input,config,services).await.unwrap();
        assert_eq!(*backend.calls.lock().unwrap(),vec!["read_pptx","view_image","read_pptx"]);
        assert_eq!(*model.round.lock().unwrap(),4);
        if empty_final_round {
            assert_eq!(outcome.stop_reason, StopReason::FailedInternal);
            let changes = events.events();
            assert!(changes.iter().any(|event| matches!(event,
                StreamEvent::Error { message } if message.contains("工具结果") && message.contains("未重放"))));
            assert!(!changes.iter().any(|event| matches!(event, StreamEvent::Done { .. })));
            println!("ppt-loop-acceptance: actual_handlers=read_pptx,view_image,read_pptx rounds=4 empty_final_round=true visible_error=true tool_replayed=false synthetic_model=true");
            return;
        }
        assert_eq!(outcome.stop_reason,StopReason::Finished);
        assert!(events.events().iter().any(|e|matches!(e,StreamEvent::TextDelta{content} if content.contains("CELL-119"))));
        assert!(events.events().iter().any(|e|matches!(e,StreamEvent::Done{..})));
        if complete_description.is_some() {
            assert!(events.events().iter().any(|e|matches!(e,StreamEvent::TextDelta{content} if content.contains("DENSE_COMPLETE_END_201_NATIVE_ELEMENTS"))));
        }
        println!("ppt-loop-acceptance: actual_handlers=read_pptx,view_image,read_pptx rounds=4 visible_followup=true complete_description={} synthetic_model=true durable_usage_verified=false", complete_description.is_some());
    }

    fn ordered_preview_fixture(order: &str, rels: &str) -> ZipArchive<Cursor<Vec<u8>>> {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        let manifest = format!(
            r#"<p:presentation xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:sldIdLst>{order}</p:sldIdLst></p:presentation>"#
        );
        let relations = format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{rels}</Relationships>"#
        );
        for (file, value) in [
            ("ppt/presentation.xml", manifest.as_str()),
            ("ppt/_rels/presentation.xml.rels", relations.as_str()),
            ("ppt/slides/slide1.xml", "one"),
            ("ppt/slides/slide7.xml", "seven"),
        ] {
            zip.start_file(file, SimpleFileOptions::default()).unwrap();
            zip.write_all(value.as_bytes()).unwrap();
        }
        ZipArchive::new(zip.finish().unwrap()).unwrap()
    }

    #[test]
    fn dot049_preview_follows_display_order_after_move_and_delete() {
        let order = r#"<p:sldId id="257" r:id="rId7"/><p:sldId r:id="rId1" id="256"/>"#;
        let rels = r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Target="slides/slide1.xml"/>
                          <Relationship Target="/ppt/slides/slide7.xml" Id="rId7" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" />"#;
        let mut deck = ordered_preview_fixture(order, rels);
        for (page, expected) in [(1, Some(7)), (2, Some(1)), (0, None), (3, None), (7, None)] {
            assert_eq!(preview_slide_no(&mut deck, &[1, 7], page), expected, "page {page}");
        }
    }

    #[test]
    fn dot049_preview_legacy_single_part_only_when_unambiguous() {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        zip.start_file("ppt/slides/slide1.xml", SimpleFileOptions::default()).unwrap();
        zip.write_all(b"one").unwrap();
        let mut deck = ZipArchive::new(zip.finish().unwrap()).unwrap();
        assert_eq!(preview_slide_no(&mut deck, &[1], 1), Some(1));
        assert_eq!(preview_slide_no(&mut deck, &[1], 2), None);
        assert_eq!(preview_slide_no(&mut deck, &[1, 7], 1), None);
    }

    #[test]
    fn dot049_preview_rejects_external_ambiguous_and_broken_references() {
        let order = r#"<p:sldId id="256" r:id="rId1"/>"#;
        let good = r#"<Relationship Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide" Id="rId1" Target="slides/slide1.xml"/>"#;
        for bad in [
            good.replace("Target=", "TargetMode='External' Target="),
            good.replace("slides/", "https://example.invalid/slides/"),
            good.replace("slides/", "../ppt/slides/"),
            good.replace("slide1.xml", "slide8.xml"),
            good.replace("rId1", "missing"),
            good.replace("/slide\"", "/slideLayout\""),
            good.repeat(2),
            format!("{good}<Relationship"),
        ] {
            let mut deck = ordered_preview_fixture(order, &bad);
            assert_eq!(preview_slide_no(&mut deck, &[1, 7], 1), None, "{bad}");
        }
    }
}
