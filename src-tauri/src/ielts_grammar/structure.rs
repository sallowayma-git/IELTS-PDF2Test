//! Task-type inference from a group's layout, for wording the instruction
//! classifier does not know and for wording the layout plainly contradicts.
//! It reads ordered line or block texts; it never edits them.

use crate::schema::ielts_authoring_v2::TaskTypeV2;

use super::question_number::{fold_width, starts_with_question_heading};

/// `（ ）1.` / `[ ] 1.`: an empty answer box printed before the item number.
pub(crate) fn strip_leading_answer_box(text: &str) -> &str {
    let trimmed = text.trim_start();
    let mut chars = trimmed.char_indices();
    if !matches!(chars.next(), Some((_, '(' | '（' | '['))) {
        return trimmed;
    }
    for (index, ch) in chars {
        match ch {
            ')' | '）' | ']' => return trimmed[index + ch.len_utf8()..].trim_start(),
            ch if ch.is_whitespace() || ch == '_' => {}
            _ => break,
        }
    }
    trimmed
}

/// Byte ranges of printed answer blanks: underscores (also spaced), dot leaders,
/// ellipsis runs, empty brackets and boxes.
pub(crate) fn blank_spans(text: &str) -> Vec<(usize, usize)> {
    let chars = text.char_indices().collect::<Vec<_>>();
    let mut spans = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let (start, ch) = chars[at];
        let mut next = at + 1;
        let blank = match ch {
            '_' | '＿' => {
                let mut count = 1;
                while next < chars.len() && matches!(chars[next].1, '_' | '＿' | ' ') {
                    count += usize::from(chars[next].1 != ' ');
                    next += 1;
                }
                count >= 3
            }
            '.' | '…' | '⋯' => {
                let mut width = if ch == '.' { 1 } else { 3 };
                while next < chars.len() && matches!(chars[next].1, '.' | '…' | '⋯') {
                    width += if chars[next].1 == '.' { 1 } else { 3 };
                    next += 1;
                }
                width >= 4
            }
            '□' => true,
            '[' | '(' | '（' | '【' => {
                while next < chars.len() && chars[next].1.is_whitespace() {
                    next += 1;
                }
                let closed = chars
                    .get(next)
                    .is_some_and(|(_, close)| matches!(close, ']' | ')' | '）' | '】'));
                if closed {
                    next += 1;
                }
                closed
            }
            _ => false,
        };
        if blank {
            let end = chars.get(next).map_or(text.len(), |(index, _)| *index);
            spans.push((start, end));
        }
        at = next.max(at + 1);
    }
    spans
}

/// `A text`, `a) text`, `(b) text`, `[C] text`: the label (upper-cased) and the
/// rest. A bare lower-case letter is a word, not a label.
fn leading_label(text: &str) -> Option<(char, &str)> {
    let text = text.trim_start();
    let wrapped = text.strip_prefix(['(', '[', '（']);
    let body = wrapped.unwrap_or(text);
    let mut chars = body.chars();
    let letter = chars.next()?;
    let rest = chars.as_str();
    if !matches!(letter.to_ascii_uppercase(), 'A'..='J') {
        return None;
    }
    let delimiter = rest.chars().next()?;
    let delimited = matches!(delimiter, '.' | ')' | ']' | '）' | '．' | '、');
    if !delimited && !(delimiter.is_whitespace() && letter.is_ascii_uppercase()) {
        return None;
    }
    let content = rest[delimiter.len_utf8()..].trim_start();
    (!content.is_empty()).then_some((letter.to_ascii_uppercase(), content))
}

/// Labels printed on one line, including a flattened `A x B y C z` run.
fn option_labels(text: &str) -> Vec<(char, &str)> {
    let Some((first, mut rest)) = leading_label(text) else {
        return Vec::new();
    };
    let mut found = vec![(first, rest)];
    loop {
        let expected = (found[found.len() - 1].0 as u8 + 1) as char;
        let next = rest.char_indices().find_map(|(index, ch)| {
            (ch.is_whitespace())
                .then(|| leading_label(&rest[index..]))
                .flatten()
                .filter(|(label, _)| *label == expected)
        });
        let Some((label, content)) = next else {
            return found;
        };
        found.push((label, content));
        rest = content;
    }
}

/// The item number that opens a line (`14.`, `Q3`, `(5)`, `（ ）2.`).
fn leading_item<'a>(text: &'a str, numbers: &[u32]) -> Option<(u32, &'a str)> {
    let body = strip_leading_answer_box(text);
    let body = body.strip_prefix(['(', '（', '[', 'Q']).unwrap_or(body);
    let digits = body.len() - body.trim_start_matches(|ch: char| ch.is_ascii_digit()).len();
    let number = body[..digits].parse().ok()?;
    if !numbers.contains(&number) {
        return None;
    }
    let rest = body[digits..].trim_start_matches([')', '）', ']', '.', '．', '、', ':']);
    Some((number, rest.trim_start()))
}

/// Numbers printed mid-line as gap markers: `(31) ____`, `20 ……….`.
fn inline_gap_numbers(text: &str, numbers: &[u32]) -> Vec<u32> {
    let mut found = Vec::new();
    for (start, _) in blank_spans(text) {
        let before = text[..start].trim_end().trim_end_matches([')', '）', ']']);
        let head = before.trim_end_matches(|ch: char| ch.is_ascii_digit());
        if let Ok(number) = before[head.len()..].parse() {
            if numbers.contains(&number) && !found.contains(&number) {
                found.push(number);
            }
        }
    }
    found
}

fn has_own_options(labels: &[char]) -> bool {
    ['A', 'B', 'C'].iter().all(|label| labels.contains(label))
}

struct Item {
    text: String,
    labels: Vec<char>,
}

/// What the layout of one group says about its task type. `None` when the
/// layout is not decisive.
pub(crate) fn infer_structured_task_type(
    lines: &[&str],
    numbers: &[u32],
    instruction_alphabet: bool,
) -> Option<TaskTypeV2> {
    let mut preamble = String::new();
    let mut preamble_labels = Vec::new();
    let mut bank = Vec::<(char, String)>::new();
    let mut items = Vec::<Item>::new();
    let mut seen = Vec::new();
    let mut roman = Vec::new();
    let mut inline_gaps = 0usize;
    let mut connected_gaps = false;
    let mut arrows = false;
    for line in lines.iter().flat_map(|line| line.lines()) {
        let folded = line.chars().map(fold_width).collect::<String>();
        let line = folded.trim();
        // A heading list may share the instruction's line.
        roman.extend(
            line.split_whitespace()
                .map(|word| word.trim_end_matches(['.', ')']))
                .filter(|word| matches!(*word, "ii" | "iii"))
                .map(str::to_string),
        );
        if line.is_empty() || starts_with_question_heading(line) {
            preamble.push_str(line);
            preamble.push(' ');
            continue;
        }
        arrows |= line.chars().all(|ch| matches!(ch, '↓' | '→' | '⇓' | ' '));
        let gaps = inline_gap_numbers(line, numbers);
        inline_gaps += gaps.len();
        connected_gaps |= gaps.len() >= 2;
        if let Some((number, rest)) = leading_item(line, numbers) {
            // The same number again is an answer key, not another question.
            if seen.contains(&number) {
                break;
            }
            seen.push(number);
            // A lettered run may share the stem's line.
            items.push(Item {
                text: rest.to_string(),
                labels: Vec::new(),
            });
            continue;
        }
        let labels = option_labels(line);
        if !labels.is_empty() {
            bank.extend(labels.iter().map(|(label, text)| (*label, text.to_string())));
            match items.last_mut() {
                Some(item) => item.labels.extend(labels.iter().map(|(label, _)| *label)),
                None => preamble_labels.extend(labels.iter().map(|(label, _)| *label)),
            }
            continue;
        }
        match items.last_mut() {
            // `Answer: ______` belongs to the question above it.
            Some(item) if !blank_spans(line).is_empty() || !item.text.ends_with(['.', '?']) => {
                item.text.push(' ');
                item.text.push_str(line);
            }
            Some(_) => {}
            None => {
                preamble.push_str(line);
                preamble.push(' ');
            }
        }
    }

    let with_options = items.iter().filter(|item| has_own_options(&item.labels)).count();
    if with_options >= 2 && with_options + 1 >= items.len() {
        return Some(TaskTypeV2::SingleChoice);
    }
    let instructions = preamble.to_ascii_lowercase();
    let about_paragraphs = |text: &str| {
        let lower = text.to_ascii_lowercase();
        lower.contains("paragraph") || lower.contains("section") || text.contains('段')
    };
    if roman.iter().any(|word| word == "ii") && roman.iter().any(|word| word == "iii") {
        let paragraph_items = items.iter().filter(|item| about_paragraphs(&item.text)).count();
        if about_paragraphs(&instructions) || paragraph_items * 2 > items.len() {
            return Some(TaskTypeV2::MatchingHeadings);
        }
    }
    let blanked = items
        .iter()
        .filter(|item| !blank_spans(&item.text).is_empty())
        .count();
    let bank_labels = bank.iter().map(|(label, _)| *label).collect::<Vec<_>>();
    let shared_bank = with_options <= 1 && has_own_options(&bank_labels);
    if shared_bank {
        // A trailing rule after each statement is an answer line, not a gap.
        let mid_gaps = inline_gaps > 0
            || items.iter().any(|item| {
                blank_spans(&item.text).first().is_some_and(|(_, end)| {
                    item.text[*end..].chars().any(char::is_alphanumeric)
                })
            });
        if mid_gaps {
            return Some(TaskTypeV2::SummaryCompletion);
        }
        if items.len() < 2 {
            return None;
        }
        if about_paragraphs(&instructions) {
            return Some(TaskTypeV2::MatchingInformation);
        }
        let endings = bank
            .iter()
            .filter(|(_, text)| text.starts_with(|ch: char| ch.is_lowercase()) && text.ends_with('.'))
            .count();
        let unfinished = items
            .iter()
            .filter(|item| !item.text.ends_with(['.', '?']))
            .count();
        return Some(if endings * 2 > bank.len() && unfinished * 2 > items.len() {
            TaskTypeV2::MatchingSentenceEndings
        } else {
            TaskTypeV2::MatchingFeatures
        });
    }
    if instruction_alphabet {
        return None;
    }
    let questions = items
        .iter()
        .filter(|item| {
            let lower = item.text.to_ascii_lowercase();
            item.text.contains('?')
                && ["what", "which", "who", "when", "where", "why", "how", "in "]
                    .iter()
                    .any(|word| lower.starts_with(word))
        })
        .count();
    if questions * 2 > items.len() {
        return Some(TaskTypeV2::ShortAnswer);
    }
    if blanked + inline_gaps == 0 || (blanked < 2 && inline_gaps < 2) {
        return None;
    }
    let words = instructions
        .split(|ch: char| !ch.is_ascii_alphabetic())
        .collect::<Vec<_>>();
    let says = |names: &[&str]| words.iter().any(|word| names.contains(word));
    Some(if says(&["table"]) {
        TaskTypeV2::TableCompletion
    } else if arrows || says(&["flow", "flowchart"]) {
        TaskTypeV2::FlowchartCompletion
    } else if says(&["diagram"]) {
        TaskTypeV2::DiagramLabelCompletion
    } else if says(&["map", "plan"]) {
        TaskTypeV2::PlanMapLabelCompletion
    } else if says(&["summary"]) || connected_gaps {
        TaskTypeV2::SummaryCompletion
    } else if says(&["note", "notes"]) {
        TaskTypeV2::NoteCompletion
    } else if says(&["form", "sheet", "booking", "registration", "application", "record", "card"]) {
        TaskTypeV2::FormCompletion
    } else if says(&["sentence", "sentences"])
        || items
            .iter()
            .filter(|item| item.text.split_whitespace().count() >= 5 && item.text.ends_with('.'))
            .count()
            * 2
            > items.len()
    {
        TaskTypeV2::SentenceCompletion
    } else {
        TaskTypeV2::NoteCompletion
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use TaskTypeV2::*;

    fn infer(lines: &[&str], numbers: std::ops::RangeInclusive<u32>) -> Option<TaskTypeV2> {
        infer_structured_task_type(lines, &numbers.collect::<Vec<_>>(), false)
    }

    #[test]
    fn layouts_decide_the_type_without_known_wording() {
        assert_eq!(
            infer(&["Ring one.", "8 Owls hunt", "(a) by day", "(b) at night", "(c) rarely",
                "9 They nest in", "a. barns b. caves c. reeds"], 8..=9),
            Some(SingleChoice)
        );
        assert_eq!(
            infer(&["Pick a title per paragraph.", "i Early days", "ii A setback", "iii Recovery",
                "1. Paragraph A", "2. Paragraph B"], 1..=2),
            Some(MatchingHeadings)
        );
        assert_eq!(
            infer(&["Who said it?", "A Ada", "B Ben", "C Cy", "5 costs are rising ______",
                "6 rain is falling ______"], 5..=6),
            Some(MatchingFeatures)
        );
        assert_eq!(
            infer(&["5 The storm", "6 The harvest", "A was lost to mould.", "B came early.",
                "C drove people inland."], 5..=6),
            Some(MatchingSentenceEndings)
        );
        assert_eq!(
            infer(&["Use the box.", "Kites need (3) …………… and a long (4) [    ] to fly.",
                "A wind B string C paper"], 3..=4),
            Some(SummaryCompletion)
        );
        assert_eq!(
            infer(&["(3) ………… are sown in (4) …………"], 3..=4),
            Some(SummaryCompletion)
        );
        assert_eq!(
            infer(&["Booking card", "1 Name: ______", "2 Day: ______"], 1..=2),
            Some(FormCompletion)
        );
        assert_eq!(
            infer(&["1 The bridge was opened by a [] in spring.", "2 Its cables are made of □ today."], 1..=2),
            Some(SentenceCompletion)
        );
        assert_eq!(
            infer(&["1 Who built it?", "Answer: ______", "2 When did it open?", "Answer: ______"], 1..=2),
            Some(ShortAnswer)
        );
        assert_eq!(infer(&["1 The sky is blue.", "2 Grass is red."], 1..=2), None);
    }
}
