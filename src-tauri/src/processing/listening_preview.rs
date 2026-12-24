//! Advisory Part boundaries within one listening item; never creates reading passages.
use super::pdf_split::{ImportSplitPreview, PdfSplitSegment};
use crate::ielts_grammar::listening_parts::detect_listening_parts;
use std::path::Path;

pub(crate) fn preview_from_pages(path: &str, pages: &[String]) -> ImportSplitPreview {
    let mut lines = Vec::new();
    let mut page_indices = Vec::new();
    for (index, text) in pages.iter().enumerate() {
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
            lines.push(line);
            page_indices.push(index as u32 + 1);
        }
    }
    let detected = detect_listening_parts(&lines);
    let mut warnings = Vec::new();
    if !detected.warnings.is_empty() {
        warnings.push("Part 标题或题号有重复、缺失或顺序异常，请核对；可跳过检查继续导入。".into());
    }
    let segments = detected
        .parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let start = page_indices[part.heading_line_index];
            let end = detected
                .parts
                .get(index + 1)
                .map(|next| {
                    let next_page = page_indices[next.heading_line_index];
                    let shares_page = next.heading_line_index > 0
                        && page_indices[next.heading_line_index - 1] == next_page;
                    if shares_page {
                        next_page
                    } else {
                        next_page.saturating_sub(1).max(start)
                    }
                })
                .unwrap_or(pages.len() as u32);
            let question_range = part
                .question_numbers
                .first()
                .zip(part.question_numbers.last())
                .map(|(first, last)| (*first, *last));
            PdfSplitSegment {
                label: format!("Part {}", part.ordinal),
                test: None,
                passage: part.ordinal,
                pages: (start..=end).collect(),
                shares_start_page: part.heading_line_index > 0
                    && page_indices[part.heading_line_index - 1] == start,
                question_range,
                signals: vec!["heading".into()],
                confidence: if question_range.is_some() {
                    "high"
                } else {
                    "medium"
                }
                .into(),
                answers: Vec::new(),
                fallback_answer_pages: Vec::new(),
            }
        })
        .collect::<Vec<_>>();
    if segments.is_empty() {
        warnings.push("未识别到明确的 Part 标题，可跳过检查，导入后在题目中核对。".into());
    }
    ImportSplitPreview {
        path: path.into(),
        page_count: pages.len() as u32,
        segments,
        answer_pages: Vec::new(),
        unassigned_pages: Vec::new(),
        default_split: false,
        warnings,
    }
}

pub(crate) fn preview_listening_import(paths: &[String]) -> Vec<ImportSplitPreview> {
    paths
        .iter()
        .map(|path| {
            let primary = crate::pdf_geometry::extract_text_by_pages_guarded(path).unwrap_or_default();
            let mut preview = preview_from_pages(path, &primary);
            if preview.segments.is_empty() {
                if let Ok(pages) =
                    crate::pdf_geometry::extract_page_texts_for_split(Path::new(path))
                {
                    let alternative = preview_from_pages(path, &pages);
                    if !alternative.segments.is_empty() {
                        preview = alternative;
                    }
                }
            }
            preview
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_pdf_maps_all_four_parts_to_pages_and_question_ranges() {
        let pages = (1..=4)
            .map(|part| {
                format!(
                    "SECTION {part}\nQuestions {}-{}\nQuestion content",
                    (part - 1) * 10 + 1,
                    part * 10
                )
            })
            .collect::<Vec<_>>();
        let preview = preview_from_pages("test.pdf", &pages);
        assert_eq!(preview.segments.len(), 4);
        for (index, segment) in preview.segments.iter().enumerate() {
            assert_eq!(segment.passage, index as u32 + 1);
            assert_eq!(segment.pages, vec![index as u32 + 1]);
            assert_eq!(
                segment.question_range,
                Some((index as u32 * 10 + 1, (index as u32 + 1) * 10))
            );
        }
    }
    #[test]
    fn three_parts_and_shared_pages_preserve_actual_part_identity() {
        let preview = preview_from_pages(
            "three.pdf",
            &[
                "PART 2\nQuestions 11-20\nPART 3\nQuestions 21-30".into(),
                "PART 4\nQuestions 31-40".into(),
            ],
        );
        assert_eq!(
            preview
                .segments
                .iter()
                .map(|s| s.passage)
                .collect::<Vec<_>>(),
            vec![2, 3, 4]
        );
        assert_eq!(preview.segments[0].pages, vec![1]);
        assert!(preview.segments[1].shares_start_page);
        assert_eq!(preview.segments[2].pages, vec![2]);
    }
    #[test]
    fn real_pdf_text_extraction_returns_all_parts() {
        let root = std::env::temp_dir().join(format!("listening-preview-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("four-parts.pdf");
        let bytes = super::super::pdf_split::minimal_text_pdf(&[
            &["PART 1", "Questions 1-10"],
            &["PART 2", "Questions 11-20"],
            &["PART 3", "Questions 21-30"],
            &["PART 4", "Questions 31-40"],
        ]);
        std::fs::write(&path, bytes).unwrap();
        let result = preview_listening_import(&[path.to_string_lossy().into_owned()]);
        assert_eq!(result[0].segments.len(), 4);
        assert_eq!(result[0].segments[3].question_range, Some((31, 40)));
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unreadable_content_remains_an_advisory_preview() {
        let preview = preview_from_pages("scan.pdf", &[String::new()]);
        assert!(preview.segments.is_empty());
        assert!(!preview.warnings.is_empty());
    }
}
