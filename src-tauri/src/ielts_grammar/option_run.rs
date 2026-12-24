use serde_json::{json, Value};

use super::instruction_zone::{normalize_instruction_text, SemanticLine};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OptionItemCandidate {
    pub label: String,
    pub text: String,
    pub line_id: String,
    pub source_anchor: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OptionRun {
    pub options: Vec<OptionItemCandidate>,
    pub source_anchors: Vec<Value>,
    pub incomplete: bool,
}

pub(crate) fn detect_option_runs(lines: &[SemanticLine]) -> Vec<OptionRun> {
    let items = option_stream(lines);
    let mut runs = Vec::new();
    let mut block: Vec<ParsedOption> = Vec::new();
    let mut index = 0usize;
    while index < items.len() {
        match &items[index] {
            StreamItem::Label(parsed) => {
                let Some(mut parsed) = resolve_style(parsed, &block, &items[index + 1..]) else {
                    // An OCR look-alike without sequence evidence is prose.
                    flush_block(&mut block, &mut runs);
                    index += 1;
                    continue;
                };
                if label_is_wrapped_prose(&parsed, &block, &items[index + 1..]) {
                    append_continuation(&mut block, &parsed.raw, &parsed.option.source_anchor);
                    index += 1;
                    continue;
                }
                // PDF extractors often split "A" and "changing the bed linen" onto
                // separate lines. Absorb the next non-label prose line as option text
                // before deciding whether the run is incomplete.
                if parsed.option.text.is_empty() {
                    if let Some(StreamItem::Other(continuation)) = items.get(index + 1) {
                        if !looks_like_question_number_line(&continuation.text) {
                            let continuation_text = normalize_instruction_text(&continuation.text);
                            if !continuation_text.is_empty() {
                                parsed.option.text = continuation_text;
                                parsed.option.source_anchor = merge_source_anchors(
                                    &parsed.option.source_anchor,
                                    &continuation.source_anchor,
                                );
                                index += 1;
                            }
                        }
                    }
                }
                block.push(parsed);
            }
            StreamItem::Other(line) => {
                if is_option_continuation(line, &block, &items[index + 1..]) {
                    append_continuation(
                        &mut block,
                        &normalize_instruction_text(&line.text),
                        &line.source_anchor,
                    );
                } else {
                    flush_block(&mut block, &mut runs);
                }
            }
        }
        index += 1;
    }
    flush_block(&mut block, &mut runs);
    runs
}

/// The line on which the first real option list starts: a run that holds at
/// least two consecutive labels. A lone `A farmer ...` or `I ...` line is prose.
pub(crate) fn first_option_block_line_id(lines: &[SemanticLine]) -> Option<String> {
    // A lone label also opens the list when the stem before it is finished
    // (`...the approach?` / `A first option B second option`).
    let follows_finished_line = |line_id: &str| {
        lines
            .iter()
            .position(|line| line.id == line_id)
            .and_then(|index| index.checked_sub(1))
            .is_some_and(|index| lines[index].text.trim_end().ends_with(['.', '?', '!', ':']))
    };
    detect_option_runs(lines)
        .into_iter()
        .find(|run| {
            run.options.windows(2).any(|pair| {
                label_sequence_value(&pair[0].label)
                    .zip(label_sequence_value(&pair[1].label))
                    .is_some_and(|(previous, next)| next == previous + 1)
            }) || run
                .options
                .first()
                .is_some_and(|option| follows_finished_line(&option.line_id))
        })
        .and_then(|run| run.options.first().map(|option| option.line_id.clone()))
}

/// Options printed as a grid (`A  B` / `C  D`) can be extracted column by
/// column. Put a right-hand `B.` back next to the `A.` printed on the same
/// baseline, together with a stem tail split off the same way. Only that exact
/// shape moves, so two columns of prose are left alone.
pub(crate) fn restore_option_grid_rows(lines: &mut Vec<SemanticLine>) {
    let label = |line: &SemanticLine| {
        parse_option_segment(&line.text, line)
            .filter(|parsed| parsed.punct && parsed.style == LabelStyle::Letter)
            .map(|parsed| sequence_value(&parsed))
    };
    let same_row = |left: &SemanticLine, right: &SemanticLine| {
        matches!((left.bbox, right.bbox), (Some(a), Some(b))
            if left.page_index == right.page_index && (a[1] - b[1]).abs() < 2.0 && b[0] > a[0])
    };
    let mut index = 0;
    while index < lines.len() {
        if let Some(value) = label(&lines[index]) {
            let partner = (index + 2..lines.len()).find(|other| {
                label(&lines[*other]) == Some(value + 1) && same_row(&lines[index], &lines[*other])
            });
            if let Some(partner) = partner {
                let line = lines.remove(partner);
                lines.insert(index + 1, line);
            }
        } else if looks_like_numbered_stem(&lines[index].text)
            && !ends_sentence(&lines[index].text)
        {
            let tail = (index + 2..lines.len()).find(|other| {
                label(&lines[*other]).is_none()
                    && !looks_like_numbered_stem(&lines[*other].text)
                    && lines[*other].text.trim_end().ends_with(['?', '？'])
                    && same_row(&lines[index], &lines[*other])
            });
            if let Some(tail) = tail {
                let line = lines.remove(tail);
                lines.insert(index + 1, line);
            }
        }
        index += 1;
    }
}

fn looks_like_numbered_stem(text: &str) -> bool {
    let text = super::structure::strip_leading_answer_box(text);
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && digits <= 3 && text[digits..].chars().count() > 1
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum LabelStyle {
    Letter,
    LowerLetter,
    Roman,
}

#[derive(Debug, Clone)]
struct ParsedOption {
    option: OptionItemCandidate,
    style: LabelStyle,
    /// The label is delimited (`A.`, `B)`, `(C)`), not only followed by a space.
    punct: bool,
    /// The whole normalized segment, used when it turns out to be wrapped prose.
    raw: String,
}

enum StreamItem<'a> {
    Label(ParsedOption),
    Other(&'a SemanticLine),
}

fn option_stream(lines: &[SemanticLine]) -> Vec<StreamItem<'_>> {
    let mut items = Vec::new();
    for line in lines {
        let parsed = split_inline_segments(&line.text)
            .iter()
            .map(|segment| parse_option_segment(segment, line))
            .collect::<Option<Vec<_>>>();
        match parsed {
            Some(options) if !options.is_empty() => {
                items.extend(options.into_iter().map(StreamItem::Label))
            }
            _ => items.push(StreamItem::Other(line)),
        }
    }
    items
}

/// Split `A red  B blue  C green` into one segment per option. A later label is
/// only trusted when the source separates it visibly (two or more spaces) or
/// when both it and the previous label are delimited (`A) red B. blue`), so
/// prose such as `A study compared B with C` is never cut apart.
fn split_inline_segments(text: &str) -> Vec<&str> {
    let trimmed = text.trim();
    let Some((mut previous, mut previous_bracketed)) = inline_label_at(trimmed) else {
        return vec![trimmed];
    };
    let mut cuts = vec![0usize];
    let mut whitespace = 0usize;
    for (offset, ch) in trimmed.char_indices() {
        if ch.is_whitespace() {
            whitespace += if ch == '\t' { 2 } else { 1 };
            continue;
        }
        if whitespace > 0 {
            if let Some((label, bracketed)) = inline_label_at(&trimmed[offset..]) {
                let same_case = label.is_ascii_uppercase() == previous.is_ascii_uppercase();
                let spaced = whitespace >= 2 && label > previous;
                let listed = bracketed && previous_bracketed && label as u32 == previous as u32 + 1;
                if same_case && (spaced || listed) {
                    cuts.push(offset);
                    previous = label;
                    previous_bracketed = bracketed;
                }
            }
        }
        whitespace = 0;
    }
    cuts.iter()
        .enumerate()
        .map(|(position, start)| {
            let end = cuts.get(position + 1).copied().unwrap_or(trimmed.len());
            trimmed[*start..end].trim()
        })
        .collect()
}

/// A single-letter label followed by some text, and whether it is delimited
/// (`A)`, `A.`).
fn inline_label_at(text: &str) -> Option<(char, bool)> {
    let (opened, body) = match text.strip_prefix('(') {
        Some(body) => (true, body),
        None => (false, text),
    };
    let mut chars = body.chars();
    let label = chars.next().filter(char::is_ascii_alphabetic)?;
    let rest = chars.as_str();
    let bracketed = rest.starts_with(')');
    if opened && !bracketed {
        return None;
    }
    if label.is_ascii_lowercase() && !bracketed {
        return None;
    }
    let stop = rest
        .chars()
        .next()
        .filter(|ch| bracketed || matches!(ch, '.' | ':' | '．'));
    let after = &rest[stop.map_or(0, char::len_utf8)..];
    (after.starts_with(char::is_whitespace) && !after.trim().is_empty())
        .then_some((label, bracketed || matches!(stop, Some('.' | '．'))))
}

fn parse_option_segment(segment: &str, line: &SemanticLine) -> Option<ParsedOption> {
    let text = normalize_instruction_text(segment);
    let (opened, body) = match text.strip_prefix('(') {
        Some(body) => (true, body),
        None => (false, text.as_str()),
    };
    let token_end = body
        .char_indices()
        .find(|(_, ch)| !(ch.is_ascii_alphabetic() || *ch == '1'))
        .map(|(index, _)| index)
        .unwrap_or(body.len());
    let token = body.get(..token_end)?;
    let after = &body[token_end..];
    if token.is_empty() || (opened && !after.starts_with(')')) {
        return None;
    }
    let rest = after.trim_start();
    let stripped = rest
        .strip_prefix('.')
        .or_else(|| rest.strip_prefix('．'))
        .or_else(|| rest.strip_prefix(')'))
        .or_else(|| rest.strip_prefix(':'));
    let punct = stripped.is_some();
    let is_upper_letter = token.len() == 1 && token.chars().all(|ch| ch.is_ascii_uppercase());
    let is_lower_letter = token.len() == 1
        && token
            .chars()
            .all(|ch| ch.is_ascii_lowercase() && !matches!(ch, 'i' | 'v' | 'x'));
    let is_roman = token.len() <= 5
        && roman_value(&token.to_ascii_lowercase()).is_some()
        && (token.chars().all(|ch| ch.is_ascii_lowercase())
            || token.chars().all(|ch| ch.is_ascii_uppercase()));
    let is_ocr_roman = token.len() <= 5
        && token.chars().any(|ch| matches!(ch, 'l' | '1'))
        && roman_value(&token.replace(['l', '1'], "i")).is_some();
    let style = if is_upper_letter {
        LabelStyle::Letter
    } else if is_roman {
        LabelStyle::Roman
    } else if is_lower_letter && punct {
        LabelStyle::LowerLetter
    } else if is_ocr_roman {
        LabelStyle::Roman
    } else {
        return None;
    };
    Some(ParsedOption {
        option: OptionItemCandidate {
            label: token.to_string(),
            text: stripped.unwrap_or(rest).trim_start().to_string(),
            line_id: line.id.clone(),
            source_anchor: line.source_anchor.clone(),
        },
        style,
        punct,
        raw: text.clone(),
    })
}

fn sequence_value(parsed: &ParsedOption) -> u32 {
    match parsed.style {
        LabelStyle::Roman => {
            100 + roman_value(&parsed.option.label.to_ascii_lowercase()).unwrap_or(0)
        }
        _ => parsed
            .option
            .label
            .chars()
            .next()
            .map(|ch| ch.to_ascii_uppercase() as u32 - 'A' as u32 + 1)
            .unwrap_or(0),
    }
}

/// Settle the ambiguous labels (`I`, `v`, OCR `l`) from their neighbours.
/// `None` means the line is not an option after all.
fn resolve_style(
    parsed: &ParsedOption,
    block: &[ParsedOption],
    following: &[StreamItem<'_>],
) -> Option<ParsedOption> {
    let mut resolved = parsed.clone();
    let previous = block.last();
    let label = parsed.option.label.as_str();
    let next_label = following.iter().find_map(|item| match item {
        StreamItem::Label(next) => Some(next.option.label.as_str()),
        StreamItem::Other(_) => None,
    });
    let follows_roman = |value: u32| {
        previous.is_some_and(|previous| {
            previous.style == LabelStyle::Roman && sequence_value(previous) + 1 == 100 + value
        })
    };
    if label.chars().any(|ch| matches!(ch, 'l' | '1')) && parsed.style != LabelStyle::LowerLetter {
        // OCR reads `i` as `l` or `1`; trust it only inside a roman sequence.
        let repaired = label.replace(['l', '1'], "i");
        let value = roman_value(&repaired)?;
        let opens_sequence = value == 1 && next_label.is_some_and(|next| next == "ii");
        if !follows_roman(value) && !opens_sequence {
            return None;
        }
        resolved.option.label = repaired;
    } else if label.len() == 1 && matches!(label, "i" | "v" | "x") {
        let continues_letters = previous.is_some_and(|previous| {
            previous.style == LabelStyle::LowerLetter
                && previous.option.label.chars().next().map(|ch| ch as u32 + 1)
                    == label.chars().next().map(|ch| ch as u32)
        });
        if continues_letters && parsed.punct {
            resolved.style = LabelStyle::LowerLetter;
        }
    } else if matches!(label, "I" | "V" | "X") {
        let value = roman_value(&label.to_ascii_lowercase())?;
        let opens_sequence = label == "I" && parsed.punct && next_label == Some("II");
        if follows_roman(value) || opens_sequence {
            resolved.style = LabelStyle::Roman;
        }
    }
    Some(resolved)
}

/// A wrapped line that happens to start like a label (`I think ...`).
fn label_is_wrapped_prose(
    parsed: &ParsedOption,
    block: &[ParsedOption],
    following: &[StreamItem<'_>],
) -> bool {
    let Some(previous) = block.last() else {
        return false;
    };
    if parsed.punct || previous.style != LabelStyle::Letter || parsed.style != LabelStyle::Letter {
        return false;
    }
    let expected = sequence_value(previous) + 1;
    // Only `A` and `I` are also words; a repeated label restarts a list.
    if !matches!(parsed.option.label.as_str(), "A" | "I")
        || sequence_value(parsed) == expected
        || parsed.option.label == previous.option.label
    {
        return false;
    }
    let next_is_expected = following.iter().take(2).any(|item| {
        matches!(item, StreamItem::Label(next)
            if next.style == LabelStyle::Letter && sequence_value(next) == expected)
    });
    let pronoun = parsed.option.label == "I"
        && parsed.option.text.starts_with(|ch: char| ch.is_lowercase())
        && !ends_sentence(&previous.option.text);
    next_is_expected || pronoun
}

/// Whether a non-label line is the wrapped tail of the previous option.
fn is_option_continuation(
    line: &SemanticLine,
    block: &[ParsedOption],
    following: &[StreamItem<'_>],
) -> bool {
    let Some(previous) = block.last() else {
        return false;
    };
    if previous.option.text.is_empty() || !could_be_wrapped_text(&line.text) {
        return false;
    }
    // Sandwiched: the list visibly resumes right after this line.
    for item in following.iter().take(2) {
        match item {
            StreamItem::Label(next) => {
                let value = sequence_value(next);
                let resumes = value == sequence_value(previous) + 1;
                // Column-major lists resume with an unused, later letter.
                let resumes_column = next.style == LabelStyle::Letter
                    && previous.style == LabelStyle::Letter
                    && value > sequence_value(&block[0])
                    && block.iter().all(|item| sequence_value(item) != value);
                return resumes || resumes_column;
            }
            StreamItem::Other(other) if could_be_wrapped_text(&other.text) => {}
            StreamItem::Other(_) => break,
        }
    }
    // Tail of the last option: only an unfinished sentence that carries on in
    // lower case, under an already established list.
    let established = block
        .windows(2)
        .any(|pair| sequence_value(&pair[1]) == sequence_value(&pair[0]) + 1);
    established
        && !ends_sentence(&previous.option.text)
        && line.text.trim_start().starts_with(|ch: char| ch.is_lowercase())
}

fn could_be_wrapped_text(text: &str) -> bool {
    let text = normalize_instruction_text(text);
    let lower = text.to_ascii_lowercase();
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    let numbered = digits > 0
        && text[digits..]
            .chars()
            .next()
            .is_none_or(|ch| ch.is_whitespace() || matches!(ch, '.' | ')'));
    !text.is_empty()
        && !numbered
        && !super::question_number::starts_with_question_heading(&lower)
        && ![
            "choose ",
            "complete ",
            "write ",
            "list of ",
            "in boxes ",
            "look at ",
            "match ",
            "nb ",
            "which ",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end().ends_with(['.', '?', '!'])
}

fn append_continuation(block: &mut [ParsedOption], text: &str, source_anchor: &Value) {
    if let Some(last) = block.last_mut() {
        last.option.text = format!("{} {text}", last.option.text);
        last.option.source_anchor =
            merge_source_anchors(&last.option.source_anchor, source_anchor);
    }
}

fn flush_block(block: &mut Vec<ParsedOption>, runs: &mut Vec<OptionRun>) {
    let mut options = std::mem::take(block);
    if options.is_empty() {
        return;
    }
    // A two-column list is read A, E, B, F ... Sort it only when the labels
    // close the alphabet from A with no repeat and no gap.
    let mut values = options.iter().map(sequence_value).collect::<Vec<_>>();
    values.sort_unstable();
    let closes_alphabet = options.len() >= 4
        && options.iter().all(|item| item.style == options[0].style)
        && options[0].style != LabelStyle::Roman
        && sequence_value(&options[0]) == 1
        && values.iter().copied().eq(1..=options.len() as u32);
    if closes_alphabet {
        options.sort_by_key(sequence_value);
    }
    let mut current: Vec<ParsedOption> = Vec::new();
    for option in options {
        let advances = current.last().is_none_or(|previous| {
            (previous.style == LabelStyle::Roman) == (option.style == LabelStyle::Roman)
                && sequence_value(&option) > sequence_value(previous)
        });
        if !advances {
            push_run(std::mem::take(&mut current), runs);
        }
        current.push(option);
    }
    push_run(current, runs);
}

fn push_run(parsed: Vec<ParsedOption>, runs: &mut Vec<OptionRun>) {
    let lowercase = parsed
        .first()
        .is_some_and(|item| item.style == LabelStyle::LowerLetter);
    // `a) ...` is only an option list with sequence evidence.
    if parsed.is_empty() || (lowercase && parsed.len() < 2) {
        return;
    }
    let options = parsed
        .into_iter()
        .map(|item| {
            let mut option = item.option;
            if item.style == LabelStyle::LowerLetter {
                option.label = option.label.to_ascii_uppercase();
            }
            option
        })
        .collect();
    runs.push(materialize_run(options));
}

fn looks_like_question_number_line(text: &str) -> bool {
    let trimmed = normalize_instruction_text(text);
    let mut end = 0usize;
    for (index, ch) in trimmed.char_indices() {
        if ch.is_ascii_digit() {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    end > 0 && end <= 3 && trimmed[end..].trim().is_empty()
}

fn merge_source_anchors(primary: &Value, secondary: &Value) -> Value {
    let mut merged = primary.clone();
    let mut node_ids = primary
        .get("nodeIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .cloned()
        .collect::<Vec<_>>();
    if let Some(extra) = secondary.get("nodeIds").and_then(Value::as_array) {
        for node_id in extra {
            if !node_ids.iter().any(|existing| existing == node_id) {
                node_ids.push(node_id.clone());
            }
        }
    }
    if !node_ids.is_empty() {
        merged["nodeIds"] = Value::Array(node_ids);
    }
    merged
}

pub(crate) fn expected_option_labels(option_alphabet: Option<&str>) -> Option<Vec<String>> {
    let alphabet = option_alphabet?.trim().to_ascii_uppercase();
    let (start, end) = alphabet.split_once('-')?;
    let start = start.trim().chars().next()?;
    let end = end.trim().chars().next()?;
    if !start.is_ascii_uppercase() || !end.is_ascii_uppercase() || start > end {
        return None;
    }
    Some(
        (start as u8..=end as u8)
            .map(|value| (value as char).to_string())
            .collect(),
    )
}

pub(crate) fn run_matches_alphabet(run: &OptionRun, option_alphabet: Option<&str>) -> bool {
    if run.incomplete {
        return false;
    }
    let Some(expected) = expected_option_labels(option_alphabet) else {
        return true;
    };
    run.options
        .iter()
        .map(|option| option.label.to_ascii_uppercase())
        .eq(expected)
}

pub(crate) fn option_run_value(run: &OptionRun, option_id_prefix: &str) -> Vec<Value> {
    run.options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            json!({
                "optionId": format!("{option_id_prefix}-{}", index + 1),
                "label": option.label,
                "content": [text_node(
                    &format!("{option_id_prefix}-text-{}", index + 1),
                    &option.text,
                    option.source_anchor.clone(),
                )],
                "sourceAnchors": [option.source_anchor]
            })
        })
        .collect()
}

fn materialize_run(options: Vec<OptionItemCandidate>) -> OptionRun {
    let roman = options.iter().any(|option| {
        option.label.len() > 1 || matches!(option.label.as_str(), "i" | "v" | "x")
    });
    let value = |label: &str| {
        if roman {
            roman_value(&label.to_ascii_lowercase()).map(|value| 100 + value)
        } else {
            label_sequence_value(label)
        }
    };
    let labels_are_contiguous = options.windows(2).all(|pair| {
        value(&pair[0].label)
            .zip(value(&pair[1].label))
            .is_some_and(|(previous, next)| next == previous + 1)
    });
    let incomplete = options.len() < 2
        || !labels_are_contiguous
        || options.iter().any(|option| option.text.is_empty());
    let source_anchors = options
        .iter()
        .map(|option| option.source_anchor.clone())
        .collect();
    OptionRun {
        options,
        source_anchors,
        incomplete,
    }
}

fn label_sequence_value(label: &str) -> Option<u32> {
    if label.len() == 1 {
        let ch = label.chars().next()?;
        if ch.is_ascii_uppercase() {
            return Some(ch as u32 - 'A' as u32 + 1);
        }
    }
    roman_value(&label.to_ascii_lowercase()).map(|value| 100 + value)
}

fn roman_value(label: &str) -> Option<u32> {
    let mut total = 0;
    let mut previous = 0;
    for ch in label.chars().rev() {
        let value = match ch {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            _ => return None,
        };
        if value < previous {
            total -= value;
        } else {
            total += value;
            previous = value;
        }
    }
    (total > 0).then_some(total)
}

fn text_node(id: &str, text: &str, source_anchor: Value) -> Value {
    json!({
        "type": "text",
        "id": id,
        "sourceAnchors": [source_anchor],
        "provenanceStatus": "source",
        "text": if text.is_empty() { "[missing option text]" } else { text }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(id: &str, text: &str) -> SemanticLine {
        SemanticLine {
            id: id.to_string(),
            text: text.to_string(),
            source_anchor: json!({"nodeIds":[id]}),
            page_index: 0,
            order: 0,
            role: String::new(),
            bbox: None,
        }
    }

    #[test]
    fn detects_monotonic_option_runs_and_marks_empty_labels_incomplete() {
        let runs = detect_option_runs(&[
            line("a", "A First option"),
            line("b", "B Second option"),
            line("c", "C"),
            line("d", "D Fourth option"),
        ]);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].options.len(), 4);
        // Bare "C" absorbs the next prose line "D Fourth option" only when that
        // line is not itself an option label. Here D is a label, so C stays empty
        // and the run remains incomplete.
        assert!(runs[0].incomplete);
    }

    #[test]
    fn split_label_and_text_lines_form_complete_option_run() {
        let runs = detect_option_runs(&[
            line("a", "A"),
            line("a-text", "changing the bed linen"),
            line("b", "B"),
            line("b-text", "washing the windows"),
            line("c", "C"),
            line("c-text", "cleaning the fridge"),
        ]);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].options.len(), 3);
        assert!(!runs[0].incomplete);
        assert_eq!(runs[0].options[0].text, "changing the bed linen");
        assert_eq!(runs[0].options[2].label, "C");
    }

    #[test]
    fn ordinary_paragraph_a_is_not_an_option_without_sequence_evidence() {
        let runs = detect_option_runs(&[line("a", "A study of western celebrity")]);
        assert_eq!(runs.len(), 1);
        assert!(runs[0].incomplete);
    }

    #[test]
    fn missing_middle_label_keeps_the_whole_run_incomplete() {
        let runs = detect_option_runs(&[
            line("a", "A First option"),
            line("b", "B Second option"),
            line("d", "D Fourth option"),
        ]);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].options.len(), 3);
        assert!(runs[0].incomplete);
        assert!(!run_matches_alphabet(&runs[0], Some("A-D")));
    }

    #[test]
    fn detects_lowercase_roman_heading_bank_without_promoting_words() {
        let runs = detect_option_runs(&[
            line("title", "Questions about celebrity"),
            line("i", "i First heading"),
            line("ii", "ii Second heading"),
            line("iii", "iii Third heading"),
            line("iv", "iv Fourth heading"),
        ]);
        assert_eq!(runs.len(), 1);
        assert_eq!(
            runs[0]
                .options
                .iter()
                .map(|option| option.label.as_str())
                .collect::<Vec<_>>(),
            vec!["i", "ii", "iii", "iv"]
        );
        assert!(!runs[0].incomplete);
    }

    fn run_of(texts: &[&str]) -> Vec<OptionRun> {
        let lines = texts
            .iter()
            .enumerate()
            .map(|(index, text)| line(&format!("l{index}"), text))
            .collect::<Vec<_>>();
        detect_option_runs(&lines)
    }

    fn pairs(run: &OptionRun) -> Vec<(&str, &str)> {
        run.options
            .iter()
            .map(|option| (option.label.as_str(), option.text.as_str()))
            .collect()
    }

    fn assert_complete(texts: &[&str], expected: &[(&str, &str)]) {
        let runs = run_of(texts);
        assert_eq!(runs.len(), 1, "{texts:?} -> {runs:?}");
        assert!(!runs[0].incomplete, "{texts:?} -> {runs:?}");
        assert_eq!(pairs(&runs[0]), expected, "{texts:?}");
    }

    #[test]
    fn wrapped_option_lines_do_not_end_the_run() {
        assert_complete(
            &["A the first idea", "B an idea which was", "later rejected", "C the third", "D the fourth"],
            &[("A", "the first idea"), ("B", "an idea which was later rejected"), ("C", "the third"), ("D", "the fourth")],
        );
        assert_complete(
            &["A one", "B a visit to", "Europe", "C three", "D a long option that", "carries on"],
            &[("A", "one"), ("B", "a visit to Europe"), ("C", "three"), ("D", "a long option that carries on")],
        );
        assert_complete(
            &["A one", "B the things that", "I never expected", "C three"],
            &[("A", "one"), ("B", "the things that I never expected"), ("C", "three")],
        );
        assert_complete(
            &["i The rise of the", "modern city", "ii A new approach", "iii Looking ahead"],
            &[("i", "The rise of the modern city"), ("ii", "A new approach"), ("iii", "Looking ahead")],
        );
    }

    #[test]
    fn prose_and_question_lines_after_a_list_are_not_absorbed() {
        let runs = run_of(&["A one", "B two", "7 What does the writer say?"]);
        assert_eq!(pairs(&runs[0]), vec![("A", "one"), ("B", "two")]);
        let runs = run_of(&["A one.", "B two.", "the passage goes on"]);
        assert_eq!(pairs(&runs[0]), vec![("A", "one."), ("B", "two.")]);
    }

    #[test]
    fn bracketed_and_lowercase_labels_are_options() {
        assert_complete(&["(A) red", "(B) blue"], &[("A", "red"), ("B", "blue")]);
        assert_complete(&["A) red", "B) blue"], &[("A", "red"), ("B", "blue")]);
        assert_complete(&["a) red", "b) blue", "c) green"], &[("A", "red"), ("B", "blue"), ("C", "green")]);
        assert_complete(&["(i) first", "(ii) second"], &[("i", "first"), ("ii", "second")]);
        assert_complete(
            &["I. first", "II. second", "III. third", "IV. fourth", "V. fifth"],
            &[("I", "first"), ("II", "second"), ("III", "third"), ("IV", "fourth"), ("V", "fifth")],
        );
        assert!(run_of(&["a farmer sells wheat", "a) lonely"]).is_empty());
    }

    #[test]
    fn several_options_on_one_line_are_split_only_with_visible_separation() {
        let expected: &[(&str, &str)] = &[("A", "red"), ("B", "blue"), ("C", "green")];
        assert_complete(&["A red  B blue  C green"], expected);
        assert_complete(&["A) red B) blue C) green"], expected);
        let runs = run_of(&["A study compared B with C"]);
        assert_eq!(pairs(&runs[0]), vec![("A", "study compared B with C")]);
        let runs = run_of(&["A farmer in the region"]);
        assert_eq!(runs[0].options.len(), 1);
    }

    #[test]
    fn two_column_reading_order_is_sorted_when_the_alphabet_closes() {
        let expected: &[(&str, &str)] =
            &[("A", "a1"), ("B", "b1"), ("C", "c1"), ("D", "d1")];
        assert_complete(&["A a1", "C c1", "B b1", "D d1"], expected);
        assert_complete(&["A a1    C c1", "B b1    D d1"], expected);
        assert!(run_of(&["A a1", "E e1", "B b1", "F f1"]).iter().all(|run| run.options.len() < 4));
    }

    #[test]
    fn ocr_roman_labels_need_sequence_evidence() {
        assert_complete(
            &["l First", "ii Second", "iii Third"],
            &[("i", "First"), ("ii", "Second"), ("iii", "Third")],
        );
        assert_complete(
            &["i First", "il Second", "1ii Third"],
            &[("i", "First"), ("ii", "Second"), ("iii", "Third")],
        );
        assert!(run_of(&["1 What is the answer?", "2 And this?"]).is_empty());
    }

    #[test]
    fn an_option_grid_read_column_by_column_is_restored_row_by_row() {
        let at = |id: &str, text: &str, x: f64, y: f64| {
            let mut line = line(id, text);
            line.bbox = Some([x, y, 50.0, 8.0]);
            line
        };
        let mut lines = vec![
            at("s", "4. Which tool was", 50.0, 700.0),
            at("a", "A. a saw", 70.0, 680.0),
            at("c", "C. a drill", 70.0, 660.0),
            at("tail", "used first?", 240.0, 700.0),
            at("b", "B. a file", 300.0, 680.0),
            at("d", "D. a clamp", 300.0, 660.0),
        ];
        restore_option_grid_rows(&mut lines);
        let ids = lines.iter().map(|line| line.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, vec!["s", "tail", "a", "b", "c", "d"]);
        assert!(!detect_option_runs(&lines)[0].incomplete);
    }

    #[test]
    fn full_width_and_dotted_labels_split_and_count_as_delimited() {
        assert_eq!(
            split_inline_segments("A. red B． blue C. green"),
            ["A. red", "B． blue", "C. green"]
        );
        assert_eq!(
            split_inline_segments("A study compared B with C."),
            ["A study compared B with C."]
        );
    }
}
