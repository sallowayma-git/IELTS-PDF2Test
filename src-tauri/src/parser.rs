use crate::authoring_pipeline::{
    collapse_whitespace, has_dynamic_ielts_question_instruction_evidence,
};
use crate::docx_ingest::numbering::{DocxNumberingCatalog, DocxNumberingCounters};
use crate::docx_ingest::xml::decode_general_reference;
use crate::docx_ingest::{is_rejected_package_error, open_docx, DocxPackageLimits};
use crate::environment::{
    cloud_pdf_vision_enabled, command_failure, find_sidecar, local_ocr_enabled,
    pdf_renderer_setting, resolve_python_command,
};
use crate::util::{read_json, read_json_opt, write_json};
use crate::{hash_bytes, html_escape, main_source_file, CommandResult, ImportJob, SourceFile};
use chrono::Utc;
use quick_xml::{events::Event, Reader};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone)]
struct TableCellIr {
    row: usize,
    col: usize,
    text: String,
    col_span: Option<usize>,
    vertical_merge: Option<String>,
}

#[derive(Debug, Clone)]
struct TableIr {
    cells: Vec<TableCellIr>,
    rows: usize,
    cols: usize,
}

fn starts_with_explicit_question_number(text: &str) -> bool {
    let normalized = text
        .trim_start()
        .trim_start_matches('#')
        .trim_start()
        .to_ascii_lowercase();
    let remainder = if let Some(remainder) = normalized.strip_prefix("questions") {
        remainder
    } else if let Some(remainder) = normalized.strip_prefix("question") {
        remainder
    } else {
        return false;
    };
    let remainder = remainder
        .trim_start_matches(|ch: char| ch.is_whitespace() || matches!(ch, ':' | '#' | '.' | ')'));
    remainder
        .chars()
        .next()
        .map(|ch| ch.is_ascii_digit())
        .unwrap_or(false)
}

fn role_hint_for_text(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("answers")
        || lower.starts_with("## answers")
        || lower.contains("answer key")
        || text
            .lines()
            .next()
            .is_some_and(crate::ielts_grammar::answer_key::is_answer_heading_line)
        || looks_like_answer_key_block(text)
    {
        Some("answer")
    } else if starts_with_explicit_question_number(text)
        || has_dynamic_ielts_question_instruction_evidence(text)
    {
        Some("question")
    } else if is_passage_marker_line(&lower) {
        Some("passage")
    } else {
        None
    }
}

/// A passage heading or the `You should spend ... Reading Passage N` preamble.
/// A wrapped instruction line that merely mentions the passage
/// (`information given in Reading Passage 1? In`) is not one.
fn is_passage_marker_line(lower: &str) -> bool {
    let line = lower.trim_start_matches(['#', ' ']);
    line.starts_with("reading passage")
        || line.starts_with("passage ")
        || (line.contains("reading passage")
            && (line.contains("you should spend") || line.contains("based on")))
}

fn looks_like_answer_key_block(text: &str) -> bool {
    let mut answer_lines = 0usize;
    let mut total_lines = 0usize;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        total_lines += 1;
        let mut chars = line.chars().peekable();
        let mut digit_count = 0usize;
        while chars.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            digit_count += 1;
            chars.next();
        }
        if digit_count == 0 {
            return false;
        }
        while chars
            .peek()
            .is_some_and(|ch| matches!(ch, '.' | ')' | ':' | '、') || ch.is_whitespace())
        {
            chars.next();
        }
        let answer = chars.collect::<String>();
        let answer_word_count = answer.split_whitespace().count();
        if answer.trim().is_empty() || answer_word_count > 6 || answer.contains('?') {
            return false;
        }
        // `14 Paragraph A` and `8 The ____ rose` are questions, not answers.
        let lower = answer.to_ascii_lowercase();
        if lower.starts_with("paragraph ")
            || lower.starts_with("section ")
            || lower.contains("__")
            || lower.contains("...")
            || lower.contains('…')
        {
            return false;
        }
        answer_lines += 1;
    }
    total_lines >= 2 && answer_lines == total_lines
}

fn block_type_for_text(text: &str) -> &'static str {
    let trimmed = text.trim();
    if trimmed.starts_with('#')
        || trimmed.to_uppercase().starts_with("READING PASSAGE")
        || trimmed.to_lowercase().starts_with("questions ")
    {
        "header"
    } else if trimmed.contains('|') && trimmed.matches('|').count() >= 2 {
        "table"
    } else if trimmed
        .lines()
        .any(|line| line.trim_start().starts_with("- ") || line.trim_start().starts_with("* "))
    {
        "list"
    } else {
        "paragraph"
    }
}

fn markdownish_to_html(text: &str, block_type: &str) -> String {
    let trimmed = text.trim();
    match block_type {
        "header" => format!(
            "<h3>{}</h3>",
            html_escape(trimmed.trim_start_matches('#').trim())
        ),
        "table" => {
            let rows = trimmed
                .lines()
                .filter(|line| {
                    (line.contains('|') || line.contains('\t'))
                        && !line
                            .trim()
                            .chars()
                            .all(|ch| matches!(ch, '|' | '-' | ':' | ' '))
                })
                .map(|line| {
                    let parts = if line.contains('\t') {
                        line.split('\t').collect::<Vec<_>>()
                    } else {
                        line.trim_matches('|').split('|').collect::<Vec<_>>()
                    };
                    let cells = parts
                        .iter()
                        .map(|cell| format!("<td>{}</td>", html_escape(cell.trim())))
                        .collect::<String>();
                    format!("<tr>{}</tr>", cells)
                })
                .collect::<String>();
            format!("<table>{}</table>", rows)
        }
        "list" => {
            let items = trimmed
                .lines()
                .map(|line| {
                    line.trim_start()
                        .trim_start_matches("- ")
                        .trim_start_matches("* ")
                        .trim()
                })
                .filter(|line| !line.is_empty())
                .map(|line| format!("<li>{}</li>", html_escape(line)))
                .collect::<String>();
            format!("<ul>{}</ul>", items)
        }
        _ => format!("<p>{}</p>", html_escape(trimmed)),
    }
}

// --- pub(crate) re-exports so the pdfium geometry backend can reuse the same
// block-shaping helpers without duplicating the heuristics. ---
pub(crate) fn block_type_for_text_pub(text: &str) -> &'static str {
    block_type_for_text(text)
}

pub(crate) fn role_hint_for_text_pub(text: &str) -> Option<&'static str> {
    role_hint_for_text(text)
}

pub(crate) fn markdownish_to_html_pub(text: &str, block_type: &str) -> String {
    markdownish_to_html(text, block_type)
}

pub(crate) fn stabilize_pdf_image_extraction_fields_pub(
    extraction: &mut Value,
    renderer_adapter: Option<&str>,
    renderer_provider: Option<&str>,
    renderer_version: Option<Value>,
    dpi: Option<u64>,
    failure_reason: Option<&str>,
    requires_manual_review: Option<bool>,
) {
    stabilize_pdf_image_extraction_fields(
        extraction,
        renderer_adapter,
        renderer_provider,
        renderer_version,
        dpi,
        failure_reason,
        requires_manual_review,
    )
}

fn table_ir_to_html(table: &TableIr) -> String {
    let rows = (0..table.rows)
        .map(|row| {
            let cells = (0..table.cols)
                .map(|col| {
                    let text = table
                        .cells
                        .iter()
                        .find(|cell| cell.row == row && cell.col == col)
                        .map(|cell| cell.text.as_str())
                        .unwrap_or_default();
                    format!("<td>{}</td>", html_escape(text))
                })
                .collect::<String>();
            format!("<tr>{}</tr>", cells)
        })
        .collect::<String>();
    format!("<table>{}</table>", rows)
}

fn table_ir_to_value(table: &TableIr) -> Value {
    json!({
        "rows": table.rows,
        "cols": table.cols,
        "cells": table.cells.iter().map(|cell| {
            json!({
                "row": cell.row,
                "col": cell.col,
                "text": cell.text,
                "colSpan": cell.col_span,
                "verticalMerge": cell.vertical_merge
            })
        }).collect::<Vec<_>>()
    })
}

fn paragraph_text_chunks(content: &str) -> Vec<String> {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let mut blocks = Vec::new();
    let mut current = Vec::new();

    for line in normalized.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                blocks.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(line.to_string());
        }
    }
    if !current.is_empty() {
        blocks.push(current.join("\n"));
    }
    blocks
}

fn semantic_text_chunks(content: &str) -> Vec<String> {
    let paragraphs = paragraph_text_chunks(content);
    if paragraphs.len() > 1 {
        return paragraphs;
    }

    let text = collapse_whitespace(content);
    if text.is_empty() {
        return Vec::new();
    }

    let lower = text.to_lowercase();
    let mut markers = Vec::new();
    for pattern in [
        "reading passage ",
        "questions ",
        "question ",
        "answer key",
        "answers",
    ] {
        markers.extend(lower.match_indices(pattern).map(|(index, _)| index));
    }
    markers.sort_unstable();
    markers.dedup();
    if markers.len() <= 1 {
        return vec![text];
    }

    let mut chunks = Vec::new();
    if markers[0] > 0 {
        chunks.push(text[..markers[0]].trim().to_string());
    }
    for (position, start) in markers.iter().enumerate() {
        let end = markers.get(position + 1).copied().unwrap_or(text.len());
        let chunk = text[*start..end].trim();
        if !chunk.is_empty() {
            chunks.push(chunk.to_string());
        }
    }
    chunks
}

fn document_block(
    block_id: String,
    text: &str,
    page_index: usize,
    ordinal: usize,
    confidence: f64,
) -> Value {
    let block_type = block_type_for_text(text);
    let role_hint = role_hint_for_text(text);
    let y0 = 72 + ((ordinal % 16) as i32 * 42);
    let mut block = json!({
        "blockId": block_id,
        "blockType": block_type,
        "text": text,
        "html": markdownish_to_html(text, block_type),
        "bbox": [72, y0, 520, (y0 + 36).min(794)],
        "confidence": confidence,
        "pageIndex": page_index
    });
    if let Some(role) = role_hint {
        block["roleHint"] = json!(role);
    }
    block
}

fn text_document_ir(job: &ImportJob, source: &SourceFile, content: &str, mode: &str) -> Value {
    let mut blocks = paragraph_text_chunks(content);
    if blocks.is_empty() {
        blocks.push(job.title.clone());
    }

    let document_blocks = blocks
        .iter()
        .enumerate()
        .map(|(index, text)| document_block(format!("b{:03}", index + 1), text, 1, index, 1.0))
        .collect::<Vec<_>>();

    json!({
        "schemaVersion": "DocumentIRV1",
        "jobId": job.job_id,
        "pages": [{
            "pageIndex": 1,
            "width": 595,
            "height": 842,
            "blocks": document_blocks
        }],
        "assets": [],
        "parser": {
            "provider": "local-text-parser",
            "version": "0.2.0",
            "mode": mode,
            "warnings": [],
            "sourceFileId": source.file_id,
            "sourceStoredName": source.stored_name
        }
    })
}

fn parse_text_with_rust_parser(
    job: &ImportJob,
    source: &SourceFile,
    upload_path: &Path,
    output_path: &Path,
    mode: &str,
) -> CommandResult<Value> {
    let content = fs::read_to_string(upload_path)
        .map_err(|error| format!("rust_text_read_failed:{}:{}", upload_path.display(), error))?;
    let mut ir = text_document_ir(job, source, &content, mode);
    let provider = if source.file_type == "md" {
        "rust-parser:text:markdown"
    } else {
        "rust-parser:text:plain"
    };
    if let Some(parser) = ir.get_mut("parser").and_then(Value::as_object_mut) {
        parser.insert("provider".to_string(), json!(provider));
        parser.insert("version".to_string(), json!("0.3.0"));
    }
    write_json(output_path, &ir)?;
    Ok(ir)
}

pub(crate) fn manual_transcription_document_ir(
    job: &ImportJob,
    content: &str,
    note: Option<&str>,
) -> Value {
    let source = main_source_file(job)
        .cloned()
        .unwrap_or_else(|| SourceFile {
            file_id: "manual-source".to_string(),
            original_name: "manual-transcription.txt".to_string(),
            stored_name: "manual-transcription.txt".to_string(),
            file_type: "txt".to_string(),
            sha256: hash_bytes(content.as_bytes()),
            size_bytes: content.len() as u64,
            role: "MainQuestion".to_string(),
            imported_at: Utc::now(),
        });
    let mut ir = text_document_ir(job, &source, content, "manual");
    if let Some(parser) = ir.get_mut("parser").and_then(Value::as_object_mut) {
        parser.insert("provider".to_string(), json!("manual-transcription"));
        parser.insert("version".to_string(), json!("0.3.0"));
        parser.insert("mode".to_string(), json!("manual"));
        parser.insert(
            "warnings".to_string(),
            json!(["manual transcription supplied by operator; verify against source PDF before publish"]),
        );
        if let Some(note) = note.filter(|value| !value.trim().is_empty()) {
            parser.insert("note".to_string(), json!(note));
        }
    }
    ir
}

pub(crate) fn vision_transcription_document_ir(
    job: &ImportJob,
    content: &str,
    confidence: f64,
    warnings: Vec<String>,
    evidence: Value,
    note: Option<&str>,
) -> Value {
    let source = main_source_file(job)
        .cloned()
        .unwrap_or_else(|| SourceFile {
            file_id: "vision-source".to_string(),
            original_name: "vision-transcription.txt".to_string(),
            stored_name: "vision-transcription.txt".to_string(),
            file_type: "txt".to_string(),
            sha256: hash_bytes(content.as_bytes()),
            size_bytes: content.len() as u64,
            role: "MainQuestion".to_string(),
            imported_at: Utc::now(),
        });
    let mut ir = text_document_ir(job, &source, content, "ocr");
    let normalized_confidence = confidence.clamp(0.0, 1.0);
    for block in ir
        .get_mut("pages")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .flat_map(|page| {
            page.get_mut("blocks")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
        })
    {
        if let Some(obj) = block.as_object_mut() {
            obj.insert("confidence".to_string(), json!(normalized_confidence));
        }
    }
    if let Some(parser) = ir.get_mut("parser").and_then(Value::as_object_mut) {
        parser.insert("provider".to_string(), json!("vision-llm-transcription"));
        parser.insert("version".to_string(), json!("0.1.0"));
        parser.insert("mode".to_string(), json!("ocr"));
        let mut parser_warnings =
            vec!["vision LLM transcription; verify against source PDF before publish".to_string()];
        parser_warnings.extend(
            warnings
                .into_iter()
                .filter(|warning| !warning.trim().is_empty()),
        );
        parser.insert("warnings".to_string(), json!(parser_warnings));
        parser.insert("evidence".to_string(), evidence);
        if let Some(note) = note.filter(|value| !value.trim().is_empty()) {
            parser.insert("note".to_string(), json!(note));
        }
    }
    ir
}

fn append_parser_warning(ir: &mut Value, warning: String) {
    if let Some(parser) = ir.get_mut("parser").and_then(Value::as_object_mut) {
        let warnings = parser.entry("warnings").or_insert_with(|| json!([]));
        if let Some(items) = warnings.as_array_mut() {
            items.push(json!(warning));
        }
    }
}

fn parse_pdf_with_rust_text_extractor(
    job: &ImportJob,
    source: &SourceFile,
    upload_path: &Path,
    output_path: &Path,
    mode: &str,
) -> CommandResult<Value> {
    // The pdfium geometry pipeline is authoritative. The text-layer parser is
    // retained solely as a degraded compatibility path when geometry cannot
    // be produced; callers can distinguish that path from parser provenance.
    match crate::pdf_geometry::parse_pdf_with_pdfium(job, source, upload_path, output_path, mode) {
        Ok(ir) => return Ok(ir),
        Err(geometry_failure) => {
            let mut fallback =
                parse_pdf_with_text_layer(job, source, upload_path, output_path, mode)?;
            if let Some(parser) = fallback.get_mut("parser").and_then(Value::as_object_mut) {
                let warnings = parser
                    .entry("warnings".to_string())
                    .or_insert_with(|| json!([]));
                if let Some(items) = warnings.as_array_mut() {
                    items.push(json!(format!(
                        "GEOMETRY_PIPELINE_UNAVAILABLE: 版面解析不可用，本次只提取了纯文本，题号、选项、分栏和表格结构可能错乱，请人工核对。legacy text-layer fallback used; structure requires review: {}",
                        geometry_failure
                    )));
                }
            }
            write_json(output_path, &fallback)?;
            return Ok(fallback);
        }
    }
}

/// Text-layer-only PDF parser (no real coordinates). Retained as the fallback
/// for environments where the native pdfium library is not available. Blocks
/// carry a fabricated `bbox: [72, y0, 520, y0+36]` envelope; column detection
/// (`dynamic_block_column`) therefore degrades to column 0 on this path.
fn parse_pdf_with_text_layer(
    job: &ImportJob,
    source: &SourceFile,
    upload_path: &Path,
    output_path: &Path,
    mode: &str,
) -> CommandResult<Value> {
    let extracted_pages = crate::pdf_geometry::extract_text_by_pages_guarded(upload_path)
        .map_err(|error| format!("rust_pdf_extract_failed:{}", error))?;
    let mut warnings = Vec::<String>::new();
    let mut block_counter = 1usize;
    let pages = if extracted_pages.is_empty() {
        warnings.push("PDF has no readable pages; OCR/manual review required".to_string());
        vec![json!({
            "pageIndex": 1,
            "width": 595,
            "height": 842,
            "blocks": [document_block(
                "b001".to_string(),
                "[No extractable text on page 1]",
                1,
                0,
                0.2,
            )]
        })]
    } else {
        extracted_pages
            .iter()
            .enumerate()
            .map(|(page_index, page_text)| {
                let page_number = page_index + 1;
                let mut chunks = semantic_text_chunks(&crate::pdf_geometry::expand_ligatures(page_text));
                if chunks.is_empty() {
                    warnings.push(format!(
                        "page {} has no extractable text; OCR/manual review required",
                        page_number
                    ));
                    chunks.push(format!("[No extractable text on page {}]", page_number));
                }
                let blocks = chunks
                    .iter()
                    .enumerate()
                    .map(|(ordinal, chunk)| {
                        let is_placeholder = chunk.starts_with("[No extractable text");
                        let block = document_block(
                            format!("b{:03}", block_counter),
                            chunk,
                            page_number,
                            ordinal,
                            if is_placeholder { 0.2 } else { 0.98 },
                        );
                        block_counter += 1;
                        block
                    })
                    .collect::<Vec<_>>();
                json!({
                    "pageIndex": page_number,
                    "width": 595,
                    "height": 842,
                    "blocks": blocks
                })
            })
            .collect::<Vec<_>>()
    };

    let ir = json!({
        "schemaVersion": "DocumentIRV1",
        "jobId": job.job_id,
        "pages": pages,
        "assets": [],
        "parser": {
            "provider": "rust-parser:pdf:pdf-extract",
            "version": "0.1.0",
            "mode": mode,
            "recognitionPipeline": "legacy_text_layer_fallback",
            "geometryAuthoritative": false,
            "degradedFallback": true,
            "warnings": warnings,
            "sourceFileId": source.file_id,
            "sourceStoredName": source.stored_name
        }
    });
    write_json(output_path, &ir)?;
    Ok(ir)
}

#[derive(Debug, Clone)]
struct DocxRawBlock {
    kind: &'static str,
    text: String,
    table: Option<TableIr>,
    layout_hints: Option<Value>,
}

fn is_word_tag(name: &[u8], tag: &[u8]) -> bool {
    name == tag || name.ends_with(&[b":", tag].concat())
}

#[derive(Debug, Clone, Default)]
struct DocxTableCell {
    text: String,
    col_span: Option<usize>,
    vertical_merge: Option<String>,
}

fn push_docx_table_block(blocks: &mut Vec<DocxRawBlock>, rows: &[Vec<DocxTableCell>]) {
    if !rows
        .iter()
        .flat_map(|row| row.iter())
        .any(|cell| !cell.text.trim().is_empty())
    {
        return;
    }
    let cols = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| cell.col_span.unwrap_or(1).max(1))
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0);
    let mut cells = Vec::new();
    let mut text_rows = Vec::new();
    for (row_index, row) in rows.iter().enumerate() {
        let mut text_cells = Vec::new();
        let mut col_index = 0usize;
        for cell in row {
            let text = cell.text.clone();
            cells.push(TableCellIr {
                row: row_index,
                col: col_index,
                text: text.clone(),
                col_span: cell.col_span,
                vertical_merge: cell.vertical_merge.clone(),
            });
            text_cells.push(text);
            col_index += cell.col_span.unwrap_or(1).max(1);
        }
        while col_index < cols {
            cells.push(TableCellIr {
                row: row_index,
                col: col_index,
                text: String::new(),
                col_span: None,
                vertical_merge: None,
            });
            text_cells.push(String::new());
            col_index += 1;
        }
        text_rows.push(text_cells.join("\t"));
    }
    blocks.push(DocxRawBlock {
        kind: "table",
        text: text_rows.join("\n"),
        table: Some(TableIr {
            cells,
            rows: rows.len(),
            cols,
        }),
        layout_hints: Some(json!({
            "source": "docx-ooxml-table",
            "rows": rows.len(),
            "cols": cols
        })),
    });
}

#[derive(Debug, Clone, Default)]
struct DocxParagraphMeta {
    style_id: Option<String>,
    style_name: Option<String>,
    based_on_style_id: Option<String>,
    resolved_style_id: Option<String>,
    numbering_level: Option<u32>,
    numbering_id: Option<String>,
    numbering_format: Option<String>,
    numbering_text: Option<String>,
    rendered_numbering_label: Option<String>,
    abstract_numbering_id: Option<String>,
    style_heading_level: Option<u32>,
    section_columns: Option<DocxSectionColumns>,
    // Run-level formatting captured from w:rPr. These are None when the run
    // properties were absent; Some(false) when explicitly turned off (e.g.
    // <w:b w:val="0"/>). Used to recognise passage titles / sub-headings in
    // documents that have no Heading styles (a common export pattern).
    is_bold: Option<bool>,
    is_italic: Option<bool>,
    max_font_size_half_pts: Option<u32>,
    min_font_size_half_pts: Option<u32>,
    justification: Option<String>,
    has_page_break_before: Option<bool>,
    /// Set by the parser after the paragraph text is known, so heading-level
    /// inference can apply length/punctuation heuristics.
    run_heading_level: Option<u32>,
}

impl DocxParagraphMeta {
    fn is_list(&self) -> bool {
        self.numbering_id.is_some() || self.numbering_level.is_some()
    }

    fn heading_level(&self) -> Option<u32> {
        if let Some(level) = self.style_heading_level {
            return Some(level);
        }
        // Derive a level from the paragraph style id (e.g. "Heading1" /
        // "标题2") when present. If there is no style id at all, fall through
        // to the run-format-derived level rather than returning early.
        let from_style = self.style_id.as_deref().and_then(|raw_style| {
            let style = raw_style.to_ascii_lowercase();
            style
                .strip_prefix("heading")
                .or_else(|| style.strip_prefix("标题"))
                .and_then(|suffix| suffix.chars().find(|ch| ch.is_ascii_digit()))
                .and_then(|ch| ch.to_digit(10))
        });
        from_style.or(self.run_heading_level)
    }

    fn block_kind(&self) -> &'static str {
        if self.heading_level().is_some() {
            "header"
        } else if self.is_list() {
            "list"
        } else {
            "paragraph"
        }
    }

    /// Infer a synthetic heading level from run formatting when there is no
    /// Heading style and no list numbering. Only fires for short, bold,
    /// period-less paragraphs — the signature of a passage sub-heading or
    /// title in Normal-styled IELTS DOCX exports.
    fn infer_run_heading_level(&self, text: &str) -> Option<u32> {
        if self.style_heading_level.is_some() || self.is_list() {
            return None;
        }
        let bold = self.is_bold.unwrap_or(false);
        let trimmed = text.trim();
        let count = trimmed.chars().count();
        let ends_period = matches!(trimmed.chars().last(), Some('.') | Some('。'));
        let centered = self
            .justification
            .as_deref()
            .map(|value| value.eq_ignore_ascii_case("center"))
            .unwrap_or(false);
        if !bold || trimmed.is_empty() || count > 30 || ends_period {
            return None;
        }
        // A bold, short, period-less paragraph with no Heading style is a
        // passage sub-heading (level 3) or, when centered, the passage title
        // (level 2). This rescues IELTS DOCX exports that mark structure only
        // via run formatting rather than Heading styles.
        if centered {
            Some(2)
        } else {
            Some(3)
        }
    }

    fn layout_hints(&self) -> Option<Value> {
        let has_run_format = self.is_bold.is_some()
            || self.is_italic.is_some()
            || self.max_font_size_half_pts.is_some()
            || self.justification.is_some()
            || self.has_page_break_before.unwrap_or(false);
        if self.style_id.is_none()
            && self.numbering_id.is_none()
            && self.numbering_level.is_none()
            && self.section_columns.is_none()
            && !has_run_format
        {
            return None;
        }
        let run_format = if has_run_format {
            json!({
                "bold": self.is_bold.unwrap_or(false),
                "italic": self.is_italic.unwrap_or(false),
                "fontSize": self.max_font_size_half_pts,
                "centered": self.justification.as_deref().map(|value| value.eq_ignore_ascii_case("center")).unwrap_or(false),
                "pageBreakBefore": self.has_page_break_before.unwrap_or(false)
            })
        } else {
            Value::Null
        };
        Some(json!({
            "source": "docx-ooxml-paragraph",
            "styleId": self.style_id,
            "styleName": self.style_name,
            "basedOnStyleId": self.based_on_style_id,
            "resolvedStyleId": self.resolved_style_id,
            "headingLevel": self.heading_level(),
            "numbering": if self.is_list() {
                json!({
                    "level": self.numbering_level,
                    "id": self.numbering_id,
                    "abstractId": self.abstract_numbering_id,
                    "format": self.numbering_format,
                    "text": self.numbering_text,
                    "renderedLabel": self.rendered_numbering_label
                })
            } else {
                Value::Null
            },
            "section": self.section_columns.as_ref().map(|columns| json!({
                "columns": {
                    "count": columns.count,
                    "spaceTwips": columns.space_twips,
                    "equalWidth": columns.equal_width
                }
            })).unwrap_or(Value::Null),
            "runFormat": run_format
        }))
    }
}

fn attr_value(event: &quick_xml::events::BytesStart<'_>, attr_name: &[u8]) -> Option<String> {
    event
        .attributes()
        .flatten()
        .find(|attr| is_word_tag(attr.key.as_ref(), attr_name))
        .and_then(|attr| {
            std::str::from_utf8(attr.value.as_ref())
                .ok()
                .map(ToString::to_string)
        })
}

#[derive(Debug, Clone, Default)]
struct DocxStyleDef {
    style_id: String,
    name: Option<String>,
    based_on: Option<String>,
    outline_level: Option<u32>,
    numbering_level: Option<u32>,
    numbering_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct DocxSectionColumns {
    count: Option<u32>,
    space_twips: Option<u32>,
    equal_width: Option<bool>,
}

fn heading_level_from_style_text(value: &str) -> Option<u32> {
    let lower = value.to_ascii_lowercase();
    lower
        .strip_prefix("heading")
        .or_else(|| lower.strip_prefix("标题"))
        .and_then(|suffix| suffix.chars().find(|ch| ch.is_ascii_digit()))
        .and_then(|ch| ch.to_digit(10))
}

fn parse_docx_styles_xml(styles_xml: &[u8]) -> CommandResult<HashMap<String, DocxStyleDef>> {
    let mut reader = Reader::from_reader(styles_xml);
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    let mut styles = HashMap::<String, DocxStyleDef>::new();
    let mut current = None::<DocxStyleDef>;

    loop {
        match reader
            .read_event_into(&mut buffer)
            .map_err(|error| format!("docx_styles_xml_read_failed:{}", error))?
        {
            Event::Start(event) => {
                let name = event.name().as_ref().to_vec();
                if is_word_tag(&name, b"style") {
                    let style_id = attr_value(&event, b"styleId").unwrap_or_default();
                    if !style_id.trim().is_empty() {
                        current = Some(DocxStyleDef {
                            style_id,
                            ..DocxStyleDef::default()
                        });
                    }
                } else if let Some(style) = current.as_mut() {
                    if is_word_tag(&name, b"name") {
                        style.name = attr_value(&event, b"val");
                    } else if is_word_tag(&name, b"basedOn") {
                        style.based_on = attr_value(&event, b"val");
                    } else if is_word_tag(&name, b"outlineLvl") {
                        style.outline_level =
                            attr_value(&event, b"val").and_then(|value| value.parse().ok());
                    } else if is_word_tag(&name, b"ilvl") {
                        style.numbering_level =
                            attr_value(&event, b"val").and_then(|value| value.parse().ok());
                    } else if is_word_tag(&name, b"numId") {
                        style.numbering_id = attr_value(&event, b"val");
                    }
                }
            }
            Event::Empty(event) => {
                let name = event.name().as_ref().to_vec();
                if is_word_tag(&name, b"style") {
                    let style_id = attr_value(&event, b"styleId").unwrap_or_default();
                    if !style_id.trim().is_empty() {
                        styles.insert(
                            style_id.clone(),
                            DocxStyleDef {
                                style_id,
                                ..DocxStyleDef::default()
                            },
                        );
                    }
                } else if let Some(style) = current.as_mut() {
                    if is_word_tag(&name, b"name") {
                        style.name = attr_value(&event, b"val");
                    } else if is_word_tag(&name, b"basedOn") {
                        style.based_on = attr_value(&event, b"val");
                    } else if is_word_tag(&name, b"outlineLvl") {
                        style.outline_level =
                            attr_value(&event, b"val").and_then(|value| value.parse().ok());
                    } else if is_word_tag(&name, b"ilvl") {
                        style.numbering_level =
                            attr_value(&event, b"val").and_then(|value| value.parse().ok());
                    } else if is_word_tag(&name, b"numId") {
                        style.numbering_id = attr_value(&event, b"val");
                    }
                }
            }
            Event::End(event) => {
                let name = event.name().as_ref().to_vec();
                if is_word_tag(&name, b"style") {
                    if let Some(style) = current.take() {
                        styles.insert(style.style_id.clone(), style);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    Ok(styles)
}

fn resolve_docx_style(
    style_id: Option<&str>,
    styles: &HashMap<String, DocxStyleDef>,
) -> (Option<String>, Option<String>, Option<u32>) {
    let Some(style_id) = style_id else {
        return (None, None, None);
    };
    let mut current_id = style_id.to_string();
    let mut based_on = None::<String>;
    let mut name = None::<String>;
    let mut heading_level = heading_level_from_style_text(style_id);
    let mut seen = Vec::<String>::new();
    for _ in 0..12 {
        if seen.contains(&current_id) {
            break;
        }
        seen.push(current_id.clone());
        let Some(style) = styles.get(&current_id) else {
            break;
        };
        if name.is_none() {
            name = style.name.clone();
        }
        if heading_level.is_none() {
            heading_level = style
                .outline_level
                .map(|level| level + 1)
                .or_else(|| {
                    style
                        .name
                        .as_deref()
                        .and_then(heading_level_from_style_text)
                })
                .or_else(|| heading_level_from_style_text(&style.style_id));
        }
        if let Some(parent) = &style.based_on {
            if based_on.is_none() {
                based_on = Some(parent.clone());
            }
            current_id = parent.clone();
        } else {
            break;
        }
    }
    (name, based_on, heading_level)
}

fn resolve_docx_style_numbering(
    style_id: Option<&str>,
    styles: &HashMap<String, DocxStyleDef>,
) -> (Option<String>, Option<u32>) {
    let Some(style_id) = style_id else {
        return (None, None);
    };
    let mut current_id = style_id.to_string();
    let mut seen = Vec::<String>::new();
    for _ in 0..12 {
        if seen.contains(&current_id) {
            break;
        }
        seen.push(current_id.clone());
        let Some(style) = styles.get(&current_id) else {
            break;
        };
        if style.numbering_id.is_some() || style.numbering_level.is_some() {
            return (style.numbering_id.clone(), style.numbering_level);
        }
        let Some(parent) = style.based_on.as_ref() else {
            break;
        };
        current_id = parent.clone();
    }
    (None, None)
}

fn text_starts_with_docx_label(text: &str, label: &str) -> bool {
    let normalized_label = label.trim().trim_end_matches(['.', ')', ':', '、']);
    let normalized_text = text.trim_start();
    normalized_text.starts_with(label)
        || (!normalized_label.is_empty()
            && normalized_text
                .strip_prefix(normalized_label)
                .and_then(|rest| rest.chars().next())
                .map(|next| next.is_whitespace() || matches!(next, '.' | ')' | ':' | '、'))
                .unwrap_or(false))
}

/// The paragraph currently being read. A text box nests whole paragraphs inside
/// one, so the outer state is set aside (not overwritten) while the box is read.
#[derive(Default)]
struct DocxParagraphState {
    text: String,
    /// Content of consecutive underlined runs, classified once the sequence ends.
    underlined: String,
    meta: DocxParagraphMeta,
    text_box_blocks: Vec<DocxRawBlock>,
}

impl DocxParagraphState {
    fn push(&mut self, text: &str, underlined: bool) {
        if underlined {
            self.underlined.push_str(text);
        } else {
            self.flush_underlined(text.chars().next());
            self.text.push_str(text);
        }
    }

    /// Teacher-made papers draw completion blanks as underlined spaces or tabs,
    /// which whitespace collapsing would otherwise erase. A lone underlined
    /// space is treated as stray formatting; underlined words are kept as text.
    fn flush_underlined(&mut self, next: Option<char>) {
        if self.underlined.is_empty() {
            return;
        }
        let segment = std::mem::take(&mut self.underlined);
        let content = segment.trim();
        let wide = segment.contains('\t') || segment.chars().count() >= 2;
        let padding = segment.chars().count() - content.chars().count();
        let blank = if content.is_empty() && wide {
            "____".to_string()
        } else if !content.is_empty()
            && content.len() <= 2
            && content.chars().all(|ch| ch.is_ascii_digit())
            && (padding >= 4 || segment.contains('\t'))
        {
            format!("{content} ____")
        } else {
            self.text.push_str(&segment);
            return;
        };
        if self.text.chars().last().is_some_and(char::is_alphanumeric) {
            self.text.push(' ');
        }
        self.text.push_str(&blank);
        if next.is_some_and(char::is_alphanumeric) {
            self.text.push(' ');
        }
    }
}

#[derive(Default)]
struct DocxTableState {
    rows: Vec<Vec<DocxTableCell>>,
    row_cells: Vec<DocxTableCell>,
    cell: DocxTableCell,
    cell_text: String,
    in_cell: bool,
}

fn append_docx_cell_text(cell_text: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    if !cell_text.is_empty() {
        cell_text.push('\n');
    }
    cell_text.push_str(text);
}

/// Hand finished blocks to the enclosing table cell, or to the document body.
fn emit_docx_blocks(
    finished: Vec<DocxRawBlock>,
    tables: &mut [DocxTableState],
    blocks: &mut Vec<DocxRawBlock>,
) {
    match tables.last_mut() {
        Some(table) if table.in_cell => {
            for block in finished {
                append_docx_cell_text(&mut table.cell_text, &block.text);
            }
        }
        _ => blocks.extend(finished),
    }
}

/// Whether the text after a manual line break (Shift+Enter) opens a new numbered
/// question or lettered option rather than continuing the previous line.
fn docx_line_starts_new_item(previous: &str, line: &str) -> bool {
    let line = line.trim_start();
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    if (1..=2).contains(&digits) {
        let mut rest = line[digits..].chars();
        return match rest.next() {
            Some('.' | ')') => !rest.next().is_some_and(|ch| ch.is_ascii_digit()),
            Some(ch) if ch.is_whitespace() => {
                let previous = previous.trim();
                previous.ends_with(['.', '?', '!', ':', '_'])
                    || previous.starts_with(|ch: char| ch.is_ascii_digit())
            }
            _ => false,
        };
    }
    let mut chars = line.chars();
    matches!(chars.next(), Some('A'..='J'))
        && matches!(chars.next(), Some('.' | ')'))
        && chars.next().map_or(true, char::is_whitespace)
}

fn split_docx_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::<String>::new();
    for raw in text.split('\n') {
        let line = collapse_whitespace(raw);
        if line.is_empty() {
            continue;
        }
        match lines.last_mut() {
            Some(previous) if !docx_line_starts_new_item(previous, &line) => {
                previous.push(' ');
                previous.push_str(&line);
            }
            _ => lines.push(line),
        }
    }
    lines
}

fn finish_docx_paragraph(
    mut state: DocxParagraphState,
    styles: &HashMap<String, DocxStyleDef>,
    numbering: &DocxNumberingCatalog,
    counters: &mut DocxNumberingCounters,
    page_break_before: bool,
) -> Vec<DocxRawBlock> {
    state.flush_underlined(None);
    let mut lines = split_docx_lines(&state.text);
    let mut meta = state.meta;
    let (style_name, based_on_style_id, style_heading_level) =
        resolve_docx_style(meta.style_id.as_deref(), styles);
    meta.style_name = style_name;
    meta.based_on_style_id = based_on_style_id;
    meta.resolved_style_id = meta.style_id.clone();
    meta.style_heading_level = style_heading_level;
    if meta.numbering_id.is_none() {
        let (style_numbering_id, style_numbering_level) =
            resolve_docx_style_numbering(meta.style_id.as_deref(), styles);
        meta.numbering_id = style_numbering_id;
        meta.numbering_level = style_numbering_level;
    }
    if let Some(resolved) =
        numbering.resolve(meta.numbering_id.as_deref(), meta.numbering_level)
    {
        let is_bullet = resolved.format.as_deref() == Some("bullet");
        let mut label = collapse_whitespace(&counters.next_label(numbering, &resolved));
        // Bullet glyphs from symbol fonts live in the private use area.
        if is_bullet && label.chars().any(|ch| ('\u{e000}'..='\u{f8ff}').contains(&ch)) {
            label = "•".to_string();
        }
        meta.abstract_numbering_id = resolved.abstract_id;
        meta.numbering_format = resolved.format;
        meta.numbering_text = resolved.text;
        if !label.is_empty() {
            match lines.first_mut() {
                Some(first) if !text_starts_with_docx_label(first, &label) => {
                    *first = format!("{label} {first}");
                }
                Some(_) => {}
                // Word prints the number of an empty list item; dropping it
                // would hide a question and leave a gap in the sequence.
                None if !is_bullet => lines.push(label.clone()),
                None => {}
            }
            meta.rendered_numbering_label = Some(label);
        }
    }
    let mut finished = Vec::new();
    for (index, line) in lines.into_iter().enumerate() {
        let mut line_meta = meta.clone();
        // Infer a synthetic heading level from run formatting
        // (bold/centered/short) when no Heading style applies.
        line_meta.run_heading_level = line_meta.infer_run_heading_level(&line);
        line_meta.has_page_break_before = Some(page_break_before && index == 0);
        finished.push(DocxRawBlock {
            kind: line_meta.block_kind(),
            text: line,
            table: None,
            layout_hints: line_meta.layout_hints(),
        });
    }
    finished.extend(state.text_box_blocks);
    finished
}

/// Resolve `w:sym`. Symbol fonts use font-specific code points, so only known
/// glyphs are translated; anything else stays visible as U+FFFD with a warning.
fn docx_symbol(font: &str, code: &str, warnings: &mut Vec<String>) -> String {
    let value = u32::from_str_radix(code, 16).unwrap_or(0);
    let font_lower = font.to_ascii_lowercase();
    let symbol_font = ["symbol", "wingdings", "webdings"]
        .iter()
        .any(|name| font_lower.starts_with(name));
    let mapped = if font_lower == "symbol" {
        match value & 0xff {
            0x2d => Some('−'),
            0xa3 => Some('≤'),
            0xae => Some('→'),
            0xb0 => Some('°'),
            0xb1 => Some('±'),
            0xb3 => Some('≥'),
            0xb4 => Some('×'),
            0xb7 => Some('•'),
            0xb8 => Some('÷'),
            _ => None,
        }
    } else if font_lower == "wingdings" {
        match value & 0xff {
            0x6f | 0xa8 => Some('□'),
            0xfc => Some('✓'),
            0xfe => Some('☑'),
            _ => None,
        }
    } else if !symbol_font && !(0xe000..=0xf8ff).contains(&value) {
        char::from_u32(value).filter(|ch| !ch.is_control())
    } else {
        None
    };
    match mapped {
        Some(ch) => ch.to_string(),
        None => {
            warnings.push(format!(
                "DOCX symbol {code} in font '{font}' could not be translated and is shown as \u{fffd}; check the source."
            ));
            "\u{fffd}".to_string()
        }
    }
}

fn parse_docx_document_xml(
    document_xml: &[u8],
    styles: &HashMap<String, DocxStyleDef>,
    numbering: &DocxNumberingCatalog,
    warnings: &mut Vec<String>,
) -> CommandResult<Vec<DocxRawBlock>> {
    let mut reader = Reader::from_reader(document_xml);
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut blocks = Vec::<DocxRawBlock>::new();
    let mut tables = Vec::<DocxTableState>::new();
    let mut paragraph = None::<DocxParagraphState>;
    // Body state set aside while reading the content of a text box.
    let mut outer_stories = Vec::<(
        Vec<DocxTableState>,
        Option<DocxParagraphState>,
        Vec<DocxRawBlock>,
    )>::new();
    let mut active_section_columns = None::<DocxSectionColumns>;
    let mut in_paragraph_properties = false;
    let mut in_numbering_properties = false;
    let mut in_section_properties = false;
    // Run-level formatting tracking. w:rPr lives inside w:r and is distinct
    // from w:pPr (paragraph properties). We accumulate bold/italic/font-size
    // across runs so a paragraph is considered bold if ANY run is bold.
    let mut in_run = false;
    let mut in_run_properties = false;
    let mut run_is_bold = false;
    let mut run_is_italic = false;
    let mut run_is_underlined = false;
    let mut run_font_size: Option<u32> = None;
    let mut pending_page_break = false;
    let mut in_text_node = false;
    let mut numbering_counters = DocxNumberingCounters::default();
    // Depth inside a subtree whose content is not part of the visible document.
    let mut skip_depth = 0_usize;
    // One entry per open mc:AlternateContent: has a branch already produced
    // content, and how much content existed when the current branch began.
    let mut alternates = Vec::<(bool, usize)>::new();
    let mut content_count = 0_usize;

    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| format!("docx_xml_read_failed:{}", error))?;
        if skip_depth > 0 {
            match event {
                Event::Start(_) => skip_depth += 1,
                Event::End(_) => skip_depth -= 1,
                Event::Eof => break,
                _ => {}
            }
            buffer.clear();
            continue;
        }
        let is_empty_element = matches!(event, Event::Empty(_));
        let mut text = None::<String>;
        match event {
            Event::Start(event) | Event::Empty(event) => {
                let name = event.name().as_ref().to_vec();
                let tag = |tag: &[u8]| is_word_tag(&name, tag);
                let opens = !is_empty_element;
                let toggle = || {
                    attr_value(&event, b"val")
                        .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
                        .unwrap_or(true)
                };
                // Tracked deletions, moved-away text and recorded previous
                // formatting must not be read as current content.
                if opens
                    && [
                        &b"del"[..],
                        b"moveFrom",
                        b"pPrChange",
                        b"rPrChange",
                        b"sectPrChange",
                        b"tblPrChange",
                        b"trPrChange",
                        b"tcPrChange",
                    ]
                    .iter()
                    .any(|item| tag(item))
                {
                    skip_depth = 1;
                } else if tag(b"AlternateContent") && opens {
                    alternates.push((false, content_count));
                } else if (tag(b"Choice") || tag(b"Fallback")) && opens {
                    if let Some(alternate) = alternates.last_mut() {
                        if alternate.0 {
                            skip_depth = 1;
                        } else {
                            alternate.1 = content_count;
                        }
                    }
                } else if tag(b"txbxContent") && opens {
                    outer_stories.push((
                        std::mem::take(&mut tables),
                        paragraph.take(),
                        std::mem::take(&mut blocks),
                    ));
                    in_run = false;
                } else if tag(b"tbl") && opens {
                    tables.push(DocxTableState::default());
                } else if tag(b"tr") && opens {
                    if let Some(table) = tables.last_mut() {
                        table.row_cells.clear();
                    }
                } else if tag(b"tc") && opens {
                    if let Some(table) = tables.last_mut() {
                        table.in_cell = true;
                        table.cell_text.clear();
                        table.cell = DocxTableCell::default();
                    }
                } else if tag(b"gridSpan") {
                    if let Some(table) = tables.last_mut().filter(|table| table.in_cell) {
                        table.cell.col_span =
                            attr_value(&event, b"val").and_then(|value| value.parse().ok());
                    }
                } else if tag(b"vMerge") {
                    if let Some(table) = tables.last_mut().filter(|table| table.in_cell) {
                        table.cell.vertical_merge = Some(
                            attr_value(&event, b"val").unwrap_or_else(|| "continue".to_string()),
                        );
                    }
                } else if tag(b"p") && opens {
                    let mut state = DocxParagraphState::default();
                    state.meta.section_columns = active_section_columns.clone();
                    paragraph = Some(state);
                } else if tag(b"pPr") && opens {
                    in_paragraph_properties = true;
                } else if tag(b"numPr") && opens && in_paragraph_properties {
                    in_numbering_properties = true;
                } else if tag(b"sectPr") && opens {
                    in_section_properties = true;
                    // A sectPr inside a paragraph's pPr marks a page/section
                    // break that precedes this paragraph's content visually.
                    if in_paragraph_properties {
                        pending_page_break = true;
                    }
                } else if tag(b"r") && opens {
                    in_run = true;
                    run_is_bold = false;
                    run_is_italic = false;
                    run_is_underlined = false;
                    run_font_size = None;
                } else if tag(b"rPr") && opens && in_run {
                    in_run_properties = true;
                } else if tag(b"t") && opens {
                    in_text_node = true;
                } else if (tag(b"b") || tag(b"bCs")) && in_run_properties {
                    run_is_bold = toggle();
                } else if (tag(b"i") || tag(b"iCs")) && in_run_properties {
                    run_is_italic = toggle();
                } else if tag(b"u") && in_run_properties {
                    run_is_underlined =
                        !matches!(attr_value(&event, b"val").as_deref(), Some("none"));
                } else if tag(b"sz") && in_run_properties {
                    run_font_size = attr_value(&event, b"val").and_then(|value| value.parse().ok());
                } else if tag(b"jc") && in_paragraph_properties {
                    if let Some(state) = paragraph.as_mut() {
                        state.meta.justification = attr_value(&event, b"val");
                    }
                } else if tag(b"pStyle") && in_paragraph_properties {
                    if let Some(state) = paragraph.as_mut() {
                        state.meta.style_id = attr_value(&event, b"val");
                    }
                } else if tag(b"ilvl") && in_numbering_properties {
                    if let Some(state) = paragraph.as_mut() {
                        state.meta.numbering_level =
                            attr_value(&event, b"val").and_then(|value| value.parse::<u32>().ok());
                    }
                } else if tag(b"numId") && in_numbering_properties {
                    if let Some(state) = paragraph.as_mut() {
                        state.meta.numbering_id = attr_value(&event, b"val");
                    }
                } else if tag(b"cols") && in_section_properties {
                    let columns = DocxSectionColumns {
                        count: attr_value(&event, b"num").and_then(|value| value.parse().ok()),
                        space_twips: attr_value(&event, b"space")
                            .and_then(|value| value.parse().ok()),
                        equal_width: attr_value(&event, b"equalWidth")
                            .map(|value| value != "0" && !value.eq_ignore_ascii_case("false")),
                    };
                    if let Some(state) = paragraph.as_mut() {
                        state.meta.section_columns = Some(columns.clone());
                    }
                    active_section_columns = Some(columns);
                } else if let (true, Some(state)) = (in_run, paragraph.as_mut()) {
                    let content = if tag(b"tab") || tag(b"ptab") {
                        Some("\t".to_string())
                    } else if tag(b"br") || tag(b"cr") {
                        Some("\n".to_string())
                    } else if tag(b"noBreakHyphen") {
                        Some("-".to_string())
                    } else if tag(b"sym") {
                        Some(docx_symbol(
                            &attr_value(&event, b"font").unwrap_or_default(),
                            &attr_value(&event, b"char").unwrap_or_default(),
                            warnings,
                        ))
                    } else {
                        // w:softHyphen is invisible unless a line wraps there.
                        None
                    };
                    if let Some(content) = content {
                        content_count += 1;
                        // A line break is layout, not part of a drawn blank.
                        state.push(&content, run_is_underlined && content != "\n");
                    }
                }
            }
            Event::Text(event) if in_text_node => {
                text = Some(
                    event
                        .decode()
                        .map_err(|error| format!("docx_text_decode_failed:{}", error))?
                        .into_owned(),
                );
            }
            Event::CData(event) if in_text_node => {
                text = Some(
                    event
                        .decode()
                        .map_err(|error| format!("docx_text_decode_failed:{}", error))?
                        .into_owned(),
                );
            }
            // quick-xml reports `&amp;`, `&#x2019;` and friends as their own events.
            Event::GeneralRef(event) if in_text_node => {
                text = Some(decode_general_reference(&String::from_utf8_lossy(
                    event.as_ref(),
                )));
            }
            Event::End(event) => {
                let name = event.name().as_ref().to_vec();
                let tag = |tag: &[u8]| is_word_tag(&name, tag);
                if tag(b"p") {
                    if let Some(state) = paragraph.take() {
                        let finished = finish_docx_paragraph(
                            state,
                            styles,
                            numbering,
                            &mut numbering_counters,
                            pending_page_break,
                        );
                        emit_docx_blocks(finished, &mut tables, &mut blocks);
                    }
                    pending_page_break = false;
                } else if tag(b"txbxContent") {
                    if let Some((outer_tables, outer_paragraph, outer_blocks)) = outer_stories.pop()
                    {
                        let boxed = std::mem::replace(&mut blocks, outer_blocks);
                        tables = outer_tables;
                        paragraph = outer_paragraph;
                        match paragraph.as_mut() {
                            Some(state) => state.text_box_blocks.extend(boxed),
                            None => emit_docx_blocks(boxed, &mut tables, &mut blocks),
                        }
                    }
                } else if tag(b"Choice") {
                    if let Some(alternate) = alternates.last_mut() {
                        alternate.0 |= content_count > alternate.1;
                    }
                } else if tag(b"AlternateContent") {
                    alternates.pop();
                } else if tag(b"r") {
                    // Fold this run's formatting into the paragraph aggregate.
                    if let Some(state) = paragraph.as_mut() {
                        let meta = &mut state.meta;
                        meta.is_bold = Some(run_is_bold || meta.is_bold == Some(true));
                        meta.is_italic = Some(run_is_italic || meta.is_italic == Some(true));
                        if let Some(size) = run_font_size {
                            meta.max_font_size_half_pts = Some(
                                meta.max_font_size_half_pts
                                    .map_or(size, |existing| existing.max(size)),
                            );
                            meta.min_font_size_half_pts = Some(
                                meta.min_font_size_half_pts
                                    .map_or(size, |existing| existing.min(size)),
                            );
                        }
                    }
                    in_run = false;
                    in_run_properties = false;
                } else if tag(b"rPr") {
                    in_run_properties = false;
                } else if tag(b"t") {
                    in_text_node = false;
                } else if tag(b"tc") {
                    if let Some(table) = tables.last_mut() {
                        let mut cell = std::mem::take(&mut table.cell);
                        cell.text = collapse_whitespace(&table.cell_text);
                        table.row_cells.push(cell);
                        table.cell_text.clear();
                        table.in_cell = false;
                    }
                } else if tag(b"tr") {
                    if let Some(table) = tables.last_mut() {
                        let row = std::mem::take(&mut table.row_cells);
                        if row.iter().any(|cell| !cell.text.is_empty()) {
                            table.rows.push(row);
                        }
                    }
                } else if tag(b"tbl") {
                    if let Some(table) = tables.pop() {
                        match tables.last_mut() {
                            // A nested table stays readable inside its parent cell.
                            Some(parent) => {
                                for row in &table.rows {
                                    let line = row
                                        .iter()
                                        .map(|cell| cell.text.as_str())
                                        .filter(|text| !text.is_empty())
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                    append_docx_cell_text(&mut parent.cell_text, &line);
                                }
                            }
                            None => push_docx_table_block(&mut blocks, &table.rows),
                        }
                    }
                } else if tag(b"numPr") {
                    in_numbering_properties = false;
                } else if tag(b"pPr") {
                    in_paragraph_properties = false;
                } else if tag(b"sectPr") {
                    in_section_properties = false;
                }
            }
            Event::Eof => break,
            _ => {}
        }
        if let (Some(text), Some(state)) = (text, paragraph.as_mut()) {
            content_count += 1;
            state.push(&text, run_is_underlined);
        }
        buffer.clear();
    }

    Ok(blocks)
}

fn parse_docx_with_rust_ooxml(
    job: &ImportJob,
    source: &SourceFile,
    upload_path: &Path,
    output_path: &Path,
    mode: &str,
) -> CommandResult<Value> {
    let package = open_docx(upload_path, DocxPackageLimits::default())
        .map_err(|error| format!("rust_docx_package_open_failed:{}", error))?;
    let document_part = package.main_document_part().unwrap_or("word/document.xml");
    let document_xml = package
        .part_bytes(document_part)
        .ok_or_else(|| format!("rust_docx_missing_document_part:{document_part}"))?
        .to_vec();

    let mut styles = HashMap::<String, DocxStyleDef>::new();
    if let Some(styles_xml) = package.part_bytes("word/styles.xml") {
        styles = parse_docx_styles_xml(styles_xml)?;
    }
    let mut numbering = DocxNumberingCatalog::default();
    if let Some(numbering_xml) = package.part_bytes("word/numbering.xml") {
        numbering = DocxNumberingCatalog::parse(numbering_xml)
            .map_err(|error| format!("docx_numbering_xml_read_failed:{}", error))?;
    }

    let mut warnings = Vec::<String>::new();
    let document_markup = String::from_utf8_lossy(&document_xml).to_ascii_lowercase();
    if document_markup.contains("<w:drawing")
        || document_markup.contains("<w:pict")
        || document_markup.contains("<a:blip")
    {
        warnings.push(
            "DOCX contains embedded drawings or images that are not yet copied into student assets; diagram, map, or plan questions require source review before export."
                .to_string(),
        );
    }
    let mut raw_blocks =
        parse_docx_document_xml(&document_xml, &styles, &numbering, &mut warnings)?;
    if raw_blocks.is_empty() {
        warnings.push(
            "DOCX contains no extractable paragraphs or tables; manual review required".to_string(),
        );
        raw_blocks.push(DocxRawBlock {
            kind: "paragraph",
            text: upload_path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("document")
                .to_string(),
            table: None,
            layout_hints: None,
        });
    }
    let blocks = raw_blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let mut value =
                document_block(format!("b{:03}", index + 1), &block.text, 1, index, 0.99);
            if block.kind == "table" {
                value["blockType"] = json!("table");
                if let Some(table) = &block.table {
                    value["table"] = table_ir_to_value(table);
                    value["html"] = json!(table_ir_to_html(table));
                } else {
                    value["html"] = json!(markdownish_to_html(&block.text, "table"));
                }
            } else if block.kind == "header" || block.kind == "list" {
                value["blockType"] = json!(block.kind);
                value["html"] = json!(markdownish_to_html(&block.text, block.kind));
            }
            if let Some(layout_hints) = &block.layout_hints {
                value["layoutHints"] = layout_hints.clone();
            }
            value
        })
        .collect::<Vec<_>>();

    let ir = json!({
        "schemaVersion": "DocumentIRV1",
        "jobId": job.job_id,
        "pages": [{
            "pageIndex": 1,
            "width": 595,
            "height": 842,
            "blocks": blocks
        }],
        "assets": [],
        "parser": {
            "provider": "rust-parser:docx:ooxml",
            "version": "0.1.0",
            "mode": mode,
            "warnings": warnings,
            "sourceFileId": source.file_id,
            "sourceStoredName": source.stored_name
        }
    });
    write_json(output_path, &ir)?;
    Ok(ir)
}

fn parse_with_python_sidecar(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    mode: &str,
) -> CommandResult<Value> {
    let script = find_sidecar("sidecars/python-parser/parser.py")
        .ok_or_else(|| "python_parser_sidecar_missing".to_string())?;
    let python =
        resolve_python_command().ok_or_else(|| "python_runtime_unavailable".to_string())?;
    let output = crate::util::background_command(&python.program)
        .args(&python.args)
        .arg(&script)
        .arg("parse")
        .arg("--input")
        .arg(input_path)
        .arg("--output")
        .arg(output_path)
        .arg("--job-id")
        .arg(job_id)
        .arg("--mode")
        .arg(mode)
        .output()
        .map_err(|error| {
            format!(
                "python_parser_spawn_failed:{}:{}:{}",
                python.display(),
                script.display(),
                error
            )
        })?;
    if !output.status.success() {
        return Err(command_failure("python-parser", &output));
    }
    read_json(output_path)
}

pub(crate) fn extract_pdf_images_with_python_sidecar(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    asset_dir: &Path,
) -> CommandResult<Value> {
    let script = find_sidecar("sidecars/python-parser/parser.py")
        .ok_or_else(|| "python_parser_sidecar_missing".to_string())?;
    let python =
        resolve_python_command().ok_or_else(|| "python_runtime_unavailable".to_string())?;
    let output = crate::util::background_command(&python.program)
        .args(&python.args)
        .arg(&script)
        .arg("extract_pdf_images")
        .arg("--input")
        .arg(input_path)
        .arg("--output")
        .arg(output_path)
        .arg("--job-id")
        .arg(job_id)
        .arg("--asset-dir")
        .arg(asset_dir)
        .output()
        .map_err(|error| {
            format!(
                "python_parser_spawn_failed:{}:{}:{}",
                python.display(),
                script.display(),
                error
            )
        })?;
    if !output.status.success() {
        return Err(command_failure("python-parser:extract_pdf_images", &output));
    }
    let mut extraction = read_json(output_path)?;
    stabilize_pdf_image_extraction_fields(&mut extraction, None, None, None, None, None, None);
    write_json(output_path, &extraction)?;
    Ok(extraction)
}

pub(crate) fn image_count_from_extraction(extraction: &Value) -> usize {
    extraction
        .get("pages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|page| {
            page.get("images")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .count()
}

fn extraction_page_count(extraction: &Value) -> usize {
    let listed = extraction
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let declared = extraction
        .get("pageCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    listed.max(declared)
}

fn available_page_indexes(extraction: &Value) -> BTreeSet<u64> {
    extraction
        .get("pages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|page| {
            page.get("images")
                .and_then(Value::as_array)
                .is_some_and(|images| !images.is_empty())
        })
        .filter_map(|page| page.get("pageIndex").and_then(Value::as_u64))
        .collect()
}

fn rendered_page_count_from_extraction(extraction: &Value) -> usize {
    extraction
        .get("pages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|page| {
            page.get("images")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|image| {
                    image
                        .get("renderedFallback")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        || image.get("renderSource").is_some()
                })
        })
        .count()
}

fn extraction_requires_manual_review(extraction: &Value) -> bool {
    extraction
        .get("requiresManualReview")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || extraction
            .get("failureReason")
            .and_then(Value::as_str)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
        || image_count_from_extraction(extraction) == 0
}

fn renderer_provider_from_extraction(extraction: &Value) -> &'static str {
    let mut saw_pymupdf = false;
    let mut saw_poppler = false;
    let mut saw_sips = false;
    let mut saw_rendered = false;
    for image in extraction
        .get("pages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|page| {
            page.get("images")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
    {
        let source = image
            .get("renderSource")
            .and_then(Value::as_str)
            .unwrap_or_default();
        saw_pymupdf |= source.contains("pymupdf");
        saw_poppler |= source.contains("pdftoppm") || source.contains("poppler");
        saw_sips |= source.contains("sips");
        saw_rendered |= !source.is_empty()
            || image
                .get("renderedFallback")
                .and_then(Value::as_bool)
                .unwrap_or(false);
    }
    if saw_pymupdf {
        "pymupdf"
    } else if saw_poppler {
        "poppler"
    } else if saw_sips {
        "system-sips"
    } else if saw_rendered {
        "pdf-page-renderer"
    } else {
        "embedded-pdf-images"
    }
}

fn stabilize_pdf_image_extraction_fields(
    extraction: &mut Value,
    renderer_adapter: Option<&str>,
    renderer_provider: Option<&str>,
    renderer_version: Option<Value>,
    dpi: Option<u64>,
    failure_reason: Option<&str>,
    requires_manual_review: Option<bool>,
) {
    let page_count = extraction_page_count(extraction);
    let rendered_page_count = rendered_page_count_from_extraction(extraction);
    let image_count = image_count_from_extraction(extraction);
    let inferred_provider =
        renderer_provider.unwrap_or_else(|| renderer_provider_from_extraction(extraction));
    let mut inferred_requires_manual_review =
        requires_manual_review.unwrap_or_else(|| extraction_requires_manual_review(extraction));
    let available_page_indexes = available_page_indexes(extraction);
    let expected_page_indexes = if page_count > 0 {
        (1..=page_count as u64).collect::<BTreeSet<_>>()
    } else {
        BTreeSet::new()
    };
    let missing_page_indexes = expected_page_indexes
        .difference(&available_page_indexes)
        .copied()
        .collect::<Vec<_>>();
    let rendered_page_indexes = rendered_page_indexes(extraction);
    let explicitly_partial = extraction
        .get("partialCoverage")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let coverage_status = if page_count == 0 {
        "unknown"
    } else if missing_page_indexes.is_empty() && !explicitly_partial {
        "complete"
    } else {
        "partial"
    };
    let partial_coverage = coverage_status == "partial";
    inferred_requires_manual_review |= partial_coverage;
    let obj = extraction
        .as_object_mut()
        .expect("PdfImageExtractionV1 should be a JSON object");
    obj.entry("schemaVersion".to_string())
        .or_insert_with(|| json!("PdfImageExtractionV1"));
    if let Some(adapter) = renderer_adapter {
        obj.insert("rendererAdapter".to_string(), json!(adapter));
    } else {
        obj.entry("rendererAdapter".to_string())
            .or_insert_with(|| json!("python-sidecar"));
    }
    obj.entry("rendererProvider".to_string())
        .or_insert_with(|| json!(inferred_provider));
    obj.entry("rendererVersion".to_string())
        .or_insert(renderer_version.unwrap_or(Value::Null));
    obj.insert("pageCount".to_string(), json!(page_count));
    obj.insert("renderedPageCount".to_string(), json!(rendered_page_count));
    obj.insert("partialCoverage".to_string(), json!(partial_coverage));
    obj.insert("coverageStatus".to_string(), json!(coverage_status));
    obj.insert(
        "coverage".to_string(),
        json!({
            "pageCount": page_count,
            "availablePageIndexes": available_page_indexes,
            "renderedPageIndexes": rendered_page_indexes,
            "missingPageIndexes": missing_page_indexes
        }),
    );
    obj.entry("dpi".to_string())
        .or_insert(json!(dpi.unwrap_or(180)));
    obj.insert("ocrPerformed".to_string(), json!(false));
    obj.insert(
        "requiresManualReview".to_string(),
        json!(inferred_requires_manual_review),
    );
    obj.entry("imageCount".to_string())
        .or_insert_with(|| json!(image_count));
    obj.entry("cloudPdfVisionEnabled".to_string())
        .or_insert_with(|| json!(cloud_pdf_vision_enabled()));
    obj.entry("localOcrEnabled".to_string())
        .or_insert_with(|| json!(local_ocr_enabled()));
    obj.entry("failureReason".to_string()).or_insert_with(|| {
        failure_reason
            .map(|value| json!(value))
            .unwrap_or(Value::Null)
    });
}

fn mark_rendering_failure(extraction: &Value, error: &str) -> Value {
    let mut marked = extraction.clone();
    let Some(obj) = marked.as_object_mut() else {
        return marked;
    };
    let warnings = obj
        .entry("warnings".to_string())
        .or_insert_with(|| json!([]));
    if !warnings.is_array() {
        *warnings = json!([]);
    }
    if let Some(items) = warnings.as_array_mut() {
        items.push(json!(format!("page renderer failed: {}", error)));
    }
    obj.insert(
        "failureReason".to_string(),
        json!("renderer_page_render_failed"),
    );
    obj.insert("partialCoverage".to_string(), json!(true));
    obj.insert("requiresManualReview".to_string(), json!(true));
    stabilize_pdf_image_extraction_fields(&mut marked, None, None, None, None, None, Some(true));
    marked
}

fn merge_rendered_page_images(extraction: &Value, rendered: &Value) -> Value {
    let mut merged = extraction.clone();
    let Some(extracted_pages) = merged.get_mut("pages").and_then(Value::as_array_mut) else {
        return extraction.clone();
    };
    let rendered_pages = rendered
        .get("pages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for extracted_page in extracted_pages.iter_mut() {
        let page_index = extracted_page
            .get("pageIndex")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let Some(rendered_page) = rendered_pages
            .iter()
            .find(|page| page.get("pageIndex").and_then(Value::as_u64).unwrap_or(0) == page_index)
        else {
            continue;
        };
        let rendered_images = rendered_page
            .get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if rendered_images.is_empty() {
            continue;
        }
        let images = extracted_page
            .as_object_mut()
            .and_then(|obj| obj.get_mut("images"))
            .and_then(Value::as_array_mut);
        if let Some(images) = images {
            images.extend(rendered_images);
        }
    }
    let merged_has_images = image_count_from_extraction(&merged) > 0;
    if let Some(obj) = merged.as_object_mut() {
        let mut warnings = obj
            .get("warnings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if let Some(rendered_warnings) = rendered.get("warnings").and_then(Value::as_array) {
            warnings.extend(rendered_warnings.iter().cloned());
        }
        obj.insert("warnings".to_string(), Value::Array(warnings));
        obj.insert(
            "renderedFallback".to_string(),
            json!(
                extraction
                    .get("renderedFallback")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || rendered
                        .get("renderedFallback")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            ),
        );
        if let Some(reason) = rendered
            .get("failureReason")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
        {
            obj.insert("failureReason".to_string(), json!(reason));
        }
        if rendered
            .get("requiresManualReview")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            obj.insert("requiresManualReview".to_string(), json!(true));
        }
        if !merged_has_images {
            obj.insert("partialCoverage".to_string(), json!(true));
        }
    }
    stabilize_pdf_image_extraction_fields(&mut merged, None, None, None, None, None, None);
    merged
}

pub(crate) fn render_pdf_pages_with_adapter(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    asset_dir: &Path,
    prior_warnings: Vec<String>,
) -> CommandResult<Value> {
    match pdf_renderer_setting().as_str() {
        "none" => render_pdf_pages_unsupported(
            job_id,
            input_path,
            output_path,
            prior_warnings,
            "renderer_disabled",
            "PDF page rendering is disabled by EPIC8_PDF_RENDERER=none; manual review required for scanned PDFs.",
        ),
        "sips" => {
            #[cfg(target_os = "macos")]
            {
                render_pdf_pages_with_macos_sips(
                    job_id,
                    input_path,
                    output_path,
                    asset_dir,
                    prior_warnings,
                )
            }
            #[cfg(not(target_os = "macos"))]
            {
                render_pdf_pages_unsupported(
                    job_id,
                    input_path,
                    output_path,
                    prior_warnings,
                    "renderer_sips_unsupported_on_platform",
                    "sips PDF rendering is only available on macOS; manual review required for scanned PDFs.",
                )
            }
        }
        "pdfium" => render_pdf_pages_with_pdfium_or_fallback(
            job_id,
            input_path,
            output_path,
            asset_dir,
            prior_warnings,
        ),
        "poppler" => render_pdf_pages_unsupported(
            job_id,
            input_path,
            output_path,
            prior_warnings,
            "renderer_poppler_unimplemented",
            "Poppler page renderer is reserved but not bundled in this runtime; manual review required for scanned PDFs.",
        ),
        "pymupdf" => render_pdf_pages_unsupported(
            job_id,
            input_path,
            output_path,
            prior_warnings,
            "renderer_pymupdf_unimplemented",
            "PyMuPDF page renderer is reserved but not bundled in this Rust runtime; manual review required for scanned PDFs.",
        ),
        _ => {
            #[cfg(target_os = "macos")]
            {
                render_pdf_pages_with_macos_sips(
                    job_id,
                    input_path,
                    output_path,
                    asset_dir,
                    prior_warnings,
                )
            }
            // pdfium is bundled per platform (`lib/pdfium-<platform>/`); when the library is
            // missing the fallback still returns a manual-review extraction.
            #[cfg(not(target_os = "macos"))]
            {
                render_pdf_pages_with_pdfium_or_fallback(
                    job_id,
                    input_path,
                    output_path,
                    asset_dir,
                    prior_warnings,
                )
            }
        }
    }
}

/// Try the bundled pdfium page renderer; if the native library is missing or
/// rendering fails, fall back to the unsupported stub so the caller still gets
/// a well-formed `PdfImageExtractionV1` (with `requiresManualReview: true`).
fn render_pdf_pages_with_pdfium_or_fallback(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    asset_dir: &Path,
    prior_warnings: Vec<String>,
) -> CommandResult<Value> {
    match crate::pdf_geometry::render_pdf_pages_with_pdfium(
        job_id,
        input_path,
        output_path,
        asset_dir,
        prior_warnings.clone(),
    ) {
        Ok(extraction) => Ok(extraction),
        Err(failure) => {
            let reason = if failure.starts_with("pdfium_bind") {
                "renderer_pdfium_library_unavailable"
            } else {
                "renderer_pdfium_failed"
            };
            let message = format!(
                "PDFium page renderer could not be used ({}); falling back to manual review for scanned PDFs.",
                failure
            );
            render_pdf_pages_unsupported(
                job_id,
                input_path,
                output_path,
                prior_warnings,
                reason,
                &message,
            )
        }
    }
}

fn render_pdf_pages_unsupported(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    prior_warnings: Vec<String>,
    failure_reason: &str,
    message: &str,
) -> CommandResult<Value> {
    let mut warnings = prior_warnings
        .into_iter()
        .filter(|warning| !warning.trim().is_empty())
        .collect::<Vec<_>>();
    warnings.push(message.to_string());
    let provider = if cfg!(target_os = "windows") {
        "windows-pdfium"
    } else if cfg!(target_os = "macos") {
        "system-sips"
    } else {
        "unsupported-platform"
    };
    let adapter = if cfg!(target_os = "windows") {
        "windows-pdfium"
    } else if cfg!(target_os = "macos") {
        "macos-sips"
    } else {
        "unsupported-renderer"
    };
    let mut extraction = json!({
        "schemaVersion": "PdfImageExtractionV1",
        "jobId": job_id,
        "sourcePath": input_path.to_string_lossy(),
        "rendererAdapter": adapter,
        "rendererProvider": provider,
        "rendererVersion": null,
        "renderPurpose": "vision-llm-transcription-input",
        "pageCount": pdf_page_count_from_file(input_path),
        "renderedPageCount": 0,
        "dpi": 180,
        "ocrPerformed": false,
        "failureReason": failure_reason,
        "requiresManualReview": true,
        "pages": [],
        "warnings": warnings,
        "renderedFallback": false
    });
    stabilize_pdf_image_extraction_fields(
        &mut extraction,
        Some(adapter),
        Some(provider),
        Some(Value::Null),
        Some(180),
        Some(failure_reason),
        Some(true),
    );
    write_json(output_path, &extraction)?;
    Ok(extraction)
}

fn render_pdf_pages_with_macos_sips(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    asset_dir: &Path,
    prior_warnings: Vec<String>,
) -> CommandResult<Value> {
    fs::create_dir_all(asset_dir)
        .map_err(|error| format!("create_sips_asset_dir:{}:{}", asset_dir.display(), error))?;
    let rendered_path = asset_dir.join("page-001-rendered.png");
    let output = crate::util::background_command("sips")
        .arg("-s")
        .arg("format")
        .arg("png")
        .arg(input_path)
        .arg("--out")
        .arg(&rendered_path)
        .output()
        .map_err(|error| format!("sips_render_spawn_failed:{}", error))?;
    if !output.status.success() {
        return Err(command_failure("sips:render_pdf_page", &output));
    }
    let bytes = fs::read(&rendered_path).map_err(|error| {
        format!(
            "read_sips_rendered_image:{}:{}",
            rendered_path.display(),
            error
        )
    })?;
    if bytes.is_empty() {
        return Err(format!(
            "sips_rendered_image_empty:{}",
            rendered_path.display()
        ));
    }

    let mut warnings = prior_warnings
        .into_iter()
        .filter(|warning| !warning.trim().is_empty())
        .collect::<Vec<_>>();
    warnings.push(
        "used Rust macOS sips rendered-page fallback for vision transcription; verify page image coverage before publish"
            .to_string(),
    );
    warnings.push(
        "sips fallback currently renders a preview image, not full OCR or guaranteed multi-page coverage"
            .to_string(),
    );
    let mut extraction = json!({
        "schemaVersion": "PdfImageExtractionV1",
        "jobId": job_id,
        "sourcePath": input_path.to_string_lossy(),
        "rendererAdapter": "macos-sips",
        "rendererProvider": "system-sips",
        "rendererVersion": null,
        "renderPurpose": "vision-llm-transcription-input",
        "pageCount": pdf_page_count_from_file(input_path).max(1),
        "renderedPageCount": 1,
        "dpi": 180,
        "ocrPerformed": false,
        "failureReason": null,
        "requiresManualReview": true,
        "futureAdapter": "pdfium-render-page-renderer",
        "pages": [{
            "pageIndex": 1,
            "width": 595,
            "height": 842,
            "images": [{
                "assetId": "pdf-page-1-rendered",
                "pageIndex": 1,
                "fileName": "page-001-rendered.png",
                "path": rendered_path.to_string_lossy(),
                "mimeType": "image/png",
                "width": 0,
                "height": 0,
                "sha256": hash_bytes(&bytes),
                "sizeBytes": bytes.len() as u64,
                "renderedFallback": true,
                "renderSource": "rust-macos-sips"
            }]
        }],
        "warnings": warnings,
        "renderedFallback": true
    });
    stabilize_pdf_image_extraction_fields(
        &mut extraction,
        Some("macos-sips"),
        Some("system-sips"),
        Some(Value::Null),
        Some(180),
        None,
        Some(true),
    );
    write_json(output_path, &extraction)?;
    Ok(extraction)
}

/// 视觉页图抽取的正式入口：**渲染失败绝不覆盖已经生成好的页图缓存**。
///
/// 所有抽取/渲染兜底都先写到同目录的临时文件（staging）；只有「真的有页图」的结果才
/// 替换正式缓存（`output_path`）。失败时（0 页图或整链报错）：
/// - 已有好缓存 ⇒ 原样保留并**复用**它，返回值如实带上这次失败的原因（警告）；
/// - 没有旧缓存 ⇒ 如实返回失败结果/错误，不往缓存路径写任何东西。
///
/// 否则一次渲染失败会把好缓存覆盖成 `pages: []`——之后包模式永远拿不到区域图，
/// 而且没有任何提示（2026-09-25 质量方复核）。作业内的上传文件不可变，复用缓存
/// 永远对应同一份 PDF。
pub(crate) fn extract_pdf_images_for_vision(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    asset_dir: &Path,
) -> CommandResult<Value> {
    extract_question_pdf_images(job_id, input_path, output_path, asset_dir, false)
}

pub(crate) fn extract_question_pdf_images(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    asset_dir: &Path,
    listening: bool,
) -> CommandResult<Value> {
    let staging_path = staging_extraction_path(output_path);
    let result = extract_pdf_images_for_vision_into(job_id, input_path, &staging_path, asset_dir, listening);
    match result {
        Ok(extraction) if image_count_from_extraction(&extraction) > 0 => {
            // staging 里的就是最终产物：同目录 rename 是原子替换；失败再兜底重写。
            if fs::rename(&staging_path, output_path).is_err() {
                write_json(output_path, &extraction)?;
            }
            let _ = fs::remove_file(&staging_path);
            Ok(extraction)
        }
        Ok(failed) => {
            let _ = fs::remove_file(&staging_path);
            match reusable_cached_extraction(output_path) {
                Some(cached) => Ok(reuse_cached_page_images(
                    cached,
                    cached_reuse_warnings(&failed),
                )),
                None => Ok(failed),
            }
        }
        Err(error) => {
            let _ = fs::remove_file(&staging_path);
            match reusable_cached_extraction(output_path) {
                Some(cached) => Ok(reuse_cached_page_images(
                    cached,
                    vec![format!("PDF page rendering failed: {}", error)],
                )),
                None => Err(error),
            }
        }
    }
}

/// staging 路径：与正式缓存同目录（同一文件系统，rename 才原子）。
fn staging_extraction_path(output_path: &Path) -> PathBuf {
    let mut name = output_path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".staging");
    output_path.with_file_name(name)
}

/// 已有缓存里确实有页图时才值得保留/复用。
fn reusable_cached_extraction(output_path: &Path) -> Option<Value> {
    read_json_opt(output_path)
        .ok()
        .flatten()
        .filter(|cached| image_count_from_extraction(cached) > 0)
}

fn cached_reuse_warnings(failed_extraction: &Value) -> Vec<String> {
    failed_extraction
        .get("warnings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|warning| !warning.trim().is_empty())
        .map(ToString::to_string)
        .collect()
}

/// 渲染失败但已有好缓存：返回缓存内容 + 如实的警告；缓存本体与页图文件不动。
fn reuse_cached_page_images(mut cached: Value, failure_warnings: Vec<String>) -> Value {
    if let Some(obj) = cached.as_object_mut() {
        let mut warnings = obj
            .get("warnings")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for warning in failure_warnings {
            warnings.push(json!(warning));
        }
        warnings.push(json!(
            "PDF page rendering failed this time; kept and reused the previously cached page images."
        ));
        obj.insert("warnings".to_string(), Value::Array(warnings));
    }
    cached
}

/// [`extract_pdf_images_for_vision`] 的实际抽取链：写盘目标由调用方决定
/// （正式入口传的是 staging 路径）。
fn extract_pdf_images_for_vision_into(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    asset_dir: &Path,
    listening: bool,
) -> CommandResult<Value> {
    let render = |mut warnings: Vec<String>| {
        if listening && cfg!(target_os = "macos") && pdf_renderer_setting() == "auto" {
            // The system sips fallback only renders page one. A listening map
            // commonly appears several pages after the cover.
            match crate::pdf_geometry::render_pdf_pages_with_pdfium(
                job_id, input_path, output_path, asset_dir, warnings.clone(),
            ) {
                Ok(rendered) => return Ok(rendered),
                Err(e) => warnings.push(format!("Listening PDFium rendering unavailable: {e}")),
            }
        }
        render_pdf_pages_with_adapter(job_id, input_path, output_path, asset_dir, warnings)
    };
    match extract_pdf_images_with_python_sidecar(job_id, input_path, output_path, asset_dir) {
        Ok(extraction) => {
            let warnings = extraction
                .get("warnings")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            match render(warnings) {
                Ok(rendered) => {
                    let merged = merge_rendered_page_images(&extraction, &rendered);
                    write_json(output_path, &merged)?;
                    Ok(merged)
                }
                Err(error) if image_count_from_extraction(&extraction) > 0 => {
                    let marked = mark_rendering_failure(&extraction, &error);
                    write_json(output_path, &marked)?;
                    Ok(marked)
                }
                Err(_) => {
                    let warnings = extraction
                        .get("warnings")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();
                    render(warnings)
                }
            }
        }
        Err(error) => render(vec![format!(
            "python PDF image extraction failed; used platform PDF renderer fallback: {error}"
        )]),
    }
}

pub(crate) fn parse_source_document(
    job: &ImportJob,
    source: &SourceFile,
    upload_path: &Path,
    output_path: &Path,
    mode: &str,
) -> CommandResult<Value> {
    if matches!(source.file_type.as_str(), "txt" | "md") {
        match parse_text_with_rust_parser(job, source, upload_path, output_path, mode) {
            Ok(ir) => return Ok(ir),
            Err(error) => {
                let fallback =
                    parse_with_python_sidecar(&job.job_id, upload_path, output_path, mode);
                return match fallback {
                    Ok(mut ir) => {
                        append_parser_warning(
                            &mut ir,
                            format!(
                                "rust text parser failed; used Python parser fallback: {}",
                                error
                            ),
                        );
                        write_json(output_path, &ir)?;
                        Ok(ir)
                    }
                    Err(python_error) => Ok(parser_failure_document_ir(
                        job,
                        source,
                        mode,
                        &format!("{}; python fallback failed: {}", error, python_error),
                    )),
                };
            }
        }
    }
    if source.file_type == "pdf" {
        match parse_pdf_with_rust_text_extractor(job, source, upload_path, output_path, mode) {
            Ok(ir) => return Ok(ir),
            Err(error) => {
                let fallback =
                    parse_with_python_sidecar(&job.job_id, upload_path, output_path, mode);
                return match fallback {
                    Ok(mut ir) => {
                        append_parser_warning(
                            &mut ir,
                            format!(
                                "geometry-first PDF pipeline failed; used legacy Python text fallback: {}",
                                error
                            ),
                        );
                        write_json(output_path, &ir)?;
                        Ok(ir)
                    }
                    Err(python_error) => Ok(parser_failure_document_ir(
                        job,
                        source,
                        mode,
                        &format!("{}; python fallback failed: {}", error, python_error),
                    )),
                };
            }
        }
    }
    if source.file_type == "docx" {
        match parse_docx_with_rust_ooxml(job, source, upload_path, output_path, mode) {
            Ok(ir) => return Ok(ir),
            Err(error) => {
                if is_rejected_package_error(&error) {
                    return Ok(parser_failure_document_ir(job, source, mode, &error));
                }
                let fallback =
                    parse_with_python_sidecar(&job.job_id, upload_path, output_path, mode);
                return match fallback {
                    Ok(mut ir) => {
                        append_parser_warning(
                            &mut ir,
                            format!(
                                "rust docx OOXML parser failed; used Python parser fallback: {}",
                                error
                            ),
                        );
                        write_json(output_path, &ir)?;
                        Ok(ir)
                    }
                    Err(python_error) => Ok(parser_failure_document_ir(
                        job,
                        source,
                        mode,
                        &format!("{}; python fallback failed: {}", error, python_error),
                    )),
                };
            }
        }
    }

    parse_with_python_sidecar(&job.job_id, upload_path, output_path, mode)
        .or_else(|error| Ok(parser_failure_document_ir(job, source, mode, &error)))
}

pub(crate) fn parser_failure_document_ir(
    job: &ImportJob,
    source: &SourceFile,
    mode: &str,
    error: &str,
) -> Value {
    let warning = format!(
        "parser failed for {} source {}; manual review required: {}",
        source.file_type, source.original_name, error
    );
    json!({
        "schemaVersion": "DocumentIRV1",
        "jobId": job.job_id,
        "pages": [{
            "pageIndex": 1,
            "width": 595,
            "height": 842,
            "blocks": [{
                "blockId": "parser-failure",
                "blockType": "paragraph",
                "text": format!("[Parser failed for {}. Manual review required.]", source.original_name),
                "html": format!("<p>{}</p>", html_escape(&format!("[Parser failed for {}. Manual review required.]", source.original_name))),
                "bbox": [72, 72, 520, 120],
                "confidence": 0.0,
                "roleHint": "ignore"
            }]
        }],
        "assets": [],
        "parser": {
            "provider": "python-parser-sidecar:failure",
            "version": "0.3.0",
            "mode": mode,
            "warnings": [warning, "no-sample-content-generated"],
            "sourceFileId": source.file_id,
            "sourceStoredName": source.stored_name
        }
    })
}

pub(crate) fn missing_source_document_ir(job: &ImportJob, mode: &str, reason: &str) -> Value {
    json!({
        "schemaVersion": "DocumentIRV1",
        "jobId": job.job_id,
        "pages": [{
            "pageIndex": 1,
            "width": 595,
            "height": 842,
            "blocks": [{
                "blockId": "source-missing",
                "blockType": "paragraph",
                "text": "[No main source file is available. Manual import/review required.]",
                "html": "<p>[No main source file is available. Manual import/review required.]</p>",
                "bbox": [72, 72, 520, 120],
                "confidence": 0.0,
                "roleHint": "ignore"
            }]
        }],
        "assets": [],
        "parser": {
            "provider": "local-parser:source-missing",
            "version": "0.3.0",
            "mode": mode,
            "warnings": [format!("main source unavailable; manual review required: {}", reason), "no-sample-content-generated"],
            "sourceFileId": null,
            "sourceStoredName": null
        }
    })
}

fn pdf_page_count_from_file(input_path: &Path) -> usize {
    let Ok(bytes) = fs::read(input_path) else {
        return 0;
    };
    let marker = b"/Type";
    bytes
        .windows(marker.len())
        .enumerate()
        .filter(|(index, window)| {
            if *window != marker {
                return false;
            }
            let rest = bytes[index + marker.len()..]
                .iter()
                .skip_while(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
                .copied()
                .collect::<Vec<_>>();
            rest.starts_with(b"/Page")
                && !rest.get(5).is_some_and(|byte| byte.is_ascii_alphabetic())
        })
        .count()
}

fn rendered_page_indexes(extraction: &Value) -> BTreeSet<u64> {
    extraction
        .get("pages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|page| {
            page.get("images")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|image| {
                    image
                        .get("renderedFallback")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                        || image.get("renderSource").is_some()
                })
        })
        .filter_map(|page| page.get("pageIndex").and_then(Value::as_u64))
        .collect()
}

#[cfg(test)]
mod pdf_image_tests {
    use super::*;

    #[test]
    fn rendered_page_coverage_is_partial_and_requires_review() {
        let mut extraction = json!({
            "schemaVersion": "PdfImageExtractionV1",
            "pages": [
                {"pageIndex": 1, "images": [{"renderedFallback": true}]},
                {"pageIndex": 2, "images": []},
                {"pageIndex": 3, "images": []}
            ],
            "renderingAttempted": true,
            "requiresManualReview": false
        });
        stabilize_pdf_image_extraction_fields(&mut extraction, None, None, None, None, None, None);
        assert_eq!(
            extraction.get("coverageStatus").and_then(Value::as_str),
            Some("partial")
        );
        assert_eq!(
            extraction.get("partialCoverage").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            extraction
                .get("requiresManualReview")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            extraction
                .pointer("/coverage/missingPageIndexes")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn render_failure_is_not_hidden_by_embedded_images() {
        let extraction = json!({
            "schemaVersion": "PdfImageExtractionV1",
            "pages": [{
                "pageIndex": 1,
                "images": [{"assetId": "embedded-1", "sizeBytes": 10}]
            }],
            "requiresManualReview": false
        });
        let marked = mark_rendering_failure(&extraction, "renderer boom");
        assert_eq!(
            marked.get("requiresManualReview").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            marked.get("partialCoverage").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            marked.get("failureReason").and_then(Value::as_str),
            Some("renderer_page_render_failed")
        );
        assert!(marked
            .get("warnings")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .any(|warning| warning
                .as_str()
                .unwrap_or_default()
                .contains("renderer boom")));
    }
}

#[cfg(test)]
mod tests {
    use super::role_hint_for_text;

    #[test]
    fn ordinary_article_question_words_do_not_set_question_role() {
        assert_eq!(
            role_hint_for_text(
                "Amid much else, the author questions whether Linnaeus really brought order to taxonomy."
            ),
            None
        );
        assert_eq!(
            role_hint_for_text(
                "The ensuing legal tussle had to settle the simple question of whether whale oil was fish oil."
            ),
            None
        );
    }

    #[test]
    fn explicit_ielts_heading_and_instruction_set_question_role() {
        assert_eq!(role_hint_for_text("Questions 5-7"), Some("question"));
        assert_eq!(
            role_hint_for_text("Choose the correct letter, A, B or C."),
            Some("question")
        );
        assert_eq!(
            role_hint_for_text("Complete the notes below."),
            Some("question")
        );
    }

    #[test]
    fn short_question_lists_are_not_answer_keys() {
        use super::looks_like_answer_key_block;
        assert!(!looks_like_answer_key_block("14 Paragraph A\n15 Paragraph B"));
        assert!(!looks_like_answer_key_block("8 The ______ rose\n9 A new ....."));
        assert!(looks_like_answer_key_block("1 TRUE\n2 river bank"));
    }

    #[test]
    fn wrapped_instruction_mentioning_the_passage_is_not_passage_text() {
        assert_eq!(role_hint_for_text("information given in Reading Passage 1? In"), None);
        for text in [
            "READING PASSAGE 1",
            "You should spend about 20 minutes on Questions 1-13 which are based on Reading Passage 1 below.",
            "Questions based on Reading Passage 1 below.",
        ] {
            assert_eq!(role_hint_for_text(text), Some("passage"), "{text}");
        }
    }
}

#[cfg(test)]
#[path = "parser_docx_tests.rs"]
mod docx_tests;
