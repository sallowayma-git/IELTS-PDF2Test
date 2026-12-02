//! Advisory checks against printed question blocks, never answer inference.
use super::*;
use crate::ielts_grammar::question_number::{
    parse_question_expression_detailed, starts_with_question_heading,
};
use std::collections::BTreeSet;

fn content_words(value: &Value) -> BTreeSet<String> {
    fn collect(value: &Value, text: &mut String) {
        match value {
            Value::Array(items) => items.iter().for_each(|item| collect(item, text)),
            Value::Object(map) => {
                if map.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(word) = map.get("text").and_then(Value::as_str) {
                        text.push(' ');
                        text.push_str(word);
                    }
                } else {
                    // Visit structural containers, including table rows, list items,
                    // flow steps, prompts and option banks; exclude metadata/answers.
                    for key in [
                        "instructions",
                        "stimulus",
                        "responseGroups",
                        "optionBank",
                        "options",
                        "prompt",
                        "content",
                        "title",
                        "children",
                        "rows",
                        "cells",
                        "items",
                        "steps",
                    ] {
                        if let Some(child) = map.get(key) {
                            collect(child, text);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut text = String::new();
    collect(value, &mut text);
    normalize_words(&text).into_iter().collect()
}

pub(super) fn assess(
    document: &mut Value,
    pages: &[(usize, String)],
    warnings: &mut Vec<String>,
) -> Option<Value> {
    let mut blocks: Vec<(Vec<u32>, String)> = Vec::new();
    for (_, text) in pages {
        if text.starts_with("SUPPLEMENTARY ANSWER KEY") {
            continue;
        }
        for line in text.lines() {
            if starts_with_question_heading(line) {
                if let Some(parsed) = parse_question_expression_detailed(line) {
                    blocks.push((parsed.numbers, String::new()));
                }
            }
            if let Some((_, source)) = blocks.last_mut() {
                source.push(' ');
                source.push_str(line);
            }
        }
    }
    if blocks.is_empty() {
        warnings.push("cloud_direct_listening_fidelity_skipped:未找到可核对的文字层题号块，请对照原卷检查听力题面".into());
        return None;
    }
    let mut reports = Vec::new();
    let mut issues = Vec::new();
    let printed_numbers: BTreeSet<u32> = blocks
        .iter()
        .flat_map(|(numbers, _)| numbers.iter().copied())
        .collect();
    let output_numbers: BTreeSet<u32> = document["answerSlots"]
        .as_object()
        .into_iter()
        .flat_map(|slots| slots.values())
        .filter_map(|slot| slot["questionNumber"].as_u64())
        .filter_map(|n| u32::try_from(n).ok())
        .collect();
    let missing_numbers: Vec<_> = printed_numbers
        .difference(&output_numbers)
        .copied()
        .collect();
    if !missing_numbers.is_empty() {
        issues.push(json!({"issueId":"cloud-direct-listening-missing-questions","code":"CLOUD_DIRECT_LISTENING_QUESTIONS_MISSING","severity":"warning","message":format!("原卷题号块中存在未生成的听力题号：{missing_numbers:?}，请核对题目是否遗漏。"),"targetType":"document","targetId":document["jobId"].as_str().unwrap_or("document"),"sourceAnchors":[],"suggestedActions":["edit_text"],"details":{"missingQuestionNumbers":missing_numbers}}));
    }
    for group in document["taskGroups"].as_array().into_iter().flatten() {
        let numbers: Vec<u32> =
            crate::reconcile::candidate::expand_question_numbers(&group["displayRange"]);
        // Broad section banners (1-10) must not be compared to a subtask (1-5).
        let Some((_, source)) = blocks.iter().find(|(printed, _)| *printed == numbers) else {
            continue;
        };
        let printed: BTreeSet<_> = normalize_words(source).into_iter().collect();
        let produced = content_words(group);
        if printed.is_empty() {
            continue;
        }
        let hits = printed.intersection(&produced).count() as f64;
        let source_coverage = hits / printed.len() as f64;
        let output_coverage = if produced.is_empty() {
            0.0
        } else {
            hits / produced.len() as f64
        };
        // Text-layer noise, page furniture and inline question numbers are expected.
        // This is a review hint only, never a publishing or answer-accuracy verdict.
        let flagged = source_coverage < 0.65 || output_coverage < 0.80;
        let id = group["taskId"].as_str().unwrap_or_default();
        let detail = json!({"taskId":id,"sourceCoverage":source_coverage,"outputCoverage":output_coverage,"flagged":flagged});
        if flagged {
            issues.push(json!({"issueId":format!("cloud-direct-listening-fidelity-{id}"),"code":"CLOUD_DIRECT_LISTENING_FIDELITY_LOW","severity":"warning","message":"这组听力题面与原卷文字层差异较大，可能遗漏或改写了题干、选项或表格/笔记内容，请对照原卷核对。","targetType":"task","targetId":id,"sourceAnchors":[],"suggestedActions":["edit_text"],"details":{"fidelity":detail}}));
        }
        reports.push(detail);
    }
    if let Some(list) = document
        .pointer_mut("/quality/issues")
        .and_then(Value::as_array_mut)
    {
        list.extend(issues);
    }
    if reports.is_empty() {
        warnings.push(
            "cloud_direct_listening_fidelity_skipped:原卷题号块与题组未匹配，请人工核对".into(),
        );
    }
    Some(
        json!({"schemaVersion":"CloudDirectListeningFidelityV1","checkedTaskCount":reports.len(),"missingQuestionNumbers":missing_numbers,"tasks":reports,"sourceThreshold":0.65,"outputThreshold":0.80}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn draft() -> Value {
        json!({"answerSlots":{"q1":{"questionNumber":1},"q2":{"questionNumber":2}},"taskGroups":[{"taskId":"g","displayRange":{"kind":"range","start":1,"end":2},"instructions":[{"type":"text","text":"Questions 1-2 Complete the form"}],"stimulus":[{"type":"table","rows":[{"cells":[{"children":[{"type":"paragraph","children":[{"type":"text","text":"Arrival date Departure city"}]}]}]}]}],"responseGroups":[{"options":[{"content":[{"type":"text","text":"London Paris"}]}]}]}],"quality":{"issues":[]}})
    }
    #[test]
    fn checks_nested_tables_and_options_and_ignores_answer_attachments() {
        let mut doc = draft();
        let report = assess(
            &mut doc,
            &[
                (
                    1,
                    "Questions 1-2 Complete the form\nArrival date Departure city London Paris"
                        .into(),
                ),
                (
                    2,
                    "SUPPLEMENTARY ANSWER KEY\nQuestions 1-2 fabricated words".into(),
                ),
            ],
            &mut vec![],
        )
        .unwrap();
        assert_eq!(report["tasks"][0]["flagged"], false);
        assert_eq!(doc["quality"]["issues"], json!([]));
    }
    #[test]
    fn flags_omitted_content_even_when_every_output_word_is_from_the_source() {
        let mut doc = draft();
        let text = "Questions 1-2 Complete the form\nArrival date Departure city London Paris\nAccommodation address postcode telephone email nationality occupation employer deposit payment receipt signature";
        let report = assess(&mut doc, &[(1, text.into())], &mut vec![]).unwrap();
        assert_eq!(report["tasks"][0]["flagged"], true);
        assert_eq!(doc["quality"]["issues"][0]["targetId"], "g");
    }
    #[test]
    fn reports_whole_missing_questions_without_inventing_them() {
        let mut doc = draft();
        let report = assess(&mut doc, &[(1,"Questions 1-2 Complete the form\nArrival date Departure city London Paris\nQuestions 3-4 Complete the notes\nAccommodation and payment".into())], &mut vec![]).unwrap();
        assert_eq!(report["missingQuestionNumbers"], json!([3, 4]));
        assert_eq!(doc["answerSlots"].as_object().unwrap().len(), 2);
        assert!(doc["quality"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "CLOUD_DIRECT_LISTENING_QUESTIONS_MISSING"));
    }

    #[test]
    fn scanned_papers_report_skipped_instead_of_passing() {
        let mut warnings = vec![];
        assert!(assess(&mut draft(), &[], &mut warnings).is_none());
        assert!(warnings[0].contains("skipped"));
    }
}
