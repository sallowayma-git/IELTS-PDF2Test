//! Real-coordinate PDF text + page rendering backend backed by `pdfium-render`.
//!
//! This module is the primary PDF parser when the native pdfium library is
//! available. Unlike the `pdf-extract` text-layer fallback (which yields text
//! only and forces the caller to fabricate bounding boxes), pdfium gives real
//! per-character geometry, which lets `dynamic_block_column` actually detect
//! 2-column layouts and reconstruct reading order. The same library also
//! renders pages to PNG for the vision/OCR rescue path, so scanned PDFs no
//! longer require a system Python + PyMuPDF.
//!
//! Binding strategy: resolve the native library via (1) `EPIC8_PDFIUM_LIB`
//! env, (2) the app exe/resources directory, (3) a `lib/pdfium-<platform>/`
//! folder next to the exe, then (4) fall back to the system library. If every
//! step fails, callers fall back to the text-layer parser / unsupported stub.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use pdfium_render::prelude::*;
use serde_json::{json, Value};

use crate::CommandResult;
use crate::{ImportJob, SourceFile};

/// pdfium binds the native library process-wide on first use. Multiple tests
/// in the same process each call `bind_pdfium()`, which the binding registry
/// (`BINDINGS`) rejects a second time. Cache one `Pdfium` instance and hand
/// out a guard to the shared instance so geometry tests can run back-to-back
/// in the default parallel harness (the guard serializes them).
static PDFIUM_INSTANCE: OnceLock<Mutex<Result<Pdfium, String>>> = OnceLock::new();

fn pdfium_instance() -> Result<MutexGuard<'static, Result<Pdfium, String>>, String> {
    let cached = PDFIUM_INSTANCE.get_or_init(|| Mutex::new(bind_pdfium()));
    let guard = cached
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Err(error) = guard.as_ref() {
        return Err(format!("pdfium_bind_failed_global:{error}"));
    }
    Ok(guard)
}

/// Resolve the native pdfium library path, trying env override, the bundled
/// resource directories, and finally the system library.
pub(crate) fn pdfium_library_path() -> Option<PathBuf> {
    if let Ok(spec) = std::env::var("EPIC8_PDFIUM_LIB") {
        let candidate = PathBuf::from(spec);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    let mut bases = crate::environment::runtime_resource_base_dirs();
    // Developer/test trees: `npm run fetch:pdfium` installs the library next
    // to the crate manifest (`src-tauri/lib/pdfium-<platform>/`). Cargo test
    // binaries live under `target/debug/deps/`, which the exe-relative probes
    // cannot see, so fall back to the manifest directory when Cargo exposed
    // it at runtime (dev/test only).
    if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        bases.push(PathBuf::from(manifest_dir));
    }
    pdfium_candidates(&bases)
        .into_iter()
        .find(|candidate| candidate.is_file())
}

fn pdfium_candidates(bases: &[PathBuf]) -> Vec<PathBuf> {
    let name = Pdfium::pdfium_platform_library_name();
    bases
        .iter()
        .flat_map(|base| [base.join(&name), platform_pdfium_folder(base).join(&name)])
        .collect()
}

fn platform_pdfium_folder(base: &Path) -> PathBuf {
    let folder = if cfg!(target_os = "windows") {
        "pdfium-windows"
    } else if cfg!(target_os = "macos") {
        "pdfium-macos"
    } else {
        "pdfium-linux"
    };
    base.join("lib").join(folder)
}

/// `pdf_extract` panics (rather than returning an error) on a number of
/// malformed or unusual fonts and content streams.
pub(crate) fn extract_text_by_pages_guarded(
    path: impl AsRef<Path>,
) -> Result<Vec<String>, String> {
    let path = path.as_ref();
    std::panic::catch_unwind(|| pdf_extract::extract_text_by_pages(path))
        .map_err(|_| "pdf_text_extractor_panicked".to_string())?
        .map_err(|error| error.to_string())
}

/// Bind to the native pdfium library. Falls back to the system library if no
/// bundled binary is found.
fn bind_pdfium() -> Result<Pdfium, String> {
    if let Some(path) = pdfium_library_path() {
        let parent = path.parent().unwrap_or(Path::new("."));
        return Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(parent))
            .map_err(|error| format!("pdfium_bind_bundled_failed:{}:{}", path.display(), error))
            .map(Pdfium::new);
    }
    Pdfium::bind_to_system_library()
        .map_err(|error| format!("pdfium_bind_system_failed:{}", error))
        .map(Pdfium::new)
}

/// A character extracted from a pdfium text page, with its origin coordinates
/// in PDF user-space (origin bottom-left, y increases upward).
#[derive(Clone, Copy, Debug)]
struct CharWithOrigin {
    ch: char,
    x: f32,
    y: f32,
    /// Right edge of the glyph's advance box (pdfium loose bounds), when the
    /// PDF exposes it. Together with `font_size` this lets word assembly see a
    /// real inter-glyph gap instead of guessing from origin spacing alone.
    glyph_right: Option<f32>,
    /// Scaled font size in points, when known.
    font_size: Option<f32>,
    /// True for spaces pdfium synthesised from a positional gap, as opposed to
    /// space characters actually present in the content stream.
    generated: bool,
}

impl CharWithOrigin {
    /// Glyph metrics absent: word assembly falls back to origin spacing only.
    #[cfg_attr(not(test), allow(dead_code))]
    const UNMEASURED: CharWithOrigin = CharWithOrigin {
        ch: ' ',
        x: 0.0,
        y: 0.0,
        glyph_right: None,
        font_size: None,
        generated: false,
    };
}

#[derive(Clone, Debug)]
struct LayoutSection {
    y_top: f32,
    y_bottom: f32,
    column_count: u8,
    /// Column separators (x coords). For 2 columns: one gutter; for 3
    /// columns: two gutters. Empty for single-column sections. The first
    /// element doubles as the legacy `split_x` used by banner heuristics.
    gutters: Vec<f32>,
}

impl LayoutSection {
    /// Legacy single split_x (first gutter), for backward-compatible banner
    /// heuristics. Returns `f32::MAX` when there are no gutters.
    fn split_x(&self) -> f32 {
        self.gutters.first().copied().unwrap_or(f32::MAX)
    }
}

#[derive(Clone, Debug)]
struct BlockWithLayout {
    text: String,
    bbox: [f32; 4],
    section_index: usize,
    column_index: u8,
    column_count: u8,
    /// Atomic columns occupied by this block. A row may span adjacent columns
    /// (for example a table in columns 0-1 beside prose in column 2) without
    /// being a full-width banner.
    column_span: Vec<u8>,
}

#[derive(Clone, Debug)]
struct RowFragment {
    chars: Vec<CharWithOrigin>,
    column_span: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
struct DiagramQuestionRegionCandidate {
    page_index: usize,
    insert_after: usize,
    question_start: u32,
    question_end: u32,
    bbox: [f32; 4],
}

/// Parse a PDF into a `DocumentIRV1` JSON value with REAL per-line bounding
/// boxes and REAL page dimensions. Each line (group of characters at the same
/// y) becomes one document block carrying a true `bbox: [x0, y0, x1, y1]`.
pub(crate) fn parse_pdf_with_pdfium(
    job: &ImportJob,
    source: &SourceFile,
    upload_path: &Path,
    output_path: &Path,
    mode: &str,
) -> CommandResult<Value> {
    let _pdfium_guard = pdfium_instance()?;
    let pdfium = _pdfium_guard.as_ref().map_err(|error| error.clone())?;
    let document = pdfium
        .load_pdf_from_file(upload_path, None)
        .map_err(|error| format!("pdfium_open_failed:{}:{}", upload_path.display(), error))?;

    let mut warnings = Vec::<String>::new();
    let mut block_counter = 1usize;
    let mut pages = Vec::<Value>::new();
    // Cross-page section continuation state: when the previous page ended mid
    // multi-column passage text and the next page opens with the SAME column
    // structure, we keep counting the global section index so the reading-order
    // comparator treats the two pages as one continuous multi-column flow.
    // `prev_page_last_section` holds (column_count, gutters, global_section_no)
    // of the previous page's last section.
    let mut prev_page_last_section: Option<(u8, Vec<f32>, usize)> = None;

    let mut page_texts = document
        .pages()
        .iter()
        .map(|page| collect_page_text(&page))
        .collect::<Vec<_>>();
    // Running headers/footers are only recognisable across pages.
    let removed_repeated_lines = strip_repeated_edge_lines(&mut page_texts);

    for (page_index, page_text) in page_texts.into_iter().enumerate() {
        let page_number = page_index + 1;
        let page_width = page_text.width;
        let page_height = page_text.height;
        warnings.extend(page_text_warnings(page_number, &page_text));

        let chars = page_text.chars;
        if chars.is_empty() {
            warnings.push(format!(
                "page {} has no extractable text; OCR/manual review required",
                page_number
            ));
            let placeholder = format!("[No extractable text on page {}]", page_number);
            pages.push(json!({
                "pageIndex": page_number,
                "width": page_width,
                "height": page_height,
                "blocks": [document_block_with_bbox(
                    format!("b{:03}", block_counter),
                    &placeholder,
                    page_number,
                    0,
                    0.2,
                    [72.0, 72.0, 520.0, 108.0],
                )]
            }));
            block_counter += 1;
            prev_page_last_section = None;
            continue;
        }

        let grouped = build_blocks_from_chars(&chars);

        // Determine this page's section structure so we can decide whether the
        // opening section continues the previous page's flow.
        let page_sections = detect_layout_sections(&chars);
        let (section_offset, continues_previous) = cross_page_section_continuation(
            &page_sections,
            &grouped,
            prev_page_last_section.as_ref(),
        );

        let blocks = grouped
            .iter()
            .enumerate()
            .map(|(ordinal, layout_block)| {
                let adjusted_section = layout_block.section_index + section_offset;
                let global_section = if continues_previous {
                    Some(adjusted_section)
                } else {
                    None
                };
                let block = document_block_with_layout(
                    format!("b{:03}", block_counter),
                    &layout_block.text,
                    page_number,
                    ordinal,
                    0.98,
                    layout_block.bbox,
                    adjusted_section,
                    layout_block.column_index,
                    layout_block.column_count,
                    &layout_block.column_span,
                    global_section,
                );
                block_counter += 1;
                block
            })
            .collect::<Vec<_>>();

        // Update the cross-page continuation state for the next page: record
        // this page's last section (column structure + its global section
        // number). When this page continued the previous one, the last section
        // keeps the shared global counter; otherwise it starts a new range at
        // `section_offset + page_section_count - 1`.
        if let Some(last_section) = page_sections.last() {
            let last_global = section_offset + page_sections.len().saturating_sub(1);
            prev_page_last_section = Some((
                last_section.column_count,
                last_section.gutters.clone(),
                last_global,
            ));
        }

        pages.push(json!({
            "pageIndex": page_number,
            "width": page_width,
            "height": page_height,
            "blocks": blocks
        }));
    }

    if pages.is_empty() {
        warnings.push("PDF has no readable pages; OCR/manual review required".to_string());
        pages.push(json!({
            "pageIndex": 1,
            "width": 595.0,
            "height": 842.0,
            "blocks": [document_block_with_bbox(
                "b001".to_string(),
                "[No extractable text on page 1]",
                1,
                0,
                0.2,
                [72.0, 72.0, 520.0, 108.0],
            )]
        }));
    }

    let diagram_asset_dir = output_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(
            "{}-assets/diagram-question-regions",
            output_path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or("document-ir")
        ));
    let diagram_assets = recover_diagram_question_region_assets(
        &document,
        &mut pages,
        &diagram_asset_dir,
        &mut block_counter,
        &mut warnings,
    )?;

    let ir = json!({
        "schemaVersion": "DocumentIRV1",
        "jobId": job.job_id,
        "pages": pages,
        "assets": diagram_assets,
        "parser": {
            "provider": "rust-parser:pdf:pdfium",
            "version": "0.1.0",
            "mode": mode,
            "recognitionPipeline": "geometry_structure_v2",
            "geometryAuthoritative": true,
            "degradedFallback": false,
            "warnings": warnings,
            "removedRepeatedLines": removed_repeated_lines,
            "sourceFileId": source.file_id,
            "sourceStoredName": source.stored_name
        }
    });
    crate::util::write_json(output_path, &ir)?;
    Ok(ir)
}

/// One page's text in DISPLAY space (page rotation applied), origin
/// bottom-left, plus the evidence needed for page-level warnings.
struct PageText {
    chars: Vec<CharWithOrigin>,
    width: f32,
    height: f32,
    glyph_total: usize,
    glyph_unmapped: usize,
    /// Fraction of the page area covered by raster images.
    image_coverage: f32,
}

/// Map a point from unrotated PDF user space into the displayed page, for a
/// clockwise `/Rotate` of `rotation` degrees. `width`/`height` are the
/// unrotated page dimensions.
fn to_display_point(rotation: u16, width: f32, height: f32, x: f32, y: f32) -> (f32, f32) {
    match rotation {
        90 => (y, width - x),
        180 => (width - x, height - y),
        270 => (height - y, x),
        _ => (x, y),
    }
}

fn is_unmapped_glyph(ch: char) -> bool {
    matches!(ch, '\0' | '\u{FFFD}' | '\u{E000}'..='\u{F8FF}' | '\u{F0000}'..='\u{10FFFD}')
}

/// Collect every text character on the page together with its origin
/// coordinates (the glyph's pen position), in display space.
fn collect_page_text(page: &PdfPage) -> PageText {
    let width = page.width().value;
    let height = page.height().value;
    let declared_rotation: u16 = match page.rotation() {
        Ok(PdfPageRenderRotation::Degrees90) => 90,
        Ok(PdfPageRenderRotation::Degrees180) => 180,
        Ok(PdfPageRenderRotation::Degrees270) => 270,
        _ => 0,
    };
    let image_area: f32 = page
        .objects()
        .iter()
        .filter(|object| object.object_type() == PdfPageObjectType::Image)
        .filter_map(|object| object.bounds().ok())
        .map(|bounds| {
            let rect = bounds.to_rect();
            (rect.width().value * rect.height().value).abs()
        })
        .sum();
    let mut result = PageText {
        chars: Vec::new(),
        width,
        height,
        glyph_total: 0,
        glyph_unmapped: 0,
        image_coverage: image_area / (width * height).max(1.0),
    };
    let text = match page.text() {
        Ok(text) => text,
        Err(_) => return result,
    };
    // Apply `/Rotate` only when most glyphs are drawn to read upright after it.
    // Some producers set the flag on pages whose text is laid out in user
    // space; rotating those would turn every line vertical.
    let baselines = text
        .chars()
        .iter()
        .map(|char_obj| baseline_angle(&char_obj))
        .collect::<Vec<_>>();
    let agreeing = baselines
        .iter()
        .flatten()
        .filter(|angle| ((*angle + 45.0) / 90.0) as u16 % 4 * 90 == declared_rotation)
        .count();
    let rotation = if agreeing * 2 > baselines.len() {
        declared_rotation
    } else {
        0
    };
    let (raw_width, raw_height) = if declared_rotation == 90 || declared_rotation == 270 {
        (height, width)
    } else {
        (width, height)
    };
    let mut diagonal = Vec::new();
    for (char_index, char_obj) in text.chars().iter().enumerate() {
        let decoded = char_obj.unicode_char();
        // pdfium can emit CR/LF as part of the text stream; skip line-break
        // control characters so they don't pollute block text.
        if matches!(decoded, Some('\r' | '\n' | '\t')) {
            continue;
        }
        if !decoded.is_some_and(char::is_whitespace) {
            result.glyph_total += 1;
            if decoded.is_none_or(is_unmapped_glyph) {
                result.glyph_unmapped += 1;
            }
        }
        let Some(mut ch) = decoded else {
            continue;
        };
        // pdfium reports a line-end hyphen as U+0002.
        if ch == '\u{2}' {
            ch = '-';
        }
        let raw_x = char_obj.origin_x().map(|p| p.value).unwrap_or(0.0);
        let raw_y = char_obj.origin_y().map(|p| p.value).unwrap_or(0.0);
        let (x, y) = to_display_point(rotation, raw_width, raw_height, raw_x, raw_y);
        let glyph_right = char_obj
            .loose_bounds()
            .ok()
            .map(|bounds| {
                let a = to_display_point(
                    rotation,
                    raw_width,
                    raw_height,
                    bounds.left().value,
                    bounds.bottom().value,
                );
                let b = to_display_point(
                    rotation,
                    raw_width,
                    raw_height,
                    bounds.right().value,
                    bounds.top().value,
                );
                a.0.max(b.0)
            })
            .filter(|right| right.is_finite() && *right >= x);
        let font_size =
            Some(char_obj.scaled_font_size().value).filter(|size| size.is_finite() && *size > 0.0);
        // Diagonal glyphs are watermarks; upright and 90-degree text stays.
        diagonal.push(
            !ch.is_whitespace()
                && baselines
                    .get(char_index)
                    .copied()
                    .flatten()
                    .is_some_and(|angle| (10.0..=80.0).contains(&angle.rem_euclid(90.0))),
        );
        result.chars.push(CharWithOrigin {
            ch,
            x,
            y,
            glyph_right,
            font_size,
            generated: char_obj.is_generated().unwrap_or(false),
        });
    }
    // Only on an otherwise upright page: a wholly skewed page keeps its text.
    let diagonal_count = diagonal.iter().filter(|value| **value).count();
    let inked = result
        .chars
        .iter()
        .filter(|c| !c.ch.is_whitespace())
        .count();
    if diagonal_count * 2 < inked {
        let mut flags = diagonal.iter();
        result.chars.retain(|_| !*flags.next().unwrap_or(&false));
    }
    result
}

/// Counter-clockwise baseline direction of a glyph, in degrees `0..360`. Taken
/// from the text matrix because pdfium's char angle also reports the shear of
/// synthetic italics.
fn baseline_angle(char_obj: &PdfPageTextChar) -> Option<f32> {
    let matrix = char_obj.text_object().ok()?.matrix().ok()?;
    Some(matrix.b().atan2(matrix.a()).to_degrees().rem_euclid(360.0))
}

fn collect_chars_with_origin(page: &PdfPage) -> Vec<CharWithOrigin> {
    collect_page_text(page).chars
}

/// Non-fatal page evidence that the extracted text cannot be trusted. The
/// "OCR/manual review required" phrase routes the file to vision rescue.
fn page_text_warnings(page_number: usize, page: &PageText) -> Vec<String> {
    let mut warnings = Vec::new();
    if page.glyph_total >= 20 && page.glyph_unmapped * 20 > page.glyph_total {
        warnings.push(format!(
            "page {} has {} of {} glyphs without a usable character mapping; text may be incomplete or garbled; OCR/manual review required",
            page_number, page.glyph_unmapped, page.glyph_total
        ));
    }
    let letters = page
        .chars
        .iter()
        .filter(|c| c.ch.is_alphabetic())
        .take(40)
        .count();
    // An entirely empty page already gets its own warning.
    if !page.chars.is_empty() && letters < 40 && page.image_coverage >= 0.5 {
        warnings.push(format!(
            "page {} has little readable text but is mostly an image (likely scanned); OCR/manual review required",
            page_number
        ));
    }
    warnings
}

/// Remove running headers/footers: a line in the top or bottom 7% of the page
/// that recurs (digits normalised) at the same height on at least 3 pages.
/// Exam structure headings are never removed. Returns the removed line texts.
fn strip_repeated_edge_lines(pages: &mut [PageText]) -> Vec<String> {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    type Occurrence = (usize, f32, Vec<CharWithOrigin>);
    let mut lines: BTreeMap<String, Vec<Occurrence>> = BTreeMap::new();
    for (page_index, page) in pages.iter().enumerate() {
        let edge = page.height * 0.07;
        for row in build_raw_rows(&page.chars, estimate_y_tolerance(&page.chars)) {
            let y = row.iter().map(|c| c.y).sum::<f32>() / row.len() as f32;
            if y > edge && y < page.height - edge {
                continue;
            }
            let key = row
                .iter()
                .filter(|c| !c.ch.is_whitespace())
                .map(|c| {
                    if c.ch.is_ascii_digit() {
                        '#'
                    } else {
                        c.ch.to_ascii_lowercase()
                    }
                })
                .collect::<String>();
            if !key.is_empty() && !is_protected_edge_line(&key) {
                lines.entry(key).or_default().push((page_index, y, row));
            }
        }
    }
    let mut removed = Vec::new();
    let mut doomed: HashSet<(usize, u32, u32, char)> = HashSet::new();
    for occurrences in lines.values() {
        for (page_index, y, row) in occurrences {
            let pages_at_height = occurrences
                .iter()
                .filter(|(_, other, _)| (other - y).abs() <= 8.0)
                .map(|(index, _, _)| *index)
                .collect::<BTreeSet<_>>();
            if pages_at_height.len() < 3 {
                continue;
            }
            removed.push(row.iter().map(|c| c.ch).collect::<String>());
            doomed.extend(
                row.iter()
                    .map(|c| (*page_index, c.x.to_bits(), c.y.to_bits(), c.ch)),
            );
        }
    }
    for (page_index, page) in pages.iter_mut().enumerate() {
        page.chars
            .retain(|c| !doomed.contains(&(page_index, c.x.to_bits(), c.y.to_bits(), c.ch)));
    }
    removed.sort();
    removed.dedup();
    removed
}

/// `key` is lowercase, whitespace-free, with digits replaced by `#`.
fn is_protected_edge_line(key: &str) -> bool {
    [
        "readingpassage",
        "question",
        "passage",
        "part",
        "test#",
        "section",
        "answer",
        "listening",
        "writingtask",
    ]
    .iter()
    .any(|prefix| key.starts_with(prefix))
        || key.contains("__")
        || key.contains("...")
}

fn estimate_y_tolerance(chars: &[CharWithOrigin]) -> f32 {
    if chars.is_empty() {
        return 3.0;
    }
    let mut ys: Vec<f32> = chars.iter().map(|c| c.y).collect();
    ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let span = ys.last().unwrap_or(&0.0) - ys.first().unwrap_or(&0.0);
    (span / 40.0).max(2.0).min(6.0)
}

fn build_raw_rows(chars: &[CharWithOrigin], y_tol: f32) -> Vec<Vec<CharWithOrigin>> {
    if chars.is_empty() {
        return Vec::new();
    }
    let mut sorted = chars.to_vec();
    sorted.sort_by(|a, b| {
        a.y.partial_cmp(&b.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .reverse()
            .then(a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
    });

    let mut rows: Vec<Vec<CharWithOrigin>> = Vec::new();
    for ch in sorted {
        let mut placed = false;
        for row in rows.iter_mut().rev().take(3) {
            let row_y = row.iter().map(|c| c.y).sum::<f32>() / row.len() as f32;
            if (ch.y - row_y).abs() <= y_tol {
                row.push(ch);
                placed = true;
                break;
            }
        }
        if !placed {
            rows.push(vec![ch]);
        }
    }

    rows.sort_by(|a, b| {
        let ay = a.iter().map(|c| c.y).sum::<f32>() / a.len() as f32;
        let by = b.iter().map(|c| c.y).sum::<f32>() / b.len() as f32;
        by.partial_cmp(&ay).unwrap_or(std::cmp::Ordering::Equal)
    });
    for row in &mut rows {
        row.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
    }
    rows
}

fn line_word_gap_threshold(line: &[CharWithOrigin]) -> f32 {
    let mut advances: Vec<f32> = Vec::new();
    for window in line.windows(2) {
        let delta = window[1].x - window[0].x;
        if delta > 0.0 {
            advances.push(delta);
        }
    }
    let median_advance = if advances.len() >= 3 {
        advances.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        advances[advances.len() / 2]
    } else {
        let x_min = line.iter().map(|c| c.x).fold(f32::MAX, f32::min);
        let x_max = line.iter().map(|c| c.x).fold(f32::MIN, f32::max);
        ((x_max - x_min) / line.len().max(1) as f32).max(3.0)
    };
    (median_advance * 2.5).max(4.0)
}

fn line_bbox(line: &[CharWithOrigin], y_tol: f32) -> [f32; 4] {
    let x0 = line.iter().map(|c| c.x).fold(f32::MAX, f32::min);
    let x1 = line.iter().map(|c| c.x).fold(f32::MIN, f32::max);
    let y0 = line.iter().map(|c| c.y).fold(f32::MAX, f32::min);
    let y1 = line.iter().map(|c| c.y).fold(f32::MIN, f32::max);
    let pad = y_tol * 0.7;
    [x0, y0 - pad, x1, y1 + pad]
}

/// Normalize whitespace artifacts introduced by PDF text matrices without
/// changing the source characters themselves.  Pdfium can expose a small
/// positive advance as a word gap after a page rotation, which yields text
/// such as `troubles .` or `High - level`.  Closing punctuation never needs a
/// leading space, and an ASCII hyphen between a multi-letter word and a
/// lowercase continuation is a compound-word join rather than a list/range
/// separator.  Keep the rule deliberately narrow so `A - B` remains spaced.
fn canonicalize_extracted_line_text(text: &str) -> String {
    let collapsed = expand_ligatures(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    let chars = collapsed.chars().collect::<Vec<_>>();
    let mut output = String::with_capacity(collapsed.len());
    let mut index = 0usize;

    while index < chars.len() {
        let ch = chars[index];
        if matches!(
            ch,
            '.' | ',' | ';' | ':' | '?' | '!' | '%' | ')' | ']' | '}'
        ) {
            while output.ends_with(' ') {
                output.pop();
            }
            output.push(ch);
            index += 1;
            continue;
        }

        if ch == '-' {
            let previous_word_len = output
                .trim_end()
                .chars()
                .rev()
                .take_while(|candidate| candidate.is_alphabetic())
                .count();
            let next = chars
                .iter()
                .skip(index + 1)
                .copied()
                .find(|candidate| !candidate.is_whitespace());
            if previous_word_len >= 2 && next.is_some_and(|candidate| candidate.is_lowercase()) {
                while output.ends_with(' ') {
                    output.pop();
                }
                output.push('-');
                index += 1;
                while index < chars.len() && chars[index].is_whitespace() {
                    index += 1;
                }
                continue;
            }
        }

        output.push(ch);
        index += 1;
    }

    output
}

pub(crate) fn expand_ligatures(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{FB00}' => out.push_str("ff"),
            '\u{FB01}' => out.push_str("fi"),
            '\u{FB02}' => out.push_str("fl"),
            '\u{FB03}' => out.push_str("ffi"),
            '\u{FB04}' => out.push_str("ffl"),
            '\u{FB05}' | '\u{FB06}' => out.push_str("st"),
            _ => out.push(ch),
        }
    }
    out
}

/// Stand-in that shields a real spaced dash from hyphen re-joining.
const SPACED_DASH: char = '\u{1}';

/// A `-` next to a space character from the content stream is a dash or
/// suspended hyphen (`cities - especially`, `short- and`), not a compound split by positional gaps.
fn is_spaced_dash(line: &[CharWithOrigin], index: usize) -> bool {
    let real_space = |c: &CharWithOrigin| c.ch == ' ' && !c.generated;
    line[index].ch == '-'
        && index > 0
        && (real_space(&line[index - 1]) || line.get(index + 1).is_some_and(real_space))
}

fn line_split_gap(line: &[CharWithOrigin], split_x: f32) -> Option<f32> {
    let left = line.iter().rev().find(|ch| ch.x < split_x)?;
    let right = line.iter().find(|ch| ch.x >= split_x)?;
    Some((right.x - left.x).max(0.0))
}

/// Split one physical text row into independent horizontal runs.  PDF text
/// extraction keeps every glyph on its own baseline, so a row can contain a
/// table spanning columns 0-1 and a separate column-2 paragraph at the same
/// y-coordinate.  Treating the row as one string silently interleaves those
/// streams.  A run boundary must be materially wider than ordinary word
/// spacing; the floor keeps wide letter spacing (and synthetic fixtures) from
/// splitting every word.
fn split_row_into_fragments(row: &[CharWithOrigin]) -> Vec<RowFragment> {
    if row.is_empty() {
        return Vec::new();
    }
    let mut sorted = row.to_vec();
    sorted.sort_by(|left, right| {
        left.x
            .total_cmp(&right.x)
            .then_with(|| left.y.total_cmp(&right.y))
    });
    // The widest normal word gap in the source corpus is still below ~18pt;
    // column gutters are generally 24pt or wider. Cap the adaptive threshold
    // so a row with a 30--40pt table/prose separation is split even when its
    // median advance is inflated by justified text or cell spacing.
    let gap_threshold = (line_word_gap_threshold(&sorted) * 1.35)
        .max(16.0)
        .min(24.0);
    let mut fragments = Vec::<Vec<CharWithOrigin>>::new();
    let mut current: Vec<CharWithOrigin> = Vec::new();
    for ch in sorted {
        if let Some(previous) = current.last() {
            let gap = ch.x - previous.x;
            // A question/option marker is frequently separated from its stem
            // by a deliberate 18--22pt hanging indent (`1  Fishbourne...`,
            // `A  changing...`). It is still one physical run. Keep this
            // short marker prefix together; independent columns are wider and
            // have a non-marker left fragment, so they continue to split.
            let keep_inline_marker = gap <= 24.0 && fragment_is_inline_marker(&current);
            if gap > gap_threshold && !keep_inline_marker {
                fragments.push(std::mem::take(&mut current));
            }
        }
        current.push(ch);
    }
    if !current.is_empty() {
        fragments.push(current);
    }
    fragments
        .into_iter()
        .map(|chars| RowFragment {
            chars,
            column_span: Vec::new(),
        })
        .collect()
}

fn fragment_is_inline_marker(chars: &[CharWithOrigin]) -> bool {
    let raw_text = chars.iter().map(|ch| ch.ch).collect::<String>();
    let text = raw_text.trim().trim_end_matches(['.', ')', ':']).trim();
    (!text.is_empty() && text.len() <= 4)
        && (text.chars().all(|ch| ch.is_ascii_digit())
            || text.chars().count() == 1 && text.chars().all(|ch| ch.is_ascii_alphabetic()))
}

/// Infer the atomic columns occupied by a horizontal run.  Crossing a gutter
/// is sufficient to mark a partial span; no run is promoted to full-width just
/// because the surrounding section has three columns.  Full-width banners are
/// handled by the caller's stronger row-level continuity predicate.
fn row_fragment_column_span(fragment: &[CharWithOrigin], gutters: &[f32]) -> Vec<u8> {
    if fragment.is_empty() {
        return Vec::new();
    }
    let x_min = fragment.iter().map(|ch| ch.x).fold(f32::MAX, f32::min);
    let x_max = fragment.iter().map(|ch| ch.x).fold(f32::MIN, f32::max);
    let first = gutters.iter().filter(|gutter| x_max >= **gutter).count();
    let last = gutters.iter().filter(|gutter| x_min >= **gutter).count();
    if gutters.is_empty() {
        return vec![0];
    }
    let start = last.min(gutters.len());
    let end = first.min(gutters.len());
    if start <= end {
        (start..=end).map(|column| column as u8).collect()
    } else {
        vec![start.min(gutters.len()) as u8]
    }
}

/// A row containing a partial span and an independent run must never be
/// classified as a full-width banner.  For example, the first page of a
/// two-column article can place a table across the left/middle area while a
/// prose column starts to its right on the same baseline.  The old banner
/// predicate only measured the aggregate row gap and consequently consumed
/// both streams into one single-column block.
fn row_has_partial_span_with_independent_run(row: &[CharWithOrigin], gutters: &[f32]) -> bool {
    if gutters.is_empty() {
        return false;
    }
    let fragments = split_row_into_fragments(row);
    if fragments.len() < 2 {
        return false;
    }
    let spans = fragments
        .iter()
        .map(|fragment| row_fragment_column_span(&fragment.chars, gutters))
        .collect::<Vec<_>>();
    spans.iter().any(|span| span.len() > 1) && spans.iter().any(|span| span.len() == 1)
}

/// Detect a band that is genuinely one continuous full-width stream. This is
/// used only while propagating a stable multi-column gutter into sparse bands;
/// unlike the aggregate banner heuristic it cannot be fooled by a partial
/// table run plus a right-column paragraph on the same baseline.
fn band_is_predominantly_full_width_stream(chars: &[CharWithOrigin], gutters: &[f32]) -> bool {
    if gutters.is_empty() {
        return false;
    }
    let rows = build_raw_rows(chars, estimate_y_tolerance(chars));
    if rows.is_empty() {
        return false;
    }
    let full_rows = rows
        .iter()
        .filter(|row| {
            let fragments = split_row_into_fragments(row);
            fragments.len() == 1
                && row_fragment_column_span(&fragments[0].chars, gutters).len() == gutters.len() + 1
        })
        .count();
    full_rows * 2 >= rows.len()
}

fn is_full_width_banner_row(
    line: &[CharWithOrigin],
    split_x: f32,
    x_min_global: f32,
    x_max_global: f32,
) -> bool {
    if line.len() < 4 {
        return false;
    }
    let page_x_span = (x_max_global - x_min_global).max(1.0);
    let left_count = line.iter().filter(|ch| ch.x < split_x).count();
    let right_count = line.len().saturating_sub(left_count);
    if left_count > 0 && right_count > 0 {
        let split_gap = line_split_gap(line, split_x).unwrap_or(page_x_span);
        // Keep the crossing-gap threshold tied to typography rather than a
        // percentage of the page width. A compact two-column gutter can be
        // only ~18pt; treating that as a continuous banner line would merge
        // both columns before the geometry splitter gets a chance to bucket
        // them. Centered banners still have a normal word gap here.
        let max_continuous_gap = line_word_gap_threshold(line).max(14.0).min(16.0);
        // A row can have a short literal gap even though it is two independent
        // column lines (a long left question ending just before an option in
        // the right column). Preserve the split when both sides start from
        // their respective column edges. Centered banners start near the
        // middle of the page and therefore do not satisfy this geometry.
        let left_start = line
            .iter()
            .filter(|ch| ch.x < split_x)
            .map(|ch| ch.x)
            .fold(f32::MAX, f32::min);
        let right_start = line
            .iter()
            .filter(|ch| ch.x >= split_x)
            .map(|ch| ch.x)
            .fold(f32::MAX, f32::min);
        // A reflowed two-column PDF can place a long left-column line right up
        // against the next column's first glyph. In that case the right glyph
        // starts only a few points after the gutter (the nominal 18pt gutter
        // is consumed by the left line's final word). Treat this as two
        // independent column starts when the left side is page-edge anchored
        // and substantial enough to be a real text line. The old lower bound
        // (`split + 2%`) rejected this exact geometry and classified it as a
        // full-width banner.
        let right_column_edge_offset = right_start - split_x;
        let left_last_char = line
            .iter()
            .filter(|ch| ch.x < split_x && !ch.ch.is_whitespace())
            .max_by(|a, b| a.x.total_cmp(&b.x))
            .map(|ch| ch.ch);
        let mut right_chars = line
            .iter()
            .filter(|ch| ch.x >= split_x && !ch.ch.is_whitespace())
            .copied()
            .collect::<Vec<_>>();
        right_chars.sort_by(|a, b| a.x.total_cmp(&b.x));
        let right_first_char = right_chars.first().map(|ch| ch.ch);
        let right_lowercase_prefix_len = right_chars
            .iter()
            .take_while(|ch| ch.ch.is_ascii_lowercase())
            .count();
        let right_prefix_is_option_tail = right_lowercase_prefix_len > 0
            && right_chars
                .iter()
                .nth(right_lowercase_prefix_len)
                .is_some_and(|ch| ch.ch.is_ascii_uppercase())
            && right_lowercase_prefix_len <= 3;
        // A word may be physically split across a compact gutter (`Ques` +
        // `tions`, or `Ne` + `il`). Treat that as one continuous row when the
        // next fragment is long enough to be a word continuation. A short
        // lowercase prefix followed by an uppercase option label (`n C`) is
        // deliberately excluded; that is a question/option boundary and is
        // repaired after column assignment instead.
        let split_word_continuation = left_last_char.is_some_and(|ch| ch.is_ascii_lowercase())
            && right_first_char.is_some_and(|ch| ch.is_ascii_lowercase())
            && right_lowercase_prefix_len > 0
            && !right_prefix_is_option_tail
            && split_gap <= max_continuous_gap;
        let split_number_continuation = left_last_char.is_some_and(|ch| ch.is_ascii_digit())
            && right_first_char.is_some_and(|ch| ch.is_ascii_digit())
            && split_gap <= max_continuous_gap;
        let independent_column_starts = left_start <= x_min_global + page_x_span * 0.12
            && right_column_edge_offset >= -1.0
            && right_column_edge_offset <= 5.0
            && left_count >= 20;
        if independent_column_starts {
            return false;
        }
        if split_word_continuation || split_number_continuation {
            return true;
        }
        return split_gap <= max_continuous_gap.max(14.0);
    }

    let bbox = line_bbox(line, estimate_y_tolerance(line));
    let width = bbox[2] - bbox[0];
    let center = (bbox[0] + bbox[2]) * 0.5;
    let center_diff = (center - split_x).abs();
    center_diff <= page_x_span * 0.07
        && width >= page_x_span * 0.10
        && width <= page_x_span * 0.42
        && bbox[0] >= split_x - page_x_span * 0.24
        && bbox[2] <= split_x + page_x_span * 0.24
}

/// Three-column variant of [`is_full_width_banner_row`]. The two-column
/// predicate intentionally treats a line whose right run starts immediately
/// after the gutter as two independent columns. That is correct for a narrow
/// two-column question layout, but rejects a genuinely continuous banner when
/// the same rule is applied independently to both gutters. For an N-column
/// section, require continuity across every gutter instead: a partial table
/// spanning columns 0-1 beside an unrelated run in column 2 has a large break
/// at the second gutter and therefore does not become a full-width block.
fn is_full_width_banner_row_across_gutters(
    line: &[CharWithOrigin],
    gutters: &[f32],
    x_min_global: f32,
    x_max_global: f32,
) -> bool {
    if line.len() < 4 || gutters.is_empty() {
        return false;
    }
    let page_x_span = (x_max_global - x_min_global).max(1.0);
    let line_x_min = line.iter().map(|ch| ch.x).fold(f32::MAX, f32::min);
    let line_x_max = line.iter().map(|ch| ch.x).fold(f32::MIN, f32::max);
    // A line that reaches every gutter but occupies only a tiny fragment of
    // the page is an ordinary column line, not a page-spanning banner. Keep
    // this lower bound looser than the centered two-column heuristic because
    // headings are often inset from the page margins.
    if line_x_max - line_x_min < page_x_span * 0.30 {
        return false;
    }
    gutters.iter().all(|&split_x| {
        let left_count = line.iter().filter(|ch| ch.x < split_x).count();
        let right_count = line.iter().filter(|ch| ch.x >= split_x).count();
        if left_count == 0 || right_count == 0 {
            return false;
        }
        // At a real continuous line, the physical gap at the gutter is no
        // larger than an ordinary word gap. An independent column opening (or
        // a partial span followed by a right-side paragraph) leaves a much
        // larger gap and is kept in separate column buckets.
        let gap = line_split_gap(line, split_x).unwrap_or(f32::MAX);
        gap <= line_word_gap_threshold(line).max(14.0).min(18.0)
    })
}

/// Repair a word that was physically split at a narrow column boundary.
///
/// The safe legacy case is an option label following the final letter of a
/// question (`a` + `n C ...`). Move only that short lowercase prefix back to
/// the left row. Lowercase text alone is ambiguous and remains untouched
/// unless the dominant-edge repair below can prove its source ownership.
fn repair_cross_column_word_prefix(
    left: &mut Vec<CharWithOrigin>,
    right: &mut Vec<CharWithOrigin>,
    split_x: f32,
) {
    if left.is_empty() || right.is_empty() {
        return;
    }
    left.sort_by(|a, b| a.x.total_cmp(&b.x));
    right.sort_by(|a, b| a.x.total_cmp(&b.x));
    let left_last = left.last().copied();
    let right_first = right.first().copied();
    let (Some(left_last), Some(right_first)) = (left_last, right_first) else {
        return;
    };
    if !left_last.ch.is_ascii_alphabetic()
        || right_first.x - split_x < -1.0
        || right_first.x - split_x > 5.0
        || right_first.x - left_last.x > 14.0
    {
        return;
    }

    // Keep this legacy repair to the unambiguous option-tail shape (`n C`).
    // Ordinary lowercase text, including a short all-lowercase right-column
    // opening, is not sufficient evidence by itself. Longer source spans such
    // as `from price` and whitespace-bearing `e time therapies` are handled
    // below only after a repeated physical right edge has been established.
    let lowercase_prefix_len = right
        .iter()
        .enumerate()
        .take_while(|(index, ch)| {
            if !ch.ch.is_ascii_lowercase() {
                return false;
            }
            if *index == 0 {
                return true;
            }
            ch.x - right[*index - 1].x <= 14.0
        })
        .count();
    if lowercase_prefix_len == 0 || lowercase_prefix_len > 3 {
        return;
    }
    let is_option_tail = right
        .get(lowercase_prefix_len)
        .is_some_and(|ch| ch.ch.is_ascii_uppercase());
    if !is_option_tail {
        return;
    }
    let moved = right.drain(..lowercase_prefix_len).collect::<Vec<_>>();
    left.extend(moved);
    left.sort_by(|a, b| a.x.total_cmp(&b.x));
}

/// Find the repeated physical start of the right column within one layout
/// segment. The histogram gutter can be pulled left when a few long left
/// lines enter the otherwise empty gutter. A true right-column edge is more
/// stable: it recurs at (roughly) the same x on several independent rows.
///
/// Run starts, rather than just the first glyph to the right of `split_x`,
/// matter here. A source row can contain both a left-column spill (`from`) and
/// the real right-column text (`price ...`) separated by the remaining gutter.
fn dominant_right_column_edge(rows: &[Vec<CharWithOrigin>], split_x: f32) -> Option<f32> {
    #[derive(Clone, Copy)]
    struct EdgeCluster {
        x_sum: f32,
        row_count: usize,
        last_row: usize,
    }

    let mut candidates = Vec::<(usize, f32)>::new();
    for (row_index, row) in rows.iter().enumerate() {
        let mut glyphs = row
            .iter()
            .copied()
            .filter(|ch| !ch.ch.is_whitespace())
            .collect::<Vec<_>>();
        glyphs.sort_by(|a, b| a.x.total_cmp(&b.x));
        if glyphs.is_empty() {
            continue;
        }
        let run_gap = line_word_gap_threshold(&glyphs).max(14.0);
        for (index, ch) in glyphs.iter().enumerate() {
            if ch.x < split_x {
                continue;
            }
            let starts_run =
                index == 0 || glyphs[index - 1].x < split_x || ch.x - glyphs[index - 1].x > run_gap;
            if starts_run {
                candidates.push((row_index, ch.x));
            }
        }
    }
    if candidates.is_empty() {
        return None;
    }

    candidates.sort_by(|left, right| left.1.total_cmp(&right.1));
    let mut clusters = Vec::<EdgeCluster>::new();
    for (row_index, x) in candidates {
        let matching = clusters.iter_mut().find(|cluster| {
            let center = cluster.x_sum / cluster.row_count as f32;
            (center - x).abs() <= 6.0
        });
        if let Some(cluster) = matching {
            // Count each physical row at most once in a cluster.
            if cluster.last_row != row_index {
                cluster.x_sum += x;
                cluster.row_count += 1;
                cluster.last_row = row_index;
            }
        } else {
            clusters.push(EdgeCluster {
                x_sum: x,
                row_count: 1,
                last_row: row_index,
            });
        }
    }

    clusters
        .into_iter()
        .filter(|cluster| {
            let center = cluster.x_sum / cluster.row_count as f32;
            center - split_x >= 16.0
                && cluster.row_count >= 3
                && cluster.row_count * 3 >= rows.len().max(1)
        })
        .max_by(|left, right| {
            left.row_count.cmp(&right.row_count).then_with(|| {
                let left_x = left.x_sum / left.row_count as f32;
                let right_x = right.x_sum / right.row_count as f32;
                left_x.total_cmp(&right_x)
            })
        })
        .map(|cluster| cluster.x_sum / cluster.row_count as f32)
}

/// Reattach a left-column tail that the histogram gutter stranded in the
/// right bucket. This deliberately requires three independent facts:
///
/// 1. a repeated right-column edge was established by other rows;
/// 2. this row has real text at that edge as well as a prefix before it; and
/// 3. that prefix is physically continuous with the left-column row.
///
/// The conjunction is what keeps genuine right-column openings such as
/// `in contrast ...` or a standalone `map` in the right column: without a
/// second run at the dominant edge they are never moved. Whitespace glyphs
/// are retained with the moved source span, so the repair works with pdfium
/// text layers that explicitly emit spaces.
fn repair_cross_column_prefix_before_dominant_edge(
    left: &mut Vec<CharWithOrigin>,
    right: &mut Vec<CharWithOrigin>,
    split_x: f32,
    dominant_edge: f32,
) {
    if left.is_empty() || right.is_empty() || dominant_edge - split_x < 16.0 {
        return;
    }
    left.sort_by(|a, b| a.x.total_cmp(&b.x));
    right.sort_by(|a, b| a.x.total_cmp(&b.x));

    let edge_floor = dominant_edge - 8.0;
    let Some(left_last) = left.iter().rev().find(|ch| !ch.ch.is_whitespace()) else {
        return;
    };
    let Some(prefix_first) = right
        .iter()
        .find(|ch| !ch.ch.is_whitespace() && ch.x < edge_floor)
    else {
        return;
    };
    let right_glyphs = right
        .iter()
        .copied()
        .filter(|ch| !ch.ch.is_whitespace())
        .collect::<Vec<_>>();
    if let Some(edge_run_index) = right_glyphs.iter().position(|ch| ch.x >= edge_floor) {
        if edge_run_index == 0 {
            return;
        }
        let run_gap = line_word_gap_threshold(&right_glyphs).max(14.0);
        if right_glyphs[edge_run_index].x - right_glyphs[edge_run_index - 1].x <= run_gap {
            return;
        }
    } else if right_glyphs.len() > 3 {
        // A very short row can consist solely of a stranded word tail (`Ne`
        // + `il`). Once a repeated real right edge is known, up to three
        // source-continuous glyphs entirely inside the gutter are not a real
        // right-column opening. Longer text still needs a second run at the
        // dominant edge as corroborating evidence.
        return;
    }

    let mut combined = left.clone();
    combined.extend(right.iter().copied().filter(|ch| ch.x < edge_floor));
    combined.sort_by(|a, b| a.x.total_cmp(&b.x));
    let continuity_limit = line_word_gap_threshold(&combined).max(14.0).min(16.0);
    if prefix_first.x - left_last.x > continuity_limit {
        return;
    }

    let mut moved = Vec::new();
    let mut retained = Vec::new();
    for ch in right.drain(..) {
        if ch.x < edge_floor {
            moved.push(ch);
        } else {
            retained.push(ch);
        }
    }
    if !moved.iter().any(|ch| !ch.ch.is_whitespace()) {
        *right = retained;
        return;
    }
    left.extend(moved);
    left.sort_by(|a, b| a.x.total_cmp(&b.x));
    *right = retained;
}

fn band_looks_like_full_width_banner(
    chars: &[CharWithOrigin],
    split_x: f32,
    x_min_global: f32,
    x_max_global: f32,
) -> bool {
    let rows = build_raw_rows(chars, estimate_y_tolerance(chars));
    if rows.is_empty() {
        return false;
    }
    // Previously this hard-capped at <= 3 rows, which made multi-line centered
    // banners (e.g. 4-6 line figure captions or section titles spanning a
    // gutter) fail. Now judge by the banner-row RATIO: a band is a banner band
    // when at least half of its rows look full-width. A guard against a very
    // long band that just happens to be all prose is the row-level check
    // inside `is_full_width_banner_row` (centered + narrow width).
    let banner_rows = rows
        .iter()
        .filter(|row| is_full_width_banner_row(row, split_x, x_min_global, x_max_global))
        .count();
    banner_rows * 2 >= rows.len()
}

/// Return whether a gutter is backed by repeated independent text runs. This
/// is deliberately row-based rather than histogram-based: a table spanning
/// adjacent columns may fill the horizontal valley even though a separate
/// article column repeatedly begins after the same physical gutter.
fn gutter_has_repeated_independent_runs(chars: &[CharWithOrigin], split_x: f32) -> bool {
    let rows = build_raw_rows(chars, estimate_y_tolerance(chars));
    let mut right_starts = Vec::<f32>::new();
    let mut left_supported_rows = 0usize;
    for row in rows {
        let left_count = row.iter().filter(|ch| ch.x < split_x).count();
        let right_count = row.len().saturating_sub(left_count);
        if left_count >= 4 {
            left_supported_rows += 1;
        }
        if right_count < 4 {
            continue;
        }
        // A genuine adjacent column has a repeatable left edge a little to
        // the right of the gutter. This remains valid when the left stream
        // is a table with irregular cell widths, where the gap at the split
        // itself is not stable enough to use as the sole signal.
        if let Some(right_start) = row
            .iter()
            .filter(|ch| !ch.ch.is_whitespace() && ch.x >= split_x)
            .map(|ch| ch.x)
            .min_by(|left, right| left.total_cmp(right))
        {
            if right_start - split_x >= 10.0 {
                right_starts.push(right_start);
            }
        }
    }
    if left_supported_rows < 2 || right_starts.len() < 2 {
        return false;
    }
    right_starts.sort_by(|left, right| left.total_cmp(right));
    let proven = right_starts.iter().enumerate().any(|(index, start)| {
        right_starts[index..]
            .iter()
            .filter(|candidate| (**candidate - *start).abs() <= 12.0)
            .count()
            >= 2
    });
    proven
}

fn detect_column_split_x(
    chars: &[CharWithOrigin],
    x_min_global: f32,
    x_max_global: f32,
) -> Option<f32> {
    if chars.len() < 24 {
        return None;
    }
    let page_x_span = (x_max_global - x_min_global).max(1.0);
    let bin_width = 4.0;
    let bin_count = ((page_x_span / bin_width).ceil() as usize).max(1);
    let mut histogram = vec![0u32; bin_count];
    for ch in chars {
        let idx = (((ch.x - x_min_global) / bin_width).floor() as usize).min(bin_count - 1);
        histogram[idx] += 1;
    }
    let lo = (bin_count as f32 * 0.2) as usize;
    let hi = (bin_count as f32 * 0.8) as usize;
    if lo >= hi {
        return None;
    }
    let mut best_gutter_lo = 0usize;
    let mut best_gutter_len = 0usize;
    let mut run_lo = lo;
    let mut run_len = 0usize;
    for index in lo..hi {
        if histogram[index] <= 2 {
            if run_len == 0 {
                run_lo = index;
            }
            run_len += 1;
            if run_len > best_gutter_len {
                best_gutter_len = run_len;
                best_gutter_lo = run_lo;
            }
        } else {
            run_len = 0;
        }
    }
    let min_gutter_width = (page_x_span * 0.10).max(28.0);
    let min_gutter_bins = ((min_gutter_width / bin_width).ceil() as usize).max(4);
    // A narrow gutter can still be a real column boundary when it repeats on
    // the same baseline across several rows. Keep the old page-span minimum
    // for ordinary layouts, but allow a >=16pt candidate through to the row
    // evidence check below. This avoids manufacturing a split from one wide
    // word gap while supporting compact two-column question sheets.
    let narrow_gutter_min_width = 16.0;
    let narrow_gutter_min_bins = (narrow_gutter_min_width / bin_width).ceil() as usize;
    let is_narrow_candidate =
        best_gutter_len >= narrow_gutter_min_bins && best_gutter_len < min_gutter_bins;
    if best_gutter_len < min_gutter_bins && !is_narrow_candidate {
        return None;
    }
    let gutter_mid_bin = best_gutter_lo + best_gutter_len / 2;
    let split_x = x_min_global + gutter_mid_bin as f32 * bin_width;
    let left_count = chars.iter().filter(|ch| ch.x < split_x).count();
    let right_count = chars.len().saturating_sub(left_count);
    let min_side_chars = ((chars.len() as f32 * 0.18).ceil() as usize).max(6);
    if left_count < min_side_chars || right_count < min_side_chars {
        return None;
    }
    let y_tol = estimate_y_tolerance(chars);
    let mut sorted = chars.to_vec();
    sorted.sort_by(|a, b| {
        b.y.partial_cmp(&a.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
    });
    let mut rows: Vec<(f32, usize, bool, bool)> = Vec::new();
    for ch in sorted {
        let mut placed = false;
        for row in rows.iter_mut().rev().take(4) {
            if (ch.y - row.0).abs() <= y_tol {
                row.0 = (row.0 * row.1 as f32 + ch.y) / (row.1 as f32 + 1.0);
                row.1 += 1;
                if ch.x < split_x {
                    row.2 = true;
                } else {
                    row.3 = true;
                }
                placed = true;
                break;
            }
        }
        if !placed {
            rows.push((ch.y, 1, ch.x < split_x, ch.x >= split_x));
        }
    }
    // Reject the candidate gutter when too many rows straddle split_x with
    // only a SMALL gap at that x — that pattern means split_x is an
    // intra-line word gap, not a column separator. But rows that straddle
    // split_x with a LARGE gap (a real column gutter crossing one line, which
    // happens in 3-column layouts where each row naturally spans the first
    // gutter) are fine and must NOT cause rejection. This generalises the
    // old "rows_with_both_sides * 3 >= rows.len() * 2" heuristic, which
    // incorrectly rejected 3-column layouts.
    let mut straddle_with_small_gap = 0usize;
    let mut straddle_rows = 0usize;
    let mut repeated_large_gap = 0usize;
    let mut left_supported_rows = 0usize;
    let mut right_supported_rows = 0usize;
    let small_gap_threshold = if is_narrow_candidate {
        // A compact gutter is deliberately below the old page-span-derived
        // threshold. Ordinary word spaces remain below this fixed bound.
        14.0
    } else {
        page_x_span * 0.035
    };
    for row in &rows {
        let has_left = row.2;
        let has_right = row.3;
        // Reconstruct this row's chars (sorted by x) both to count repeated
        // vertical support on each side and, for crossing rows, to measure the
        // gap at split_x. line_split_gap assumes an x-sorted line.
        let mut row_chars: Vec<CharWithOrigin> = chars
            .iter()
            .copied()
            .filter(|ch| (ch.y - row.0).abs() <= y_tol)
            .collect();
        row_chars.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
        let left_chars = row_chars.iter().filter(|ch| ch.x < split_x).count();
        let right_chars = row_chars.len().saturating_sub(left_chars);
        if left_chars >= 4 {
            left_supported_rows += 1;
        }
        if right_chars >= 4 {
            right_supported_rows += 1;
        }
        if !(has_left && has_right) {
            continue;
        }
        if left_chars < 4 || right_chars < 4 {
            continue;
        }
        straddle_rows += 1;
        let gap_at_split = line_split_gap(&row_chars, split_x).unwrap_or(page_x_span);
        if gap_at_split <= small_gap_threshold.max(14.0) {
            straddle_with_small_gap += 1;
        }
        // Require a gap materially larger than a normal inter-word space for
        // the narrow-candidate path. The repeated x-position plus this
        // per-row gap evidence is what distinguishes a compact gutter from a
        // paragraph whose words happen to leave one large space.
        let row_gap_threshold = (line_word_gap_threshold(&row_chars) * 1.15).max(14.0);
        if gap_at_split >= row_gap_threshold {
            repeated_large_gap += 1;
        }
    }
    // Character totals alone are not column evidence: one long instruction
    // row can put dozens of glyphs on the otherwise empty side of a candidate
    // while all table rows remain on the left. Require at least two distinct
    // baselines with substantive text on each side. This intentionally favors
    // a source-preserving single flow when there is not enough geometry to
    // prove a second column.
    if left_supported_rows < 2 || right_supported_rows < 2 {
        return None;
    }
    if is_narrow_candidate && (straddle_rows < 3 || repeated_large_gap * 3 < straddle_rows * 2) {
        return None;
    }
    // Judge word-gap evidence against the rows that actually CROSS the
    // candidate, not every row in the band. A single-column completion block
    // often has several short table rows plus two long control/answer rows;
    // using all rows as the denominator let the repeated word gap in those
    // long rows masquerade as a gutter (the checked-in complex fixture became
    // three columns). Two or more crossing rows whose split gaps are mostly
    // ordinary word spaces are affirmative evidence that this is continuous
    // text. A lone crossing row is left to the banner logic so a centered
    // heading does not erase a real surrounding column layout.
    if straddle_rows >= 2 && straddle_with_small_gap * 3 >= straddle_rows * 2 {
        return None;
    }
    Some(split_x)
}

/// Detect ALL column gutters on a character set by recursively finding the
/// deepest histogram valley, then re-running the search on the left and right
/// sub-ranges. Returns a sorted list of gutter x-coordinates. Empty = single
/// column; length 1 = two columns; length 2 = three columns.
///
/// The recursion stops when a sub-range has too few characters or the found
/// gutter falls outside the central 20%-80% band of that sub-range (i.e. the
/// sub-range is a single column).
fn detect_column_gutters(chars: &[CharWithOrigin], x_min: f32, x_max: f32) -> Vec<f32> {
    // A single text row does not contain enough vertical evidence to
    // distinguish real column gutters from ordinary word spacing. Let the
    // surrounding layout section provide the column hint for sparse edge
    // bands instead of manufacturing gutters from one line.
    if build_raw_rows(chars, estimate_y_tolerance(chars)).len() < 2 {
        return Vec::new();
    }
    let mut gutters = Vec::new();
    detect_column_gutters_recursive(chars, x_min, x_max, &mut gutters, 0);
    gutters.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    gutters.dedup_by(|a, b| (*a - *b).abs() < 4.0);
    gutters
}

fn detect_column_gutters_recursive(
    chars: &[CharWithOrigin],
    x_min: f32,
    x_max: f32,
    gutters: &mut Vec<f32>,
    depth: u8,
) {
    // Cap recursion: at most 2 gutters => 3 columns.
    if depth >= 2 || gutters.len() >= 2 || chars.len() < 24 {
        return;
    }
    let Some(split_x) = detect_column_split_x(chars, x_min, x_max) else {
        return;
    };
    gutters.push(split_x);
    // Recurse into left and right sub-ranges relative to this gutter.
    let left: Vec<CharWithOrigin> = chars.iter().copied().filter(|ch| ch.x < split_x).collect();
    let right: Vec<CharWithOrigin> = chars.iter().copied().filter(|ch| ch.x >= split_x).collect();
    if !left.is_empty() && gutters.len() < 2 {
        detect_column_gutters_recursive(&left, x_min, split_x, gutters, depth + 1);
    }
    if !right.is_empty() && gutters.len() < 2 {
        detect_column_gutters_recursive(&right, split_x, x_max, gutters, depth + 1);
    }
}

/// Return whether an apparent middle column is only a continuation of text
/// that crossed the first gutter. A genuine middle column starts materially
/// inside its bucket; a false recursive split has its first glyph almost on
/// the candidate gutter in repeated rows.
fn middle_bucket_is_gutter_continuation(
    rows: &[Vec<CharWithOrigin>],
    first_split: f32,
    second_split: f32,
) -> bool {
    let mut middle_rows = 0usize;
    let mut near_gutter_rows = 0usize;
    let mut typographically_continuous_rows = 0usize;
    for row in rows {
        let middle = row
            .iter()
            .filter(|ch| ch.x >= first_split && ch.x < second_split)
            .collect::<Vec<_>>();
        if middle.len() < 4 {
            continue;
        }
        middle_rows += 1;
        let middle_start = middle.iter().map(|ch| ch.x).fold(f32::MAX, f32::min);
        if middle_start - first_split <= 8.0 {
            near_gutter_rows += 1;
            // Starting close to the detected split is not sufficient evidence
            // that this bucket is a stranded tail. Compact real columns can
            // start immediately after a narrow gutter as well. Require the
            // preceding glyph on the same baseline to be separated by no more
            // than an ordinary word gap; a stable, wider separation is direct
            // evidence for an independent middle column.
            if let Some(split_gap) = line_split_gap(row, first_split) {
                if split_gap <= line_word_gap_threshold(row) {
                    typographically_continuous_rows += 1;
                }
            }
        }
    }
    middle_rows >= 2
        && near_gutter_rows * 3 >= middle_rows * 2
        && typographically_continuous_rows * 3 >= middle_rows * 2
}

/// Decide whether moving a sparse edge band's gutter rightward only returns
/// source-continuous text tails to the left column. The adjacent band must
/// establish a repeated physical right-column edge, and every glyph whose
/// owner would change must continue a same-baseline left run. Genuine shifted
/// two-column panels fail this proof and retain their own gutter.
fn sparse_edge_ownership_changes_are_left_continuations(
    band_chars: &[CharWithOrigin],
    current_split: f32,
    adjacent_split: f32,
    adjacent_chars: &[CharWithOrigin],
) -> bool {
    if current_split >= adjacent_split {
        return false;
    }
    let adjacent_rows = build_raw_rows(adjacent_chars, estimate_y_tolerance(adjacent_chars));
    let Some(dominant_edge) = dominant_right_column_edge(&adjacent_rows, adjacent_split) else {
        return false;
    };
    if dominant_edge <= adjacent_split {
        return false;
    }

    let rows = build_raw_rows(band_chars, estimate_y_tolerance(band_chars));
    let mut changed_row_count = 0usize;
    for row in rows {
        let mut glyphs = row
            .iter()
            .copied()
            .filter(|ch| !ch.ch.is_whitespace())
            .collect::<Vec<_>>();
        glyphs.sort_by(|left, right| left.x.total_cmp(&right.x));
        let changed = glyphs
            .iter()
            .copied()
            .filter(|ch| ch.x >= current_split && ch.x < adjacent_split)
            .collect::<Vec<_>>();
        if changed.is_empty() {
            continue;
        }
        changed_row_count += 1;
        if changed.iter().any(|ch| ch.x >= dominant_edge - 8.0) {
            return false;
        }
        let Some(left_last) = glyphs.iter().rev().find(|ch| ch.x < current_split).copied() else {
            return false;
        };
        let continuity_limit = line_word_gap_threshold(&glyphs).max(14.0).min(16.0);
        if changed[0].x - left_last.x > continuity_limit {
            return false;
        }
    }
    changed_row_count > 0
}

fn detect_layout_sections(chars: &[CharWithOrigin]) -> Vec<LayoutSection> {
    if chars.is_empty() {
        return Vec::new();
    }
    #[derive(Clone)]
    struct BandHint {
        y_top: f32,
        y_bottom: f32,
        gutters: Vec<f32>,
        char_count: usize,
    }

    let x_min_global = chars.iter().map(|c| c.x).fold(f32::MAX, f32::min);
    let x_max_global = chars.iter().map(|c| c.x).fold(f32::MIN, f32::max);
    let y_min = chars.iter().map(|c| c.y).fold(f32::MAX, f32::min);
    let y_max = chars.iter().map(|c| c.y).fold(f32::MIN, f32::max);
    let page_x_span = (x_max_global - x_min_global).max(1.0);
    let band_ranges = adaptive_horizontal_band_ranges(chars, y_min, y_max);
    let mut bands = Vec::with_capacity(band_ranges.len());

    for (y_top, y_bottom) in band_ranges {
        let band_chars = chars
            .iter()
            .copied()
            .filter(|ch| ch.y <= y_top && ch.y > y_bottom)
            .collect::<Vec<_>>();
        bands.push(BandHint {
            y_top,
            y_bottom,
            gutters: detect_column_gutters(&band_chars, x_min_global, x_max_global),
            char_count: band_chars.len(),
        });
    }

    // A partial-width table/caption can erase one histogram valley for
    // several consecutive bands even though the surrounding page keeps the
    // same three atomic columns. Establish a three-column seed only when two
    // independently detected bands agree, then restore a missing gutter band
    // by band when repeated row gaps prove the independent runs. A genuine
    // wide two-column region crosses the missing gutter with ordinary word
    // spacing and therefore does not satisfy this proof.
    let gutter_tolerance = (page_x_span * 0.08).clamp(18.0, 44.0);
    let stable_three_column_gutters = bands
        .iter()
        .enumerate()
        .filter(|(_, band)| band.gutters.len() == 2)
        .filter(|(index, band)| {
            bands.iter().enumerate().any(|(other_index, other)| {
                other_index != *index
                    && other.gutters.len() == 2
                    && band
                        .gutters
                        .iter()
                        .zip(other.gutters.iter())
                        .all(|(left, right)| (left - right).abs() <= gutter_tolerance)
            })
        })
        .max_by_key(|(_, band)| band.char_count)
        .map(|(_, band)| band.gutters.clone());

    if let Some(stable_gutters) = stable_three_column_gutters {
        for band in &mut bands {
            if band.gutters.len() >= stable_gutters.len() {
                continue;
            }
            let band_chars = chars
                .iter()
                .copied()
                .filter(|ch| ch.y <= band.y_top && ch.y > band.y_bottom)
                .collect::<Vec<_>>();
            let existing_gutters_are_compatible = band.gutters.iter().all(|existing| {
                stable_gutters
                    .iter()
                    .any(|stable| (existing - stable).abs() <= gutter_tolerance)
            });
            if !existing_gutters_are_compatible
                || band_is_predominantly_full_width_stream(&band_chars, &stable_gutters)
            {
                continue;
            }
            let all_missing_gutters_are_proven = stable_gutters.iter().all(|stable| {
                band.gutters
                    .iter()
                    .any(|existing| (existing - stable).abs() <= gutter_tolerance)
                    || gutter_has_repeated_independent_runs(&band_chars, *stable)
            });
            if all_missing_gutters_are_proven {
                band.gutters = stable_gutters.clone();
            }
        }
    }

    // Fill empty bands between two bands that agree on their gutters, so a
    // sparse or text-heavy row that does not independently expose a histogram
    // valley does not split a continuous multi-column region in half. Only
    // fills when the surrounding gutters match (same column count and close
    // gutter x), and the band itself does not look like a full-width banner
    // crossing the gutter.
    if bands.len() >= 3 {
        for index in 1..bands.len() - 1 {
            if !bands[index].gutters.is_empty() {
                continue;
            }
            let prev = &bands[index - 1];
            let next = &bands[index + 1];
            if prev.gutters.len() != next.gutters.len() || prev.gutters.is_empty() {
                continue;
            }
            let gutters_close = prev
                .gutters
                .iter()
                .zip(next.gutters.iter())
                .all(|(l, r)| (l - r).abs() <= page_x_span * 0.08);
            if !gutters_close {
                continue;
            }
            let candidate_gutters: Vec<f32> = prev
                .gutters
                .iter()
                .zip(next.gutters.iter())
                .map(|(l, r)| (l + r) * 0.5)
                .collect();
            let band_chars = chars
                .iter()
                .copied()
                .filter(|ch| ch.y <= bands[index].y_top && ch.y > bands[index].y_bottom)
                .collect::<Vec<_>>();
            let looks_like_banner = candidate_gutters.first().is_some_and(|&split_x| {
                band_looks_like_full_width_banner(&band_chars, split_x, x_min_global, x_max_global)
            });
            if !looks_like_banner {
                bands[index].gutters = candidate_gutters;
            }
        }
    }

    // A section can end (or begin) with one sparse row that falls across the
    // fixed band boundary. Reuse the adjacent multi-column layout when that
    // row is not a centered/full-width banner; otherwise it would be treated
    // as a new single-column section or have word gaps mistaken for gutters.
    if bands.len() >= 2 {
        // Repair the lower edge first so a reliable upper band is not
        // overwritten by a misleading sparse lower-band candidate.
        for index in [bands.len() - 1, 0usize] {
            let band_chars = chars
                .iter()
                .copied()
                .filter(|ch| ch.y <= bands[index].y_top && ch.y > bands[index].y_bottom)
                .collect::<Vec<_>>();
            if build_raw_rows(&band_chars, estimate_y_tolerance(&band_chars)).len() > 6 {
                continue;
            }
            let neighbor_index = if index == 0 { 1 } else { bands.len() - 2 };
            let neighbor = &bands[neighbor_index];
            if neighbor.gutters.is_empty() {
                continue;
            }
            // A sparse edge band may expose a misleading gutter, but equal
            // column counts alone do not prove that it belongs to the same
            // layout. An inset panel can have two real columns whose gutter
            // is far from the adjacent two-column body. Replace an explicit
            // edge candidate only when the gutter positions are close AND
            // moving them would preserve every source glyph's column owner.
            // An empty edge band can still inherit an established layout;
            // that is the one-row continuation case this repair exists for.
            if !bands[index].gutters.is_empty() {
                if bands[index].gutters.len() != neighbor.gutters.len() {
                    continue;
                }
                let gutter_tolerance = (page_x_span * 0.04).clamp(12.0, 24.0);
                let gutters_close = bands[index]
                    .gutters
                    .iter()
                    .zip(neighbor.gutters.iter())
                    .all(|(edge, adjacent)| (edge - adjacent).abs() <= gutter_tolerance);
                let ownership_unchanged = band_chars
                    .iter()
                    .filter(|ch| !ch.ch.is_whitespace())
                    .all(|ch| {
                        let edge_owner = bands[index]
                            .gutters
                            .iter()
                            .filter(|&&gutter| ch.x >= gutter)
                            .count();
                        let adjacent_owner = neighbor
                            .gutters
                            .iter()
                            .filter(|&&gutter| ch.x >= gutter)
                            .count();
                        edge_owner == adjacent_owner
                    });
                let source_continuation_proves_inheritance =
                    if bands[index].gutters.len() == 1 && neighbor.gutters.len() == 1 {
                        let neighbor_chars = chars
                            .iter()
                            .copied()
                            .filter(|ch| ch.y <= neighbor.y_top && ch.y > neighbor.y_bottom)
                            .collect::<Vec<_>>();
                        sparse_edge_ownership_changes_are_left_continuations(
                            &band_chars,
                            bands[index].gutters[0],
                            neighbor.gutters[0],
                            &neighbor_chars,
                        )
                    } else {
                        false
                    };
                if !(gutters_close && ownership_unchanged)
                    && !source_continuation_proves_inheritance
                {
                    continue;
                }
            }
            let Some(&split_x) = neighbor.gutters.first() else {
                continue;
            };
            let looks_like_banner =
                band_looks_like_full_width_banner(&band_chars, split_x, x_min_global, x_max_global);
            if !looks_like_banner {
                bands[index].gutters = neighbor.gutters.clone();
            }
        }
    }

    extend_two_column_gutter(chars, &mut bands.iter_mut().map(|band| {
        (band.y_top, band.y_bottom, &mut band.gutters)
    }).collect::<Vec<_>>());

    // A recursive histogram split can create a fake middle column when a
    // long line continues a few points past the first candidate gutter. Only
    // collapse that extra gutter when repeated middle rows begin immediately
    // at the gutter; genuine three-column transitions have a real inset
    // middle-column start and remain untouched.
    if bands.len() >= 2 {
        for index in 0..bands.len() {
            if bands[index].gutters.len() != 2 {
                continue;
            }
            let neighbor_index = if index > 0 { index - 1 } else { 1 };
            let neighbor = &bands[neighbor_index];
            if neighbor.gutters.len() != 1 {
                continue;
            }
            let Some(&neighbor_split) = neighbor.gutters.first() else {
                continue;
            };
            let first_split = bands[index].gutters[0];
            let second_split = bands[index].gutters[1];
            if (second_split - neighbor_split).abs() > page_x_span * 0.08 {
                continue;
            }
            let band_chars = chars
                .iter()
                .copied()
                .filter(|ch| ch.y <= bands[index].y_top && ch.y > bands[index].y_bottom)
                .collect::<Vec<_>>();
            let rows = build_raw_rows(&band_chars, estimate_y_tolerance(&band_chars));
            if middle_bucket_is_gutter_continuation(&rows, first_split, second_split) {
                bands[index].gutters = neighbor.gutters.clone();
            }
        }
    }

    let mut sections = Vec::new();
    for band in bands.into_iter().filter(|band| band.char_count > 0) {
        let band_column_count = (band.gutters.len() + 1) as u8;
        let can_merge = sections.last().is_some_and(|current: &LayoutSection| {
            if current.column_count != band_column_count {
                return false;
            }
            if current.gutters.len() != band.gutters.len() {
                return false;
            }
            current
                .gutters
                .iter()
                .zip(band.gutters.iter())
                .all(|(l, r)| (l - r).abs() <= page_x_span * 0.08)
        });
        if can_merge {
            if let Some(current) = sections.last_mut() {
                current.y_bottom = band.y_bottom;
                for (current_gutter, band_gutter) in
                    current.gutters.iter_mut().zip(band.gutters.iter())
                {
                    *current_gutter = (*current_gutter + band_gutter) * 0.5;
                }
            }
            continue;
        }
        sections.push(LayoutSection {
            y_top: band.y_top,
            y_bottom: band.y_bottom,
            column_count: band_column_count,
            gutters: band.gutters,
        });
    }

    if sections.is_empty() {
        sections.push(LayoutSection {
            y_top: y_max,
            y_bottom: y_min - 0.5,
            column_count: 1,
            gutters: Vec::new(),
        });
    }
    sections
}

/// A band can lose its histogram valley (hanging indents, short lines) even
/// though the page keeps two columns. Where another band already found the
/// gutter, extend it to bands whose rows all leave that x blank, provided the
/// whole page proves the gutter: many rows with real text on both sides and
/// almost none drawn through it.
fn extend_two_column_gutter(
    chars: &[CharWithOrigin],
    bands: &mut [(f32, f32, &mut Vec<f32>)],
) {
    const MIN_ROWS: usize = 8;
    const MIN_SIDE_GLYPHS: usize = 8;
    let rows = build_raw_rows(chars, estimate_y_tolerance(chars));
    let crosses = |row: &[CharWithOrigin], x: f32| {
        row.iter()
            .filter(|c| !c.ch.is_whitespace())
            .any(|c| c.x <= x && x <= c.glyph_right.unwrap_or(c.x + 4.0))
    };
    let proven = |x: f32| {
        let support = rows
            .iter()
            .filter(|row| {
                let inked = row.iter().filter(|c| !c.ch.is_whitespace());
                let left = inked.clone().filter(|c| c.x < x).count();
                let right = inked.filter(|c| c.x >= x).count();
                left >= MIN_SIDE_GLYPHS && right >= MIN_SIDE_GLYPHS && !crosses(row, x)
            })
            .count();
        let crossing = rows.iter().filter(|row| crosses(row, x)).count();
        support >= MIN_ROWS && crossing * 10 <= rows.len()
    };
    // Candidate x: just left of where a detected right column starts.
    let candidate = bands
        .iter()
        .filter(|(_, _, gutters)| gutters.len() == 1)
        .flat_map(|(_, _, gutters)| [0.0f32, -6.0, 6.0, -12.0, 12.0].map(|d| gutters[0] + d))
        .find(|x| proven(*x));
    let Some(x) = candidate else {
        return;
    };
    for (y_top, y_bottom, gutters) in bands.iter_mut() {
        if !gutters.is_empty() {
            continue;
        }
        let clear = rows
            .iter()
            .filter(|row| row[0].y <= *y_top && row[0].y > *y_bottom)
            .all(|row| !crosses(row, x));
        if clear {
            gutters.push(x);
        }
    }
}

/// Build analysis bands whose boundaries fall between physical text rows.
///
/// The previous fixed 56-88pt grid was stable, but a layout transition could
/// land a few points either side of an arbitrary grid boundary. That mixed a
/// full-width heading with the first two-column rows, or split the final row
/// of an option bank into a different layout. Keep the same approximate band
/// size while snapping every cut to the strongest nearby inter-row gap.
fn adaptive_horizontal_band_ranges(
    chars: &[CharWithOrigin],
    y_min: f32,
    y_max: f32,
) -> Vec<(f32, f32)> {
    let y_span = (y_max - y_min).max(1.0);
    let target_height = (y_span / 10.0).clamp(56.0, 88.0);
    let rows = build_raw_rows(chars, estimate_y_tolerance(chars));
    let row_centers = rows
        .iter()
        .map(|row| row.iter().map(|ch| ch.y).sum::<f32>() / row.len().max(1) as f32)
        .collect::<Vec<_>>();
    if row_centers.len() < 3 {
        return vec![(y_max, y_min - 0.5)];
    }

    let gaps = row_centers
        .windows(2)
        .map(|pair| {
            let top = pair[0];
            let bottom = pair[1];
            ((top + bottom) * 0.5, (top - bottom).abs())
        })
        .collect::<Vec<_>>();
    let mut cuts: Vec<f32> = Vec::new();
    let mut band_top = y_max;
    while band_top - target_height > y_min {
        let target = band_top - target_height;
        let min_cut = band_top - target_height * 1.4;
        let max_cut = band_top - target_height * 0.6;
        let cut = gaps
            .iter()
            .copied()
            .filter(|(midpoint, _)| *midpoint >= min_cut && *midpoint <= max_cut)
            .max_by(|(left_mid, left_gap), (right_mid, right_gap)| {
                let left_score = *left_gap - (*left_mid - target).abs() * 0.12;
                let right_score = *right_gap - (*right_mid - target).abs() * 0.12;
                left_score.total_cmp(&right_score)
            })
            .map(|(midpoint, _)| midpoint)
            .unwrap_or(target);
        if band_top - cut < 1.0 || cuts.last().is_some_and(|last| (*last - cut).abs() < 1.0) {
            break;
        }
        cuts.push(cut);
        band_top = cut;
    }

    let mut ranges = Vec::with_capacity(cuts.len() + 1);
    let mut top = y_max;
    for cut in cuts {
        ranges.push((top, cut));
        top = cut;
    }
    ranges.push((top, y_min - 0.5));
    ranges
}

/// Decide whether the current page's opening section continues the previous
/// page's last section, so multi-column passage text that flows across pages
/// stays in one continuous reading order instead of restarting at section 0.
///
/// Returns `(section_index_offset, continues_previous)`. When the page does
/// NOT continue, both are 0/false (the page's sections number from 0 as
/// before). When it DOES continue, `section_index_offset` rewrites this page's
/// section indices so the opening section shares the previous page's last
/// section number, and `continues_previous` is true so `_epic8GlobalSection`
/// gets emitted for downstream reading-order continuity.
fn cross_page_section_continuation(
    page_sections: &[LayoutSection],
    blocks: &[BlockWithLayout],
    prev_page_last_section: Option<&(u8, Vec<f32>, usize)>,
) -> (usize, bool) {
    let Some((prev_columns, prev_gutters, prev_last_global)) = prev_page_last_section else {
        return (0, false);
    };
    let prev_last_global = *prev_last_global;
    let Some(first_section) = page_sections.first() else {
        return (0, false);
    };
    if first_section.column_count != *prev_columns {
        return (0, false);
    }
    if first_section.gutters.len() != prev_gutters.len() {
        return (0, false);
    }
    // Gutters must be roughly at the same x for the columns to be the same flow.
    let all_x = first_section
        .gutters
        .iter()
        .chain(prev_gutters.iter())
        .copied();
    let span = all_x.clone().fold(f32::MIN, f32::max) - all_x.fold(f32::MAX, f32::min);
    let span = span.max(1.0);
    let gutters_match = first_section
        .gutters
        .iter()
        .zip(prev_gutters.iter())
        .all(|(l, r)| (l - r).abs() <= span * 0.08);
    if !gutters_match {
        return (0, false);
    }
    // Don't continue if the page opens with a section heading (READING PASSAGE,
    // Questions N-M) — that signals a new logical block, not a continuation.
    let opens_with_section_heading = blocks
        .first()
        .map(|block| looks_like_hard_line_break(&block.text))
        .unwrap_or(false);
    if opens_with_section_heading {
        return (0, false);
    }
    // Rewrite this page's section 0 to equal the previous page's last section
    // number, so the two pages share a continuous section flow.
    (prev_last_global, true)
}

/// Build paragraph-ish blocks from page characters while honoring per-section
/// layout changes such as "top half 2-column, bottom half single-column".
fn build_blocks_from_chars(chars: &[CharWithOrigin]) -> Vec<BlockWithLayout> {
    build_blocks_from_chars_with_short_tails(chars, true)
}

fn build_blocks_from_chars_with_short_tails(
    chars: &[CharWithOrigin],
    merge_short_tails: bool,
) -> Vec<BlockWithLayout> {
    if chars.is_empty() {
        return Vec::new();
    }
    let y_tol = estimate_y_tolerance(chars);
    let sections = detect_layout_sections(chars);
    let mut result = Vec::new();
    let mut emitted_section_index = 0usize;
    for section in sections {
        let section_chars = chars
            .iter()
            .copied()
            .filter(|ch| ch.y <= section.y_top && ch.y >= section.y_bottom)
            .collect::<Vec<_>>();
        if section_chars.is_empty() {
            continue;
        }
        if section.column_count == 1 {
            let lines = build_lines_within_column_refined(&section_chars, y_tol);
            let grouped = group_lines_into_blocks_with_short_tails(&lines, merge_short_tails);
            result.extend(grouped.into_iter().map(|(text, bbox)| BlockWithLayout {
                text,
                bbox,
                section_index: emitted_section_index,
                column_index: 0,
                column_count: 1,
                column_span: vec![0],
            }));
            emitted_section_index += 1;
            continue;
        }
        // Multi-column section. A true full-width banner must cross every
        // gutter. In three-column material, crossing only the first gutter can
        // be a table/caption spanning columns 0-1 beside independent column-2
        // prose, which must remain isolated.
        let section_x_min = section_chars.iter().map(|c| c.x).fold(f32::MAX, f32::min);
        let section_x_max = section_chars.iter().map(|c| c.x).fold(f32::MIN, f32::max);
        let rows = build_raw_rows(&section_chars, y_tol);
        let mut segments: Vec<(bool, Vec<CharWithOrigin>)> = Vec::new();
        for row in rows {
            let is_partial_span = row_has_partial_span_with_independent_run(&row, &section.gutters);
            let is_banner = if is_partial_span {
                false
            } else if section.gutters.len() > 1 {
                is_full_width_banner_row_across_gutters(
                    &row,
                    &section.gutters,
                    section_x_min,
                    section_x_max,
                )
            } else {
                section.gutters.iter().all(|&split_x| {
                    is_full_width_banner_row(&row, split_x, section_x_min, section_x_max)
                })
            };
            match segments.last_mut() {
                Some((current_banner, segment_chars)) if *current_banner == is_banner => {
                    segment_chars.extend(row);
                }
                _ => segments.push((is_banner, row)),
            }
        }

        for (is_banner, segment_chars) in segments {
            if is_banner {
                let lines = build_lines_within_column_refined(&segment_chars, y_tol);
                let grouped = group_lines_into_blocks_with_short_tails(&lines, merge_short_tails);
                result.extend(grouped.into_iter().map(|(text, bbox)| BlockWithLayout {
                    text,
                    bbox,
                    section_index: emitted_section_index,
                    column_index: 0,
                    column_count: 1,
                    column_span: vec![0],
                }));
                emitted_section_index += 1;
                continue;
            }

            // Split the segment into N column buckets by the section gutters.
            // For a 2-column section this is equivalent to the old left/right
            // hard-coded split; for 3 columns it yields left/middle/right.
            let column_count = section.column_count;
            let segment_rows = build_raw_rows(&segment_chars, y_tol);
            // Build row fragments up front.  A three-column row can contain a
            // left/middle table run and an independent right-column run at
            // the same y; assigning glyphs one-by-one to buckets loses that
            // relationship and merges the two strings later in
            // `group_lines_into_blocks`.
            let mut row_fragments = segment_rows
                .iter()
                .map(|row| {
                    split_row_into_fragments(row)
                        .into_iter()
                        .map(|mut fragment| {
                            fragment.column_span =
                                row_fragment_column_span(&fragment.chars, &section.gutters);
                            fragment
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            // A two-column page normally benefits from the legacy word-tail
            // repair. Switch to span-aware rows only when there is proof of a
            // partial run crossing the gutter beside another run; otherwise
            // preserve the established repair path for ordinary prose.
            let span_mode = section.gutters.len() > 1
                || row_fragments.iter().any(|fragments| {
                    fragments.len() > 1
                        && fragments
                            .iter()
                            .any(|fragment| fragment.column_span.len() > 1)
                });
            if span_mode {
                // Keep independent runs with the same atomic span separate.
                // A table's right-aligned numeric cell and the prose column
                // beside it can both map to column 1 when the section has one
                // detected gutter; grouping by span alone would concatenate
                // them on every shared baseline.  Cluster by a stable x-start
                // as well, tolerating normal paragraph indents.
                let mut buckets = Vec::<(Vec<u8>, f32, Vec<CharWithOrigin>)>::new();
                for fragments in row_fragments.drain(..) {
                    for fragment in fragments {
                        if fragment.chars.is_empty() || fragment.column_span.is_empty() {
                            continue;
                        }
                        let x_start = fragment
                            .chars
                            .iter()
                            .filter(|ch| !ch.ch.is_whitespace())
                            .map(|ch| ch.x)
                            .fold(f32::MAX, f32::min);
                        let matching = buckets.iter_mut().find(|(span, start, _)| {
                            *span == fragment.column_span && (*start - x_start).abs() <= 24.0
                        });
                        if let Some((_, start, chars)) = matching {
                            // Smooth small indentation changes so a later row
                            // can still join the same paragraph stream.
                            *start = (*start + x_start) * 0.5;
                            chars.extend(fragment.chars);
                        } else {
                            buckets.push((fragment.column_span, x_start, fragment.chars));
                        }
                    }
                }
                buckets.sort_by(|left, right| {
                    left.0
                        .first()
                        .cmp(&right.0.first())
                        .then_with(|| left.1.total_cmp(&right.1))
                });
                for (column_span, _, column_chars) in buckets {
                    if column_chars.is_empty() {
                        continue;
                    }
                    let lines = build_lines_within_column_refined(&column_chars, y_tol);
                    let grouped =
                        group_lines_into_blocks_with_short_tails(&lines, merge_short_tails);
                    let column_index = column_span.first().copied().unwrap_or(0);
                    result.extend(grouped.into_iter().map(|(text, bbox)| BlockWithLayout {
                        text,
                        bbox,
                        section_index: emitted_section_index,
                        column_index,
                        column_count,
                        column_span: column_span.clone(),
                    }));
                }
                emitted_section_index += 1;
                continue;
            }

            let mut columns: Vec<Vec<CharWithOrigin>> =
                (0..column_count).map(|_| Vec::new()).collect();
            // Keep row boundaries while assigning characters so a narrow
            // gutter cannot strand the tail of a word in the next column.
            // This only changes text ownership for the conservative lowercase
            // prefix pattern handled by `repair_cross_column_word_prefix`.
            let dominant_right_edge = if column_count == 2 {
                dominant_right_column_edge(&segment_rows, section.split_x())
            } else {
                None
            };
            for mut row in segment_rows {
                if column_count == 2 {
                    let split_x = section.split_x();
                    let mut left = row
                        .iter()
                        .copied()
                        .filter(|ch| ch.x < split_x)
                        .collect::<Vec<_>>();
                    let mut right = row
                        .iter()
                        .copied()
                        .filter(|ch| ch.x >= split_x)
                        .collect::<Vec<_>>();
                    repair_cross_column_word_prefix(&mut left, &mut right, split_x);
                    if let Some(dominant_edge) = dominant_right_edge {
                        repair_cross_column_prefix_before_dominant_edge(
                            &mut left,
                            &mut right,
                            split_x,
                            dominant_edge,
                        );
                    }
                    columns[0].extend(left);
                    columns[1].extend(right);
                } else {
                    for ch in row.drain(..) {
                        let column_index = section
                            .gutters
                            .iter()
                            .filter(|gutter| ch.x >= **gutter)
                            .count() as usize;
                        let bucket = column_index.min(columns.len() - 1);
                        columns[bucket].push(ch);
                    }
                }
            }
            for (column_index, column_chars) in columns.into_iter().enumerate() {
                if column_chars.is_empty() {
                    continue;
                }
                let lines = build_lines_within_column_refined(&column_chars, y_tol);
                let grouped = group_lines_into_blocks_with_short_tails(&lines, merge_short_tails);
                result.extend(grouped.into_iter().map(|(text, bbox)| BlockWithLayout {
                    text,
                    bbox,
                    section_index: emitted_section_index,
                    column_index: column_index as u8,
                    column_count,
                    column_span: vec![column_index as u8],
                }));
            }
            emitted_section_index += 1;
        }
    }
    result
}

/// Build lines from a single column's characters (already x-isolated from
/// other columns). Clusters by y-origin proximity, then splits into words.
#[allow(dead_code)]
fn build_lines_within_column(chars: &[CharWithOrigin], y_tol: f32) -> Vec<(String, [f32; 4])> {
    if chars.is_empty() {
        return Vec::new();
    }
    let lines = build_raw_rows(chars, y_tol);

    let mut result = Vec::new();
    for line in lines {
        // Build words by splitting on horizontal gaps. The threshold is
        // derived from the MEDIAN consecutive-character advance (robust to the
        // occasional wide letter-spacing of centered titles), then scaled so
        // only genuine inter-word spaces trigger a split. Falls back to the
        // x-spread average when there are too few characters for a median.
        let mut advances: Vec<f32> = Vec::new();
        for window in line.windows(2) {
            let delta = window[1].x - window[0].x;
            if delta > 0.0 {
                advances.push(delta);
            }
        }
        let median_advance = if advances.len() >= 3 {
            advances.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            advances[advances.len() / 2]
        } else {
            let x_min = line.iter().map(|c| c.x).fold(f32::MAX, f32::min);
            let x_max = line.iter().map(|c| c.x).fold(f32::MIN, f32::max);
            ((x_max - x_min) / line.len().max(1) as f32).max(3.0)
        };
        // A word space is typically ~2-4× a character advance; use 2.5× as the
        // split threshold, with a sensible floor so tiny fonts still split.
        let gap_threshold = (median_advance * 2.5).max(4.0);

        let mut words: Vec<String> = Vec::new();
        let mut prev_x: Option<f32> = None;
        for ch in &line {
            let start_new = match prev_x {
                Some(px) => ch.x - px > gap_threshold,
                None => true,
            };
            if start_new {
                words.push(String::new());
            }
            words.last_mut().unwrap().push(ch.ch);
            prev_x = Some(ch.x);
        }

        let text = words.join(" ");
        let x0 = line.iter().map(|c| c.x).fold(f32::MAX, f32::min);
        let x1 = line.iter().map(|c| c.x).fold(f32::MIN, f32::max);
        let y0 = line.iter().map(|c| c.y).fold(f32::MAX, f32::min);
        let y1 = line.iter().map(|c| c.y).fold(f32::MIN, f32::max);
        // Pad the bbox vertically a little so adjacent lines don't have zero
        // height (origin points sit on the baseline).
        let pad = y_tol * 0.7;
        result.push((text, [x0, y0 - pad, x1, y1 + pad]));
    }
    result
}

/// Minimum blank run, as a fraction of the font size, that reads as a word
/// space. Real inter-word spaces are ~0.25 em; kerning and tracking inside a
/// word stay well below 0.05 em (observed on the listening corpus: intra-word
/// gaps within +/-0.01 em, word gaps 0.17-0.26 em).
const GLYPH_WORD_GAP_EM: f32 = 0.15;

/// Whether the blank run between two consecutive glyphs on a line is a word
/// space, judged from the previous glyph's advance box and the font size. Some
/// PDFs (the listening corpus) position every word without emitting space
/// characters, and their word gaps are far below the origin-spacing threshold.
/// Only whitespace is ever added by this rule, never removed or reordered text.
fn glyph_gap_is_word_space(previous: &CharWithOrigin, current: &CharWithOrigin) -> bool {
    if previous.ch.is_whitespace() || current.ch.is_whitespace() {
        return false;
    }
    let (Some(previous_right), Some(previous_size), Some(current_size)) =
        (previous.glyph_right, previous.font_size, current.font_size)
    else {
        return false;
    };
    let em = previous_size.max(current_size);
    current.x - previous_right > em * GLYPH_WORD_GAP_EM
}

fn build_lines_within_column_refined(
    chars: &[CharWithOrigin],
    y_tol: f32,
) -> Vec<(String, [f32; 4])> {
    if chars.is_empty() {
        return Vec::new();
    }
    let lines = build_raw_rows(chars, y_tol);
    let mut result = Vec::new();
    for line in lines {
        let gap_threshold = line_word_gap_threshold(&line);
        let mut words: Vec<String> = Vec::new();
        let mut prev: Option<&CharWithOrigin> = None;
        for (index, ch) in line.iter().enumerate() {
            let start_new = match prev {
                Some(previous) => {
                    ch.x - previous.x > gap_threshold || glyph_gap_is_word_space(previous, ch)
                }
                None => true,
            };
            if start_new {
                words.push(String::new());
            }
            let glyph = if is_spaced_dash(&line, index) {
                SPACED_DASH
            } else {
                ch.ch
            };
            words.last_mut().unwrap().push(glyph);
            prev = Some(ch);
        }
        result.push((
            canonicalize_extracted_line_text(&words.join(" ")).replace(SPACED_DASH, "-"),
            line_bbox(&line, y_tol),
        ));
    }
    result
}

/// Leading list marker of a line: a question number (`14`, `(14)`, `14.`) or
/// an option letter A-H, followed by a space.
fn leading_list_marker(text: &str) -> Option<(bool, u32)> {
    let first = text.split_whitespace().next()?;
    if first.len() == text.trim().len() {
        return None;
    }
    let token = first
        .trim_start_matches('(')
        .trim_end_matches(['.', ')', '、']);
    if (1..=2).contains(&token.len()) && token.chars().all(|c| c.is_ascii_digit()) {
        return token.parse().ok().map(|value| (true, value));
    }
    match token.as_bytes() {
        [letter @ b'A'..=b'H'] => Some((false, u32::from(*letter))),
        _ => None,
    }
}

/// Lines that open a list item. A marker alone is not enough ("A farmer",
/// "20 miles"): a nearby line at the same left edge must carry the previous or
/// next marker in sequence.
fn sequential_marker_breaks(lines: &[(String, [f32; 4])]) -> Vec<bool> {
    let markers = lines
        .iter()
        .map(|(text, bbox)| leading_list_marker(text).map(|marker| (marker, bbox[0])))
        .collect::<Vec<_>>();
    (0..markers.len())
        .map(|index| {
            let Some(((numeric, value), left)) = markers[index] else {
                return false;
            };
            let window = index.saturating_sub(6)..(index + 7).min(markers.len());
            markers[window].iter().flatten().any(|((kind, other), x)| {
                *kind == numeric && other.abs_diff(value) == 1 && (x - left).abs() <= 6.0
            })
        })
        .collect()
}

/// Merge consecutive lines into paragraph-ish blocks when the vertical gap
/// between them is small (≤ 1.5× the previous line's height). Each emitted
/// block carries the union bbox of its constituent lines.
fn looks_like_hard_line_break(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    lower.starts_with("reading passage")
        || lower.starts_with("questions ")
        || lower.starts_with("question ")
        || lower.starts_with("answers")
        || lower.contains("answer key")
}

#[cfg(test)]
fn group_lines_into_blocks(lines: &[(String, [f32; 4])]) -> Vec<(String, [f32; 4])> {
    group_lines_into_blocks_with_short_tails(lines, true)
}

fn group_lines_into_blocks_with_short_tails(
    lines: &[(String, [f32; 4])],
    merge_short_tails: bool,
) -> Vec<(String, [f32; 4])> {
    // Track per-group running stats so the merge thresholds can adapt to the
    // paragraph being built (e.g. wider/justified paragraphs, indented first
    // lines) instead of using fixed pixel constants that fail on real-world
    // typography.
    #[derive(Clone)]
    struct GroupStats {
        text: String,
        bbox: [f32; 4],
        line_lefts: Vec<f32>,
        line_widths: Vec<f32>,
        line_rights: Vec<f32>,
        line_heights: Vec<f32>,
    }

    impl GroupStats {
        fn new(text: String, bbox: [f32; 4]) -> Self {
            let height = (bbox[3] - bbox[1]).abs().max(1.0);
            let width = (bbox[2] - bbox[0]).abs().max(1.0);
            GroupStats {
                text,
                bbox,
                line_lefts: vec![bbox[0]],
                line_widths: vec![width],
                line_rights: vec![bbox[2]],
                line_heights: vec![height],
            }
        }

        fn mean_left(&self) -> f32 {
            if self.line_lefts.is_empty() {
                return 0.0;
            }
            self.line_lefts.iter().sum::<f32>() / self.line_lefts.len() as f32
        }

        fn mean_height(&self) -> f32 {
            if self.line_heights.is_empty() {
                return 12.0;
            }
            self.line_heights.iter().sum::<f32>() / self.line_heights.len() as f32
        }

        fn mean_width(&self) -> f32 {
            if self.line_widths.is_empty() {
                return 0.0;
            }
            self.line_widths.iter().sum::<f32>() / self.line_widths.len() as f32
        }

        fn push_line(&mut self, text: &str, bbox: [f32; 4]) {
            // A line wrapped at a hyphen continues the same word: keep the
            // hyphen (it may belong to a compound) but add no space.
            let next_word = text.split_whitespace().next().unwrap_or_default();
            let mut tail = self.text.chars().rev();
            let glue = tail.next() == Some('-')
                && tail.next().is_some_and(char::is_alphabetic)
                && text.starts_with(char::is_lowercase)
                && !matches!(next_word, "and" | "or" | "to" | "nor");
            let separator = if glue { "" } else { " " };
            self.text = format!("{}{separator}{text}", self.text);
            self.bbox = [
                self.bbox[0].min(bbox[0]),
                self.bbox[1].min(bbox[1]),
                self.bbox[2].max(bbox[2]),
                self.bbox[3].max(bbox[3]),
            ];
            self.line_lefts.push(bbox[0]);
            self.line_widths.push((bbox[2] - bbox[0]).abs().max(1.0));
            self.line_rights.push(bbox[2]);
            self.line_heights.push((bbox[3] - bbox[1]).abs().max(1.0));
        }
    }

    let marker_breaks = sequential_marker_breaks(lines);
    let mut groups: Vec<GroupStats> = Vec::new();
    for (line_index, (text, bbox)) in lines.iter().enumerate() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let should_join = match groups.last_mut() {
            Some(prev) => {
                let prev_height = prev.mean_height();
                let current_height = ((bbox[3] - bbox[1]).abs()).max(1.0);
                let gap = (prev.bbox[1] - bbox[3]).max(0.0);
                let left_delta = (bbox[0] - prev.bbox[0]).abs();
                let center_delta =
                    (((bbox[0] + bbox[2]) * 0.5) - ((prev.bbox[0] + prev.bbox[2]) * 0.5)).abs();
                let width_delta = ((bbox[2] - bbox[0]) - prev.mean_width()).abs();
                // Adaptive thresholds: scale by the paragraph's running mean
                // height/width so larger fonts and wider justified columns
                // tolerate larger deltas. Floor by the original constants so
                // small-font text still merges tightly.
                let gap_tol = prev_height.max(current_height) * 0.9;
                let left_tol = (prev_height * 2.3).max(28.0);
                let center_tol = (prev_height * 3.3).max(40.0);
                let width_tol = (prev.mean_width() * 0.5).max(80.0);
                // First-line indent detection: a line that starts clearly to
                // the right of the paragraph's mean left edge signals a new
                // paragraph (classic indented first line). ~2 character widths
                // of indent is enough to be confident.
                let char_width = (prev_height * 0.45).max(2.0);
                let indented = bbox[0] > prev.mean_left() + char_width * 2.0;
                // A short final line in a justified paragraph has a very different
                // centre and width. Its aligned left edge and normal line spacing
                // still establish continuation; width is not a paragraph boundary.
                let aligned_short_line = (bbox[0] - prev.mean_left()).abs() <= char_width
                    && (bbox[2] - bbox[0]) <= prev.mean_width();
                !indented
                    && gap <= gap_tol
                    && left_delta <= left_tol
                    && ((merge_short_tails && aligned_short_line)
                        || (center_delta <= center_tol && width_delta <= width_tol))
                    && !looks_like_hard_line_break(trimmed)
                    && !marker_breaks[line_index]
                    && !prev.text.trim_end().ends_with(':')
            }
            None => false,
        };
        if should_join {
            groups.last_mut().unwrap().push_line(trimmed, *bbox);
        } else {
            groups.push(GroupStats::new(trimmed.to_string(), *bbox));
        }
    }
    groups
        .into_iter()
        .map(|stats| (stats.text, stats.bbox))
        .collect()
}

/// Build a DocumentIRV1 block carrying a REAL bounding box (no fabricated
/// `[72, y0, 520, y0+36]`). Mirrors `parser::document_block` but accepts an
/// explicit bbox and omits the placeholder-only behaviour.
fn document_block_with_bbox(
    block_id: String,
    text: &str,
    page_index: usize,
    ordinal: usize,
    confidence: f64,
    bbox: [f32; 4],
) -> Value {
    let block_type = crate::parser::block_type_for_text_pub(text);
    let role_hint = crate::parser::role_hint_for_text_pub(text);
    let mut block = json!({
        "blockId": block_id,
        "blockType": block_type,
        "text": text,
        "html": crate::parser::markdownish_to_html_pub(text, block_type),
        "bbox": [bbox[0] as f64, bbox[1] as f64, bbox[2] as f64, bbox[3] as f64],
        "confidence": confidence,
        "pageIndex": page_index,
        "_epic8Ordinal": ordinal
    });
    if let Some(role) = role_hint {
        block["roleHint"] = json!(role);
    }
    block
}

fn document_block_with_layout(
    block_id: String,
    text: &str,
    page_index: usize,
    ordinal: usize,
    confidence: f64,
    bbox: [f32; 4],
    section_index: usize,
    column_index: u8,
    column_count: u8,
    column_span: &[u8],
    global_section: Option<usize>,
) -> Value {
    let mut block = document_block_with_bbox(block_id, text, page_index, ordinal, confidence, bbox);
    if let Some(obj) = block.as_object_mut() {
        obj.insert("_epic8LayoutSection".to_string(), json!(section_index));
        obj.insert("_epic8ColumnIndex".to_string(), json!(column_index));
        obj.insert("_epic8SectionColumns".to_string(), json!(column_count));
        if !column_span.is_empty() {
            obj.insert("_epic8ColumnSpan".to_string(), json!(column_span));
        }
        if let Some(global) = global_section {
            obj.insert("_epic8GlobalSection".to_string(), json!(global));
        }
        let layout_hints = obj
            .entry("layoutHints".to_string())
            .or_insert_with(|| json!({}));
        if let Some(layout_obj) = layout_hints.as_object_mut() {
            layout_obj.insert(
                "section".to_string(),
                json!({
                    "index": section_index,
                    "columns": {
                        "count": column_count,
                        "current": column_index,
                        "span": column_span
                    }
                }),
            );
        }
    }
    block
}

/// Finds raster-backed diagram/plan/map tasks for which the PDF text layer
/// contains the declared question range and instructions, but not the labels
/// drawn into the image. The candidate is deliberately strict: without both
/// an explicit range heading and a nearby `Label the ... below` instruction,
/// no visual question region is manufactured.
fn diagram_question_region_candidates(pages: &[Value]) -> Vec<DiagramQuestionRegionCandidate> {
    let mut candidates = Vec::new();
    for page in pages {
        let page_index = page.get("pageIndex").and_then(Value::as_u64).unwrap_or(0) as usize;
        let page_width = page.get("width").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let page_height = page.get("height").and_then(Value::as_f64).unwrap_or(0.0) as f32;
        let Some(blocks) = page.get("blocks").and_then(Value::as_array) else {
            continue;
        };
        if page_index == 0 || page_width <= 72.0 || page_height <= 144.0 {
            continue;
        }

        for (heading_index, heading) in blocks.iter().enumerate() {
            let heading_text = heading
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some((question_start, question_end)) = strict_questions_range(heading_text) else {
                continue;
            };

            let mut label_index = None;
            let mut instruction_end = heading_index;
            for (index, block) in blocks.iter().enumerate().skip(heading_index + 1).take(7) {
                let text = block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if strict_questions_range(text).is_some() {
                    break;
                }
                let normalized = normalized_instruction_text(text);
                if is_diagram_label_instruction(&normalized) {
                    label_index = Some(index);
                    instruction_end = index;
                    continue;
                }
                if label_index.is_some() && is_diagram_instruction_tail(&normalized) {
                    instruction_end = index;
                    continue;
                }
                if label_index.is_some() && !normalized.is_empty() {
                    break;
                }
            }
            let Some(_label_index) = label_index else {
                continue;
            };

            let instruction_bottom = blocks[instruction_end]
                .get("bbox")
                .and_then(json_bbox)
                .map(|bbox| bbox[1]);
            let Some(instruction_bottom) = instruction_bottom else {
                continue;
            };

            // If another declared question group begins on this page, stop the
            // crop above it. This prevents a diagram region from swallowing a
            // later question or an unrelated lower-page passage section.
            let next_heading = blocks
                .iter()
                .enumerate()
                .skip(instruction_end + 1)
                .find_map(|(index, block)| {
                    let text = block.get("text").and_then(Value::as_str)?;
                    strict_questions_range(text)?;
                    json_bbox(block.get("bbox")?).map(|bbox| (index, bbox[3]))
                });
            let region_end = next_heading.map(|(index, _)| index).unwrap_or(blocks.len());
            let native_region_blocks = &blocks[instruction_end + 1..region_end];
            let native_number_closure = (question_start..=question_end).all(|number| {
                native_region_blocks.iter().any(|block| {
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text_contains_standalone_number(text, number))
                })
            });
            if native_number_closure {
                // The source text layer already exposes every declared slot.
                // Do not add an OCR-required asset or downgrade a recoverable
                // vector/text diagram merely because it also has visuals.
                continue;
            }

            let x0 = 36.0_f32;
            let x1 = (page_width - 36.0).max(x0);
            let y1 = (instruction_bottom - 10.0).min(page_height - 1.0);
            let y0 = next_heading
                .map(|(_, value)| value + 10.0)
                .unwrap_or(36.0)
                .max(0.0);
            if x1 - x0 < 100.0 || y1 - y0 < 72.0 {
                continue;
            }
            candidates.push(DiagramQuestionRegionCandidate {
                page_index,
                insert_after: instruction_end,
                question_start,
                question_end,
                bbox: [x0, y0, x1, y1],
            });
        }
    }
    candidates
}

fn normalized_instruction_text(text: &str) -> String {
    text.to_lowercase()
        .replace(['\u{2013}', '\u{2014}'], "-")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_diagram_label_instruction(normalized: &str) -> bool {
    let starts_with_label = normalized.starts_with("label the ");
    let visual_kind =
        normalized.contains("diagram") || normalized.contains("plan") || normalized.contains("map");
    starts_with_label && visual_kind && normalized.contains("below")
}

fn is_diagram_instruction_tail(normalized: &str) -> bool {
    normalized.starts_with("choose ")
        || normalized.starts_with("write ")
        || normalized.starts_with("use ")
        || normalized.contains("word only")
        || normalized.contains("words from the passage")
        || normalized.contains("answer sheet")
}

fn strict_questions_range(text: &str) -> Option<(u32, u32)> {
    let normalized = normalized_instruction_text(text);
    let suffix = normalized
        .strip_prefix("questions ")
        .or_else(|| normalized.strip_prefix("question "))?;
    let numeric = suffix
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '-' || ch.is_whitespace())
        .collect::<String>();
    let mut parts = numeric.split('-');
    let start = parts.next()?.trim().parse::<u32>().ok()?;
    let end = parts.next()?.trim().parse::<u32>().ok()?;
    if parts.next().is_some() || start == 0 || end < start || end - start > 40 {
        return None;
    }
    Some((start, end))
}

fn text_contains_standalone_number(text: &str, number: u32) -> bool {
    let digits = number.to_string();
    text.match_indices(&digits).any(|(start, matched)| {
        let end = start + matched.len();
        let before_ok = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !ch.is_ascii_digit());
        let after_ok = text[end..]
            .chars()
            .next()
            .is_none_or(|ch| !ch.is_ascii_digit());
        before_ok && after_ok
    })
}

fn json_bbox(value: &Value) -> Option<[f32; 4]> {
    let values = value.as_array()?;
    if values.len() != 4 {
        return None;
    }
    Some([
        values[0].as_f64()? as f32,
        values[1].as_f64()? as f32,
        values[2].as_f64()? as f32,
        values[3].as_f64()? as f32,
    ])
}

fn recover_diagram_question_region_assets(
    document: &PdfDocument<'_>,
    pages: &mut [Value],
    asset_dir: &Path,
    block_counter: &mut usize,
    warnings: &mut Vec<String>,
) -> CommandResult<Vec<Value>> {
    let mut candidates = diagram_question_region_candidates(pages);
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    // Insert lower regions first so an earlier insertion on the same page
    // cannot shift the source index recorded for a later diagram task.
    candidates.sort_by(|left, right| {
        left.page_index
            .cmp(&right.page_index)
            .then(right.insert_after.cmp(&left.insert_after))
    });
    fs::create_dir_all(asset_dir).map_err(|error| {
        format!(
            "create_diagram_question_region_asset_dir:{}:{}",
            asset_dir.display(),
            error
        )
    })?;

    let mut assets = Vec::new();
    for candidate in candidates {
        let page = document
            .pages()
            .get((candidate.page_index - 1) as PdfPageIndex)
            .map_err(|error| {
                format!(
                    "diagram_question_region_page_{}_failed:{}",
                    candidate.page_index, error
                )
            })?;
        let bitmap = page
            .render_with_config(
                &PdfRenderConfig::new()
                    .set_target_width(2000)
                    .set_maximum_height(2800),
            )
            .map_err(|error| {
                format!(
                    "diagram_question_region_render_page_{}_failed:{}",
                    candidate.page_index, error
                )
            })?;
        let full_width = bitmap.width() as u32;
        let full_height = bitmap.height() as u32;
        let page_width = page.width().value;
        let page_height = page.height().value;
        let (rgba, crop_width, crop_height) = crop_pdf_bbox_from_rgba(
            &bitmap.as_rgba_bytes(),
            full_width,
            full_height,
            page_width,
            page_height,
            candidate.bbox,
        )?;

        let asset_id = format!(
            "diagram-question-region-p{:03}-q{}-{}",
            candidate.page_index, candidate.question_start, candidate.question_end
        );
        let file_name = format!("{}.png", asset_id);
        let asset_path = asset_dir.join(&file_name);
        write_rgba_png(&asset_path, crop_width, crop_height, &rgba)?;
        let bytes = fs::read(&asset_path).map_err(|error| {
            format!(
                "read_diagram_question_region_asset:{}:{}",
                asset_path.display(),
                error
            )
        })?;
        let expected_numbers =
            (candidate.question_start..=candidate.question_end).collect::<Vec<_>>();
        assets.push(json!({
            "assetId": asset_id,
            "type": "image",
            "sourceKind": "page_crop",
            "pageIndex": candidate.page_index,
            "path": asset_path.to_string_lossy(),
            "fileName": file_name,
            "mimeType": "image/png",
            "width": crop_width,
            "height": crop_height,
            "bbox": candidate.bbox,
            "sha256": crate::hash_bytes(&bytes),
            "sizeBytes": bytes.len() as u64,
            "diagramQuestionRegion": {
                "questionRange": [candidate.question_start, candidate.question_end],
                "expectedNumbers": expected_numbers,
                "recoveryStatus": "ocr_required",
                "numberClosure": false,
                "sourceBacked": true
            }
        }));

        let block = json!({
            "blockId": format!("b{:03}", *block_counter),
            "blockType": "image",
            "text": "",
            "html": "",
            "bbox": candidate.bbox,
            "confidence": 1.0,
            "pageIndex": candidate.page_index,
            "roleHint": "question",
            "assetId": asset_id,
            "layoutHints": {
                "diagramQuestionRegion": {
                    "questionRange": [candidate.question_start, candidate.question_end],
                    "expectedNumbers": expected_numbers,
                    "regionBbox": candidate.bbox,
                    "recoveryStatus": "ocr_required",
                    "numberClosure": false,
                    "sourceBacked": true
                }
            }
        });
        *block_counter += 1;
        if let Some(blocks) = pages
            .iter_mut()
            .find(|page| {
                page.get("pageIndex").and_then(Value::as_u64) == Some(candidate.page_index as u64)
            })
            .and_then(|page| page.get_mut("blocks"))
            .and_then(Value::as_array_mut)
        {
            let insertion = (candidate.insert_after + 1).min(blocks.len());
            blocks.insert(insertion, block);
            for (ordinal, block) in blocks.iter_mut().enumerate() {
                if let Some(obj) = block.as_object_mut() {
                    obj.insert("_epic8Ordinal".to_string(), json!(ordinal));
                }
            }
        }
        warnings.push(format!(
            "DIAGRAM_QUESTION_REGION_OCR_REQUIRED:page={}:questions={}-{}:assetId={}",
            candidate.page_index, candidate.question_start, candidate.question_end, asset_id
        ));
    }
    Ok(assets)
}

fn crop_pdf_bbox_from_rgba(
    rgba: &[u8],
    full_width: u32,
    full_height: u32,
    page_width: f32,
    page_height: f32,
    bbox: [f32; 4],
) -> CommandResult<(Vec<u8>, u32, u32)> {
    if full_width == 0 || full_height == 0 || page_width <= 0.0 || page_height <= 0.0 {
        return Err("diagram_question_region_invalid_page_geometry".to_string());
    }
    let x0 = ((bbox[0] / page_width) * full_width as f32)
        .floor()
        .clamp(0.0, full_width.saturating_sub(1) as f32) as u32;
    let x1 = ((bbox[2] / page_width) * full_width as f32)
        .ceil()
        .clamp((x0 + 1) as f32, full_width as f32) as u32;
    let top = (((page_height - bbox[3]) / page_height) * full_height as f32)
        .floor()
        .clamp(0.0, full_height.saturating_sub(1) as f32) as u32;
    let bottom = (((page_height - bbox[1]) / page_height) * full_height as f32)
        .ceil()
        .clamp((top + 1) as f32, full_height as f32) as u32;
    let crop_width = x1 - x0;
    let crop_height = bottom - top;
    let stride = full_width as usize * 4;
    if rgba.len() < stride * full_height as usize {
        return Err("diagram_question_region_rgba_buffer_too_short".to_string());
    }
    let mut cropped = Vec::with_capacity(crop_width as usize * crop_height as usize * 4);
    for row in top..bottom {
        let start = row as usize * stride + x0 as usize * 4;
        let end = start + crop_width as usize * 4;
        cropped.extend_from_slice(&rgba[start..end]);
    }
    Ok((cropped, crop_width, crop_height))
}

fn write_rgba_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> CommandResult<()> {
    let file = fs::File::create(path).map_err(|error| {
        format!(
            "create_diagram_question_region_png:{}:{}",
            path.display(),
            error
        )
    })?;
    let buffered = std::io::BufWriter::new(file);
    let mut encoder = png::Encoder::new(buffered, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| format!("diagram_question_region_png_header:{}", error))?;
    writer
        .write_image_data(rgba)
        .map_err(|error| format!("diagram_question_region_png_write:{}", error))
}

/// Import preflight uses the same geometric line reconstruction as the parser,
/// independently of pdf-extract's content-stream order and spacing.
pub(crate) fn extract_page_texts_for_split(path: &Path) -> CommandResult<Vec<String>> {
    let guard = pdfium_instance()?;
    let pdfium = guard.as_ref().map_err(|error| error.clone())?;
    let document = pdfium
        .load_pdf_from_file(path, None)
        .map_err(|error| format!("split_pdfium_open:{error}"))?;
    Ok(document
        .pages()
        .iter()
        .map(|page| {
            build_blocks_from_chars(&collect_chars_with_origin(&page))
                .into_iter()
                .map(|block| block.text)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect())
}

/// Copy original pages without rasterising or changing their layout.
pub(crate) fn subset_pdf_pages(
    bytes: &[u8],
    pages: &[u32],
    original_count: usize,
) -> CommandResult<Vec<u8>> {
    let guard = pdfium_instance()?;
    let pdfium = guard.as_ref().map_err(|error| error.clone())?;
    let source = pdfium
        .load_pdf_from_byte_slice(bytes, None)
        .map_err(|e| format!("candidate_pdf_open:{e}"))?;
    if source.pages().len() as usize != original_count
        || pages.is_empty()
        || pages
            .iter()
            .any(|page| *page == 0 || *page as usize > original_count)
        || pages.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("candidate_pdf_page_selection_invalid".into());
    }
    let mut subset = pdfium.create_new_pdf().map_err(|e| e.to_string())?;
    let range = pages
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    subset
        .pages_mut()
        .copy_pages_from_document(&source, &range, 0)
        .map_err(|e| format!("candidate_pdf_copy:{e}"))?;
    if subset.pages().len() as usize != pages.len() {
        return Err("candidate_pdf_copy_incomplete".into());
    }
    subset
        .save_to_bytes()
        .map_err(|e| format!("candidate_pdf_save:{e}"))
}

/// Render every page of the PDF to a PNG (2× scale ≈ 144 DPI) for the
/// vision/OCR rescue path. Emits a `PdfImageExtractionV1`-shaped value
/// matching the contract `extract_pdf_images_for_vision` consumes.
pub(crate) fn render_pdf_pages_with_pdfium(
    job_id: &str,
    input_path: &Path,
    output_path: &Path,
    asset_dir: &Path,
    prior_warnings: Vec<String>,
) -> CommandResult<Value> {
    let _pdfium_guard = pdfium_instance()?;
    let pdfium = _pdfium_guard.as_ref().map_err(|error| error.clone())?;
    let document = pdfium
        .load_pdf_from_file(input_path, None)
        .map_err(|error| format!("pdfium_open_failed:{}:{}", input_path.display(), error))?;

    fs::create_dir_all(asset_dir)
        .map_err(|error| format!("create_pdfium_asset_dir:{}:{}", asset_dir.display(), error))?;

    let mut warnings = prior_warnings
        .into_iter()
        .filter(|w| !w.trim().is_empty())
        .collect::<Vec<_>>();
    warnings.push("used bundled pdfium page renderer for vision transcription input".to_string());

    let page_count = document.pages().len();
    let mut pages_json = Vec::<Value>::new();

    for (page_index, page) in document.pages().iter().enumerate() {
        let page_number = page_index + 1;
        let bitmap_config = PdfRenderConfig::new()
            .set_target_width(2000)
            .set_maximum_height(2800);
        let bitmap = page
            .render_with_config(&bitmap_config)
            .map_err(|error| format!("pdfium_render_page_{}_failed:{}", page_number, error))?;
        // Use pdfium's native RGBA buffer directly + the lightweight `png`
        // encoder, instead of pulling in the heavyweight `image` crate (which
        // drags in moxcms/zune-jpeg/etc. for codecs we never need).
        let rgba_bytes = bitmap.as_rgba_bytes();
        let width = bitmap.width() as u32;
        let height = bitmap.height() as u32;

        let file_name = format!("page-{:03}-rendered.png", page_number);
        let rendered_path = asset_dir.join(&file_name);
        // Encode RGBA bytes into a PNG file.
        {
            let file = fs::File::create(&rendered_path).map_err(|error| {
                format!(
                    "pdfium_create_png_{}_failed:{}:{}",
                    page_number,
                    rendered_path.display(),
                    error
                )
            })?;
            let buffered = std::io::BufWriter::new(file);
            let mut encoder = png::Encoder::new(buffered, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|error| format!("pdfium_png_header_{}_failed:{}", page_number, error))?;
            writer
                .write_image_data(&rgba_bytes)
                .map_err(|error| format!("pdfium_png_write_{}_failed:{}", page_number, error))?;
        }
        let bytes = fs::read(&rendered_path)
            .map_err(|error| format!("pdfium_read_png_{}_failed:{}", page_number, error))?;

        pages_json.push(json!({
            "pageIndex": page_number,
            "width": width,
            "height": height,
            "images": [{
                "assetId": format!("pdf-page-{}-rendered", page_number),
                "pageIndex": page_number,
                "fileName": file_name,
                "path": rendered_path.to_string_lossy(),
                "mimeType": "image/png",
                "width": width,
                "height": height,
                "sha256": crate::hash_bytes(&bytes),
                "sizeBytes": bytes.len() as u64,
                "renderedFallback": true,
                "renderSource": "rust-pdfium"
            }]
        }));
    }

    let mut extraction = json!({
        "schemaVersion": "PdfImageExtractionV1",
        "jobId": job_id,
        "sourcePath": input_path.to_string_lossy(),
        "rendererAdapter": "windows-pdfium",
        "rendererProvider": "pdfium-render",
        "rendererVersion": "0.1.0",
        "renderPurpose": "vision-llm-transcription-input",
        "pageCount": page_count,
        "renderedPageCount": page_count,
        "dpi": 180,
        "ocrPerformed": false,
        "failureReason": null,
        "requiresManualReview": false,
        "pages": pages_json,
        "warnings": warnings,
        "renderedFallback": true
    });
    crate::parser::stabilize_pdf_image_extraction_fields_pub(
        &mut extraction,
        Some("windows-pdfium"),
        Some("pdfium-render"),
        Some(json!("0.1.0")),
        Some(180),
        None,
        Some(false),
    );
    crate::util::write_json(output_path, &extraction)?;
    Ok(extraction)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_text_line(chars: &mut Vec<CharWithOrigin>, text: &str, x_start: f32, y: f32) {
        let mut x = x_start;
        for ch in text.chars() {
            if ch == ' ' {
                x += 8.0;
                continue;
            }
            chars.push(CharWithOrigin {
                ch,
                x,
                y,
                ..CharWithOrigin::UNMEASURED
            });
            x += 4.8;
        }
    }

    fn push_fixed_glyph_line(
        chars: &mut Vec<CharWithOrigin>,
        prefix: &str,
        fill: char,
        glyph_count: usize,
        x_start: f32,
        y: f32,
    ) {
        assert!(prefix.len() <= glyph_count);
        let text = format!(
            "{}{}",
            prefix,
            std::iter::repeat_n(fill, glyph_count - prefix.len()).collect::<String>()
        );
        push_text_line(chars, &text, x_start, y);
    }

    #[test]
    fn pdfium_library_path_does_not_panic() {
        // Resolution must be safe to call even when no library is bundled.
        let _ = pdfium_library_path();
    }

    fn diagram_test_block(id: &str, text: &str, y0: f64, y1: f64) -> Value {
        json!({
            "blockId": id,
            "blockType": "paragraph",
            "text": text,
            "bbox": [54.0, y0, 520.0, y1],
            "pageIndex": 3
        })
    }

    #[test]
    fn detects_roller_and_elephant_raster_diagram_question_regions() {
        let pages = vec![json!({
            "pageIndex": 3,
            "width": 595.2,
            "height": 841.92,
            "blocks": [
                diagram_test_block("b028", "Questions 14–16", 756.1, 759.2),
                diagram_test_block("b029", "Label the diagram below.", 726.6, 729.7),
                diagram_test_block("b030", "Choose ONE WORD ONLY from the passage for each answer.", 696.8, 699.9),
                diagram_test_block("b031", "Write your answers in boxes 14–16 on your answer sheet.", 667.3, 670.4),
                diagram_test_block("b040", "Questions 28-31", 320.0, 323.0),
                diagram_test_block("b041", "Label the diagram below.", 290.0, 293.0),
                diagram_test_block("b042", "Choose NO MORE THAN TWO WORDS from the passage for each answer.", 260.0, 263.0),
                diagram_test_block("b043", "Write your answers in boxes 28-31 on your answer sheet.", 230.0, 233.0)
            ]
        })];

        let candidates = diagram_question_region_candidates(&pages);
        assert_eq!(candidates.len(), 2);
        assert_eq!(
            (candidates[0].question_start, candidates[0].question_end),
            (14, 16)
        );
        assert_eq!(
            (candidates[1].question_start, candidates[1].question_end),
            (28, 31)
        );
        assert!(
            candidates[0].bbox[1] > candidates[1].bbox[3],
            "the first crop must stop above the next declared question group"
        );
        assert_eq!(
            candidates[1].bbox[1], 36.0,
            "the final diagram crop should extend to the safe page margin"
        );
    }

    #[test]
    fn diagram_region_detection_fails_closed_without_strict_range_and_label_pair() {
        let pages = vec![json!({
            "pageIndex": 1,
            "width": 595.2,
            "height": 841.92,
            "blocks": [
                diagram_test_block("b001", "The questions raised by this diagram are important.", 756.0, 760.0),
                diagram_test_block("b002", "Label the diagram below.", 726.0, 730.0),
                diagram_test_block("b003", "Questions 10-12", 696.0, 700.0),
                diagram_test_block("b004", "Complete the notes below.", 666.0, 670.0),
                diagram_test_block("b005", "A map below the valley illustrates the route.", 636.0, 640.0)
            ]
        })];
        assert!(diagram_question_region_candidates(&pages).is_empty());
        assert_eq!(strict_questions_range("Questions 14–16"), Some((14, 16)));
        assert_eq!(strict_questions_range("Questions 28-31"), Some((28, 31)));
        assert_eq!(strict_questions_range("Questions in the passage"), None);
    }

    #[test]
    fn diagram_region_detection_does_not_downgrade_complete_native_slot_text() {
        let pages = vec![json!({
            "pageIndex": 2,
            "width": 595.2,
            "height": 841.92,
            "blocks": [
                diagram_test_block("b001", "Questions 14-16", 756.0, 760.0),
                diagram_test_block("b002", "Label the diagram below.", 726.0, 730.0),
                diagram_test_block("b003", "Choose ONE WORD ONLY from the passage for each answer.", 696.0, 700.0),
                diagram_test_block("b004", "Write your answers in boxes 14-16 on your answer sheet.", 666.0, 670.0),
                diagram_test_block("b005", "14 ______ upper bearing", 540.0, 544.0),
                diagram_test_block("b006", "15 ______ lower bearing", 470.0, 474.0),
                diagram_test_block("b007", "16 ______ drive housing", 400.0, 404.0)
            ]
        })];

        assert!(diagram_question_region_candidates(&pages).is_empty());
        assert!(text_contains_standalone_number("slot 16 ______", 16));
        assert!(!text_contains_standalone_number("year 2016", 16));
    }

    #[test]
    fn crop_pdf_bbox_maps_bottom_left_pdf_coordinates_to_top_left_pixels() {
        // Four 2x2 RGBA pixels: red/green on the top row, blue/white below.
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ];
        let (top_right, width, height) =
            crop_pdf_bbox_from_rgba(&rgba, 2, 2, 100.0, 100.0, [50.0, 50.0, 100.0, 100.0])
                .expect("valid crop");
        assert_eq!((width, height), (1, 1));
        assert_eq!(top_right, vec![0, 255, 0, 255]);
    }

    #[test]
    fn real_raster_diagram_fixtures_emit_source_backed_fail_closed_regions() {
        let fixture_root =
            Path::new(r"C:\Users\lenovo\Desktop\working space\0.3.1 working\ReadingPractice\PDF");
        let fixtures = [
            ("46. P2 - Roller coaster 过山车.pdf", 14_u64, 16_u64),
            (
                "66. P3 - Elephant Communication 大象交流.pdf",
                28_u64,
                31_u64,
            ),
        ];
        if fixtures
            .iter()
            .any(|(name, _, _)| !fixture_root.join(name).exists())
        {
            return;
        }

        let artifact_root = std::env::temp_dir().join("epic8-diagram-region-real-fixtures");
        fs::create_dir_all(&artifact_root).expect("create diagram artifact directory");
        for (name, expected_start, expected_end) in fixtures {
            let input = fixture_root.join(name);
            let output = artifact_root.join(format!("{}-document-ir.json", expected_start));
            let mut job = crate::job_store::make_job(crate::CreateJobInput {
                title: Some(name.to_string()),
                ..Default::default()
            });
            let source = SourceFile {
                file_id: format!("diagram-fixture-{}", expected_start),
                original_name: name.to_string(),
                stored_name: name.to_string(),
                file_type: "pdf".to_string(),
                sha256: "fixture".to_string(),
                size_bytes: fs::metadata(&input).map(|meta| meta.len()).unwrap_or(0),
                role: "MainQuestion".to_string(),
                imported_at: chrono::Utc::now(),
            };
            job.source_files = vec![source.clone()];

            let ir = parse_pdf_with_pdfium(&job, &source, &input, &output, "auto")
                .expect("real raster diagram fixture should parse");
            let assets = ir
                .get("assets")
                .and_then(Value::as_array)
                .expect("assets array");
            let asset = assets
                .iter()
                .find(|asset| {
                    asset
                        .pointer("/diagramQuestionRegion/questionRange/0")
                        .and_then(Value::as_u64)
                        == Some(expected_start)
                })
                .expect("declared diagram question region asset");
            assert_eq!(
                asset
                    .pointer("/diagramQuestionRegion/questionRange/1")
                    .and_then(Value::as_u64),
                Some(expected_end)
            );
            assert_eq!(
                asset
                    .pointer("/diagramQuestionRegion/recoveryStatus")
                    .and_then(Value::as_str),
                Some("ocr_required")
            );
            assert_eq!(
                asset
                    .pointer("/diagramQuestionRegion/numberClosure")
                    .and_then(Value::as_bool),
                Some(false)
            );
            let asset_path = asset
                .get("path")
                .and_then(Value::as_str)
                .map(Path::new)
                .expect("asset path");
            assert!(asset_path.exists(), "rendered region must persist on disk");
            assert!(
                fs::metadata(asset_path)
                    .map(|meta| meta.len() > 10_000)
                    .unwrap_or(false),
                "rendered region should contain substantial source pixels"
            );
            let image_block = ir
                .get("pages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .flat_map(|page| {
                    page.get("blocks")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                })
                .find(|block| {
                    block.get("assetId").and_then(Value::as_str)
                        == asset.get("assetId").and_then(Value::as_str)
                })
                .expect("source-backed image block");
            assert_eq!(image_block.get("text").and_then(Value::as_str), Some(""));

            let shadow_dir = artifact_root.join(format!("q{}-shadow", expected_start));
            fs::create_dir_all(&shadow_dir).expect("create V2 shadow fixture directory");
            let shadow_output = shadow_dir.join(crate::pdf_facts_shadow::SHADOW_ARTIFACT_FILE);
            let shadow = crate::pdf_facts_shadow::write_pdf_facts_shadow_with_v1(
                &job,
                &source,
                &input,
                &shadow_output,
                Some(&ir),
            )
            .expect("V1 region asset should bridge into the physical shadow");
            let promoted = shadow
                .get("assets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|item| item.get("assetId") == asset.get("assetId"))
                .expect("canonical V2 page_crop asset");
            assert_eq!(
                promoted.get("kind").and_then(Value::as_str),
                Some("page_crop")
            );
            assert_eq!(
                promoted.get("extractionMode").and_then(Value::as_str),
                Some("page_crop")
            );
            serde_json::from_value::<crate::schema::DocumentIRV2>(shadow.clone())
                .expect("promoted diagram asset must preserve the typed DocumentIRV2 contract");
            let split = crate::authoring_pipeline::make_dynamic_split_candidates(
                &job.job_id,
                &job,
                Some(&ir),
            );
            let v1_authoring =
                crate::authoring_pipeline::make_dynamic_authoring_ir(&job, &split, Some(&ir));
            let v2_authoring = crate::ielts_grammar::build_authoring_v2_shadow(
                &job,
                &v1_authoring,
                &split,
                Some(&ir),
                Some(&shadow),
            )
            .expect("product grammar path should consume the promoted physical asset");
            assert!(v2_authoring
                .get("assets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|item| item.get("assetId") == asset.get("assetId")));
            assert!(v2_authoring
                .pointer("/quality/hardFailures")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|failure| {
                    failure.as_str() == Some("DIAGRAM_QUESTION_REGION_OCR_REQUIRED")
                }));
            let relative_path = promoted
                .get("relativePath")
                .and_then(Value::as_str)
                .expect("V2 relative path");
            assert!(
                shadow_dir
                    .join(relative_path.replace('/', std::path::MAIN_SEPARATOR_STR))
                    .exists(),
                "promoted V2 asset must be committed beside the product shadow artifact"
            );
        }
        eprintln!(
            "diagram question-region artifacts preserved at {}",
            artifact_root.display()
        );
    }

    #[test]
    fn extracted_line_text_normalizes_rotation_spacing_without_joining_ranges() {
        assert_eq!(
            canonicalize_extracted_line_text("14 High - level workers"),
            "14 High-level workers"
        );
        assert_eq!(
            canonicalize_extracted_line_text("A taking a break . B resting ."),
            "A taking a break. B resting."
        );
        assert_eq!(
            canonicalize_extracted_line_text("23 ________ . This absence"),
            "23 ________. This absence"
        );
        assert_eq!(canonicalize_extracted_line_text("A - B"), "A - B");
    }

    #[test]
    fn pdfium_parse_yields_real_bbox_when_library_present() {
        let sample =
            Path::new(r"D:\xwechat_files\wxid_zg93z3d7b4aq21_8fcc\msg\file\2026-06\PDF(1).pdf");
        if !sample.exists() {
            return; // sample or pdfium library not available in this environment
        }
        let guard = match pdfium_instance() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        let pdfium = match guard.as_ref() {
            Ok(pdfium) => pdfium,
            Err(_) => return,
        };
        let document = pdfium
            .load_pdf_from_file(sample, None)
            .expect("sample pdf should open");
        let mut found_real = false;
        for page in document.pages().iter() {
            let chars = collect_chars_with_origin(&page);
            for ch in &chars {
                // A real coordinate escapes the fabricated envelope [72..520].
                if ch.x > 520.5 || ch.x < 71.5 {
                    found_real = true;
                    break;
                }
            }
            if found_real {
                break;
            }
        }
        assert!(found_real, "expected at least one char with a real x coord");
    }

    #[test]
    fn build_blocks_from_chars_preserves_mixed_column_sections() {
        let mut chars = Vec::new();
        push_text_line(
            &mut chars,
            "LEFT PASSAGE TEXT WITH CLEAR COLUMN SHAPE",
            78.0,
            760.0,
        );
        push_text_line(
            &mut chars,
            "LEFT PASSAGE LINE THAT CONTINUES NATURALLY",
            78.0,
            751.0,
        );
        push_text_line(
            &mut chars,
            "RIGHT PASSAGE TEXT WITH CLEAR COLUMN SHAPE",
            336.0,
            742.0,
        );
        push_text_line(
            &mut chars,
            "RIGHT PASSAGE LINE THAT CONTINUES NATURALLY",
            336.0,
            733.0,
        );
        push_text_line(
            &mut chars,
            "A LATER FULL WIDTH PARAGRAPH CONTINUES DOWN THE PAGE WITH DIFFERENT WORD SPACING",
            82.0,
            500.0,
        );
        push_text_line(
            &mut chars,
            "Readers then see one uninterrupted block instead of a forced two column split",
            82.0,
            491.0,
        );

        let blocks = build_blocks_from_chars(&chars);

        assert!(
            blocks
                .iter()
                .any(|block| block.column_count == 2 && block.column_index == 0),
            "left column block should be detected"
        );
        assert!(
            blocks
                .iter()
                .any(|block| block.column_count == 2 && block.column_index == 1),
            "right column block should be detected"
        );

        let single_column_blocks = blocks
            .iter()
            .filter(|block| block.column_count == 1)
            .collect::<Vec<_>>();
        assert_eq!(
            single_column_blocks.len(),
            1,
            "bottom single-column section should remain a single block"
        );
        assert!(
            single_column_blocks[0]
                .text
                .contains("FULL WIDTH PARAGRAPH CONTINUES"),
            "single-column tail should survive as original passage text"
        );
        let max_two_column_section = blocks
            .iter()
            .filter(|block| block.column_count == 2)
            .map(|block| block.section_index)
            .max()
            .unwrap_or(0);
        assert!(
            single_column_blocks[0].section_index > max_two_column_section,
            "single-column tail should be emitted after the earlier two-column section"
        );
    }

    #[test]
    fn build_blocks_from_chars_preserves_centered_banner_inside_two_column_flow() {
        let mut chars = Vec::new();
        push_text_line(
            &mut chars,
            "LEFT COLUMN INTRODUCES THE FIRST IDEA",
            78.0,
            760.0,
        );
        push_text_line(
            &mut chars,
            "RIGHT COLUMN ADDS SUPPORTING DETAIL",
            336.0,
            756.0,
        );
        push_text_line(
            &mut chars,
            "LEFT COLUMN CONTINUES THE ARGUMENT",
            78.0,
            752.0,
        );
        push_text_line(
            &mut chars,
            "RIGHT COLUMN CONTINUES THE ARGUMENT",
            336.0,
            748.0,
        );
        push_text_line(&mut chars, "FURTHER EVIDENCE FROM JAPAN", 238.0, 744.0);
        push_text_line(
            &mut chars,
            "LEFT COLUMN RESUMES BELOW THE BANNER",
            78.0,
            736.0,
        );
        push_text_line(
            &mut chars,
            "RIGHT COLUMN RESUMES BELOW THE BANNER",
            336.0,
            732.0,
        );
        push_text_line(
            &mut chars,
            "LEFT COLUMN CLOSES WITH A FINAL CLAIM",
            78.0,
            728.0,
        );
        push_text_line(
            &mut chars,
            "RIGHT COLUMN CLOSES WITH A FINAL CLAIM",
            336.0,
            724.0,
        );

        let blocks = build_blocks_from_chars(&chars);
        let debug_blocks = blocks
            .iter()
            .map(|block| {
                format!(
                    "[section={} col={}/{} text={}]",
                    block.section_index, block.column_index, block.column_count, block.text
                )
            })
            .collect::<Vec<_>>()
            .join(" | ");
        let banner_index = blocks
            .iter()
            .position(|block| {
                block.column_count == 1 && block.text.contains("FURTHER EVIDENCE FROM JAPAN")
            })
            .expect("centered banner should remain a single-column block");

        assert_eq!(
            blocks[banner_index].text, "FURTHER EVIDENCE FROM JAPAN",
            "banner text should not be split into separate column fragments"
        );
        assert!(
            banner_index >= 2,
            "banner should appear after the opening two-column blocks: {}",
            debug_blocks
        );
        assert!(
            blocks
                .iter()
                .skip(banner_index + 1)
                .any(|block| block.column_count == 2 && block.column_index == 0),
            "left column should continue after the centered banner: {}",
            debug_blocks
        );
        assert!(
            blocks
                .iter()
                .skip(banner_index + 1)
                .any(|block| block.column_count == 2 && block.column_index == 1),
            "right column should continue after the centered banner: {}",
            debug_blocks
        );
    }

    #[test]
    fn adaptive_bands_snap_to_large_inter_row_layout_gap() {
        let mut chars = Vec::new();
        for (index, y) in [760.0, 748.0, 736.0, 724.0, 712.0, 660.0, 648.0, 636.0]
            .into_iter()
            .enumerate()
        {
            push_text_line(&mut chars, &format!("ROW {index} HAS ENOUGH TEXT"), 72.0, y);
        }
        // Extend the page span so the nominal first cut is around y=704; the
        // adaptive cut should instead use the strong 712->660 transition.
        push_text_line(&mut chars, "LOWER PAGE TEXT", 72.0, 460.0);
        let ranges = adaptive_horizontal_band_ranges(&chars, 460.0, 760.0);
        assert!(
            ranges
                .iter()
                .any(|(_, bottom)| (*bottom - 686.0).abs() < 1.0),
            "expected a cut in the large inter-row gap, got {ranges:?}"
        );
    }

    #[test]
    fn detect_column_gutters_finds_three_columns() {
        // Three non-overlapping columns separated by two gutters around x=185
        // and x=350.
        // Each column needs enough characters for the recursive gutter detector
        // to satisfy its per-side minimum (>=24 chars per sub-range).
        let mut chars = Vec::new();
        let ys = [760.0, 751.0, 742.0, 733.0, 724.0, 715.0, 706.0, 697.0];
        // Left column
        for (i, y) in ys.iter().enumerate() {
            push_text_line(&mut chars, &format!("LEFT COLUMN LINE {}", i + 1), 60.0, *y);
        }
        // Middle column
        for (i, y) in ys.iter().enumerate() {
            push_text_line(
                &mut chars,
                &format!("MIDDLE COLUMN LINE {}", i + 1),
                220.0,
                *y,
            );
        }
        // Right column
        for (i, y) in ys.iter().enumerate() {
            push_text_line(
                &mut chars,
                &format!("RIGHT COLUMN LINE {}", i + 1),
                380.0,
                *y,
            );
        }

        let x_min = chars.iter().map(|c| c.x).fold(f32::MAX, f32::min);
        let x_max = chars.iter().map(|c| c.x).fold(f32::MIN, f32::max);
        let gutters = detect_column_gutters(&chars, x_min, x_max);

        assert_eq!(
            gutters.len(),
            2,
            "expected two gutters for a 3-column layout, got {:?}",
            gutters
        );
        // First gutter should sit between left and middle column (~x=185).
        assert!(
            gutters[0] > 180.0 && gutters[0] < 240.0,
            "first gutter should be near x=200, got {}",
            gutters[0]
        );
        // Second gutter should sit between middle and right column (~x=350).
        assert!(
            gutters[1] > 300.0 && gutters[1] < 360.0,
            "second gutter should be near x=340, got {}",
            gutters[1]
        );
    }

    #[test]
    fn build_blocks_from_chars_preserves_three_column_sections() {
        let mut chars = Vec::new();
        let ys = [760.0, 751.0, 742.0, 733.0, 724.0, 715.0, 706.0, 697.0];
        for y in ys.iter() {
            push_text_line(&mut chars, "LEFT COL LINE TEXT", 60.0, *y);
            push_text_line(&mut chars, "MIDDLE COL LINE TEXT", 220.0, *y);
            push_text_line(&mut chars, "RIGHT COL LINE TEXT", 380.0, *y);
        }

        let blocks = build_blocks_from_chars(&chars);
        let column_indices: std::collections::HashSet<u8> = blocks
            .iter()
            .filter(|block| block.column_count == 3)
            .map(|block| block.column_index)
            .collect();
        assert!(
            column_indices.contains(&0)
                && column_indices.contains(&1)
                && column_indices.contains(&2),
            "expected all three column indices in a 3-column section, got blocks: {:?}",
            blocks
                .iter()
                .map(|block| format!(
                    "[section={} col={}/{:?} text={}]",
                    block.section_index, block.column_index, block.column_count, block.text
                ))
                .collect::<Vec<_>>()
        );
        assert!(
            blocks.iter().any(|block| block.column_count == 3),
            "expected at least one 3-column section block"
        );
    }

    #[test]
    fn partial_two_of_three_column_span_does_not_absorb_right_column() {
        let mut chars = Vec::new();
        for (index, y) in [760.0, 751.0, 742.0, 733.0, 715.0, 706.0, 697.0]
            .iter()
            .enumerate()
        {
            push_fixed_glyph_line(
                &mut chars,
                &format!("LEFT_FLOW_{index}_"),
                'L',
                22,
                60.0,
                *y,
            );
            push_fixed_glyph_line(
                &mut chars,
                &format!("MIDDLE_FLOW_{index}_"),
                'M',
                22,
                240.0,
                *y,
            );
            push_fixed_glyph_line(
                &mut chars,
                &format!("RIGHT_FLOW_{index}_"),
                'R',
                22,
                420.0,
                *y,
            );
        }
        // This title crosses the left/middle gutter but ends well before the
        // right column. Independent right-column prose shares its baseline.
        push_text_line(
            &mut chars,
            "PARTIAL TABLE TITLE SPANS LEFT AND MIDDLE",
            60.0,
            724.0,
        );
        push_text_line(&mut chars, "RIGHT_SIDE_PROSE_STAYS_SEPARATE", 420.0, 724.0);

        let blocks = build_blocks_from_chars(&chars);
        assert!(
            blocks
                .iter()
                .any(|block| block.text.contains("RIGHT_SIDE_PROSE_STAYS_SEPARATE")),
            "right-side prose must survive as source-backed text: {blocks:?}"
        );
        assert!(
            blocks.iter().all(|block| {
                !(block.text.contains("PARTIAL")
                    && block.text.contains("RIGHT_SIDE_PROSE_STAYS_SEPARATE"))
            }),
            "a partial [0,1] span must not absorb independent column 2: {blocks:?}"
        );
    }

    #[test]
    fn true_full_width_banner_across_three_columns_remains_single_block() {
        let mut chars = Vec::new();
        for (index, y) in [760.0, 751.0, 742.0, 715.0, 706.0, 697.0]
            .iter()
            .enumerate()
        {
            push_fixed_glyph_line(&mut chars, &format!("LEFT_{index}_"), 'L', 22, 60.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("MIDDLE_{index}_"), 'M', 22, 240.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("RIGHT_{index}_"), 'R', 22, 420.0, *y);
        }
        let banner = "FULL WIDTH BANNER CONTINUES ACROSS ALL THREE COLUMNS WITHOUT A COLUMN BREAK";
        push_text_line(&mut chars, banner, 90.0, 730.0);

        let blocks = build_blocks_from_chars(&chars);
        let banner_block = blocks
            .iter()
            .find(|block| block.text == banner)
            .expect("true full-width banner should remain source-exact");
        assert_eq!(banner_block.column_count, 1);
        assert!(
            blocks.iter().any(|block| block.column_count == 3),
            "surrounding uniform three-column flow must remain intact: {blocks:?}"
        );
    }

    #[test]
    fn build_blocks_from_chars_preserves_single_column_then_two_column_layout() {
        // Top: single-column full-width paragraph. Bottom: two-column flow.
        // This is the reverse of the existing mixed-column test and guards
        // against the layout switch being missed when it goes 1 -> 2.
        let mut chars = Vec::new();
        // Several full-width lines at the top so the single-column section has
        // enough density to be detected as its own section.
        for (i, y) in [760.0, 751.0, 742.0, 733.0].iter().enumerate() {
            push_text_line(
                &mut chars,
                &format!(
                    "FULL WIDTH INTRODUCTORY PARAGRAPH LINE NUMBER {} SPANS THE WHOLE PAGE",
                    i + 1
                ),
                78.0,
                *y,
            );
        }
        // Now switch to two columns lower down (a large y-gap separates them so
        // the layout detector sees two distinct bands).
        for y in [500.0, 491.0, 482.0, 473.0].iter() {
            push_text_line(&mut chars, "LEFT COLUMN PASSAGE TEXT LINE", 78.0, *y);
            push_text_line(&mut chars, "RIGHT COLUMN PASSAGE TEXT LINE", 336.0, *y);
        }

        let blocks = build_blocks_from_chars(&chars);
        let single_column_blocks: Vec<_> = blocks
            .iter()
            .filter(|block| block.column_count == 1)
            .collect();
        let two_column_blocks: Vec<_> = blocks
            .iter()
            .filter(|block| block.column_count == 2)
            .collect();

        assert!(
            !single_column_blocks.is_empty(),
            "expected a leading single-column section"
        );
        assert!(
            !two_column_blocks.is_empty(),
            "expected a trailing two-column section, got blocks: {:?}",
            blocks
                .iter()
                .map(|block| format!(
                    "[section={} col={}/{:?} text={}]",
                    block.section_index, block.column_index, block.column_count, block.text
                ))
                .collect::<Vec<_>>()
        );
        // The single-column section must come BEFORE the two-column section
        // (lower section_index) so reading order is preserved.
        let max_single_section = single_column_blocks
            .iter()
            .map(|block| block.section_index)
            .max()
            .unwrap_or(0);
        let min_two_section = two_column_blocks
            .iter()
            .map(|block| block.section_index)
            .min()
            .unwrap_or(0);
        assert!(
            min_two_section > max_single_section,
            "two-column section should come after the single-column intro"
        );
        assert!(
            two_column_blocks
                .iter()
                .any(|block| block.column_index == 0),
            "left column should be present in the two-column section"
        );
        assert!(
            two_column_blocks
                .iter()
                .any(|block| block.column_index == 1),
            "right column should be present in the two-column section"
        );
    }

    #[test]
    fn short_paragraph_tail_stays_with_its_wrapped_lines() {
        let lines = vec![
            (
                "A long sentence that wraps across the full text column".to_string(),
                [80.0, 750.0, 500.0, 760.0],
            ),
            (
                "and finishes here.".to_string(),
                [80.0, 737.0, 170.0, 747.0],
            ),
            (
                "A separate paragraph after a blank line.".to_string(),
                [80.0, 710.0, 460.0, 720.0],
            ),
        ];
        let blocks = group_lines_into_blocks(&lines);
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].0.ends_with("and finishes here."));
        assert_eq!(blocks[0].1, [80.0, 737.0, 500.0, 760.0]);
    }

    #[test]
    fn group_lines_into_blocks_respects_first_line_indent() {
        // Two paragraphs in a single column. The second paragraph's first line
        // is indented by ~3 character widths; it should NOT be merged into the
        // first paragraph.
        let mut chars = Vec::new();
        // Paragraph 1 (left edge x=80)
        push_text_line(&mut chars, "FIRST PARAGRAPH LINE ONE", 80.0, 760.0);
        push_text_line(&mut chars, "FIRST PARAGRAPH LINE TWO", 80.0, 751.0);
        // Paragraph 2 first line indented to x=100 (>2 char widths of indent)
        push_text_line(&mut chars, "SECOND PARAGRAPH OPENS HERE", 100.0, 742.0);
        push_text_line(&mut chars, "SECOND PARAGRAPH LINE TWO", 80.0, 733.0);

        let blocks = build_blocks_from_chars(&chars);
        // We expect at least 2 distinct paragraph blocks (one per paragraph).
        assert!(
            blocks.len() >= 2,
            "expected the indented paragraph to be split into its own block, got {} blocks: {:?}",
            blocks.len(),
            blocks
                .iter()
                .map(|block| block.text.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            blocks
                .iter()
                .any(|block| block.text.contains("SECOND PARAGRAPH OPENS")),
            "the indented opening line should belong to a block containing the second paragraph"
        );
    }

    #[test]
    fn band_looks_like_full_width_banner_accepts_multi_row_banner() {
        // A 5-row centered banner crossing a gutter at x=300. Previously the
        // <=3 row cap would reject this; the ratio-based check should accept.
        let mut chars = Vec::new();
        for (i, text) in [
            "FIGURE ONE CAPTION LINE",
            "WITH A SECOND LINE OF DETAIL",
            "AND A THIRD LINE OF CLARITY",
            "FOLLOWED BY A FOURTH LINE",
            "AND A FIFTH FINAL LINE",
        ]
        .iter()
        .enumerate()
        {
            // Center each line around x=180 (narrow + centered).
            let line_width = text.len() as f32 * 4.8;
            let x_start = 300.0 - line_width * 0.5;
            push_text_line(&mut chars, text, x_start, 760.0 - i as f32 * 9.0);
        }

        let rows = build_raw_rows(&chars, estimate_y_tolerance(&chars));
        assert!(
            rows.len() > 3,
            "test setup should have >3 banner rows, got {}",
            rows.len()
        );
        let result = band_looks_like_full_width_banner(&chars, 300.0, 60.0, 540.0);
        assert!(
            result,
            "a 5-row centered banner should be detected as a full-width banner band"
        );
    }

    #[test]
    fn build_blocks_splits_repeated_same_baseline_columns_with_narrow_gutter() {
        // Two dense columns share every baseline, like a PDF text layer that
        // emits the left and right question columns on the same physical row.
        // The gap between the final left glyph origin (x=282.4) and first
        // right glyph origin (x=300.4) is only 18pt. The old page-span-based
        // minimum gutter (>=10%, about 53pt here) merged each pair of rows.
        let mut chars = Vec::new();
        for (index, y) in [760.0, 749.0, 738.0, 727.0, 716.0, 705.0]
            .iter()
            .enumerate()
        {
            push_fixed_glyph_line(
                &mut chars,
                &format!("LEFT{:02}", index + 1),
                'L',
                54,
                28.0,
                *y,
            );
            push_fixed_glyph_line(
                &mut chars,
                &format!("RIGHT{:02}", index + 1),
                'R',
                54,
                300.4,
                *y,
            );
        }

        let x_min = chars.iter().map(|c| c.x).fold(f32::MAX, f32::min);
        let x_max = chars.iter().map(|c| c.x).fold(f32::MIN, f32::max);
        let gutters = detect_column_gutters(&chars, x_min, x_max);
        assert_eq!(
            gutters.len(),
            1,
            "the repeated 18pt gap should be accepted as one gutter: {:?}",
            gutters
        );
        assert!(
            gutters[0] > 282.4 && gutters[0] < 300.4,
            "gutter should lie between the two columns, got {}",
            gutters[0]
        );

        let blocks = build_blocks_from_chars(&chars);
        let left = blocks
            .iter()
            .find(|block| block.column_count == 2 && block.column_index == 0)
            .expect("left narrow-gutter column should be emitted separately");
        let right = blocks
            .iter()
            .find(|block| block.column_count == 2 && block.column_index == 1)
            .expect("right narrow-gutter column should be emitted separately");
        assert!(left.text.contains("LEFT01") && !left.text.contains("RIGHT01"));
        assert!(right.text.contains("RIGHT01") && !right.text.contains("LEFT01"));
        assert!(
            blocks
                .iter()
                .all(|block| { !(block.text.contains("LEFT") && block.text.contains("RIGHT")) }),
            "no emitted block may merge text from both columns: {:?}",
            blocks
                .iter()
                .map(|block| (&block.text, block.column_index, block.column_count))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn repair_cross_column_word_prefix_moves_only_lowercase_word_tails() {
        let mut left = vec![CharWithOrigin {
            ch: 'a',
            x: 290.0,
            y: 700.0,
            ..CharWithOrigin::UNMEASURED
        }];
        let mut right = vec![
            CharWithOrigin {
                ch: 'n',
                x: 301.0,
                y: 700.0,
                ..CharWithOrigin::UNMEASURED
            },
            CharWithOrigin {
                ch: 'C',
                x: 309.0,
                y: 700.0,
                ..CharWithOrigin::UNMEASURED
            },
        ];
        repair_cross_column_word_prefix(&mut left, &mut right, 300.0);
        assert_eq!(left.iter().map(|ch| ch.ch).collect::<String>(), "an");
        assert_eq!(right.iter().map(|ch| ch.ch).collect::<String>(), "C");

        let mut left = vec![
            CharWithOrigin {
                ch: 'N',
                x: 285.0,
                y: 680.0,
                ..CharWithOrigin::UNMEASURED
            },
            CharWithOrigin {
                ch: 'e',
                x: 290.0,
                y: 680.0,
                ..CharWithOrigin::UNMEASURED
            },
        ];
        let mut right = vec![
            CharWithOrigin {
                ch: 'i',
                x: 301.0,
                y: 680.0,
                ..CharWithOrigin::UNMEASURED
            },
            CharWithOrigin {
                ch: 'l',
                x: 306.0,
                y: 680.0,
                ..CharWithOrigin::UNMEASURED
            },
        ];
        repair_cross_column_word_prefix(&mut left, &mut right, 300.0);
        assert_eq!(left.iter().map(|ch| ch.ch).collect::<String>(), "Ne");
        assert_eq!(right.iter().map(|ch| ch.ch).collect::<String>(), "il");

        let mut left = vec![CharWithOrigin {
            ch: 't',
            x: 290.0,
            y: 660.0,
            ..CharWithOrigin::UNMEASURED
        }];
        let mut right = vec![CharWithOrigin {
            ch: 'A',
            x: 301.0,
            y: 660.0,
            ..CharWithOrigin::UNMEASURED
        }];
        repair_cross_column_word_prefix(&mut left, &mut right, 300.0);
        assert_eq!(left.iter().map(|ch| ch.ch).collect::<String>(), "t");
        assert_eq!(right.iter().map(|ch| ch.ch).collect::<String>(), "A");
    }

    #[test]
    fn banner_detection_keeps_independent_column_word_tail_in_column_flow() {
        let mut line = Vec::new();
        for index in 0..55 {
            let ch = match index {
                53 => 'N',
                54 => 'e',
                _ => 'x',
            };
            line.push(CharWithOrigin {
                ch,
                x: 28.0 + index as f32 * 4.8,
                y: 700.0,
                ..CharWithOrigin::UNMEASURED
            });
        }
        line.extend([
            CharWithOrigin {
                ch: 'i',
                x: 301.0,
                y: 700.0,
                ..CharWithOrigin::UNMEASURED
            },
            CharWithOrigin {
                ch: 'l',
                x: 306.0,
                y: 700.0,
                ..CharWithOrigin::UNMEASURED
            },
        ]);

        assert!(
            !is_full_width_banner_row(&line, 300.0, 28.0, 520.0),
            "a page-edge left line plus a split-adjacent lowercase tail is a two-column row"
        );
    }

    #[test]
    fn middle_bucket_continuation_distinguishes_false_three_column_band() {
        let continuation_rows = (0..3)
            .map(|row_index| {
                let mut row = Vec::new();
                for index in 0..8 {
                    row.push(CharWithOrigin {
                        ch: 'l',
                        // The left fragment ends one normal glyph advance
                        // before the would-be middle bucket. This is a word
                        // continuation, not an independent column boundary.
                        x: 126.4 + index as f32 * 4.8,
                        y: 700.0 - row_index as f32 * 11.0,
                        ..CharWithOrigin::UNMEASURED
                    });
                    row.push(CharWithOrigin {
                        ch: 'm',
                        x: 164.8 + index as f32 * 4.8,
                        y: 700.0 - row_index as f32 * 11.0,
                        ..CharWithOrigin::UNMEASURED
                    });
                    row.push(CharWithOrigin {
                        ch: 'r',
                        x: 306.6 + index as f32 * 4.8,
                        y: 700.0 - row_index as f32 * 11.0,
                        ..CharWithOrigin::UNMEASURED
                    });
                }
                row.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap());
                row
            })
            .collect::<Vec<_>>();
        assert!(middle_bucket_is_gutter_continuation(
            &continuation_rows,
            164.0,
            264.0
        ));

        // A compact genuine middle column can also start immediately after
        // first_split. What distinguishes it is the stable typographic gutter
        // before that start, not an arbitrary minimum inset from the split.
        let compact_real_middle_rows = continuation_rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|ch| CharWithOrigin {
                        x: if ch.x < 164.0 { ch.x - 12.0 } else { ch.x },
                        ..*ch
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        assert!(!middle_bucket_is_gutter_continuation(
            &compact_real_middle_rows,
            164.0,
            264.0
        ));
    }

    #[test]
    fn sparse_internal_band_inherits_matching_two_column_gutter() {
        let mut chars = Vec::new();
        for (index, y) in [760.0, 749.0, 738.0, 727.0].iter().enumerate() {
            push_fixed_glyph_line(&mut chars, &format!("TOPLEFT{index}"), 'L', 34, 60.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("TOPRIGHT{index}"), 'R', 34, 340.0, *y);
        }
        // This one-row continuation occupies only the left column and cannot
        // prove a gutter by itself. It sits in its own fixed-height band.
        push_text_line(&mut chars, "SPARSE LEFT CONTINUATION", 60.0, 680.0);
        for (index, y) in [635.0, 624.0, 613.0, 602.0].iter().enumerate() {
            push_fixed_glyph_line(&mut chars, &format!("BOTTOMLEFT{index}"), 'L', 34, 60.0, *y);
            push_fixed_glyph_line(
                &mut chars,
                &format!("BOTTOMRIGHT{index}"),
                'R',
                34,
                340.0,
                *y,
            );
        }

        let sections = detect_layout_sections(&chars);
        assert_eq!(
            sections.len(),
            1,
            "the sparse internal band must not fracture one two-column flow: {sections:?}"
        );
        assert_eq!(sections[0].column_count, 2);

        let blocks = build_blocks_from_chars(&chars);
        let sparse = blocks
            .iter()
            .find(|block| block.text.contains("SPARSE LEFT CONTINUATION"))
            .expect("sparse continuation block");
        assert_eq!(sparse.column_count, 2);
        assert_eq!(sparse.column_index, 0);
    }

    #[test]
    fn sparse_edge_band_keeps_shifted_two_column_ownership() {
        let mut chars = Vec::new();
        // The sparse top band is a genuine inset two-column panel. Both of
        // its columns sit to the left of the body layout's gutter, so copying
        // the body gutter would collapse TOPRIGHT into the left column.
        for (index, y) in [760.0, 749.0, 738.0].iter().enumerate() {
            push_fixed_glyph_line(&mut chars, &format!("TOPLEFT{index}"), 'L', 16, 60.0, *y);
            // Offset the two columns vertically, as happens in question cards
            // whose left and right items wrap to different baselines.
            push_fixed_glyph_line(
                &mut chars,
                &format!("TOPRIGHT{index}"),
                'R',
                13,
                230.0,
                *y - 4.0,
            );
        }
        for y in [690.0, 679.0, 668.0, 657.0].iter() {
            push_fixed_glyph_line(&mut chars, "B", 'L', 42, 60.0, *y);
            push_fixed_glyph_line(&mut chars, "R", 'R', 10, 330.0, *y);
        }

        let page_x_min = chars.iter().map(|ch| ch.x).fold(f32::MAX, f32::min);
        let page_x_max = chars.iter().map(|ch| ch.x).fold(f32::MIN, f32::max);
        let top_chars = chars
            .iter()
            .copied()
            .filter(|ch| ch.y > 704.0)
            .collect::<Vec<_>>();
        let top_gutters = detect_column_gutters(&top_chars, page_x_min, page_x_max);
        assert_eq!(
            top_gutters.len(),
            1,
            "test precondition: sparse inset panel must expose its own gutter: {top_gutters:?}"
        );

        let sections = detect_layout_sections(&chars);
        assert_eq!(
            sections.iter().map(|s| s.column_count).collect::<Vec<_>>(),
            vec![2, 2],
            "same column count must not erase a real gutter transition: {sections:?}"
        );
        assert!(
            (sections[0].gutters[0] - sections[1].gutters[0]).abs() > 50.0,
            "the inset panel and body must retain their distinct gutters: {sections:?}"
        );

        let blocks = build_blocks_from_chars(&chars);
        let top_right = blocks
            .iter()
            .find(|block| block.text.contains("TOPRIGHT"))
            .expect("top-right panel column");
        assert_eq!(top_right.column_count, 2);
        assert_eq!(
            top_right.column_index, 1,
            "TOPRIGHT must remain owned by the inset panel's right column: {blocks:?}"
        );
    }

    #[test]
    fn sparse_edge_inheritance_accepts_only_source_continuous_changed_tail() {
        let mut adjacent = Vec::new();
        for (index, y) in [760.0, 749.0, 738.0, 727.0].iter().enumerate() {
            push_fixed_glyph_line(&mut adjacent, &format!("LEFT{index}"), 'L', 34, 28.0, *y);
            push_fixed_glyph_line(&mut adjacent, &format!("RIGHT{index}"), 'R', 24, 306.0, *y);
        }

        let mut sparse = Vec::new();
        push_text_line(&mut sparse, "sug", 210.0, 700.0);
        push_text_line(&mut sparse, "gested by Neil", 229.0, 700.0);
        for (index, y) in [689.0, 678.0, 667.0].iter().enumerate() {
            push_fixed_glyph_line(&mut sparse, &format!("OPTION{index}"), 'L', 20, 28.0, *y);
            push_fixed_glyph_line(&mut sparse, &format!("ANSWER{index}"), 'R', 24, 306.0, *y);
        }

        assert!(sparse_edge_ownership_changes_are_left_continuations(
            &sparse, 228.0, 280.0, &adjacent
        ));

        let mut independent = sparse.clone();
        for ch in independent
            .iter_mut()
            .filter(|ch| ch.y == 700.0 && ch.x >= 229.0)
        {
            ch.y -= 4.0;
        }
        assert!(
            !sparse_edge_ownership_changes_are_left_continuations(
                &independent,
                228.0,
                280.0,
                &adjacent,
            ),
            "a separate-baseline inset column is not a source-continuous left tail"
        );
    }

    #[test]
    fn genuine_three_to_two_column_transition_is_not_collapsed() {
        let mut chars = Vec::new();
        for (index, y) in [760.0, 751.0, 742.0, 733.0, 724.0, 715.0]
            .iter()
            .enumerate()
        {
            push_fixed_glyph_line(&mut chars, &format!("LEFT3{index}"), 'L', 20, 60.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("MIDDLE3{index}"), 'M', 20, 220.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("RIGHT3{index}"), 'R', 20, 380.0, *y);
        }
        // The lower layout intentionally merges the old left+middle region
        // into a wide left column. Its one gutter is close to the upper
        // section's second gutter, which is exactly the shape that a false
        // three-column repair must distinguish from a real 3 -> 2 switch.
        for (index, y) in [704.0, 695.0, 686.0, 677.0, 668.0, 659.0]
            .iter()
            .enumerate()
        {
            push_fixed_glyph_line(&mut chars, &format!("WIDELEFT2{index}"), 'L', 50, 60.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("RIGHT2{index}"), 'R', 20, 380.0, *y);
        }

        let sections = detect_layout_sections(&chars);
        assert_eq!(
            sections.iter().map(|s| s.column_count).collect::<Vec<_>>(),
            vec![3, 2],
            "a genuine adjacent 3 -> 2 transition must remain intact: {sections:?}"
        );
    }

    #[test]
    fn compact_genuine_three_to_two_column_transition_is_not_collapsed() {
        let mut chars = Vec::new();
        for (index, y) in [760.0, 751.0, 742.0, 733.0, 724.0, 715.0]
            .iter()
            .enumerate()
        {
            // The middle column begins only one narrow typographic gutter
            // after the left column. Its first glyph therefore sits close to
            // the recursively detected first split, but the repeated 17.8pt
            // separation is still an independent-column boundary.
            push_fixed_glyph_line(&mut chars, &format!("CL{index}"), 'L', 20, 60.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("CM{index}"), 'M', 20, 169.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("CR{index}"), 'R', 20, 380.0, *y);
        }
        for (index, y) in [704.0, 695.0, 686.0, 677.0, 668.0, 659.0]
            .iter()
            .enumerate()
        {
            push_fixed_glyph_line(&mut chars, &format!("CWL{index}"), 'L', 50, 60.0, *y);
            push_fixed_glyph_line(&mut chars, &format!("CWR{index}"), 'R', 20, 380.0, *y);
        }

        let sections = detect_layout_sections(&chars);
        assert_eq!(
            sections.iter().map(|s| s.column_count).collect::<Vec<_>>(),
            vec![3, 2],
            "a compact but independently separated middle column must survive an adjacent 3 -> 2 transition: {sections:?}"
        );
    }

    #[test]
    fn checked_in_complex_fixture_keeps_completion_rows_single_column() {
        let guard = match pdfium_instance() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        let cached = guard.as_ref();
        let Ok(pdfium) = cached.as_ref() else {
            return;
        };
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/parser/complex-reading.pdf");
        let document = pdfium
            .load_pdf_from_file(&path, None)
            .expect("checked-in complex fixture should open");
        let page = document.pages().get(0).expect("fixture page");
        let chars = collect_chars_with_origin(&page);
        let sections = detect_layout_sections(&chars);
        assert!(
            sections.iter().all(|section| section.column_count == 1),
            "continuous completion/table/answer rows are not three columns: {sections:?}"
        );

        let blocks = build_blocks_from_chars(&chars);
        let texts = blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>();
        assert!(texts.iter().any(|text| {
            text.contains(
                "Questions 4-5 Complete the table below. Choose ONE WORD ONLY from the passage for each answer.",
            )
        }), "Q4-5 instruction must remain one source-backed row: {texts:?}");
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Answers 1 TRUE 2 FALSE 3 NOT GIVEN 4 maps 5 diaries")),
            "answer evidence including q5 diaries must remain intact: {texts:?}"
        );
    }

    #[test]
    fn synthetic_completion_table_rows_do_not_create_recursive_gutters() {
        // Mirrors the geometry of the checked-in complex fixture without
        // requiring the native pdfium library. The long instruction/answer
        // rows and short `item | location` rows are intentionally mixed: a
        // histogram valley in this shape must remain one reading flow.
        let mut chars = Vec::new();
        push_text_line(
            &mut chars,
            "Questions 4-5 Complete the table below. Choose ONE WORD ONLY from the passage for each answer.",
            72.0,
            780.0,
        );
        push_text_line(&mut chars, "Item | Location", 72.0, 758.0);
        push_text_line(&mut chars, "maps | room", 72.0, 736.0);
        push_text_line(&mut chars, "diaries | room", 72.0, 714.0);
        push_text_line(
            &mut chars,
            "Answers 1 TRUE 2 FALSE 3 NOT GIVEN 4 maps 5 diaries",
            72.0,
            692.0,
        );

        let sections = detect_layout_sections(&chars);
        assert!(
            sections.iter().all(|section| section.column_count == 1),
            "single-column completion/table rows must not be recursively split: {sections:?}"
        );
        let blocks = build_blocks_from_chars(&chars);
        let texts = blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>();
        assert!(
            texts.iter().any(|text| text.contains("diaries | room")),
            "the final table row must remain source-backed: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Answers 1 TRUE 2 FALSE 3 NOT GIVEN 4 maps 5 diaries")),
            "answer evidence must remain intact: {texts:?}"
        );
    }

    #[test]
    fn dominant_right_edge_repairs_only_source_continuous_left_spills() {
        let split_x = 252.0;
        let mut segment_chars = Vec::new();
        for (index, y) in [740.0, 729.0, 718.0, 707.0].iter().enumerate() {
            push_text_line(&mut segment_chars, &format!("LEFT ROW {index}"), 28.0, *y);
            push_text_line(&mut segment_chars, &format!("RIGHT ROW {index}"), 306.0, *y);
        }
        // `from` is source-continuous with NUMBER but lies to the right of
        // the histogram split. `price` begins at the repeated true edge.
        push_text_line(&mut segment_chars, "NUMBER from", 220.0, 696.0);
        push_text_line(&mut segment_chars, "price while claims", 306.0, 696.0);

        let rows = build_raw_rows(&segment_chars, estimate_y_tolerance(&segment_chars));
        let dominant_edge = dominant_right_column_edge(&rows, split_x)
            .expect("the repeated x=306 right-column edge should be established");
        assert!((dominant_edge - 306.0).abs() <= 6.0, "{dominant_edge}");

        let spill_row = rows
            .iter()
            .find(|row| row.iter().any(|ch| ch.ch == 'N' && ch.x >= 220.0))
            .expect("spill row");
        let mut left = spill_row
            .iter()
            .copied()
            .filter(|ch| ch.x < split_x)
            .collect::<Vec<_>>();
        let mut right = spill_row
            .iter()
            .copied()
            .filter(|ch| ch.x >= split_x)
            .collect::<Vec<_>>();
        repair_cross_column_prefix_before_dominant_edge(
            &mut left,
            &mut right,
            split_x,
            dominant_edge,
        );
        let left_text = build_lines_within_column_refined(&left, estimate_y_tolerance(&left))
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join(" ");
        let right_text = build_lines_within_column_refined(&right, estimate_y_tolerance(&right))
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(left_text.contains("NUMBER from"), "{left_text:?}");
        assert!(right_text.starts_with("price"), "{right_text:?}");

        // Explicit pdfium whitespace in the stranded span must not stop a
        // multi-word continuation such as `e time` from returning to `mor`.
        let mut left = vec![
            CharWithOrigin {
                ch: 'm',
                x: 240.0,
                y: 680.0,
                ..CharWithOrigin::UNMEASURED
            },
            CharWithOrigin {
                ch: 'o',
                x: 244.8,
                y: 680.0,
                ..CharWithOrigin::UNMEASURED
            },
            CharWithOrigin {
                ch: 'r',
                x: 249.6,
                y: 680.0,
                ..CharWithOrigin::UNMEASURED
            },
        ];
        let mut right = Vec::new();
        push_text_line(&mut right, "e time", 254.4, 680.0);
        push_text_line(&mut right, "therapies", 306.0, 680.0);
        repair_cross_column_prefix_before_dominant_edge(
            &mut left,
            &mut right,
            split_x,
            dominant_edge,
        );
        let left_text = build_lines_within_column_refined(&left, estimate_y_tolerance(&left))
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join(" ");
        let right_text = build_lines_within_column_refined(&right, estimate_y_tolerance(&right))
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(left_text, "more time");
        assert_eq!(right_text, "therapies");

        let mut left = Vec::new();
        push_text_line(&mut left, "Ne", 240.0, 660.0);
        let mut right = Vec::new();
        push_text_line(&mut right, "il", 253.0, 660.0);
        repair_cross_column_prefix_before_dominant_edge(
            &mut left,
            &mut right,
            split_x,
            dominant_edge,
        );
        assert_eq!(left.iter().map(|ch| ch.ch).collect::<String>(), "Neil");
        assert!(right.is_empty());
    }

    #[test]
    fn dominant_right_edge_does_not_steal_real_right_column_openings() {
        let split_x = 252.0;
        let dominant_edge = 306.0;
        let make_left = || {
            vec![
                CharWithOrigin {
                    ch: 'l',
                    x: 238.0,
                    y: 680.0,
                    ..CharWithOrigin::UNMEASURED
                },
                CharWithOrigin {
                    ch: 'e',
                    x: 242.8,
                    y: 680.0,
                    ..CharWithOrigin::UNMEASURED
                },
                CharWithOrigin {
                    ch: 'f',
                    x: 247.6,
                    y: 680.0,
                    ..CharWithOrigin::UNMEASURED
                },
            ]
        };

        // A long, continuous right-column sentence may cross the dominant x
        // coordinate, but it has no second source run separated by a gutter.
        let mut left = make_left();
        let mut right = Vec::new();
        push_text_line(&mut right, "in contrast with earlier results", 253.0, 680.0);
        let original = right.iter().map(|ch| ch.ch).collect::<String>();
        repair_cross_column_prefix_before_dominant_edge(
            &mut left,
            &mut right,
            split_x,
            dominant_edge,
        );
        assert_eq!(right.iter().map(|ch| ch.ch).collect::<String>(), original);

        // A short independent label/item beginning at the established right
        // edge also remains right-owned.
        let mut left = make_left();
        let mut right = Vec::new();
        push_text_line(&mut right, "map", 306.0, 660.0);
        repair_cross_column_prefix_before_dominant_edge(
            &mut left,
            &mut right,
            split_x,
            dominant_edge,
        );
        assert_eq!(right.iter().map(|ch| ch.ch).collect::<String>(), "map");
    }

    /// The Geodiversity article is a real mixed-layout page: its table spans
    /// the left and middle columns while prose continues independently in the
    /// right column. Keep this as an opt-in corpus regression because the
    /// fixture lives outside the repository. A block crossing the table/right
    /// boundary is evidence that two physical streams were silently merged.
    #[test]
    #[ignore = "requires the local ReadingPractice corpus"]
    fn real_geodiversity_pages_keep_table_and_right_column_blocks_separate() {
        let input = Path::new(
            r"C:\Users\lenovo\Desktop\working space\0.3.1 working\ReadingPractice\PDF\26. P2 - Geodiversity 地质多样性.pdf",
        );
        if !input.exists() {
            return;
        }
        let output = std::env::temp_dir().join("pdf2test-geodiversity-layout-regression.json");
        let mut job = crate::job_store::make_job(crate::CreateJobInput {
            title: Some("Geodiversity layout regression".to_string()),
            ..Default::default()
        });
        let source = SourceFile {
            file_id: "geodiversity-layout-regression".to_string(),
            original_name: input
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("geodiversity.pdf")
                .to_string(),
            stored_name: "geodiversity.pdf".to_string(),
            file_type: "pdf".to_string(),
            sha256: "fixture".to_string(),
            size_bytes: fs::metadata(input).map(|meta| meta.len()).unwrap_or(0),
            role: "MainQuestion".to_string(),
            imported_at: chrono::Utc::now(),
        };
        job.source_files = vec![source.clone()];
        let ir = parse_pdf_with_pdfium(&job, &source, input, &output, "auto")
            .expect("Geodiversity fixture should parse through the product pdfium path");

        for (page_number, expected_text) in [(4_u64, "Physical Restraint"), (5, "Mobile Rangers")] {
            let page = ir
                .get("pages")
                .and_then(Value::as_array)
                .and_then(|pages| {
                    pages.iter().find(|page| {
                        page.get("pageIndex").and_then(Value::as_u64) == Some(page_number)
                    })
                })
                .expect("fixture page should be present");
            let blocks = page
                .get("blocks")
                .and_then(Value::as_array)
                .expect("fixture page blocks should be present");
            assert!(
                blocks.iter().any(|block| {
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains(expected_text))
                }),
                "expected independent right-column text on page {page_number}: {blocks:?}"
            );
            let cross_column = blocks
                .iter()
                .filter(|block| {
                    // Page headers intentionally place independent metadata
                    // runs near the right edge; the content assertion below
                    // starts after that header section.
                    if block.get("_epic8LayoutSection").and_then(Value::as_u64) == Some(0) {
                        return false;
                    }
                    let Some(bbox) = block.get("bbox").and_then(Value::as_array) else {
                        return false;
                    };
                    let left = bbox.first().and_then(Value::as_f64).unwrap_or(0.0);
                    let right = bbox.get(2).and_then(Value::as_f64).unwrap_or(0.0);
                    left < 400.0 && right > 405.0
                })
                .collect::<Vec<_>>();
            assert!(
                cross_column.is_empty(),
                "page {page_number} merged left/middle table content with right prose: {cross_column:?}"
            );
        }
        let _ = fs::remove_file(&output);
    }

    fn listening_fixture_path() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/golden/private-real/listening-vol7-t9.pdf")
    }

    #[test]
    #[ignore = "private PDF A/B diagnostic for f922690; writes artifacts/v1-blockcount-drift.json"]
    fn diagnose_short_tail_blockcount_drift() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let guard = pdfium_instance().expect("PDFium required for an actual A/B comparison");
        let pdfium = guard.as_ref().expect("PDFium initialization");
        let mut reports = Vec::new();
        for name in [
            "chili-peppers",
            "conformity",
            "fishbourne-roman-palace",
            "listening-to-the-ocean",
            "organisational-design",
            "petri-dish",
            "sleep-study",
            "western-celebrity",
        ] {
            let path = root.join(format!("fixtures/golden/private-real/{name}.pdf"));
            let document = pdfium
                .load_pdf_from_file(&path, None)
                .expect("private PDF required");
            let mut modern = 0;
            let mut historical = 0;
            let mut examples = Vec::new();
            for (page_index, page) in document.pages().iter().enumerate() {
                let chars = collect_chars_with_origin(&page);
                let current = build_blocks_from_chars_with_short_tails(&chars, true);
                let before = build_blocks_from_chars_with_short_tails(&chars, false);
                modern += current.len();
                historical += before.len();
                for block in &current {
                    let parts: Vec<_> = before
                        .iter()
                        .filter(|old| block.text.contains(&old.text))
                        .collect();
                    if parts.len() > 1 && examples.len() < 3 {
                        examples.push(serde_json::json!({"page":page_index+1,"after":{"text":block.text,"bbox":block.bbox},"before":parts.iter().map(|part|serde_json::json!({"text":part.text,"bbox":part.bbox})).collect::<Vec<_>>()}));
                    }
                }
            }
            let baseline: serde_json::Value = serde_json::from_slice(
                &std::fs::read(root.join(format!("fixtures/golden/baseline/v1/{name}.json")))
                    .unwrap(),
            )
            .unwrap();
            reports.push(serde_json::json!({"fixture":name,"baselineBlockCount":baseline["observed"]["blockCount"],"withoutShortTailMerge":historical,"current":modern,"examples":examples}));
        }
        // The product parser also adds blank-page placeholders and diagram images.
        // Count those separately, after releasing the process-wide PDFium lock.
        drop(guard);
        let scratch = std::env::temp_dir().join(format!("v1-drift-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&scratch).unwrap();
        for report in &mut reports {
            let name = report["fixture"].as_str().unwrap().to_string();
            let input = root.join(format!("fixtures/golden/private-real/{name}.pdf"));
            let mut job = crate::job_store::make_job(crate::CreateJobInput {
                title: Some(name.clone()),
                ..Default::default()
            });
            let source = SourceFile {
                file_id: name.clone(),
                original_name: format!("{name}.pdf"),
                stored_name: format!("{name}.pdf"),
                file_type: "pdf".into(),
                sha256: "diagnostic".into(),
                size_bytes: fs::metadata(&input).unwrap().len(),
                role: "MainQuestion".into(),
                imported_at: chrono::Utc::now(),
            };
            job.source_files = vec![source.clone()];
            let ir = parse_pdf_with_pdfium(
                &job,
                &source,
                &input,
                &scratch.join(format!("{name}.json")),
                "auto",
            )
            .unwrap();
            let blocks: Vec<_> = ir["pages"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|page| page["blocks"].as_array().unwrap())
                .collect();
            report["productBlockCount"] = json!(blocks.len());
            report["nonGeometryBlocks"]=json!(blocks.iter().filter(|block|block["blockType"]=="image" || block["text"].as_str().is_some_and(|s|s.starts_with("[No extractable text"))).map(|block|json!({"blockType":block["blockType"],"text":block["text"],"bbox":block["bbox"]})).collect::<Vec<_>>());
        }
        let output = root.join("artifacts/v1-blockcount-drift.json");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::write(&output,serde_json::to_vec_pretty(&serde_json::json!({"candidateCommit":"f9226902eedb4872f33e88a4adfe9508b3e1f54a","method":"same PDFium, same glyphs; only aligned short-tail merge toggled","fixtures":reports})).unwrap()).unwrap();
        println!("{}", output.display());
    }

    /// Block texts for every page of a PDF through the product line builder.
    /// `strip_metrics` removes glyph advance/font-size data so the legacy
    /// origin-gap-only word assembly can be compared on the same characters.
    fn page_block_texts(path: &Path, strip_metrics: bool) -> Option<Vec<Vec<String>>> {
        let guard = pdfium_instance().ok()?;
        let pdfium = guard.as_ref().ok()?;
        let document = pdfium.load_pdf_from_file(path, None).ok()?;
        let mut pages = Vec::new();
        for page in document.pages().iter() {
            let mut chars = collect_chars_with_origin(&page);
            if strip_metrics {
                for ch in &mut chars {
                    ch.glyph_right = None;
                    ch.font_size = None;
                }
            }
            pages.push(
                build_blocks_from_chars(&chars)
                    .into_iter()
                    .map(|block| block.text)
                    .collect(),
            );
        }
        Some(pages)
    }

    #[test]
    fn real_listening_instruction_lines_regain_word_spaces() {
        let path = listening_fixture_path();
        if !path.exists() {
            return;
        }
        let Some(pages) = page_block_texts(&path, false) else {
            return;
        };
        let page_two = pages
            .get(1)
            .expect("listening fixture has page 2")
            .join("\n");
        assert!(
            page_two.contains("Questions 1-4"),
            "page 2 must expose a spaced question range: {page_two}"
        );
        assert!(
            page_two.contains("Complete the form below"),
            "page 2 must expose the spaced completion instruction: {page_two}"
        );
    }

    #[test]
    fn glyph_advance_gaps_split_words_without_space_characters() {
        // 10pt font, 5pt glyph advances, no space characters in the stream:
        // "Questions" and "1-4" are separated by a 2.5pt (0.25em) blank run,
        // far below the legacy 2.5x-median origin threshold.
        let mut chars = Vec::new();
        let mut x = 72.0;
        for (word_index, word) in ["Questions", "1-4"].iter().enumerate() {
            if word_index > 0 {
                x += 2.5;
            }
            for ch in word.chars() {
                chars.push(CharWithOrigin {
                    ch,
                    x,
                    y: 700.0,
                    glyph_right: Some(x + 5.0),
                    font_size: Some(10.0),
                    generated: false,
                });
                x += 5.0;
            }
        }
        let lines = build_lines_within_column_refined(&chars, estimate_y_tolerance(&chars));
        assert_eq!(lines[0].0, "Questions 1-4");

        // Tight kerning (a small negative/positive gap) never splits a word.
        let mut kerned = Vec::new();
        let mut x = 72.0;
        for (index, ch) in "AVAILABLE".chars().enumerate() {
            let advance = if index % 2 == 0 { 4.6 } else { 5.3 };
            kerned.push(CharWithOrigin {
                ch,
                x,
                y: 700.0,
                glyph_right: Some(x + 5.0),
                font_size: Some(10.0),
                generated: false,
            });
            x += advance;
        }
        let lines = build_lines_within_column_refined(&kerned, estimate_y_tolerance(&kerned));
        assert_eq!(lines[0].0, "AVAILABLE");
    }

    fn collect_reading_fixture_pdfs(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_reading_fixture_pdfs(&path, found);
            } else if path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
                && !path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("listening-"))
            {
                found.push(path);
            }
        }
    }

    /// Hard invariant for the glyph-gap word splitter: on every reading PDF
    /// fixture present (checked-in parser/synthetic fixtures plus any local
    /// private-real corpus), block segmentation is unchanged and each block's
    /// text differs from the legacy origin-gap-only text in whitespace only.
    #[test]
    fn glyph_gap_word_split_changes_only_whitespace_on_reading_fixtures() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures");
        let mut pdfs = Vec::new();
        collect_reading_fixture_pdfs(&root.join("parser"), &mut pdfs);
        collect_reading_fixture_pdfs(&root.join("golden"), &mut pdfs);
        pdfs.sort();
        let squash = |text: &str| {
            text.chars()
                .filter(|ch| !ch.is_whitespace())
                .collect::<String>()
        };
        let mut checked = 0usize;
        let mut whitespace_diffs = Vec::<String>::new();
        for pdf in &pdfs {
            let (Some(legacy), Some(current)) =
                (page_block_texts(pdf, true), page_block_texts(pdf, false))
            else {
                return; // pdfium unavailable in this environment
            };
            checked += 1;
            let name = pdf.file_name().unwrap().to_string_lossy().to_string();
            assert_eq!(legacy.len(), current.len(), "{name}: page count changed");
            for (page_index, (legacy_page, current_page)) in
                legacy.iter().zip(current.iter()).enumerate()
            {
                assert_eq!(
                    legacy_page.len(),
                    current_page.len(),
                    "{name} page {}: block segmentation changed",
                    page_index + 1
                );
                for (legacy_text, current_text) in legacy_page.iter().zip(current_page.iter()) {
                    assert_eq!(
                        squash(legacy_text),
                        squash(current_text),
                        "{name} page {}: non-whitespace text changed",
                        page_index + 1
                    );
                    if legacy_text != current_text {
                        whitespace_diffs.push(format!(
                            "{name} p{}: {legacy_text:?} -> {current_text:?}",
                            page_index + 1
                        ));
                    }
                }
            }
        }
        eprintln!(
            "glyph-gap invariant: {checked} reading PDFs, {} whitespace-only block diffs",
            whitespace_diffs.len()
        );
        for diff in &whitespace_diffs {
            eprintln!("  {diff}");
        }
    }
}

/// End-to-end over real PDFium with tiny hand-written PDFs.
#[cfg(test)]
mod generated_pdf_tests {
    use super::*;

    /// Build a PDF from `(content_stream, rotate)` pages. Every page shares
    /// Helvetica as `/F1` and a 1x1 grey image as `/Im0`.
    fn build_pdf(pages: &[(String, u16)]) -> Vec<u8> {
        let kids = (0..pages.len())
            .map(|i| format!("{} 0 R", 5 + i * 2))
            .collect::<Vec<_>>()
            .join(" ");
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {} >>", pages.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
            "<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 1 >>\nstream\nx\nendstream".to_string(),
        ];
        for (index, (content, rotate)) in pages.iter().enumerate() {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Rotate {rotate} /Resources << /Font << /F1 3 0 R >> /XObject << /Im0 4 0 R >> >> /Contents {} 0 R >>",
                6 + index * 2
            ));
            objects.push(format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ));
        }
        let mut out = b"%PDF-1.5\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{object}\nendobj\n", index + 1).bytes());
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
        for offset in offsets {
            out.extend(format!("{offset:010} 00000 n \n").bytes());
        }
        out.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .bytes(),
        );
        out
    }

    fn text_at(x: f32, y: f32, text: &str) -> String {
        format!("BT /F1 11 Tf 1 0 0 1 {x} {y} Tm ({text}) Tj ET\n")
    }

    fn parse(pages: &[(String, u16)]) -> Option<Value> {
        pdfium_library_path()?;
        let dir = std::env::temp_dir().join(format!("pdfgen-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.pdf");
        fs::write(&input, build_pdf(pages)).unwrap();
        let job = crate::job_store::make_job(crate::CreateJobInput {
            title: Some("generated".into()),
            ..Default::default()
        });
        let source = SourceFile {
            file_id: "f".into(),
            original_name: "in.pdf".into(),
            stored_name: "in.pdf".into(),
            file_type: "pdf".into(),
            sha256: "0".repeat(64),
            size_bytes: 1,
            role: "MainQuestion".into(),
            imported_at: chrono::Utc::now(),
        };
        let ir = parse_pdf_with_pdfium(&job, &source, &input, &dir.join("ir.json"), "auto").unwrap();
        let _ = fs::remove_dir_all(dir);
        Some(ir)
    }

    fn page_texts(ir: &Value) -> Vec<Vec<String>> {
        ir["pages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|page| {
                page["blocks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|block| block["text"].as_str().unwrap().to_string())
                    .collect()
            })
            .collect()
    }

    fn warnings(ir: &Value) -> String {
        ir["parser"]["warnings"].to_string()
    }

    #[test]
    fn rotated_pages_keep_reading_order() {
        let lines = ["READING PASSAGE 1", "The first line of text", "continues on the second line"];
        for rotate in [90u16, 270, 180] {
            let content = lines
                .iter()
                .enumerate()
                .map(|(i, text)| {
                    // Displayed position (dx, dy), mapped back to user space.
                    let (dx, dy) = (60.0, 500.0 - i as f32 * 14.0);
                    let (a, b, c, d, x, y) = match rotate {
                        90 => (0, 1, -1, 0, 595.0 - dy, dx),
                        270 => (0, -1, 1, 0, dy, 842.0 - dx),
                        _ => (-1, 0, 0, -1, 595.0 - dx, 842.0 - dy),
                    };
                    format!("BT /F1 11 Tf {a} {b} {c} {d} {x} {y} Tm ({text}) Tj ET\n")
                })
                .collect::<String>();
            let Some(ir) = parse(&[(content, rotate)]) else {
                return;
            };
            let joined = page_texts(&ir)[0].join(" ");
            assert_eq!(joined, lines.join(" "), "rotate {rotate}");
        }
    }

    #[test]
    fn diagonal_watermark_is_dropped() {
        let mut content = String::new();
        for i in 0..6 {
            content += &text_at(60.0, 700.0 - i as f32 * 14.0, "Ordinary passage words fill this line");
        }
        // Synthetic italic (sheared, not rotated) is real text.
        content += "BT /F1 11 Tf 1 0 0.33 1 60 500 Tm (Slanted emphasis stays) Tj ET\n";
        // 45 degree watermark across the page.
        content += "BT /F1 40 Tf 0.707 0.707 -0.707 0.707 80 560 Tm (ZZZZZZ) Tj ET\n";
        let Some(ir) = parse(&[(content, 0)]) else {
            return;
        };
        let joined = page_texts(&ir)[0].join(" ");
        assert!(!joined.contains('Z'), "{joined}");
        assert!(joined.contains("Ordinary passage words"));
        assert!(joined.contains("Slanted emphasis stays"), "{joined}");
    }

    #[test]
    fn repeated_headers_are_removed_but_exam_headings_stay() {
        let pages = (1..=3)
            .map(|n| {
                let content = text_at(60.0, 820.0, "Gongzhonghao IELTS Club")
                    + &text_at(60.0, 800.0, "READING PASSAGE 1")
                    + &text_at(60.0, 600.0, &format!("Body text of page number {n}"))
                    + &text_at(280.0, 20.0, &format!("- {n} -"));
                (content, 0)
            })
            .collect::<Vec<_>>();
        let Some(ir) = parse(&pages) else {
            return;
        };
        for (index, page) in page_texts(&ir).iter().enumerate() {
            let joined = page.join("|");
            assert!(!joined.contains("Gongzhonghao"), "{joined}");
            assert!(!joined.contains(&format!("- {} -", index + 1)), "{joined}");
            assert!(joined.contains("READING PASSAGE 1"), "{joined}");
            assert!(joined.contains("Body text of page"), "{joined}");
        }
    }

    #[test]
    fn scanned_page_with_only_a_watermark_warns_but_figure_with_text_does_not() {
        let scan = "q 595 0 0 842 0 0 cm /Im0 Do Q\n".to_string() + &text_at(200.0, 40.0, "Page 1");
        let Some(ir) = parse(&[(scan, 0)]) else {
            return;
        };
        assert!(warnings(&ir).contains("likely scanned"), "{}", warnings(&ir));
        assert!(warnings(&ir).contains("OCR/manual review required"));

        let figure = "q 595 0 0 700 0 100 cm /Im0 Do Q\n".to_string()
            + &text_at(60.0, 40.0, "The diagram shows how water moves through the whole system");
        let ir = parse(&[(figure, 0)]).unwrap();
        assert_eq!(warnings(&ir), "[]");
        let ir = parse(&[(text_at(200.0, 400.0, "Page 2"), 0)]).unwrap();
        assert_eq!(warnings(&ir), "[]");
    }

    #[test]
    fn spaced_dash_survives_and_wrapped_compound_gets_no_space() {
        let content = text_at(60.0, 700.0, "Large cities - especially ports - grew inter-")
            + &text_at(60.0, 687.0, "national trade and short- and long-term links")
            + &text_at(60.0, 100.0, "End");
        let Some(ir) = parse(&[(content, 0)]) else {
            return;
        };
        let joined = page_texts(&ir)[0].join(" ");
        assert!(joined.contains("cities - especially ports - grew"), "{joined}");
        assert!(joined.contains("inter-national"), "{joined}");
        assert!(joined.contains("short- and long-term"), "{joined}");
    }

    #[test]
    fn sequential_markers_split_lines_without_splitting_prose() {
        let content = [
            "Choose the correct answer for each question",
            "14 the first statement about farming",
            "15 the second statement about trade",
            "A a rise in the price of grain",
            "B a fall in the number of workers",
        ]
        .iter()
        .enumerate()
        .map(|(i, text)| text_at(60.0, 700.0 - i as f32 * 14.0, text))
        .collect::<String>()
            + &text_at(60.0, 100.0, "End");
        let Some(ir) = parse(&[(content, 0)]) else {
            return;
        };
        assert_eq!(page_texts(&ir)[0].len(), 6, "{:?}", page_texts(&ir));

        let prose = text_at(60.0, 700.0, "The distance between the two villages was about")
            + &text_at(60.0, 687.0, "20 miles and the road was often closed to any")
            + &text_at(60.0, 674.0, "A farmer travelling there needed an entire day")
            + &text_at(60.0, 100.0, "End");
        let ir = parse(&[(prose, 0)]).unwrap();
        assert_eq!(page_texts(&ir)[0].len(), 2, "{:?}", page_texts(&ir));
    }

    #[test]
    fn narrow_gutter_columns_do_not_interleave_in_lower_bands() {
        if pdfium_library_path().is_none() {
            return;
        }
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../fixtures/rule-benchmark/r21-two-columns.pdf");
        for text in extract_page_texts_for_split(&path).unwrap() {
            assert!(!text.contains("Schools used teacher"), "{text}");
            assert!(text.contains("5 Sorel had once been employed as a"), "{text}");
        }
    }

    #[test]
    fn glyph_mapping_and_ligature_helpers() {
        let page = PageText {
            chars: Vec::new(),
            width: 595.0,
            height: 842.0,
            glyph_total: 100,
            glyph_unmapped: 6,
            image_coverage: 0.0,
        };
        assert!(page_text_warnings(2, &page)[0].contains("6 of 100"));
        assert!(page_text_warnings(2, &PageText { glyph_unmapped: 5, ..page }).is_empty());
        assert!(is_unmapped_glyph('\u{FFFD}') && is_unmapped_glyph('\u{F0B7}'));
        assert_eq!(expand_ligatures("\u{FB01}eld \u{FB02}ow"), "field flow");
    }

    #[test]
    fn pdfium_is_found_in_packaged_resource_layouts() {
        let root = std::env::temp_dir().join(format!("pdfium-layout-{}", uuid::Uuid::new_v4().simple()));
        for (exe, resources) in [
            ("app/Contents/MacOS/author", "app/Contents/Resources"),
            ("usr/bin/author", "usr/lib/IELTS Author Studio"),
        ] {
            let exe = root.join(exe);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            let library = platform_pdfium_folder(&root.join(resources))
                .join(Pdfium::pdfium_platform_library_name());
            fs::create_dir_all(library.parent().unwrap()).unwrap();
            fs::write(&library, b"x").unwrap();
            let found = pdfium_candidates(&crate::environment::resource_base_dirs(None, Some(&exe)))
                .into_iter()
                .find(|path| path.is_file())
                .expect("pdfium in bundle layout");
            assert_eq!(found.canonicalize().unwrap(), library.canonicalize().unwrap());
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn text_extractor_panic_becomes_an_error() {
        let path = std::env::temp_dir().join(format!("panic-{}.pdf", uuid::Uuid::new_v4().simple()));
        // `/F9` is absent from the page resources.
        fs::write(&path, build_pdf(&[("BT /F9 11 Tf 60 700 Td (x) Tj ET".into(), 0)])).unwrap();
        let result = extract_text_by_pages_guarded(&path);
        let _ = fs::remove_file(path);
        assert_eq!(result, Err("pdf_text_extractor_panicked".to_string()));
    }
}
