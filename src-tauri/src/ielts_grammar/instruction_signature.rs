use crate::schema::common::SourceAnchorV2;
use crate::schema::ielts_authoring_v2::{
    AssignmentV2, CardinalityV2, InstructionSignatureV2, TaskTypeV2, WordLimitV2,
};
use serde_json::Value;

use super::instruction_zone::normalize_instruction_text;
use super::question_number::{
    expand_expression, fold_width, instruction_cue_text, leading_question_range,
    starts_with_question_heading,
};
use crate::schema::ielts_authoring_v2::QuestionNumberExpressionV2;

#[derive(Debug, Clone)]
pub(crate) struct SignatureResult {
    pub signature: InstructionSignatureV2,
    pub warnings: Vec<String>,
}

pub(crate) fn infer_instruction_signature(
    text: &str,
    expression: &QuestionNumberExpressionV2,
    kind_hint: Option<&str>,
    evidence_anchors: Vec<Value>,
) -> SignatureResult {
    infer_instruction_signature_with_structure(text, expression, kind_hint, None, evidence_anchors)
}

pub(crate) fn declares_option_alphabet(text: &str) -> bool {
    let folded = text.chars().map(fold_width).collect::<String>();
    infer_option_alphabet(&instruction_cue_text(&folded)).is_some()
}

/// Layout evidence outranks wording only where the two cannot both be true:
/// every item has its own options, a roman heading list serves paragraphs, or a
/// "short answer" group is really printed with gaps.
pub(crate) fn structure_overrides(wording: &TaskTypeV2, structure: &TaskTypeV2) -> bool {
    match structure {
        TaskTypeV2::SingleChoice => !matches!(
            wording,
            TaskTypeV2::SingleChoice
                | TaskTypeV2::MultipleChoice
                | TaskTypeV2::TrueFalseNotGiven
                | TaskTypeV2::YesNoNotGiven
        ),
        TaskTypeV2::MatchingHeadings => !matches!(wording, TaskTypeV2::MatchingHeadings),
        structure => *wording == TaskTypeV2::ShortAnswer && is_completion_task(structure),
    }
}

pub(crate) fn infer_instruction_signature_with_structure(
    text: &str,
    expression: &QuestionNumberExpressionV2,
    kind_hint: Option<&str>,
    structure: Option<TaskTypeV2>,
    evidence_anchors: Vec<Value>,
) -> SignatureResult {
    let normalized_text = normalize_instruction_text(text);
    // Cue matching reads a derived view in which compact instruction phrases
    // (`Completetheformbelow`) are re-spaced; `normalized_text` keeps the source.
    let expected_question_numbers = expand_expression(expression);
    // Only the text before the first numbered item instructs; stems and options
    // must not decide the task type. Declarations (word limit, alphabet) fall
    // back to the whole text so a misjudged boundary cannot lose them.
    let folded = normalized_text.chars().map(fold_width).collect::<String>();
    let lower = instruction_cue_text(instruction_region(
        &folded,
        expected_question_numbers.first().copied(),
    ));
    let whole = instruction_cue_text(&folded);
    let cue_type = infer_task_type_from_cues(&lower)
        .or_else(|| legend_task_type(&folded));
    let chinese_type = cue_type.is_none().then(|| chinese_task_hint(&folded)).flatten();
    let asks_for_answers = lower.contains("answer the questions")
        || lower.contains("answer the following questions");
    let worded = cue_type.clone().or(chinese_type.clone());
    let from_structure = structure.filter(|structure| {
        worded
            .as_ref()
            .is_none_or(|wording| structure_overrides(wording, structure))
            && !(asks_for_answers && *structure == TaskTypeV2::ShortAnswer)
    });
    let task_type = from_structure
        .clone()
        .or(worded)
        .or_else(|| task_type_from_kind_hint(kind_hint))
        .unwrap_or(TaskTypeV2::ShortAnswer);
    let unrecognised = from_structure.is_none()
        && cue_type.is_none()
        && chinese_type.is_none()
        && task_type == TaskTypeV2::ShortAnswer
        && !asks_for_answers;
    let selection_cardinality = selection_cardinality(&lower);
    // The structure decided: the wording's own claim no longer competes.
    let cue_type = from_structure.clone().or(cue_type);
    let option_alphabet = infer_option_alphabet(&lower).or_else(|| infer_option_alphabet(&whole));
    let word_limit = parse_word_limit(&lower).or_else(|| parse_word_limit(&whole));
    let allow_option_reuse = parse_reuse_policy(&whole, &task_type);
    let answer_assignment = Some(
        crate::schema::task_presentation::rule_for(&task_type, false)
            .assignment
            .clone(),
    );

    let mut warnings = Vec::new();
    if expected_question_numbers.is_empty() {
        warnings.push("instruction_signature_has_no_expected_questions".to_string());
    }
    if !has_strong_task_cue(&lower, &task_type) {
        warnings.push("instruction_signature_weak_task_cue".to_string());
    }
    if is_completion_task(&task_type) && word_limit.is_none() && option_alphabet.is_none() {
        warnings.push("completion_word_limit_not_found".to_string());
    }
    // `short_answer` is the V1.5 classifier's **fallback**, not a positive
    // finding: it means "no specific structure signal was recognised". Reading it
    // as a competing claim made the gate fire on the classifier's ignorance —
    // `Choose FOUR correct answers, A-F` came back as
    // `task_type_conflict:instruction=multiple_choice;structure_hint=short_answer`
    // and the quality gate blocked the whole paper with `TASK_TYPE_CONFLICT`.
    // Only a hint that names a concrete structure counts as evidence.
    let structure_hint = kind_hint.filter(|hint| !hint.eq_ignore_ascii_case("short_answer"));
    if let (Some(instruction_type), Some(structure_type)) = (
        cue_type.clone(),
        task_type_from_kind_hint(structure_hint),
    ) {
        if !task_types_structurally_compatible(&instruction_type, &structure_type) {
            warnings.push(format!(
                "task_type_conflict:instruction={};structure_hint={}",
                task_type_label(&instruction_type),
                task_type_label(&structure_type)
            ));
        }
    }
    if unrecognised {
        warnings.push("instruction_signature_unrecognised_task_type".to_string());
    }
    if chinese_type.is_some() {
        warnings.push("instruction_signature_chinese_hint_only".to_string());
    }
    let mut confidence = signature_confidence(&lower, &task_type, &warnings);
    // Below the quality gate's 0.7 so a guess is visible (non-blocking).
    if unrecognised || chinese_type.is_some() {
        confidence = confidence.min(0.5);
    }
    if from_structure.is_some() {
        warnings.push("instruction_signature_inferred_from_structure".to_string());
        confidence = confidence.min(0.65);
    }
    let evidence_anchors = evidence_anchors
        .into_iter()
        .filter_map(|anchor| serde_json::from_value::<SourceAnchorV2>(anchor).ok())
        .collect();
    SignatureResult {
        signature: InstructionSignatureV2 {
            normalized_text,
            task_type,
            expected_question_numbers: expected_question_numbers.clone(),
            expected_slot_count: expected_question_numbers.len() as u32,
            option_alphabet,
            selection_cardinality,
            answer_assignment,
            allow_option_reuse,
            word_limit,
            evidence_anchors,
            confidence,
        },
        warnings,
    }
}

fn task_types_structurally_compatible(left: &TaskTypeV2, right: &TaskTypeV2) -> bool {
    if left == right {
        return true;
    }
    let both_completion = is_completion_task(left) && is_completion_task(right);
    let both_matching = matches!(
        left,
        TaskTypeV2::MatchingInformation
            | TaskTypeV2::MatchingHeadings
            | TaskTypeV2::MatchingFeatures
            | TaskTypeV2::MatchingSentenceEndings
            | TaskTypeV2::Classification
    ) && matches!(
        right,
        TaskTypeV2::MatchingInformation
            | TaskTypeV2::MatchingHeadings
            | TaskTypeV2::MatchingFeatures
            | TaskTypeV2::MatchingSentenceEndings
            | TaskTypeV2::Classification
    );
    both_completion || both_matching
}

pub(crate) fn task_type_label(task_type: &TaskTypeV2) -> &'static str {
    match task_type {
        TaskTypeV2::SingleChoice => "single_choice",
        TaskTypeV2::MultipleChoice => "multiple_choice",
        TaskTypeV2::TrueFalseNotGiven => "true_false_not_given",
        TaskTypeV2::YesNoNotGiven => "yes_no_not_given",
        TaskTypeV2::MatchingInformation => "matching_information",
        TaskTypeV2::MatchingHeadings => "matching_headings",
        TaskTypeV2::MatchingFeatures => "matching_features",
        TaskTypeV2::MatchingSentenceEndings => "matching_sentence_endings",
        TaskTypeV2::Classification => "classification",
        TaskTypeV2::SentenceCompletion => "sentence_completion",
        TaskTypeV2::SummaryCompletion => "summary_completion",
        TaskTypeV2::NoteCompletion => "note_completion",
        TaskTypeV2::TableCompletion => "table_completion",
        TaskTypeV2::FormCompletion => "form_completion",
        TaskTypeV2::FlowchartCompletion => "flowchart_completion",
        TaskTypeV2::DiagramLabelCompletion => "diagram_label_completion",
        TaskTypeV2::PlanMapLabelCompletion => "plan_map_label_completion",
        TaskTypeV2::ShortAnswer => "short_answer",
    }
}

pub(crate) fn is_completion_task(task_type: &TaskTypeV2) -> bool {
    matches!(
        task_type,
        TaskTypeV2::SentenceCompletion
            | TaskTypeV2::SummaryCompletion
            | TaskTypeV2::NoteCompletion
            | TaskTypeV2::TableCompletion
            | TaskTypeV2::FormCompletion
            | TaskTypeV2::FlowchartCompletion
            | TaskTypeV2::DiagramLabelCompletion
            | TaskTypeV2::PlanMapLabelCompletion
    )
}

/// Shared instruction classifier for legacy V1 recognition and canonical V2.
/// Callers that need a V1 artifact name must adapt this typed result without
/// reclassifying the instruction independently.
pub(crate) fn classify_instruction_task_type(text: &str) -> Option<TaskTypeV2> {
    let folded = normalize_instruction_text(&text.chars().map(fold_width).collect::<String>());
    let start = leading_question_range(&folded).map(|(start, _)| start);
    let cue_text = instruction_cue_text(instruction_region(&folded, start));
    infer_task_type_from_cues(&cue_text)
        .or_else(|| legend_task_type(&folded))
        .or_else(|| chinese_task_hint(&folded))
        .or_else(|| {
            has_numbered_inline_blank_sequence(text).then_some(TaskTypeV2::SentenceCompletion)
        })
}

/// The part of a task's text that instructs: from its `Questions a-b` heading up
/// to the first numbered question item.
fn instruction_region(text: &str, first_number: Option<u32>) -> &str {
    let mut text = text;
    // A heading merged after other prose in one block: skip that prose.
    if !starts_with_question_heading(text) {
        if let Some(position) = embedded_heading_position(text) {
            text = &text[position..];
        }
    }
    let mut previous = String::new();
    let mut offset = 0usize;
    let mut tokens = text.split(' ').peekable();
    while let Some(token) = tokens.next() {
        let at = offset;
        offset += token.len() + 1;
        let marker = token.strip_prefix(['Q', 'q']).unwrap_or(token);
        let digits = marker.trim_end_matches(['.', ')']);
        let next = tokens.peek().copied().unwrap_or_default();
        if let Ok(number) = digits.parse::<u32>() {
            let next_word = next
                .trim_matches(|ch: char| !ch.is_alphanumeric())
                .to_ascii_lowercase();
            let referential = matches!(
                previous.as_str(),
                "passage" | "boxes" | "box" | "questions" | "question" | "paragraph" | "section"
                    | "part" | "test" | "page" | "pages" | "to" | "and" | "than" | "choose"
                    | "write" | "about"
            ) || matches!(
                next_word.as_str(),
                "word" | "words" | "number" | "numbers" | "letter" | "letters" | "answers"
            );
            let item_shaped = (digits.len() < marker.len() && !next.is_empty())
                || next.starts_with("__")
                || next.starts_with("..")
                || next.starts_with('…')
                || next.starts_with(|ch: char| ch.is_ascii_uppercase());
            let expected = first_number.map_or(number >= 1 && number <= 40, |first| number == first);
            if expected && item_shaped && !referential {
                return &text[..at.min(text.len())];
            }
        }
        previous = token
            .trim_matches(|ch: char| !ch.is_alphanumeric())
            .to_ascii_lowercase();
    }
    text
}

/// Position of a `Questions a-b <instruction>` heading that follows a finished
/// sentence inside the same block. `answer questions 1-5 on page 3` and
/// `... Questions 1-13, which are based on ...` do not qualify.
pub(crate) fn embedded_heading_position(text: &str) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("questions").find_map(|(position, _)| {
        let before = text[..position].trim_end();
        if !before.ends_with(['.', '?', '!']) {
            return None;
        }
        let (start, end) = leading_question_range(&text[position..])?;
        if end <= start {
            return None;
        }
        let tail = lower[position + "questions".len()..].trim_start_matches(|ch: char| {
            !ch.is_alphabetic() || ch.is_ascii_digit()
        });
        let tail = tail.strip_prefix("to ").unwrap_or(tail).trim_start_matches(|ch: char| {
            !ch.is_alphabetic()
        });
        [
            "do the following", "complete", "choose", "look at", "match", "label", "write",
            "answer", "which paragraph", "which section", "reading passage", "the reading passage",
            "classify",
        ]
        .iter()
        .any(|cue| tail.starts_with(cue))
        .then_some(position)
    })
}

/// An upper-case answer legend (or heading bank) is unambiguous wherever a
/// two-column extraction happens to put it.
fn legend_task_type(text: &str) -> Option<TaskTypeV2> {
    let squashed = text.chars().filter(|ch| ch.is_alphanumeric()).collect::<String>();
    let words = text
        .split(|ch: char| !ch.is_alphanumeric())
        .collect::<std::collections::HashSet<_>>();
    let not_given = squashed.contains("NOTGIVEN");
    if squashed.contains("TRUEFALSENOTGIVEN")
        || (not_given && words.contains("TRUE") && words.contains("FALSE"))
    {
        Some(TaskTypeV2::TrueFalseNotGiven)
    } else if squashed.contains("YESNONOTGIVEN")
        || (not_given && words.contains("YES") && words.contains("NO"))
    {
        Some(TaskTypeV2::YesNoNotGiven)
    } else if text.contains("List of Headings") {
        Some(TaskTypeV2::MatchingHeadings)
    } else {
        None
    }
}

/// Weak evidence from Chinese prep-material labels, used only when the English
/// instruction is absent or unrecognised.
fn chinese_task_hint(text: &str) -> Option<TaskTypeV2> {
    let any = |labels: &[&str]| labels.iter().any(|label| text.contains(label));
    let pairing = any(&["匹配", "配对"]);
    // Most specific first: `段落…配对` before plain pairing, `选择题` and
    // `填空` last because they also name whole families.
    [
        (any(&["判断题", "判断正误"]), TaskTypeV2::TrueFalseNotGiven),
        (any(&["多选题", "多项选择"]), TaskTypeV2::MultipleChoice),
        (
            any(&["小标题"]) || (pairing && any(&["标题"])),
            TaskTypeV2::MatchingHeadings,
        ),
        (pairing && any(&["结尾"]), TaskTypeV2::MatchingSentenceEndings),
        (
            pairing && any(&["段落", "信息匹配", "信息配对"]),
            TaskTypeV2::MatchingInformation,
        ),
        (any(&["流程图"]), TaskTypeV2::FlowchartCompletion),
        (any(&["地图题", "地图填", "平面图"]), TaskTypeV2::PlanMapLabelCompletion),
        (any(&["表格题", "表格填空", "完成下表", "完成表格"]), TaskTypeV2::TableCompletion),
        (any(&["摘要", "概要填空"]), TaskTypeV2::SummaryCompletion),
        (any(&["笔记填空", "完成笔记"]), TaskTypeV2::NoteCompletion),
        (pairing, TaskTypeV2::MatchingFeatures),
        (any(&["简答题"]), TaskTypeV2::ShortAnswer),
        (any(&["填空题", "句子填空", "完成句子"]), TaskTypeV2::SentenceCompletion),
        (
            any(&["单选题", "单项选择", "选择题", "最佳答案", "个选项中选"]),
            TaskTypeV2::SingleChoice,
        ),
    ]
    .into_iter()
    .find_map(|(found, task_type)| found.then_some(task_type))
}

fn words_of(text: &str) -> Vec<&str> {
    text.split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '\''))
        .filter(|word| !word.is_empty())
        .collect()
}

/// `Complete the X` / `Fill in the X` / `Label the X`: the earliest sentence that
/// names what is to be completed wins over words that merely occur elsewhere.
fn completion_object(lower: &str) -> Option<TaskTypeV2> {
    for sentence in lower.split(['.', '?', '!', ';']) {
        let words = words_of(sentence);
        let Some(verb) = words.iter().enumerate().position(|(index, word)| {
            matches!(*word, "complete" | "label")
                || (*word == "fill" && words.get(index + 1) == Some(&"in"))
        }) else {
            continue;
        };
        let label = words[verb] == "label";
        let tail = &words[verb + 1..words.len().min(verb + 10)];
        let specific = tail.iter().enumerate().find_map(|(index, word)| {
            Some(match *word {
                "table" => TaskTypeV2::TableCompletion,
                "form" => TaskTypeV2::FormCompletion,
                "flowchart" => TaskTypeV2::FlowchartCompletion,
                "flow" if tail.get(index + 1) == Some(&"chart") => TaskTypeV2::FlowchartCompletion,
                "summary" => TaskTypeV2::SummaryCompletion,
                "note" | "notes" => TaskTypeV2::NoteCompletion,
                "sentence" | "sentences" => TaskTypeV2::SentenceCompletion,
                "diagram" => TaskTypeV2::DiagramLabelCompletion,
                "map" | "plan" => TaskTypeV2::PlanMapLabelCompletion,
                _ => return None,
            })
        });
        let generic = || {
            tail.iter().find_map(|word| {
                Some(match *word {
                    "information" | "timeline" => TaskTypeV2::NoteCompletion,
                    "text" | "description" => TaskTypeV2::SummaryCompletion,
                    "gaps" | "blanks" => TaskTypeV2::SentenceCompletion,
                    _ => return None,
                })
            })
        };
        let found = specific.or_else(|| (!label).then(generic).flatten());
        if found.is_some() {
            return found;
        }
    }
    None
}

fn infer_task_type_from_cues(lower: &str) -> Option<TaskTypeV2> {
    let words = words_of(lower);
    let has = |word: &str| words.iter().any(|candidate| *candidate == word);
    let squashed = lower
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>();
    let not_given = lower.contains("not given") || has("notgiven");
    if squashed.contains("truefalsenotgiven") || (has("true") && has("false") && not_given) {
        return Some(TaskTypeV2::TrueFalseNotGiven);
    }
    if squashed.contains("yesnonotgiven") || (has("yes") && has("no") && not_given) {
        return Some(TaskTypeV2::YesNoNotGiven);
    }
    if lower.contains("list of headings") || lower.contains("correct heading for each paragraph") {
        return Some(TaskTypeV2::MatchingHeadings);
    }
    let matches_word = has("match") || has("matching") || has("matches") || squashed.starts_with("match");
    if lower.contains("sentence endings")
        || lower.contains("endings") && matches_word
        || lower.contains("complete each sentence") && lower.contains("ending")
        || lower.contains("complete the sentences") && lower.contains("ending")
    {
        return Some(TaskTypeV2::MatchingSentenceEndings);
    }
    if let Some(task_type) = completion_object(lower) {
        return Some(task_type);
    }
    if lower.contains("which paragraph")
        || lower.contains("which section")
        || (matches_word && (lower.contains("paragraph") || lower.contains("section")))
    {
        return Some(TaskTypeV2::MatchingInformation);
    }
    if lower.contains("list of people")
        || lower.contains("list of features")
        || lower.contains("list of categories")
        || lower.contains("correct person")
        || lower.contains("correct people")
        || (lower.contains("match each statement") && lower.contains("list of"))
    {
        return Some(TaskTypeV2::MatchingFeatures);
    }
    if has("classify") || has("classification") || lower.contains("according to which") {
        return Some(TaskTypeV2::Classification);
    }
    if lower.contains("complete the flow") || lower.contains("flow-chart") {
        return Some(TaskTypeV2::FlowchartCompletion);
    }
    if has("summary") && lower.contains("complete") {
        return Some(TaskTypeV2::SummaryCompletion);
    }
    if (has("note") || has("notes")) && lower.contains("complete") {
        return Some(TaskTypeV2::NoteCompletion);
    }
    if has("diagram") && (lower.contains("label") || lower.contains("complete")) {
        return Some(TaskTypeV2::DiagramLabelCompletion);
    }
    if (has("map") || has("plan")) && (has("label") || has("complete")) {
        return Some(TaskTypeV2::PlanMapLabelCompletion);
    }
    let has_letter_alphabet =
        infer_option_alphabet(lower).is_some_and(|alphabet| alphabet.starts_with("A-"));
    let declared_answer_count = selection_cardinality(lower)
        .and_then(|cardinality| cardinality.exact)
        .unwrap_or_default();
    let asks_which = lower.contains("of the following")
        && ["which two", "which three"].iter().any(|cue| lower.contains(cue));
    if (asks_which || has("choose"))
        && (declared_answer_count == 2 || declared_answer_count == 3)
        && (asks_which
            || lower.contains("letter")
            || lower.contains("option")
            || lower.contains("answer")
            || has_letter_alphabet)
    {
        return Some(TaskTypeV2::MultipleChoice);
    }
    // In this corpus, Choose FOUR/FIVE over a numbered bank task supplies one
    // answer to each row. Keep that row identity instead of flattening it to a set.
    if has("choose") && declared_answer_count >= 4 && has_letter_alphabet {
        return Some(TaskTypeV2::MatchingFeatures);
    }
    if matches_word {
        return Some(TaskTypeV2::MatchingFeatures);
    }
    let single_choice_letter_bank = infer_option_alphabet(lower)
        .and_then(|alphabet| alphabet.chars().last())
        .is_some_and(|terminal| terminal <= 'D');
    // `Write the correct letter, A, B or C` without `Choose` is a shared bank.
    let listed_bank = ["a, b or c", "a, b, or c"].iter().any(|list| lower.contains(list));
    if lower.contains("choose the correct letter")
        || lower.contains("choose the correct answer")
        || lower.contains("select the correct")
        || (lower.contains("write the correct letter")
            && has_letter_alphabet
            && single_choice_letter_bank
            && !listed_bank)
    {
        return Some(TaskTypeV2::SingleChoice);
    }
    if has_letter_alphabet
        && (lower.contains("write the correct letter")
            || lower.contains("write the letter")
            || lower.contains("from the box"))
    {
        return Some(TaskTypeV2::MatchingFeatures);
    }
    if lower.contains("fill in the") && (has("gaps") || has("blanks")) {
        return Some(TaskTypeV2::SentenceCompletion);
    }
    None
}

fn has_numbered_inline_blank_sequence(text: &str) -> bool {
    let characters = text.chars().collect::<Vec<_>>();
    let mut cursor = 0usize;
    let mut numbered_blanks = 0usize;

    while cursor < characters.len() {
        if !characters[cursor].is_ascii_digit() {
            cursor += 1;
            continue;
        }
        let mut number_end = cursor + 1;
        while number_end < characters.len() && characters[number_end].is_ascii_digit() {
            number_end += 1;
        }
        let mut marker_start = number_end;
        while marker_start < characters.len() && characters[marker_start].is_whitespace() {
            marker_start += 1;
        }
        if marker_start >= characters.len() {
            break;
        }
        let marker = characters[marker_start];
        if marker == '…' {
            numbered_blanks += 1;
            cursor = marker_start + 1;
            continue;
        }
        if marker == '.' || marker == '_' {
            let mut marker_end = marker_start + 1;
            while marker_end < characters.len() && characters[marker_end] == marker {
                marker_end += 1;
            }
            if marker_end - marker_start >= 3 {
                numbered_blanks += 1;
                cursor = marker_end;
                continue;
            }
        }
        cursor = number_end;
    }

    numbered_blanks >= 2
}

pub(crate) fn task_type_from_kind_hint(kind_hint: Option<&str>) -> Option<TaskTypeV2> {
    Some(
        match kind_hint.unwrap_or_default().to_ascii_lowercase().as_str() {
            "true_false_not_given" => TaskTypeV2::TrueFalseNotGiven,
            "yes_no_not_given" => TaskTypeV2::YesNoNotGiven,
            "single_choice" => TaskTypeV2::SingleChoice,
            "multi_choice" | "multiple_choice" => TaskTypeV2::MultipleChoice,
            "heading_matching" | "matching_headings" => TaskTypeV2::MatchingHeadings,
            "matching_information" => TaskTypeV2::MatchingInformation,
            "matching_features" => TaskTypeV2::MatchingFeatures,
            "classification" => TaskTypeV2::Classification,
            "table_completion" => TaskTypeV2::TableCompletion,
            "form_completion" => TaskTypeV2::FormCompletion,
            "summary_completion" => TaskTypeV2::SummaryCompletion,
            "note_completion" => TaskTypeV2::NoteCompletion,
            "diagram_completion" | "diagram_label_completion" => TaskTypeV2::DiagramLabelCompletion,
            "plan_map_label_completion" => TaskTypeV2::PlanMapLabelCompletion,
            "flowchart_completion" => TaskTypeV2::FlowchartCompletion,
            "sentence_completion" => TaskTypeV2::SentenceCompletion,
            "short_answer" => TaskTypeV2::ShortAnswer,
            _ => return None,
        },
    )
}

pub(crate) fn selection_cardinality(lower: &str) -> Option<CardinalityV2> {
    let count = [
        ("one", "1", 1),
        ("two", "2", 2),
        ("three", "3", 3),
        ("four", "4", 4),
        ("five", "5", 5),
        ("six", "6", 6),
    ]
    .iter()
    .find_map(|(word, digit, number)| {
        [*word, *digit]
            .iter()
            .any(|form| {
                [
                    format!("choose {form}"),
                    format!("what {form} "),
                    format!("which {form} "),
                    format!("{form} answers"),
                    format!("{form} letters"),
                ]
                .iter()
                .any(|marker| lower.contains(marker.as_str()))
            })
            .then_some(*number)
    });
    count.map(|exact| CardinalityV2 {
        min: exact,
        max: exact,
        exact: Some(exact),
    })
}

fn infer_option_alphabet(lower: &str) -> Option<String> {
    if lower.contains("roman") || lower.contains("list of headings") {
        return Some("roman".to_string());
    }
    if lower.contains("a, b, c, or d")
        || lower.contains("a, b, c or d")
        || lower.contains("a, b, c, and d")
        || lower.contains("a, b, c and d")
    {
        return Some("A-D".to_string());
    }
    // 单字母区间。这张表要与 `authoring_pipeline.rs` 的选项库标签推导对齐——那边
    // （`dynamic_declared_option_bank_labels`）覆盖 a-e … a-j，而这里以前只有
    // a-d / a-e / a-i / a-g，**缺了 a-f 与 a-h**。两处回答的是同一个问题
    // （「题干声明了哪一段字母」），认不出来的一侧会直接变成发布阻断。
    //
    // 真实链路验收里的一份 summary completion，题干原文是
    //   "Complete the summary using the list of words and phrases, A-H, below.
    //    Write the correct letter, A-H, in boxes 27-31 on your answer sheet."
    // `normalizedText` 里确实含 `a-h`，但表里没有这一项，于是：
    //   optionAlphabet = None → 该题组被判成「非选择型」→ 题干里又没有 word limit
    //   → WORD_LIMIT_UNPARSED（blocking）。`quality.rs:1566` 只认 optionAlphabet
    //   或 wordLimit，而这两个字段**界面上都没有入口**，所以那份卷子无论用户
    //   怎么操作都发布不出去。
    //
    // 方向仍然是「认不出来就不认」——只有题干真的写出该区间才返回。
    let alphabet_for = |start: char, end: char| -> Option<String> {
        let compact = format!("{start}-{end}");
        if lower.contains(&compact)
            || lower.contains(&format!("{} to {}", start, end))
            || lower.contains(&format!("{}–{}", start, end))
            || lower.contains(&format!("{}—{}", start, end))
        {
            return Some(format!(
                "{}-{}",
                start.to_ascii_uppercase(),
                end.to_ascii_uppercase()
            ));
        }
        None
    };

    // ① **原有**四种区间：保持在 `paragraphs`/`sections` 分支**之前**，
    //    与改动前逐字相同 ⇒ 任何既有输入的返回值都不变。
    //
    //    为什么这很重要（为什么不能把它们一起挪到分支之后）：真实 IELTS 高频写法
    //      "The reading passage has seven paragraphs, A-G. Write the correct letter A-G."
    //    同时含 `paragraphs` 与 `A-G`。若区间判在分支之后，它就会返回
    //    `paragraph_letters`；而 `expected_option_labels` 对没有 `-` 的名字返回
    //    `None` ⇒ 约束消失 ⇒ 真实的标签错配不再被 `OPTION_ALPHABET_MISMATCH` 拦下。
    //    那是**静默移除一条既有阻塞检查**，与本轮的目标相反。
    for (start, end) in [('a', 'd'), ('a', 'e'), ('a', 'i'), ('a', 'g')] {
        if let Some(alphabet) = alphabet_for(start, end) {
            return Some(alphabet);
        }
    }
    if lower.contains("paragraphs") || lower.contains("sections") {
        return Some("paragraph_letters".to_string());
    }
    // ② 后续补充的区间（a-f / a-h / a-j / a-k）放在分支**之后**。
    //    这样"新增严格只影响原本返回 `None` 的输入"：含 `paragraphs`/`sections` 的
    //    题干仍然走 `paragraph_letters`（它同样是 `Some`、非 null ⇒ 仍被判为选择型，
    //    `WORD_LIMIT_UNPARSED` 不会误报），也不会因此新增 `OPTION_ALPHABET_MISMATCH`
    //    约束。两条目标因此不冲突。
    for (start, end) in [('a', 'f'), ('a', 'h'), ('a', 'j'), ('a', 'k'), ('a', 'c')] {
        if let Some(alphabet) = alphabet_for(start, end) {
            return Some(alphabet);
        }
    }
    if ["a, b or c", "a, b, or c", "a, b and c", "a, b, and c"]
        .iter()
        .any(|list| lower.contains(list))
    {
        return Some("A-C".to_string());
    }
    None
}

/// What the wording itself says about reusing options; negations first.
pub(crate) fn stated_reuse(lower: &str) -> Option<bool> {
    let mut allowed = None;
    for sentence in lower.split(['.', ';', '!', '?']) {
        if let Some(position) = sentence.find("more than once") {
            let words = words_of(&sentence[..position]);
            let negated = words.iter().rev().take(6).any(|word| {
                matches!(*word, "not" | "no" | "never" | "cannot") || word.ends_with("n't")
            });
            if negated {
                return Some(false);
            }
            allowed = Some(true);
        }
    }
    if lower.contains("once only") || lower.contains("only once") {
        return Some(false);
    }
    if lower.contains("any number of times") {
        return Some(true);
    }
    allowed
}

fn parse_reuse_policy(lower: &str, task_type: &TaskTypeV2) -> Option<bool> {
    if let Some(stated) = stated_reuse(lower) {
        return Some(stated);
    }
    if matches!(
        task_type,
        TaskTypeV2::TrueFalseNotGiven | TaskTypeV2::YesNoNotGiven
    ) {
        return Some(true);
    }
    matches!(
        task_type,
        TaskTypeV2::MatchingHeadings | TaskTypeV2::MatchingSentenceEndings
    )
    .then_some(false)
}

pub(crate) fn option_reuse_for_instruction(
    text: &str,
    task_type: &TaskTypeV2,
    default: bool,
) -> bool {
    let normalized = normalize_instruction_text(text);
    let lower = instruction_cue_text(&normalized);
    parse_reuse_policy(&lower, task_type).unwrap_or(default)
}

fn parse_word_limit(lower: &str) -> Option<WordLimitV2> {
    let words = words_of(lower);
    let count = |word: &str| match word {
        "one" | "1" => Some(1),
        "two" | "2" => Some(2),
        "three" | "3" => Some(3),
        "four" | "4" => Some(4),
        "five" | "5" => Some(5),
        _ => None,
    };
    let mut max_words = None;
    let mut max_numbers = None;
    for pair in words.windows(2) {
        match pair[1] {
            "word" | "words" => max_words = max_words.or_else(|| count(pair[0])),
            "number" | "numbers" => {
                let value = if pair[0] == "a" { Some(1) } else { count(pair[0]) };
                max_numbers = max_numbers.or(value);
            }
            _ => {}
        }
    }
    let and_or = lower.contains("and/or") || lower.contains("and or");
    // `TWO WORDS AND/OR NUMBERS`
    if and_or && max_words.is_some() && words.iter().any(|word| word.starts_with("number")) {
        max_numbers = max_numbers.or(Some(1));
    }
    if max_words.is_none() && max_numbers.is_none() {
        return None;
    }
    Some(WordLimitV2 {
        max_words,
        max_numbers,
        words_and_or_number: and_or.then_some(true),
    })
}

fn has_strong_task_cue(lower: &str, task_type: &TaskTypeV2) -> bool {
    match task_type {
        TaskTypeV2::TrueFalseNotGiven => lower.contains("agree") || lower.contains("statements"),
        TaskTypeV2::YesNoNotGiven => lower.contains("views") || lower.contains("claims"),
        TaskTypeV2::MatchingInformation => {
            lower.contains("which paragraph")
                || lower.contains("which section")
                || lower.contains("match")
        }
        TaskTypeV2::MatchingHeadings
        | TaskTypeV2::MatchingFeatures
        | TaskTypeV2::MatchingSentenceEndings => {
            lower.contains("match") || lower.contains("heading")
        }
        TaskTypeV2::SingleChoice | TaskTypeV2::MultipleChoice => lower.contains("choose"),
        _ => lower.contains("complete") || lower.contains("answer") || lower.contains("write"),
    }
}

fn signature_confidence(lower: &str, task_type: &TaskTypeV2, warnings: &[String]) -> f64 {
    let strong = has_strong_task_cue(lower, task_type);
    let base = if strong { 0.94 } else { 0.72 };
    (base - warnings.len() as f64 * 0.08).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ielts_authoring_v2::QuestionNumberExpressionV2;

    fn range() -> QuestionNumberExpressionV2 {
        QuestionNumberExpressionV2::Range { start: 1, end: 3 }
    }

    #[test]
    fn which_paragraph_and_section_are_strong_matching_information_cues() {
        // `option_alphabet` 断言是**补上的**：这条用例原来只看 task_type / confidence /
        // warnings，所以 `option_alphabet` 的行为怎么变它都是绿的 —— 正是这次
        // 「a-f / a-h / a-j 增补是否改了既有输入」的问题被藏住的原因。
        //
        // 现在两句都是**单数** `paragraph` / `section`（不是复数），因此都走不到
        // `paragraph_letters` 那个分支，仍然由字母区间作答：
        //   A-G ∈ 原有四种；A-F ∈ 本轮新增三种。
        for (text, expected_alphabet) in [
            (
                "Questions 5-8 Which paragraph contains the following information? Write A-G.",
                "A-G",
            ),
            (
                "Questions 14-19 Which section contains the following information? Write A-F.",
                "A-F",
            ),
        ] {
            let result = infer_instruction_signature(text, &range(), None, Vec::new());
            assert_eq!(result.signature.task_type, TaskTypeV2::MatchingInformation);
            assert!(result.signature.confidence >= 0.9, "{result:?}");
            assert!(result.warnings.is_empty(), "{result:?}");
            assert_eq!(
                result.signature.option_alphabet.as_deref(),
                Some(expected_alphabet),
                "text={text:?}"
            );
        }
    }

    /// 拆表的**分界点**：`paragraphs`（复数）与字母区间同时出现时，谁说话。
    ///
    /// 这条是 `single_letter_ranges_cover_the_span_the_pipeline_already_supports`
    /// 的对照用例 —— 那条里所有题干都不含 `paragraphs`/`sections`，所以它证明不了
    /// 「分支与区间循环的相对顺序」。这里把两种情形并排放：
    ///
    /// | 题干 | 期望 | 理由 |
    /// |---|---|---|
    /// | `…seven paragraphs, A-G…` | `Some("A-G")` | a-g 属**原有**四种，判在分支之前 ⇒ 与改动前逐字相同 |
    /// | `…six paragraphs, A-F…` | `Some("paragraph_letters")` | a-f 属**新增**三种，判在分支之后 ⇒ 不改变既有行为 |
    ///
    /// 若把整张表挪到分支之后，第一行会变成 `paragraph_letters` ⇒
    /// `expected_option_labels` 拿不到字母集 ⇒ 既有的 `OPTION_ALPHABET_MISMATCH`
    /// 检查被**静默移除**。这条用例就是用来钉住这一点的。
    #[test]
    fn paragraph_letter_cues_take_precedence_only_for_the_newly_added_ranges() {
        let established = infer_instruction_signature(
            "The reading passage has seven paragraphs, A-G. Write the correct letter A-G.",
            &range(),
            None,
            Vec::new(),
        );
        assert_eq!(
            established.signature.option_alphabet.as_deref(),
            Some("A-G"),
            "原有区间必须仍判在 paragraph_letters 分支之前"
        );

        let newly_added = infer_instruction_signature(
            "The reading passage has six paragraphs, A-F. Write the correct letter A-F.",
            &range(),
            None,
            Vec::new(),
        );
        assert_eq!(
            newly_added.signature.option_alphabet.as_deref(),
            Some("paragraph_letters"),
            "新增区间不得抢在 paragraph_letters 分支之前"
        );
        // `paragraph_letters` 仍是 `Some`/非 null ⇒ 依旧算选择型，`WORD_LIMIT_UNPARSED` 不误报。
        assert!(newly_added.signature.option_alphabet.is_some());
    }

    /// a-j 的 `to` / en-dash 变体（表格用例只覆盖了 a-h 的两种写法）。
    #[test]
    fn newly_added_ranges_accept_space_and_en_dash_spellings() {
        for text in [
            "Choose the correct letter, A to J.",
            "Choose the correct letter, A–J.",
            "Choose the correct letter, A-J.",
        ] {
            let result = infer_instruction_signature(text, &range(), None, Vec::new());
            assert_eq!(
                result.signature.option_alphabet.as_deref(),
                Some("A-J"),
                "text={text:?}"
            );
        }
        for text in [
            "Choose the correct letter, A to F.",
            "Choose the correct letter, A–F.",
        ] {
            let result = infer_instruction_signature(text, &range(), None, Vec::new());
            assert_eq!(
                result.signature.option_alphabet.as_deref(),
                Some("A-F"),
                "text={text:?}"
            );
        }
    }

    #[test]
    fn recognizes_tfng_and_ynng_as_distinct_signatures() {
        let tfng = infer_instruction_signature(
            "Do the following statements agree with the information given? TRUE FALSE NOT GIVEN",
            &range(),
            None,
            Vec::new(),
        );
        assert_eq!(tfng.signature.task_type, TaskTypeV2::TrueFalseNotGiven);
        let ynng = infer_instruction_signature(
            "Do the following statements agree with the views of the writer? YES NO NOT GIVEN",
            &range(),
            None,
            Vec::new(),
        );
        assert_eq!(ynng.signature.task_type, TaskTypeV2::YesNoNotGiven);
    }

    #[test]
    fn shared_classifier_preserves_specific_instruction_task_types() {
        for (text, expected) in [
            (
                "Complete the form below. Write NO MORE THAN TWO WORDS.",
                TaskTypeV2::FormCompletion,
            ),
            (
                "Label the map below with the correct letters.",
                TaskTypeV2::PlanMapLabelCompletion,
            ),
            (
                "Choose the correct heading for each paragraph from the list of headings.",
                TaskTypeV2::MatchingHeadings,
            ),
            ("Choose TWO letters, A-E.", TaskTypeV2::MultipleChoice),
            (
                "Choose FOUR correct answers, A-F.",
                TaskTypeV2::MatchingFeatures,
            ),
            ("Choose the correct answer, A-D.", TaskTypeV2::SingleChoice),
            (
                "Fill in the table below. Write NO MORE THAN TWO WORDS.",
                TaskTypeV2::TableCompletion,
            ),
            (
                "Complete the information in the table below.",
                TaskTypeV2::TableCompletion,
            ),
            (
                "Fill in the form below. Write ONE WORD AND/OR A NUMBER.",
                TaskTypeV2::FormCompletion,
            ),
        ] {
            assert_eq!(
                classify_instruction_task_type(text),
                Some(expected.clone()),
                "text={text:?}"
            );
        }
    }

    #[test]
    fn extracts_choose_two_and_word_limit_reuse_policy() {
        let result = infer_instruction_signature(
            "Choose TWO letters, A-E. You may use any letter more than once.",
            &range(),
            None,
            Vec::new(),
        );
        assert_eq!(result.signature.task_type, TaskTypeV2::MultipleChoice);
        assert_eq!(
            result.signature.selection_cardinality.unwrap().exact,
            Some(2)
        );
        assert_eq!(result.signature.option_alphabet.as_deref(), Some("A-E"));
        assert_eq!(result.signature.allow_option_reuse, Some(true));

        let completion = infer_instruction_signature(
            "Complete the notes below. NO MORE THAN TWO WORDS AND/OR A NUMBER.",
            &range(),
            Some("note_completion"),
            Vec::new(),
        );
        assert_eq!(completion.signature.task_type, TaskTypeV2::NoteCompletion);
        assert_eq!(completion.signature.word_limit.unwrap().max_words, Some(2));
    }

    #[test]
    fn does_not_classify_according_to_as_single_choice() {
        let result = infer_instruction_signature(
            "According to the passage, complete the sentence.",
            &range(),
            None,
            Vec::new(),
        );
        assert_ne!(result.signature.task_type, TaskTypeV2::SingleChoice);
    }

    #[test]
    fn note_completion_wins_over_incidental_plan_and_choose_word_limit_text() {
        let chili = infer_instruction_signature(
            "Complete the notes below. Choose ONE WORD ONLY. Unlike many other plants, chilies contain capsaicin.",
            &range(),
            Some("sentence_completion"),
            Vec::new(),
        );
        assert_eq!(chili.signature.task_type, TaskTypeV2::NoteCompletion);
        assert_eq!(chili.signature.word_limit.unwrap().max_words, Some(1));

        let fishbourne = infer_instruction_signature(
            "Complete the notes below. Choose NO MORE THAN TWO WORDS AND/OR A NUMBER from the passage.",
            &range(),
            Some("sentence_completion"),
            Vec::new(),
        );
        assert_eq!(fishbourne.signature.task_type, TaskTypeV2::NoteCompletion);
        assert_eq!(fishbourne.signature.word_limit.unwrap().max_words, Some(2));
    }

    #[test]
    fn word_list_summary_completion_declaring_a_to_h_is_selection_type() {
        // 真实链路验收里那份稿子的题干原文（PDF `demanding-reading-passage-3.pdf`，
        // 第 27–31 题）。它声明的是 A-H 词表，答案写的是**字母**，因此属于选择型
        // completion：不该再要求 IELTS word limit。
        //
        // 改动前 `optionAlphabet` 是 None，题组被判成非选择型，于是报
        // `WORD_LIMIT_UNPARSED`（blocking）——整卷发不出去，而界面上没有任何入口
        // 能设置 `optionAlphabet` 或 `wordLimit`。这条用例钉住这个行为。
        let result = infer_instruction_signature(
            "Questions 27 - 31 Complete the summary using the list of words and phrases, A-H, below. \
             Write the correct letter, A-H, in boxes 27-31 on your answer sheet.",
            &range(),
            Some("summary_completion"),
            Vec::new(),
        );
        assert_eq!(result.signature.task_type, TaskTypeV2::SummaryCompletion);
        assert_eq!(result.signature.option_alphabet.as_deref(), Some("A-H"));
        assert!(
            !result
                .warnings
                .iter()
                .any(|warning| warning == "completion_word_limit_not_found"),
            "认出了 A-H 就不该再报找不到 word limit，warnings={:?}",
            result.warnings
        );
    }

    #[test]
    fn single_letter_ranges_cover_the_span_the_pipeline_already_supports() {
        // 表驱动：既钉住新加的 a-f / a-h，也钉住原有的 a-d / a-e / a-g / a-i
        // 没有被挤掉——`authoring_pipeline.rs` 的选项库标签推导早就覆盖
        // a-e … a-j，这里必须与之对齐，否则两侧对同一份题干给出不同结论。
        for (text, expected) in [
            ("Choose the correct letter, A-D.", "A-D"),
            ("Choose the correct letter, A-E.", "A-E"),
            ("Choose the correct letter, A-F.", "A-F"),
            ("Choose the correct letter, A-G.", "A-G"),
            ("Choose the correct letter, A-H.", "A-H"),
            ("Choose the correct letter, A-I.", "A-I"),
            ("Choose the correct letter, A-J.", "A-J"),
            ("Complete the summary using the list of words, A-K, below. Write the correct letter, A-K.", "A-K"),
            ("Write the correct letter, A–K.", "A-K"),
            // 空格与 en dash 两种写法都要认（PDF 常把连字符排成 en dash）。
            ("Choose the correct letter, A to H.", "A-H"),
            ("Choose the correct letter, A–H.", "A-H"),
        ] {
            let result = infer_instruction_signature(text, &range(), None, Vec::new());
            assert_eq!(
                result.signature.option_alphabet.as_deref(),
                Some(expected),
                "text={text:?}"
            );
        }
    }

    #[test]
    fn statement_to_named_period_list_is_matching_features() {
        let result = infer_instruction_signature(
            "Look at the statements and the list of historical periods below. Match each statement with the correct historical period, A, B, C, or D.",
            &range(),
            Some("matching"),
            Vec::new(),
        );
        assert_eq!(result.signature.task_type, TaskTypeV2::MatchingFeatures);
        assert_eq!(result.signature.option_alphabet.as_deref(), Some("A-D"));
    }

    #[test]
    fn matching_named_people_is_not_paragraph_information_matching() {
        let result = infer_instruction_signature(
            "Match each statement with the correct person, A, B, C or D.",
            &range(),
            Some("matching_features"),
            Vec::new(),
        );
        assert_eq!(result.signature.task_type, TaskTypeV2::MatchingFeatures);
    }

    #[test]
    fn incompatible_instruction_and_structure_hint_are_blocking_evidence() {
        let result = infer_instruction_signature(
            "Choose the correct letter, A, B or C.",
            &range(),
            Some("table_completion"),
            Vec::new(),
        );
        assert_eq!(result.signature.task_type, TaskTypeV2::SingleChoice);
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.starts_with("task_type_conflict:")));
    }

    #[test]
    fn explicit_note_cue_can_refine_generic_completion_hint() {
        let result = infer_instruction_signature(
            "Complete the notes below. Write ONE WORD ONLY.",
            &range(),
            Some("sentence_completion"),
            Vec::new(),
        );
        assert_eq!(result.signature.task_type, TaskTypeV2::NoteCompletion);
        assert!(!result
            .warnings
            .iter()
            .any(|warning| warning.starts_with("task_type_conflict:")));
    }

    fn signature_shape(text: &str, expression: &QuestionNumberExpressionV2) -> String {
        let result = infer_instruction_signature(text, expression, None, Vec::new());
        let signature = result.signature;
        format!(
            "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
            signature.task_type,
            signature.expected_question_numbers,
            signature.option_alphabet,
            signature.selection_cardinality,
            signature.answer_assignment,
            signature.word_limit,
            signature.confidence,
            result.warnings
        )
    }

    #[test]
    fn compact_listening_instructions_match_their_spaced_signatures() {
        let cases = [
            (
                "Questions1-4 Completetheformbelow WriteNOMORETHANTWOWORDSforeachanswer.",
                "Questions 1-4 Complete the form below Write NO MORE THAN TWO WORDS for each answer.",
                QuestionNumberExpressionV2::Range { start: 1, end: 4 },
            ),
            (
                "Questions8-10 Completetheformbelow WriteNOMORETHANTWOWORDSANDIORANUMBERforeachanswer.",
                "Questions 8-10 Complete the form below Write NO MORE THAN TWO WORDS AND/OR A NUMBER for each answer.",
                QuestionNumberExpressionV2::Range { start: 8, end: 10 },
            ),
            (
                "Questions17-20 ChooseFOURcorrectanswers,A-F,nexttoquestions17-20.",
                "Questions 17-20 Choose FOUR correct answers, A-F, next to questions 17-20.",
                QuestionNumberExpressionV2::Range { start: 17, end: 20 },
            ),
            (
                "Questions21-25 ChooseFIVEcorrectletters,A-G,nexttoquestions21-25.",
                "Questions 21-25 Choose FIVE correct letters, A-G, next to questions 21-25.",
                QuestionNumberExpressionV2::Range { start: 21, end: 25 },
            ),
            (
                "Questions31-40 Completethenotesbelow WriteNOMORETHANTWOWORDSforeachanswer.",
                "Questions 31-40 Complete the notes below Write NO MORE THAN TWO WORDS for each answer.",
                QuestionNumberExpressionV2::Range { start: 31, end: 40 },
            ),
        ];
        for (compact, spaced, expression) in cases {
            assert_eq!(
                signature_shape(compact, &expression),
                signature_shape(spaced, &expression),
                "compact={compact:?}"
            );
        }
    }

    /// `Choose FOUR/FIVE ... next to questions N-M` on a list of entities means
    /// one answer per numbered row from a shared bank. Row identity matters, so
    /// it stays per-slot matching rather than a group-wide set.
    #[test]
    fn choose_four_and_five_are_feature_matches_with_declared_alphabets() {
        let four = infer_instruction_signature(
            "Questions 17-20 Choose FOUR correct answers, A-F, next to questions 17-20.",
            &QuestionNumberExpressionV2::Range { start: 17, end: 20 },
            None,
            Vec::new(),
        )
        .signature;
        assert_eq!(four.task_type, TaskTypeV2::MatchingFeatures);
        assert_eq!(four.option_alphabet.as_deref(), Some("A-F"));
        assert_eq!(four.selection_cardinality.and_then(|c| c.exact), Some(4));
        assert_eq!(four.answer_assignment, Some(AssignmentV2::PerSlot));

        let five = infer_instruction_signature(
            "Questions 21-25 Choose FIVE correct letters, A-G, next to questions 21-25.",
            &QuestionNumberExpressionV2::Range { start: 21, end: 25 },
            None,
            Vec::new(),
        )
        .signature;
        assert_eq!(five.task_type, TaskTypeV2::MatchingFeatures);
        assert_eq!(five.option_alphabet.as_deref(), Some("A-G"));
        assert_eq!(five.selection_cardinality.and_then(|c| c.exact), Some(5));
        assert_eq!(five.answer_assignment, Some(AssignmentV2::PerSlot));
    }

    /// The V1.5 structure hint for these rows is the generic `short_answer`
    /// fallback. It must not be read as a competing structural claim, or the
    /// group carries `task_type_conflict:` and the quality gate blocks it with
    /// `TASK_TYPE_CONFLICT`.
    #[test]
    fn choose_four_reads_a_generic_structure_hint_as_no_claim() {
        let result = infer_instruction_signature(
            "Questions 17-20 What information does the guide give about each of the following collections? Choose FOUR correct answers, A-F, next to questions 17-20.",
            &QuestionNumberExpressionV2::Range { start: 17, end: 20 },
            Some("short_answer"),
            Vec::new(),
        );
        assert_eq!(result.signature.task_type, TaskTypeV2::MatchingFeatures);
        assert!(
            !result
                .warnings
                .iter()
                .any(|warning| warning.starts_with("task_type_conflict:")),
            "a generic fallback hint is not evidence of a conflict: {:?}",
            result.warnings
        );
    }

    #[test]
    fn compact_word_limit_with_and_or_number_is_parsed() {
        let limit = infer_instruction_signature(
            "WriteNOMORETHANTWOWORDSANDIORANUMBERforeachanswer.",
            &range(),
            Some("form_completion"),
            Vec::new(),
        )
        .signature
        .word_limit
        .expect("word limit");
        assert_eq!(limit.max_words, Some(2));
        assert_eq!(limit.max_numbers, Some(1));
        assert_eq!(limit.words_and_or_number, Some(true));
    }

    #[test]
    fn classifies_cambridge_style_phrasings() {
        use TaskTypeV2::*;
        let cases: &[(&str, TaskTypeV2)] = &[
            ("Do the following statements agree with the information given in Reading Passage 1? TRUE FALSE NOT GIVEN", TrueFalseNotGiven),
            ("In boxes 1-6 on your answer sheet, write TRUE if the statement agrees with the information FALSE if the statement contradicts the information NOT GIVEN if there is no information on this", TrueFalseNotGiven),
            ("Write TRUE FALSE NOTGIVEN", TrueFalseNotGiven),
            ("TRUEFALSENOTGIVEN", TrueFalseNotGiven),
            ("Ｄｏ ｔｈｅ ｆｏｌｌｏｗｉｎｇ ｓｔａｔｅｍｅｎｔｓ ａｇｒｅｅ？ ＴＲＵＥ ＦＡＬＳＥ ＮＯＴ ＧＩＶＥＮ", TrueFalseNotGiven),
            ("Do the following statements agree with the claims of the writer in Reading Passage 3? YES NO NOT GIVEN", YesNoNotGiven),
            ("Do the following statements agree with the views of the writer? Write YES NO or NOT GIVEN", YesNoNotGiven),
            ("YESNONOTGIVEN", YesNoNotGiven),
            ("Reading Passage 2 has six paragraphs, A-F. Choose the correct heading for each paragraph from the list of headings below.", MatchingHeadings),
            ("The passage has five sections. List of Headings i The early days ii A new approach", MatchingHeadings),
            ("Which paragraph contains the following information?", MatchingInformation),
            ("Which section of the passage mentions the following? Write the correct letter, A-G.", MatchingInformation),
            ("Match each piece of information with the correct paragraph.", MatchingInformation),
            ("Look at the following statements and the list of people below. Match each statement with the correct person, A, B or C.", MatchingFeatures),
            ("Look at the following inventions and the list of countries below. Match each invention with the correct country.", MatchingFeatures),
            ("Choose your answers from the box and write the letters A-G next to Questions 1-4.", MatchingFeatures),
            ("What opinion is given about each museum? Write the correct letter, A, B or C, next to Questions 1-4.", MatchingFeatures),
            ("Write the correct letter, A, B or C, in boxes 6-10 on your answer sheet.", MatchingFeatures),
            ("Choose FOUR answers from the box and write the correct letter, A-F.", MatchingFeatures),
            ("Complete each sentence with the correct ending, A-G, below.", MatchingSentenceEndings),
            ("Match each sentence beginning with the correct sentence endings.", MatchingSentenceEndings),
            ("Classify the following features as characterising A the Minoans B the Mycenaeans", Classification),
            ("Choose the correct letter, A, B, C or D.", SingleChoice),
            ("Choose the correct letter, A, B or C.", SingleChoice),
            ("Choose the correct answer.", SingleChoice),
            ("Choose TWO letters, A-E.", MultipleChoice),
            ("Choose 2 letters, A-E.", MultipleChoice),
            ("Which TWO of the following statements are made about the scheme?", MultipleChoice),
            ("Which THREE of the following are mentioned by the writer?", MultipleChoice),
            ("Complete the sentences below. Choose ONE WORD ONLY.", SentenceCompletion),
            ("Complete the following sentences. Use NO MORE THAN 2 WORDS.", SentenceCompletion),
            ("Fill in the gaps. Write ONE WORD ONLY.", SentenceCompletion),
            ("Fill in the blanks with words from the passage.", SentenceCompletion),
            ("Complete the summary below.", SummaryCompletion),
            ("Complete the summary using the list of people below.", SummaryCompletion),
            ("Complete the following text. Write ONE WORD ONLY.", SummaryCompletion),
            ("Complete the description below.", SummaryCompletion),
            ("Complete the notes below.", NoteCompletion),
            ("Completethenotesbelow", NoteCompletion),
            ("Complete the information below.", NoteCompletion),
            ("Complete the timeline below.", NoteCompletion),
            ("Complete the notes below. Early form of writing", NoteCompletion),
            ("Complete the notes below about the round table discussion.", NoteCompletion),
            ("Complete the table below.", TableCompletion),
            ("Complete the information in the table below.", TableCompletion),
            ("Fill in the table below.", TableCompletion),
            ("Complete the form below.", FormCompletion),
            ("Complete the Health Centre registration form.", FormCompletion),
            ("Complete the flow-chart below.", FlowchartCompletion),
            ("Complete the flow chart below.", FlowchartCompletion),
            ("Completetheflow-chartbelow", FlowchartCompletion),
            ("Label the diagram below.", DiagramLabelCompletion),
            ("Complete the diagram below.", DiagramLabelCompletion),
            ("Label the map below. Write the correct letter, A-H, next to Questions 11-15.", PlanMapLabelCompletion),
            ("Label the plan below.", PlanMapLabelCompletion),
            ("判断题", TrueFalseNotGiven),
            ("选择题", SingleChoice),
            ("多选题", MultipleChoice),
            ("填空题", SentenceCompletion),
            ("段落匹配", MatchingInformation),
            ("信息匹配", MatchingInformation),
            ("小标题", MatchingHeadings),
            ("人名匹配", MatchingFeatures),
            ("简答题", ShortAnswer),
            ("流程图", FlowchartCompletion),
            ("表格题", TableCompletion),
            ("地图题", PlanMapLabelCompletion),
        ];
        let wrong = cases
            .iter()
            .filter(|(text, expected)| classify_instruction_task_type(text).as_ref() != Some(expected))
            .map(|(text, expected)| format!("{text:?}: expected {expected:?}, got {:?}", classify_instruction_task_type(text)))
            .collect::<Vec<_>>();
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn stems_and_substrings_do_not_decide_the_task_type() {
        for (text, forbidden) in [
            ("Questions 1-2 Answer the questions below. 1 What were the matching socks made of?", TaskTypeV2::MatchingFeatures),
            ("Questions 1-2 Choose the correct letter, A, B, C or D. 1 The third paragraph of the letter matches which idea?", TaskTypeV2::MatchingInformation),
            ("Questions 1-2 Complete the sentences below. 1 They plan to label every ______", TaskTypeV2::PlanMapLabelCompletion),
            ("Questions 7-8 Complete the notes below. Early form of writing 7 ______", TaskTypeV2::FormCompletion),
            ("Questions 7-8 Complete the notes below. The round table 7 ______", TaskTypeV2::TableCompletion),
            ("Complete the sentences below: nobody had not given up.", TaskTypeV2::YesNoNotGiven),
        ] {
            assert_ne!(classify_instruction_task_type(text), Some(forbidden), "{text:?}");
        }
        for text in ["The festival is matchless.", "Reading Passage 1 planted the seed."] {
            assert_eq!(classify_instruction_task_type(text), None, "{text:?}");
        }
    }

    #[test]
    fn unrecognised_wording_is_a_visible_low_confidence_fallback() {
        let result = infer_instruction_signature(
            "Questions 1-3 Think about the passage.", &range(), Some("short_answer"), Vec::new());
        assert_eq!(result.signature.task_type, TaskTypeV2::ShortAnswer);
        assert!(result.signature.confidence < 0.7, "{result:?}");
        assert!(result.warnings.iter().any(|w| w == "instruction_signature_unrecognised_task_type"));
        let answered = infer_instruction_signature(
            "Answer the questions below.", &range(), Some("short_answer"), Vec::new());
        assert!(answered.signature.confidence >= 0.7, "{answered:?}");
    }

    #[test]
    fn word_limit_wordings() {
        for (text, words, numbers) in [
            ("Write ONE NUMBER ONLY.", None, Some(1)),
            ("Write NO MORE THAN 3 WORDS.", Some(3), None),
            ("Write no more than 2 WORDS for each answer.", Some(2), None),
            ("Write no more than two words and/or numbers.", Some(2), Some(1)),
            ("Write ONE WORD OR A NUMBER.", Some(1), Some(1)),
        ] {
            let limit = parse_word_limit(&text.to_ascii_lowercase()).expect(text);
            assert_eq!((limit.max_words, limit.max_numbers), (words, numbers), "{text}");
        }
    }

    #[test]
    fn negated_reuse_wording_forbids_reuse() {
        for (text, expected) in [
            ("you may not use any letter more than once.", false),
            ("no letter may be used more than once.", false),
            ("letters cannot be used more than once", false),
            ("you may use any letter more than once.", true),
            ("you do not need all the letters. you may use any letter more than once.", true),
        ] {
            assert_eq!(stated_reuse(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn chinese_instruction_families_beyond_the_fixed_labels() {
        use TaskTypeV2::*;
        for (text, expected) in [
            ("第二部分 观点与科学家配对", MatchingFeatures),
            ("把下面的国家和对应的发明进行匹配", MatchingFeatures),
            ("请将信息与段落配对", MatchingInformation),
            ("为每个段落选择合适的标题并配对", MatchingHeadings),
            ("将句子开头与结尾配对", MatchingSentenceEndings),
            ("阅读后完成摘要", SummaryCompletion),
            ("请完成下表", TableCompletion),
            ("从三个选项中选出正确的一项，选出最佳答案", SingleChoice),
        ] {
            assert_eq!(classify_instruction_task_type(text), Some(expected), "{text}");
        }
    }
}
