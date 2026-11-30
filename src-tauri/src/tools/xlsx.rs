// SPDX-License-Identifier: Apache-2.0
//! read_xlsx / edit_xlsx — let the agent read a spreadsheet as a table and write
//! values into specific cells (e.g. "summarize column B into column C").
//!
//! read_xlsx streams workbook metadata, the requested worksheet range, and only
//! the referenced shared-string entries. edit_xlsx still reads the whole workbook,
//! applies the requested cell edits, and rewrites it with rust_xlsxwriter.
//!
//! Caveat: edit_xlsx rebuilds each sheet from its *values* — original cell
//! styling and live formulas (kept as their last computed value) are not
//! preserved. Fine for data tables (the common case); not for styled reports.

use calamine::{open_workbook_auto, Data, DataType, Reader};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader as XmlReader;
use rust_xlsxwriter::Workbook;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Read, Seek};
use std::path::Path;
use std::time::{Duration, Instant};

use super::{workspace_path, ExecCtx, ToolOutput};
use crate::errors::Result;
use crate::openrouter::types::{FunctionDefinition, ToolDefinition};

// ── A1 helpers ────────────────────────────────────────────────────────────────

/// Parse an A1 reference ("C2", "AB14") into 0-based (row, col). None if invalid.
fn parse_a1(s: &str) -> Option<(u32, u32)> {
    let s = s.trim();
    let split = s.find(|c: char| c.is_ascii_digit())?;
    let (col_part, row_part) = s.split_at(split);
    if col_part.is_empty() {
        return None;
    }
    let mut col: u32 = 0;
    for c in col_part.chars() {
        if !c.is_ascii_alphabetic() {
            return None;
        }
        col = col * 26 + (c.to_ascii_uppercase() as u32 - 'A' as u32 + 1);
    }
    let row: u32 = row_part.parse().ok()?;
    if col == 0 || row == 0 {
        return None;
    }
    Some((row - 1, col - 1))
}

/// 0-based column index → letters (0 → "A", 26 → "AA").
fn col_letter(col0: u32) -> String {
    let mut s = String::new();
    let mut n = col0 + 1;
    while n > 0 {
        let rem = (n - 1) % 26;
        s.insert(0, (b'A' + rem as u8) as char);
        n = (n - 1) / 26;
    }
    s
}

// ── read_xlsx ─────────────────────────────────────────────────────────────────

const XLSX_READ_MAX_BYTES: u64 = crate::clipboard_attachments::MAX_ATTACHMENT_BYTES as u64;
const MAX_ROWS: usize = 400;
const READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct SheetResult {
    rows: Vec<(usize, Vec<(u32, CellValue)>)>,
    first_row: usize,
    first_col: u32,
    width: usize,
    total_rows: Option<usize>,
    shared_indices: HashSet<usize>,
}

enum CellValue {
    Direct(String),
    Shared(usize),
}

fn xml_attr(start: &BytesStart<'_>, key: &[u8]) -> Option<String> {
    start.attributes().flatten().find_map(|attr| {
        (attr.key.as_ref() == key)
            .then(|| attr.unescape_value().ok().map(|v| v.into_owned()))
            .flatten()
    })
}

fn zip_error(path: &Path, detail: impl std::fmt::Display) -> ToolOutput {
    ToolOutput::err(format!("无法读取工作簿 {}：{detail}", path.display()))
}

fn read_workbook_parts<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    started: Instant,
) -> std::result::Result<(Vec<(String, String)>, HashMap<String, String>), String> {
    let mut sheets = Vec::new();
    {
        let entry = archive
            .by_name("xl/workbook.xml")
            .map_err(|e| format!("缺少工作簿信息：{e}"))?;
        let mut reader = XmlReader::from_reader(BufReader::new(entry));
        let mut buf = Vec::new();
        loop {
            if started.elapsed() > READ_TIMEOUT {
                return Err("读取工作簿信息超时，请指定工作表和更小的行范围后重试".into());
            }
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e))
                    if e.local_name().as_ref() == b"sheet" =>
                {
                    if let (Some(name), Some(rel)) = (xml_attr(&e, b"name"), xml_attr(&e, b"r:id"))
                    {
                        sheets.push((name, rel));
                    }
                }
                Ok(Event::Eof) => break,
                Err(e) => return Err(format!("工作簿信息损坏：{e}")),
                _ => {}
            }
            buf.clear();
        }
    }
    let mut relationships = HashMap::new();
    {
        let entry = archive
            .by_name("xl/_rels/workbook.xml.rels")
            .map_err(|e| format!("缺少工作表关系信息：{e}"))?;
        let mut reader = XmlReader::from_reader(BufReader::new(entry));
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Empty(e)) | Ok(Event::Start(e))
                    if e.local_name().as_ref() == b"Relationship" =>
                {
                    if let (Some(id), Some(target)) = (xml_attr(&e, b"Id"), xml_attr(&e, b"Target"))
                    {
                        let target = target.trim_start_matches('/');
                        let path = if target.starts_with("xl/") {
                            target.into()
                        } else {
                            format!("xl/{target}")
                        };
                        relationships.insert(id, path);
                    }
                }
                Ok(Event::Eof) => break,
                Err(e) => return Err(format!("工作表关系信息损坏：{e}")),
                _ => {}
            }
            buf.clear();
        }
    }
    Ok((sheets, relationships))
}

fn parse_dimension(reference: &str) -> Option<(usize, u32, usize, usize)> {
    let (first, last) = reference.split_once(':').unwrap_or((reference, reference));
    let (first_row, first_col) = parse_a1(first)?;
    let (last_row, last_col) = parse_a1(last)?;
    Some((
        first_row as usize + 1,
        first_col,
        last_row as usize + 1,
        (last_col - first_col + 1) as usize,
    ))
}

fn read_sheet<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    sheet_path: &str,
    requested_start: usize,
    row_limit: usize,
    start_col: Option<u32>,
    end_col: Option<u32>,
    started: Instant,
) -> std::result::Result<SheetResult, String> {
    let entry = archive
        .by_name(sheet_path)
        .map_err(|e| format!("缺少工作表数据：{e}"))?;
    let mut reader = XmlReader::from_reader(BufReader::new(entry));
    let mut buf = Vec::new();
    let mut result = SheetResult::default();
    let end_row = requested_start.saturating_add(row_limit).saturating_sub(1);
    let mut current_row = 0usize;
    let mut current_col = 0u32;
    let mut current_type = String::new();
    let mut current_value = String::new();
    let mut inline_text = String::new();
    let mut in_value = false;
    let mut in_inline_text = false;
    let mut row_cells = Vec::new();

    loop {
        if started.elapsed() > READ_TIMEOUT {
            return Err(format!(
                "读取工作表超时，请从 start_row={requested_start} 开始并缩小 row_limit 后重试"
            ));
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Empty(e)) | Ok(Event::Start(e))
                if e.local_name().as_ref() == b"dimension" =>
            {
                if let Some(reference) = xml_attr(&e, b"ref") {
                    if let Some((first_row, first_col, total_rows, width)) =
                        parse_dimension(&reference)
                    {
                        result.first_row = first_row;
                        result.first_col = first_col;
                        result.total_rows = Some(total_rows);
                        result.width = width;
                    }
                }
            }
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"row" => {
                current_row = xml_attr(&e, b"r")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(current_row + 1);
                row_cells.clear();
            }
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"c" => {
                current_col = xml_attr(&e, b"r")
                    .and_then(|v| parse_a1(&v).map(|(_, col)| col))
                    .unwrap_or(0);
                current_type = xml_attr(&e, b"t").unwrap_or_default();
                current_value.clear();
                inline_text.clear();
            }
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"v" => in_value = true,
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"t" => in_inline_text = true,
            Ok(Event::Text(e)) if in_value => {
                current_value.push_str(&e.decode().map_err(|e| format!("单元格内容损坏：{e}"))?)
            }
            Ok(Event::Text(e)) if in_inline_text => {
                inline_text.push_str(&e.decode().map_err(|e| format!("单元格文本损坏：{e}"))?)
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == b"v" => in_value = false,
            Ok(Event::End(e)) if e.local_name().as_ref() == b"t" => in_inline_text = false,
            Ok(Event::End(e)) if e.local_name().as_ref() == b"c" => {
                if current_row >= requested_start
                    && current_row <= end_row
                    && start_col.is_none_or(|v| current_col >= v)
                    && end_col.is_none_or(|v| current_col <= v)
                {
                    let value = if current_type == "s" {
                        let index = current_value
                            .parse::<usize>()
                            .map_err(|_| "共享字符串索引无效".to_string())?;
                        result.shared_indices.insert(index);
                        CellValue::Shared(index)
                    } else {
                        CellValue::Direct(if current_type == "inlineStr" {
                            inline_text.clone()
                        } else {
                            current_value.clone()
                        })
                    };
                    row_cells.push((current_col, value));
                }
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == b"row" => {
                if current_row >= requested_start
                    && current_row <= end_row {
                    result
                        .rows
                        .push((current_row, std::mem::take(&mut row_cells)));
                }
                if current_row >= end_row {
                    break;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("工作表 XML 损坏：{e}")),
            _ => {}
        }
        buf.clear();
    }
    Ok(result)
}

fn read_selected_shared_strings<R: Read + Seek>(
    archive: &mut zip::ZipArchive<R>,
    wanted: &HashSet<usize>,
    started: Instant,
) -> std::result::Result<HashMap<usize, String>, String> {
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    let entry = archive
        .by_name("xl/sharedStrings.xml")
        .map_err(|e| format!("缺少共享字符串表：{e}"))?;
    let mut reader = XmlReader::from_reader(BufReader::new(entry));
    let mut buf = Vec::new();
    let mut index = 0usize;
    let mut in_item = false;
    let mut in_text = false;
    let mut value = String::new();
    let mut found = HashMap::new();
    loop {
        if started.elapsed() > READ_TIMEOUT {
            return Err("读取共享字符串超时，请缩小本次行范围后重试".into());
        }
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"si" => {
                in_item = true;
                value.clear();
            }
            Ok(Event::Start(e)) if in_item && e.local_name().as_ref() == b"t" => in_text = true,
            Ok(Event::Text(e)) if in_text => {
                value.push_str(&e.decode().map_err(|e| format!("共享字符串损坏：{e}"))?)
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == b"t" => in_text = false,
            Ok(Event::End(e)) if e.local_name().as_ref() == b"si" => {
                if wanted.contains(&index) {
                    found.insert(index, value.clone());
                }
                index += 1;
                in_item = false;
                if found.len() == wanted.len() {
                    break;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("共享字符串表损坏：{e}")),
            _ => {}
        }
        buf.clear();
    }
    Ok(found)
}

pub fn read_definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "read_xlsx".into(),
            description: "按工作表和行范围读取 .xlsx 表格；每行列出 1-based 行号、列字母和值。大工作簿只解压并解析请求的工作表范围。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "工作簿路径（.xlsx）" },
                    "sheet": { "type": "string", "description": "工作表名称（可选，默认第一张）" },
                    "start_row": { "type": "integer", "minimum": 1, "description": "首行（1-based，默认 1）" },
                    "row_limit": { "type": "integer", "minimum": 1, "maximum": 400, "description": "最多返回行数（默认 200）" },
                    "start_col": { "type": "string", "description": "首列字母（可选，如 B）" },
                    "end_col": { "type": "string", "description": "末列字母（可选，如 F）" }
                },
                "required": ["path"]
            }),
        },
    }
}

pub async fn execute_read(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct A { path: String, sheet: Option<String>, start_row: Option<usize>, row_limit: Option<usize>, start_col: Option<String>, end_col: Option<String> }
    let a: A = match serde_json::from_value(args) {
        Ok(v) => v,
        Err(e) => return Ok(ToolOutput::err(format!("read_xlsx 参数错误：{e}"))),
    };
    let path = match workspace_path::resolve_existing(&ctx.cwd, &a.path) {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutput::err(e.message())),
    };
    let lower = path.to_string_lossy().to_lowercase();
    if lower.ends_with(".xls") {
        return Ok(ToolOutput::err("暂不支持旧版 .xls 工作簿，请在 Excel 或 LibreOffice 中另存为 .xlsx 后读取"));
    }
    if !lower.ends_with(".xlsx") {
        return Ok(ToolOutput::err("read_xlsx 的 path 必须是 .xlsx 工作簿"));
    }
    let file_size = match std::fs::metadata(&path) {
        Ok(metadata) => metadata.len(),
        Err(e) => return Ok(ToolOutput::err(format!("无法读取 {} 的文件信息：{e}", path.display()))),
    };
    if file_size > XLSX_READ_MAX_BYTES {
        return Ok(ToolOutput::err(format!("工作簿大小为 {file_size} 字节，超过 200 MiB 附件上限；请缩小文件后重试")));
    }
    let parse_col = |value: Option<String>, label: &str| -> std::result::Result<Option<u32>, ToolOutput> {
        value.map(|v| parse_a1(&format!("{v}1")).map(|(_, c)| c)
            .ok_or_else(|| ToolOutput::err(format!("{label} 必须是列字母，如 A 或 AB")))).transpose()
    };
    let start_col = match parse_col(a.start_col, "start_col") { Ok(v) => v, Err(e) => return Ok(e) };
    let end_col = match parse_col(a.end_col, "end_col") { Ok(v) => v, Err(e) => return Ok(e) };
    if start_col.zip(end_col).is_some_and(|(start, end)| start > end) {
        return Ok(ToolOutput::err("start_col 不能晚于 end_col"));
    }

    let started = Instant::now();
    let file = match std::fs::File::open(&path) { Ok(v) => v, Err(e) => return Ok(zip_error(&path, e)) };
    let mut archive = match zip::ZipArchive::new(file) { Ok(v) => v, Err(e) => return Ok(zip_error(&path, e)) };
    let (sheets, relationships) = match read_workbook_parts(&mut archive, started) {
        Ok(v) => v,
        Err(e) => return Ok(zip_error(&path, e)),
    };
    if sheets.is_empty() { return Ok(ToolOutput::err("工作簿里没有工作表")); }
    let names = sheets.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>();
    let sheet_name = a.sheet.unwrap_or_else(|| names[0].clone());
    let Some((_, rel_id)) = sheets.iter().find(|(name, _)| name == &sheet_name) else {
        return Ok(ToolOutput::err(format!("找不到工作表「{sheet_name}」。可用工作表: {}", names.join(", "))));
    };
    let Some(sheet_path) = relationships.get(rel_id) else {
        return Ok(zip_error(&path, "找不到所选工作表的数据关系"));
    };
    let requested_start = a.start_row.unwrap_or(1).max(1);
    let row_limit = a.row_limit.unwrap_or(200).clamp(1, MAX_ROWS);
    let result = match read_sheet(&mut archive, sheet_path, requested_start, row_limit, start_col, end_col, started) {
        Ok(v) => v,
        Err(e) => return Ok(zip_error(&path, e)),
    };
    let shared = match read_selected_shared_strings(&mut archive, &result.shared_indices, started) {
        Ok(v) => v,
        Err(e) => return Ok(zip_error(&path, e)),
    };
    if result.rows.is_empty() && result.total_rows.unwrap_or(0) == 0 {
        return Ok(ToolOutput::ok(format!("工作表「{sheet_name}」为空。工作簿里的工作表: {}", names.join(", "))));
    }
    let total_rows = result.total_rows;
    let width = result.width;
    let shown_end = result.rows.last().map(|(row, _)| *row).unwrap_or(requested_start.saturating_sub(1));
    let range_start_col = start_col.unwrap_or(result.first_col);
    let range_end_col = end_col.unwrap_or_else(|| result.first_col.saturating_add(width.saturating_sub(1) as u32));
    let mut out = match total_rows {
        Some(total) => format!("工作表「{sheet_name}」共 {total} 行 × {width} 列。工作簿工作表: {}\n", names.join(", ")),
        None => format!("工作表「{sheet_name}」。工作簿工作表: {}\n", names.join(", ")),
    };
    out.push_str(&format!("本次区间: 第 {requested_start}–{shown_end} 行，{}–{} 列\n每行格式: 行号: 列字母=值 …\n\n", col_letter(range_start_col), col_letter(range_end_col)));
    for (row, cells) in result.rows {
        out.push_str(&format!("行{row}:"));
        for (col, value) in cells {
            let value = match value { CellValue::Direct(v) => v, CellValue::Shared(i) => shared.get(&i).cloned().unwrap_or_default() };
            if !value.is_empty() { out.push_str(&format!(" {}={} |", col_letter(col), value)); }
        }
        out.push('\n');
    }
    if let Some(total) = total_rows {
        let remaining = total.saturating_sub(shown_end);
        if remaining > 0 { out.push_str(&format!("\n…(还有 {remaining} 行，可用 start_row={} 继续读)\n", shown_end + 1)); }
    }
    Ok(ToolOutput::ok(out))
}

// ── edit_xlsx ─────────────────────────────────────────────────────────────────

pub fn edit_definition() -> ToolDefinition {
    ToolDefinition {
        r#type: "function".into(),
        function: FunctionDefinition {
            name: "edit_xlsx".into(),
            description: "Write values into specific cells of an .xlsx file and save it. Pass a \
                list of { cell, value } (A1 refs like \"C2\"). All other cells are preserved (by \
                value). Use this to write summaries/results back into a column. NOTE: rebuilds the \
                sheet from values — original styling and formulas are not kept."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the .xlsx file" },
                    "sheet": { "type": "string", "description": "Sheet to edit (optional; default = first sheet)" },
                    "edits": {
                        "type": "array",
                        "description": "Cells to set",
                        "items": {
                            "type": "object",
                            "properties": {
                                "cell": { "type": "string", "description": "A1 reference, e.g. C2" },
                                "value": { "type": "string", "description": "Text to write into the cell" }
                            },
                            "required": ["cell", "value"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }),
        },
    }
}

pub async fn execute_edit(args: Value, ctx: &ExecCtx) -> Result<ToolOutput> {
    #[derive(Deserialize)]
    struct Edit {
        cell: String,
        value: String,
    }
    #[derive(Deserialize)]
    struct A {
        path: String,
        sheet: Option<String>,
        edits: Vec<Edit>,
    }
    let a: A = match serde_json::from_value(args) {
        Ok(v) => v,
        Err(e) => return Ok(ToolOutput::err(format!("edit_xlsx 参数错误: {e}"))),
    };
    if a.edits.is_empty() {
        return Ok(ToolOutput::err("edits 为空,没有要写的单元格"));
    }
    let path = match workspace_path::resolve_existing(&ctx.cwd, &a.path) {
        Ok(p) => p,
        Err(e) => return Ok(ToolOutput::err(e.message())),
    };
    if !path.to_string_lossy().to_lowercase().ends_with(".xlsx") {
        return Ok(ToolOutput::err("edit_xlsx 的 path 必须以 .xlsx 结尾"));
    }

    // Parse the requested edits up front.
    let mut parsed: Vec<((u32, u32), String)> = Vec::with_capacity(a.edits.len());
    for e in &a.edits {
        match parse_a1(&e.cell) {
            Some(rc) => parsed.push((rc, e.value.clone())),
            None => return Ok(ToolOutput::err(format!("无效单元格引用「{}」", e.cell))),
        }
    }

    let mut src = match open_workbook_auto(&path) {
        Ok(w) => w,
        Err(e) => return Ok(ToolOutput::err(format!("打不开 {}: {e}", path.display()))),
    };
    let names = src.sheet_names().to_vec();
    if names.is_empty() {
        return Ok(ToolOutput::err("工作簿里没有工作表"));
    }
    let target = match &a.sheet {
        Some(s) => s.clone(),
        None => names[0].clone(),
    };
    if !names.iter().any(|n| n == &target) {
        return Ok(ToolOutput::err(format!(
            "没有工作表「{target}」。可用: {}",
            names.join(", ")
        )));
    }

    let mut book = Workbook::new();
    for name in &names {
        let range = match src.worksheet_range(name) {
            Ok(r) => r,
            Err(e) => return Ok(ToolOutput::err(format!("读不到工作表「{name}」: {e}"))),
        };
        let ws = book.add_worksheet();
        if ws.set_name(name).is_err() {
            // Sheet name too long / invalid for the writer — fall back to default.
        }
        let (sr, sc) = range.start().unwrap_or((0, 0));
        for (ri, row) in range.rows().enumerate() {
            for (ci, cell) in row.iter().enumerate() {
                if matches!(cell, Data::Empty) {
                    continue;
                }
                let r = sr + ri as u32;
                let c = (sc + ci as u32) as u16;
                let _ = match cell.as_f64() {
                    Some(f) => ws.write_number(r, c, f),
                    None => ws.write_string(r, c, cell.to_string()),
                };
            }
        }
        if name == &target {
            for ((r, c), v) in &parsed {
                let _ = ws.write_string(*r, *c as u16, v);
            }
        }
    }

    let bytes = match book.save_to_buffer() {
        Ok(bytes) => bytes,
        Err(e) => {
            return Ok(ToolOutput::err(format!(
                "序列化 {} 失败: {e}",
                path.display()
            )))
        }
    };
    if let Err(e) = super::file_lock::atomic_write(&path, &bytes).await {
        return Ok(ToolOutput::err(format!("保存 {} 失败: {e}", path.display())));
    }
    let cells = parsed
        .iter()
        .map(|((r, c), _)| format!("{}{}", col_letter(*c), r + 1))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(ToolOutput::ok(format!(
        "已写入工作表「{target}」的 {} 个单元格({cells})并保存。",
        parsed.len()
    )))
}

#[cfg(test)]
mod tests {
    use super::{col_letter, execute_read, parse_a1};
    use crate::tools::ExecCtx;
    use serde_json::json;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn write_streaming_fixture(path: &std::path::Path, padding_bytes: u64) {
        let file = std::fs::File::create(path).expect("create xlsx fixture");
        let mut zip = zip::ZipWriter::new(file);
        let deflated = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        zip.start_file("[Content_Types].xml", deflated).unwrap();
        zip.write_all(br#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/></Types>"#).unwrap();
        zip.start_file("_rels/.rels", deflated).unwrap();
        zip.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#).unwrap();
        zip.start_file("xl/workbook.xml", deflated).unwrap();
        zip.write_all(r#"<?xml version="1.0"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="数据" sheetId="1" r:id="rId1"/><sheet name="空表" sheetId="2" r:id="rId2"/></sheets></workbook>"#.as_bytes()).unwrap();
        zip.start_file("xl/_rels/workbook.xml.rels", deflated).unwrap();
        zip.write_all(br#"<?xml version="1.0"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#).unwrap();
        zip.start_file("xl/sharedStrings.xml", deflated).unwrap();
        zip.write_all(r#"<?xml version="1.0"?><sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2"><si><t>共享首值</t></si><si><r><t>共享</t></r><r><t>尾值</t></r></si></sst>"#.as_bytes()).unwrap();
        zip.start_file("xl/worksheets/sheet1.xml", deflated).unwrap();
        zip.write_all(br#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><dimension ref="A1:C100050"/><sheetData>"#).unwrap();
        for row in 1..=100_050u32 {
            write!(zip, "<row r=\"{row}\"><c r=\"A{row}\" t=\"inlineStr\"><is><t>行{row}</t></is></c><c r=\"B{row}\"><v>{row}</v></c>").unwrap();
            if row == 1 {
                zip.write_all(b"<c r=\"C1\" t=\"s\"><v>0</v></c>").unwrap();
            } else if row == 100_050 {
                zip.write_all(b"<c r=\"C100050\" t=\"s\"><v>1</v></c>").unwrap();
            }
            zip.write_all(b"</row>").unwrap();
        }
        zip.write_all(b"</sheetData></worksheet>").unwrap();
        zip.start_file("xl/worksheets/sheet2.xml", deflated).unwrap();
        zip.write_all(br#"<?xml version="1.0"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#).unwrap();
        zip.start_file("xl/media/padding.bin", stored).unwrap();
        let chunk = [0xA5u8; 1024 * 1024];
        for _ in 0..padding_bytes / chunk.len() as u64 {
            zip.write_all(&chunk).unwrap();
        }
        zip.write_all(&chunk[..(padding_bytes % chunk.len() as u64) as usize]).unwrap();
        zip.finish().unwrap();
    }

    #[tokio::test]
    async fn m299c_large_xlsx_reads_first_middle_and_last_ranges() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("large.xlsx");
        write_streaming_fixture(&path, 80 * 1024 * 1024);
        assert!(std::fs::metadata(&path).unwrap().len() > 80 * 1024 * 1024);
        let ctx = ExecCtx::new(dir.path().to_path_buf(), None);
        let started = std::time::Instant::now();
        for (start_row, expected) in [(1, "行1"), (50_000, "行50000"), (100_050, "共享尾值")] {
            let output = execute_read(
                json!({"path": "large.xlsx", "sheet": "数据", "start_row": start_row, "row_limit": 1}),
                &ctx,
            ).await.expect("tool output");
            assert!(!output.is_error, "{}", output.content);
            assert!(output.content.contains(expected), "{}", output.content);
            assert!(output.content.contains("工作簿工作表: 数据, 空表"), "{}", output.content);
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(30), "elapsed: {:?}", started.elapsed());
    }

    #[cfg(unix)]
    fn peak_rss_bytes() -> u64 {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
        assert_eq!(status, 0, "getrusage failed");
        let rss = unsafe { usage.assume_init() }.ru_maxrss as u64;
        if cfg!(target_os = "macos") { rss } else { rss * 1024 }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn m299c_190mb_xlsx_peak_rss_and_elapsed_are_bounded() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("near-limit.xlsx");
        write_streaming_fixture(&path, 190 * 1024 * 1024);
        let size = std::fs::metadata(&path).unwrap().len();
        assert!(size > 190 * 1024 * 1024 && size <= 200 * 1024 * 1024, "size={size}");
        let before = peak_rss_bytes();
        let started = std::time::Instant::now();
        let output = execute_read(
            json!({"path": "near-limit.xlsx", "sheet": "数据", "start_row": 100_000, "row_limit": 51}),
            &ExecCtx::new(dir.path().to_path_buf(), None),
        ).await.expect("tool output");
        let elapsed = started.elapsed();
        let rss_delta = peak_rss_bytes().saturating_sub(before);
        assert!(!output.is_error, "{}", output.content);
        assert!(output.content.contains("行100000:"), "{}", output.content);
        assert!(output.content.contains("行100050:"), "{}", output.content);
        assert!(rss_delta < 300 * 1024 * 1024, "peak RSS delta={rss_delta}");
        assert!(elapsed < std::time::Duration::from_secs(30), "elapsed={elapsed:?}");
    }

    #[tokio::test]
    async fn m299c_large_xlsx_supports_column_ranges_and_continuation() {
        let dir = tempfile::tempdir().expect("temp dir");
        write_streaming_fixture(&dir.path().join("large.xlsx"), 80 * 1024 * 1024);
        let output = execute_read(
            json!({"path": "large.xlsx", "start_row": 50_000, "row_limit": 2, "start_col": "B", "end_col": "B"}),
            &ExecCtx::new(dir.path().to_path_buf(), None),
        ).await.expect("tool output");
        assert!(!output.is_error, "{}", output.content);
        assert!(output.content.contains("本次区间: 第 50000–50001 行，B–B 列"), "{}", output.content);
        assert!(output.content.contains("B=50000"), "{}", output.content);
        assert!(!output.content.contains("A=行50000"), "{}", output.content);
        assert!(output.content.contains("还有 50049 行，可用 start_row=50002 继续读"), "{}", output.content);
    }

    #[tokio::test]
    async fn m299c_corrupt_empty_and_legacy_workbooks_are_readable_errors() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("broken.xlsx"), b"not a zip").unwrap();
        std::fs::write(dir.path().join("legacy.xls"), b"legacy").unwrap();
        write_streaming_fixture(&dir.path().join("book.xlsx"), 0);
        let ctx = ExecCtx::new(dir.path().to_path_buf(), None);

        let broken = execute_read(json!({"path": "broken.xlsx"}), &ctx).await.unwrap();
        assert!(broken.is_error);
        assert!(broken.content.contains("无法读取工作簿"), "{}", broken.content);
        let legacy = execute_read(json!({"path": "legacy.xls"}), &ctx).await.unwrap();
        assert!(legacy.is_error);
        assert!(legacy.content.contains("另存为 .xlsx"), "{}", legacy.content);
        let empty = execute_read(json!({"path": "book.xlsx", "sheet": "空表"}), &ctx).await.unwrap();
        assert!(!empty.is_error, "{}", empty.content);
        assert!(empty.content.contains("工作表「空表」为空"), "{}", empty.content);
        assert!(!empty.content.contains("memory limit"));
        assert!(!empty.content.contains("calamine"));
    }

    #[test]
    fn a1_parses() {
        assert_eq!(parse_a1("A1"), Some((0, 0)));
        assert_eq!(parse_a1("C2"), Some((1, 2)));
        assert_eq!(parse_a1("AA10"), Some((9, 26)));
        assert_eq!(parse_a1("c3"), Some((2, 2))); // lowercase column ok
        assert_eq!(parse_a1(" B4 "), Some((3, 1))); // trimmed
    }

    #[test]
    fn a1_rejects_garbage() {
        assert_eq!(parse_a1(""), None);
        assert_eq!(parse_a1("3"), None); // no column letters
        assert_eq!(parse_a1("C"), None); // no row number
        assert_eq!(parse_a1("C0"), None); // rows are 1-based
        assert_eq!(parse_a1("C-1"), None);
    }

    #[test]
    fn columns_to_letters() {
        assert_eq!(col_letter(0), "A");
        assert_eq!(col_letter(25), "Z");
        assert_eq!(col_letter(26), "AA");
        assert_eq!(col_letter(701), "ZZ");
        assert_eq!(col_letter(702), "AAA");
    }
}
