use crate::schema::ielts_authoring_v2::{QuestionNumberExpressionV2, QuestionNumberValueV2};

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ParsedQuestionExpression {
    pub expression: QuestionNumberExpressionV2,
    pub numbers: Vec<u32>,
    pub raw: String,
    pub normalized: String,
}

#[derive(Debug, Clone, PartialEq)]
enum ExpressionItem {
    Number(u32),
    Range(u32, u32),
}

/// Full-width ASCII and ideographic space folded to their half-width forms.
/// Always one char to one char, so byte offsets can be mapped by char count.
pub(crate) fn fold_width(ch: char) -> char {
    match ch {
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
        '\u{3000}' => ' ',
        _ => ch,
    }
}

const HEADING_WRAPPERS: [char; 6] = ['#', '(', '[', '【', '*', ' '];

/// Match a question keyword starting at `start` of an ASCII-lowercased string.
/// Returns (end, is_plural). Tolerates glyph-split words (`q uestions`) and the
/// Chinese forms `问题 1-5`, `题目 1-5`, `第1-5题`.
fn question_word_at(lower: &str, start: usize) -> Option<(usize, bool)> {
    let rest = &lower[start..];
    let digit_follows = |from: usize| {
        lower[from..]
            .trim_start_matches(|ch: char| ch.is_whitespace() || matches!(ch, ':' | '(' | '[' | '#'))
            .starts_with(|ch: char| ch.is_ascii_digit())
    };
    for word in ["问题", "题目"] {
        if rest.starts_with(word) {
            let end = start + word.len();
            return digit_follows(end).then_some((end, true));
        }
    }
    if rest.starts_with('第') {
        let end = start + '第'.len_utf8();
        let closes = lower[end..].chars().take(16).any(|ch| ch == '题');
        return (closes && digit_follows(end)).then_some((end, true));
    }
    if !rest.starts_with('q')
        || lower[..start]
            .chars()
            .last()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    let mut end = start + 1;
    for expected in "uestion".chars() {
        if lower[end..].starts_with(' ') {
            end += 1;
        }
        if !lower[end..].starts_with(expected) {
            return None;
        }
        end += 1;
    }
    let plural = lower[end..].starts_with('s');
    if plural {
        end += 1;
    }
    // `questions1-10` is a real PDF text-layer output.  A digit immediately
    // after the keyword is therefore valid; letters and `_` still mean this is
    // part of another word.
    let after_ok = !lower[end..]
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_');
    after_ok.then_some((end, plural))
}

/// Strip a leading `SECTION 1` / `PART 2 -` / `READING PASSAGE 1` label.
fn strip_part_label(lower: &str) -> Option<&str> {
    let rest = ["reading passage", "section", "part"]
        .iter()
        .find_map(|label| lower.strip_prefix(label))?
        .trim_start();
    let rest = rest.strip_prefix(|ch: char| ch.is_ascii_digit())?;
    Some(rest.trim_start_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, ':' | '.' | '-' | '|' | '(' | ',')
    }))
}

/// Whether a line opens with a `Question(s) <n>` heading. Accepts the compact
/// `Questions1-4` form that PDFs without space glyphs produce, but never a
/// longer word such as `Questionnaire`.
pub(crate) fn starts_with_question_heading(text: &str) -> bool {
    let lower = normalize_question_text(text).to_ascii_lowercase();
    if is_labelled_range_in_brackets(&lower)
        || is_chinese_label_before_range(&lower)
        || is_labelled_chinese_range(&lower)
    {
        return true;
    }
    let mut lower = lower.trim_start_matches(HEADING_WRAPPERS);
    let mut labelled = false;
    if let Some(rest) = strip_part_label(lower) {
        lower = rest;
        labelled = true;
    }
    let Some((end, _)) = question_word_at(lower, 0) else {
        return false;
    };
    let rest = &lower[end..];
    let numbered = rest
        .trim_start_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, ':' | '#' | '(' | '[' | '.' | '-')
        })
        .starts_with(|ch: char| ch.is_ascii_digit());
    if labelled || !lower.starts_with('q') {
        return numbered;
    }
    match rest.chars().next() {
        Some(ch) if ch.is_whitespace() || ch.is_ascii_digit() => true,
        Some(':' | '#' | '(' | '[' | '.' | '-') => numbered,
        _ => false,
    }
}

/// `题型一：人名配对（Questions 1-4）`: a short non-English label followed by
/// the range in brackets (width already folded).
fn is_labelled_range_in_brackets(lower: &str) -> bool {
    let line = lower.trim_end();
    let Some(open) = line.rfind("(question") else {
        return false;
    };
    let label = &line[..open];
    line.ends_with(')')
        && label.chars().count() <= 30
        && label.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch))
        && !label.contains(['。', '?'])
        && line[open..].chars().any(|ch| ch.is_ascii_digit())
}

/// `Task 2 句子填空 (第5-8题)`: a short label around a `第a-b题` range.
fn is_labelled_chinese_range(lower: &str) -> bool {
    let line = lower.trim();
    if line.chars().count() > 40 || line.contains(['。', '?']) {
        return false;
    }
    let Some(position) = line.find('第') else {
        return false;
    };
    let after = &line[position + '第'.len_utf8()..];
    let range = after
        .trim_start()
        .trim_start_matches(|ch: char| ch.is_ascii_digit() || matches!(ch, '-' | ' '));
    after.trim_start().starts_with(|ch: char| ch.is_ascii_digit())
        && after[..after.len() - range.len()].contains('-')
        && range.starts_with('题')
}

/// `三、句子填空 Questions 10-13`: a short Chinese task label, then nothing but
/// the question range.
fn is_chinese_label_before_range(lower: &str) -> bool {
    let line = lower.trim_end();
    let Some(position) = line.rfind("question") else {
        return false;
    };
    let label = &line[..position];
    let tail = line[position + "question".len()..]
        .trim_start_matches('s')
        .trim();
    label.chars().count() <= 20
        && !label.contains(['。', '?'])
        && ["题", "填空", "匹配", "配对", "判断", "选择"]
            .iter()
            .any(|word| label.contains(word))
        && tail.starts_with(|ch: char| ch.is_ascii_digit())
        && tail
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, ' ' | '-' | ',' | '&' | '.'))
}

/// The question numbers of the first `Questions ...` expression anywhere in the
/// text, reduced to the contiguous run that starts it (`27-30 and 36-40` gives
/// 27-30). No prose-context filtering: callers decide what counts as a heading.
pub(crate) fn leading_question_range(text: &str) -> Option<(u32, u32)> {
    let normalized = normalize_question_text(text);
    let (_, word_end) = find_question_word(&normalized)?;
    let (items, _) = parse_expression_items(&normalized[word_end..])?;
    let numbers = expand_items(&items)?;
    let mut end = *numbers.first()?;
    for number in numbers.iter().skip(1) {
        if *number != end + 1 {
            break;
        }
        end = *number;
    }
    Some((numbers[0], end))
}

/// Known IELTS instruction phrases, in canonical lowercase spacing.
fn instruction_cue_lexicon() -> &'static [String] {
    static LEXICON: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LEXICON.get_or_init(|| {
        let counts = ["one", "two", "three", "four", "five", "six"];
        let mut phrases = Vec::new();
        for count in counts {
            phrases.push(format!("no more than {count} words"));
            phrases.push(format!("no more than {count} word"));
            phrases.push(format!("choose {count} correct answers"));
            phrases.push(format!("choose {count} correct letters"));
            phrases.push(format!("choose {count} answers"));
            phrases.push(format!("choose {count} letters"));
        }
        phrases.push("true false not given".to_string());
        phrases.push("yes no not given".to_string());
        for container in [
            "form",
            "notes",
            "table",
            "summary",
            "sentences",
            "flow-chart",
            "diagram",
            "map",
            "plan",
        ] {
            phrases.push(format!("complete the {container} below"));
            phrases.push(format!("complete the {container}"));
        }
        for phrase in [
            "one word only",
            "choose the correct letter",
            "choose the correct answer",
            "write the correct letter",
            "and/or a number",
        ] {
            phrases.push(phrase.to_string());
        }
        let key = |phrase: &String| phrase.chars().filter(|ch| !ch.is_whitespace()).count();
        phrases.sort_by(|left, right| key(right).cmp(&key(left)));
        phrases
    })
}

/// Match `phrase` at `start` ignoring whitespace in the text (so both
/// `completetheformbelow` and `an d/o r a num ber` match). A `/` in the phrase
/// optionally matches one of `/ | i l 1` (`ANDIORANUMBER` is a real text-layer
/// rendering of `AND/OR A NUMBER`). Returns the end index on a match.
fn match_spacing_insensitive(text: &[char], start: usize, phrase: &str) -> Option<usize> {
    let mut index = start;
    let mut first = true;
    for expected in phrase.chars().filter(|ch| !ch.is_whitespace()) {
        if !first {
            while text.get(index).is_some_and(|ch| ch.is_whitespace()) {
                index += 1;
            }
        }
        first = false;
        if expected == '/' {
            if text
                .get(index)
                .is_some_and(|ch| matches!(ch, '/' | '|' | 'i' | 'l' | '1'))
            {
                index += 1;
            }
            continue;
        }
        if text.get(index) != Some(&expected) {
            return None;
        }
        index += 1;
    }
    Some(index)
}

/// Derived grammar view of instruction text for cue matching: ASCII-lowercased,
/// with known instruction phrases re-spaced to their canonical form when the
/// source lost (or split) the word spaces. Text whose phrases are already
/// canonically spaced is returned unchanged apart from case. The source text
/// and its evidence are never rewritten; only cue matching reads this view.
pub(crate) fn instruction_cue_text(text: &str) -> String {
    let folded = text.chars().map(fold_width).collect::<String>();
    let lower = super::instruction_zone::normalize_instruction_text(&folded).to_ascii_lowercase();
    let chars = lower.chars().collect::<Vec<_>>();
    let lexicon = instruction_cue_lexicon();
    let mut output = String::with_capacity(lower.len() + 16);
    let mut index = 0;
    while index < chars.len() {
        let replacement = lexicon.iter().find_map(|phrase| {
            let end = match_spacing_insensitive(&chars, index, phrase)?;
            let raw = chars[index..end].iter().collect::<String>();
            (raw != *phrase).then_some((phrase, end))
        });
        match replacement {
            Some((phrase, end)) => {
                if output
                    .chars()
                    .last()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric())
                {
                    output.push(' ');
                }
                output.push_str(phrase);
                if chars.get(end).is_some_and(|ch| ch.is_ascii_alphanumeric()) {
                    output.push(' ');
                }
                index = end;
            }
            None => {
                output.push(chars[index]);
                index += 1;
            }
        }
    }
    output
}

pub(crate) fn parse_question_expression(text: &str) -> Option<QuestionNumberExpressionV2> {
    parse_question_expression_detailed(text).map(|result| result.expression)
}

pub(crate) fn parse_question_expression_detailed(text: &str) -> Option<ParsedQuestionExpression> {
    let normalized = normalize_question_text(text);
    let (word_start, word_end) = find_question_word(&normalized)?;
    let prefix = normalized[..word_start].to_ascii_lowercase();
    let prefix = prefix.trim_start_matches(HEADING_WRAPPERS);
    let part_label_only = strip_part_label(prefix).is_some_and(str::is_empty);
    if !part_label_only && has_non_question_context(prefix) {
        return None;
    }

    let raw_tail = &normalized[word_end..];
    let (items, _) = parse_expression_items(raw_tail)?;
    let numbers = expand_items(&items)?;
    if numbers.is_empty() || numbers.windows(2).any(|pair| pair[0] >= pair[1]) {
        return None;
    }
    let expression = compact_items(items);
    let raw = raw_tail
        .split(|ch: char| matches!(ch, '.' | ':' | ';'))
        .next()
        .unwrap_or(raw_tail)
        .trim()
        .to_string();
    Some(ParsedQuestionExpression {
        expression,
        numbers,
        raw,
        normalized,
    })
}

pub(crate) fn expand_expression(expression: &QuestionNumberExpressionV2) -> Vec<u32> {
    match expression {
        QuestionNumberExpressionV2::Range { start, end } => (*start..=*end).collect(),
        QuestionNumberExpressionV2::Set { values } => values.clone(),
        QuestionNumberExpressionV2::Mixed { values } => values
            .iter()
            .flat_map(|value| match value {
                QuestionNumberValueV2::Number(number) => vec![*number],
                QuestionNumberValueV2::Range { start, end } => (*start..=*end).collect(),
            })
            .collect(),
    }
}

pub(crate) fn normalize_question_text(text: &str) -> String {
    let collapsed = text
        .chars()
        .map(|ch| match fold_width(ch) {
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2212}' | '~'
            | '\u{301c}' => '-',
            '\u{00a0}' | '\u{2007}' | '\u{202f}' => ' ',
            other => other,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    // `1一5`: the CJK numeral one typed (or OCR'd) in place of a range dash.
    let chars = collapsed.chars().collect::<Vec<_>>();
    let digit_at = |index: Option<usize>, step: isize| {
        let mut index = index;
        while let Some(at) = index {
            match chars.get(at) {
                Some(' ') => index = at.checked_add_signed(step),
                other => return other.is_some_and(char::is_ascii_digit),
            }
        }
        false
    };
    chars
        .iter()
        .enumerate()
        .map(|(at, ch)| {
            if *ch == '一' && digit_at(at.checked_sub(1), -1) && digit_at(Some(at + 1), 1) {
                '-'
            } else {
                *ch
            }
        })
        .collect()
}

/// Byte offset, in the whitespace-normalized text, just past the expression.
pub(crate) fn question_expression_end(text: &str) -> Option<usize> {
    let normalized = normalize_question_text(text);
    let (_, word_end) = find_question_word(&normalized)?;
    let (_, end) = parse_expression_items(&normalized[word_end..])?;
    Some(word_end + end)
}

/// The first plural question keyword, otherwise the first singular one.
fn find_question_word(text: &str) -> Option<(usize, usize)> {
    let lower = text.to_ascii_lowercase();
    let mut singular = None;
    for (start, _) in lower.char_indices() {
        match question_word_at(&lower, start) {
            Some((end, true)) => return Some((start, end)),
            Some((end, false)) => {
                singular.get_or_insert((start, end));
            }
            None => {}
        }
    }
    singular
}

fn has_non_question_context(prefix: &str) -> bool {
    let lower = prefix.to_ascii_lowercase();
    ["in boxes", "box", "passage", "part", "section", "page"]
        .iter()
        .any(|marker| lower.contains(marker))
}

fn skip_chars(text: &str, cursor: usize, skip: impl Fn(char) -> bool) -> usize {
    cursor + (text[cursor..].len() - text[cursor..].trim_start_matches(skip).len())
}

/// One `N`, `N-M` or `N to M` item. `None` when there is no number or the range
/// is inverted.
fn parse_expression_item(text: &str, cursor: usize) -> Option<(ExpressionItem, usize)> {
    let (start, after) = parse_number_at(text, cursor)?;
    let next = skip_chars(text, after, char::is_whitespace);
    let tail = text[next..].to_ascii_lowercase();
    let width = if tail.starts_with('-') {
        1
    } else if tail
        .strip_prefix("to")
        .is_some_and(|rest| rest.starts_with(|ch: char| ch.is_whitespace() || ch.is_ascii_digit()))
    {
        2
    } else {
        return Some((ExpressionItem::Number(start), after));
    };
    match parse_number_at(text, next + width) {
        Some((end, cursor)) if end > start => Some((ExpressionItem::Range(start, end), cursor)),
        // `Questions 1-1`
        Some((end, cursor)) if end == start => Some((ExpressionItem::Number(start), cursor)),
        Some(_) => None,
        None => Some((ExpressionItem::Number(start), after)),
    }
}

/// Items separated by `,`, `and` or `&`. A separator that is not followed by a
/// larger number ends the expression (`Questions 1-5, in boxes ...`).
fn parse_expression_items(text: &str) -> Option<(Vec<ExpressionItem>, usize)> {
    let start = skip_chars(text, 0, |ch| {
        ch.is_whitespace() || matches!(ch, ':' | '#' | '(' | '[' | ',')
    });
    let (first, mut cursor) = parse_expression_item(text, start)?;
    let mut items = vec![first];
    loop {
        let mut next = skip_chars(text, cursor, char::is_whitespace);
        let mut separated = false;
        if text[next..].starts_with(',') {
            next = skip_chars(text, next + 1, char::is_whitespace);
            separated = true;
        }
        let tail = text[next..].to_ascii_lowercase();
        if tail.starts_with('&') {
            next += 1;
            separated = true;
        } else if tail.starts_with("and ") {
            next += 3;
            separated = true;
        }
        if !separated {
            break;
        }
        let previous = match items.last()? {
            ExpressionItem::Number(number) | ExpressionItem::Range(_, number) => *number,
        };
        match parse_expression_item(text, next) {
            Some((item @ (ExpressionItem::Number(n) | ExpressionItem::Range(n, _)), end))
                if n > previous && n <= 200 =>
            {
                items.push(item);
                cursor = end;
            }
            _ => break,
        }
    }
    Some((items, cursor))
}

fn parse_number_at(text: &str, mut cursor: usize) -> Option<(u32, usize)> {
    while cursor < text.len()
        && text[cursor..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_whitespace())
    {
        cursor += text[cursor..].chars().next()?.len_utf8();
    }
    let start = cursor;
    while cursor < text.len()
        && text[cursor..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_digit())
    {
        cursor += text[cursor..].chars().next()?.len_utf8();
    }
    (cursor > start)
        .then(|| text[start..cursor].parse::<u32>().ok())
        .flatten()
        .map(|number| (number, cursor))
}

fn expand_items(items: &[ExpressionItem]) -> Option<Vec<u32>> {
    let mut numbers = Vec::new();
    for item in items {
        match item {
            ExpressionItem::Number(number) => numbers.push(*number),
            ExpressionItem::Range(start, end) => {
                if *end - *start > 500 {
                    return None;
                }
                numbers.extend(*start..=*end);
            }
        }
    }
    Some(numbers)
}

fn compact_items(items: Vec<ExpressionItem>) -> QuestionNumberExpressionV2 {
    if items.len() == 1 {
        if let ExpressionItem::Range(start, end) = items[0] {
            return QuestionNumberExpressionV2::Range { start, end };
        }
    }
    if items
        .iter()
        .all(|item| matches!(item, ExpressionItem::Number(_)))
    {
        return QuestionNumberExpressionV2::Set {
            values: items
                .into_iter()
                .map(|item| match item {
                    ExpressionItem::Number(number) => number,
                    ExpressionItem::Range(_, _) => unreachable!(),
                })
                .collect(),
        };
    }
    QuestionNumberExpressionV2::Mixed {
        values: items
            .into_iter()
            .map(|item| match item {
                ExpressionItem::Number(number) => QuestionNumberValueV2::Number(number),
                ExpressionItem::Range(start, end) => QuestionNumberValueV2::Range { start, end },
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_range_dash_and_to_variants() {
        for text in ["Questions 1–6", "Questions 1 - 6", "Questions 1 to 6"] {
            assert_eq!(
                parse_question_expression(text),
                Some(QuestionNumberExpressionV2::Range { start: 1, end: 6 })
            );
        }
    }

    #[test]
    fn parses_sets_and_mixed_ranges_without_expanding_the_expression() {
        assert_eq!(
            parse_question_expression("Questions 14 and 15"),
            Some(QuestionNumberExpressionV2::Set {
                values: vec![14, 15]
            })
        );
        assert_eq!(
            parse_question_expression("Questions 27–30 and 36–40"),
            Some(QuestionNumberExpressionV2::Mixed {
                values: vec![
                    QuestionNumberValueV2::Range { start: 27, end: 30 },
                    QuestionNumberValueV2::Range { start: 36, end: 40 },
                ]
            })
        );
        assert_eq!(
            parse_question_expression_detailed("Questions 11, 12 and 13")
                .unwrap()
                .numbers,
            vec![11, 12, 13]
        );
    }

    #[test]
    fn rejects_embedded_number_context_and_invalid_ranges() {
        assert!(parse_question_expression("In boxes 1–6 write answers").is_none());
        assert!(parse_question_expression("Reading Passage 1").is_none());
        assert!(parse_question_expression("Questions 6–1").is_none());
        assert!(parse_question_expression("Questions 1–1000").is_none());
    }

    #[test]
    fn keeps_heading_expression_separate_from_following_instruction() {
        let parsed = parse_question_expression_detailed(
            "Questions 1-3 Do the following statements agree with Reading Passage 1?",
        )
        .unwrap();
        assert_eq!(parsed.numbers, vec![1, 2, 3]);
    }

    #[test]
    fn parses_compact_questions_without_a_space_before_the_number() {
        assert_eq!(
            parse_question_expression("questions1-10"),
            Some(QuestionNumberExpressionV2::Range { start: 1, end: 10 })
        );
    }

    #[test]
    fn question_heading_gate_accepts_compact_and_spaced_forms_only() {
        for heading in [
            "Questions 1-4",
            "Questions1-4",
            "questions1-10",
            "  QUESTIONS 17-20",
            "Question 5",
            "Question5",
        ] {
            assert!(starts_with_question_heading(heading), "{heading:?}");
        }
        for text in [
            "Questionnaire results were mixed",
            "questioning the survey",
            "The questions in this section are hard",
            "Section 1 explains the questions",
            "",
        ] {
            assert!(!starts_with_question_heading(text), "{text:?}");
        }
    }

    #[test]
    fn instruction_cue_text_respaces_compact_instruction_phrases() {
        for (compact, spaced) in [
            ("Completetheformbelow", "complete the form below"),
            (
                "WriteNOMORETHANTWOWORDSforeachanswer.",
                "write no more than two words foreachanswer.",
            ),
            (
                "ChooseFOURcorrectanswers,A-F",
                "choose four correct answers,a-f",
            ),
            (
                "WriteNOMORETHANTWOWORDSANDIORANUMBER",
                "write no more than two words and/or a number",
            ),
            (
                "Write NO MORE THAN TWO WORDS AN D/O R A NUM BER fo r each answer.",
                "write no more than two words and/or a number fo r each answer.",
            ),
        ] {
            assert_eq!(instruction_cue_text(compact), spaced, "{compact:?}");
        }
    }

    #[test]
    fn instruction_cue_text_leaves_spaced_text_unchanged_apart_from_case() {
        for text in [
            "Questions 1-3 Do the following statements agree with Reading Passage 1?",
            "Complete the summary using the list of words and phrases, A-H, below.",
            "Choose the correct letter, A, B, C or D. Write NO MORE THAN TWO WORDS AND/OR A NUMBER.",
            "The committee could choose four new members for the section next year.",
        ] {
            assert_eq!(instruction_cue_text(text), text.to_ascii_lowercase(), "{text:?}");
        }
    }

    #[test]
    fn heading_range_variants() {
        for text in [
            "Questions 1 to 5", "Questions 1~5", "Questions 1～5", "Questions 1−5", "Questions 1一5",
            "Questions 1－5", "Questions (1-5)", "Questions １－５", "Questions: 1-5", "(Questions 1-5)",
            "Q uestions 1-5", "问题 1-5", "第1-5题", "Questions 1-5, in boxes 1-5", "Questions 1-5 and choose",
            "SECTION 1 Questions 1-5", "PART 1 – Questions 1-5",
        ] {
            assert!(starts_with_question_heading(text), "{text:?}");
            assert_eq!(leading_question_range(text), Some((1, 5)), "{text:?}");
        }
        for text in ["Questions 1, 2 and 3", "Questions 1, 2, and 3", "Questions 1, 2 & 3"] {
            assert_eq!(leading_question_range(text), Some((1, 3)), "{text:?}");
        }
        assert_eq!(leading_question_range("Questions 1 & 2"), Some((1, 2)));
        for text in [
            "answer questions 1-5 on page 3",
            "You should spend about 20 minutes on Questions 1-13, which are based on Reading Passage 1",
        ] {
            assert!(!starts_with_question_heading(text), "{text:?}");
        }
    }

    #[test]
    fn bracketed_range_after_a_chinese_label_is_a_heading() {
        assert!(starts_with_question_heading("第二部分 句子配对（Questions 9-13）"));
        assert!(!starts_with_question_heading("请阅读后回答问题。(Questions 9-13)"));
        assert!(!starts_with_question_heading("see the notes (Questions 9-13)"));
    }

    #[test]
    fn chinese_label_before_an_unbracketed_range_is_a_heading() {
        for text in ["三、句子填空 Questions 10-13", "第二组：人物配对 Questions 10-13"] {
            assert!(starts_with_question_heading(text), "{text}");
            assert_eq!(leading_question_range(text), Some((10, 13)), "{text}");
        }
        for text in ["请在答题卡上作答 questions 1-5 的答案。", "本文较长 Questions 1-5"] {
            assert!(!starts_with_question_heading(text), "{text}");
        }
    }

    #[test]
    fn labelled_chinese_ranges_are_headings() {
        for text in ["练习二 完形（第9～12题）", "Part B 单词填写 (第 9—12 题)"] {
            assert!(starts_with_question_heading(text), "{text}");
            assert_eq!(leading_question_range(text), Some((9, 12)), "{text}");
        }
        assert!(!starts_with_question_heading("请完成第9-12题。"));
    }
}
