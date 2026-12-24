use serde_json::{json, Map, Value};

pub(crate) fn answer_key_from_v1(authoring: &Value) -> Map<String, Value> {
    let mut answers = Map::new();
    let source = authoring
        .get("answerKey")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (key, value) in source {
        let normalized = normalize_answer(value);
        answers.insert(key, normalized);
    }
    answers
}

pub(crate) fn answer_value_for_slot(
    answer_key: &Map<String, Value>,
    slot_id: &str,
    question_number: u32,
) -> Value {
    answer_value_for_slot_with_option_labels(answer_key, slot_id, question_number, &[])
}

pub(crate) fn answer_value_for_slot_with_option_labels(
    answer_key: &Map<String, Value>,
    slot_id: &str,
    question_number: u32,
    option_labels: &[String],
) -> Value {
    let value = answer_key
        .get(slot_id)
        .or_else(|| answer_key.get(&format!("q{question_number}")))
        .cloned()
        .unwrap_or(Value::Null);
    if value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty()) {
        return json!({"kind":"unresolved"});
    }
    if let Some(text) = value.as_str() {
        if let Some(labels) = parse_option_labels(text, option_labels) {
            return json!({"kind":"option","labels":labels,"assignment":"per_slot"});
        }
        let labels = text
            .split(|ch: char| matches!(ch, ',' | '/' | '&' | ' '))
            .map(|part| part.trim().to_ascii_uppercase())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        if labels
            .iter()
            .all(|label| label.len() == 1 && label.as_bytes()[0].is_ascii_uppercase())
            && !labels.is_empty()
        {
            return json!({"kind":"option","labels":labels,"assignment":"per_slot"});
        }
        return json!({"kind":"text","values":expand_text_alternatives(text.trim()),"normalization":"ielts_default"});
    }
    json!({"kind":"unresolved"})
}

pub(crate) fn option_labels_for_slot(task_groups: &[Value], slot_id: &str) -> Vec<String> {
    for task in task_groups {
        let responses = task.get("responseGroups").and_then(Value::as_array);
        let Some(response) = responses.into_iter().flatten().find(|response| {
            response
                .get("slotIds")
                .and_then(Value::as_array)
                .is_some_and(|slot_ids| slot_ids.iter().any(|id| id.as_str() == Some(slot_id)))
        }) else {
            continue;
        };
        let response_options = response
            .get("options")
            .and_then(Value::as_array)
            .filter(|options| !options.is_empty());
        let task_options = task
            .pointer("/optionBank/options")
            .and_then(Value::as_array);
        return response_options
            .or(task_options)
            .into_iter()
            .flatten()
            .filter_map(|option| option.get("label").and_then(Value::as_str))
            .map(ToString::to_string)
            .collect();
    }
    Vec::new()
}

fn parse_option_labels(text: &str, allowed: &[String]) -> Option<Vec<String>> {
    if allowed.is_empty() {
        return None;
    }
    let is_truth_label_set = is_fixed_truth_label_set(allowed);
    let canonical = |value: &str| -> Option<String> {
        let normalized = normalize_label(value);
        let matches: Vec<&String> = allowed
            .iter()
            .filter(|label| {
                let candidate = normalize_label(label);
                candidate == normalized
                    || (is_truth_label_set
                        && candidate.replace(' ', "") == normalized.replace(' ', ""))
            })
            .collect();
        if matches.len() == 1 {
            return Some(matches[0].clone());
        }
        if matches.is_empty() && is_truth_label_set {
            let target = fixed_label_alias_target(&normalized, allowed)?;
            let aliases: Vec<&String> = allowed
                .iter()
                .filter(|label| normalize_label(label).replace(' ', "") == target)
                .collect();
            return (aliases.len() == 1).then(|| aliases[0].clone());
        }
        None
    };
    if let Some(label) = canonical(text) {
        return Some(vec![label]);
    }
    let lower = text.to_ascii_lowercase();
    let pieces = lower
        .split(|ch: char| matches!(ch, ',' | '/' | '&' | ';'))
        .flat_map(|piece| piece.split(" and "))
        .map(str::trim)
        .filter(|piece| !piece.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if pieces.len() < 2 {
        return None;
    }
    let labels = pieces
        .iter()
        .map(|piece| canonical(piece.trim()))
        .collect::<Option<Vec<_>>>()?;
    Some(labels)
}

fn normalize_label(label: &str) -> String {
    label
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase()
}

/// Abbreviated or translated spellings of a fixed TRUE/FALSE or YES/NO label,
/// resolved against the set this group actually prints. A spelling that belongs
/// to the other family (`Y` in a TRUE/FALSE group, `N` in a TRUE/FALSE group)
/// is not guessed: it stays unmatched so the quality gate shows it.
fn fixed_label_alias_target(normalized: &str, allowed: &[String]) -> Option<&'static str> {
    let yes_no = allowed.iter().any(|label| normalize_label(label) == "YES");
    let compact = normalized
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '-' | '_' | '.'))
        .collect::<String>();
    match compact.as_str() {
        "NG" | "NOTGIVEN" | "NOTSTATED" | "NOTMENTIONED" | "未提及" | "未给出" => Some("NOTGIVEN"),
        "T" if !yes_no => Some("TRUE"),
        "F" if !yes_no => Some("FALSE"),
        "Y" if yes_no => Some("YES"),
        "N" if yes_no => Some("NO"),
        "对" | "正确" => Some(if yes_no { "YES" } else { "TRUE" }),
        "错" | "错误" => Some(if yes_no { "NO" } else { "FALSE" }),
        _ => None,
    }
}

fn is_fixed_truth_label_set(allowed: &[String]) -> bool {
    let labels: Vec<String> = allowed.iter().map(|label| normalize_label(label)).collect();
    let has = |label: &str| labels.iter().any(|candidate| candidate == label);
    has("NOT GIVEN") && ((has("TRUE") && has("FALSE")) || (has("YES") && has("NO")))
}
fn normalize_answer(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(text.trim().to_string()),
        other => other,
    }
}

/// Printed alternatives become separate accepted values, which the student
/// runtime matches one by one: `colour/color`, `(the) library`, `book(s)`,
/// `car or bus`. Anything that is not clearly an alternative (`24/7`, `km/h`,
/// `12/5`, `more or less`) stays a single literal.
fn expand_text_alternatives(text: &str) -> Vec<String> {
    let collapse = |value: &str| value.split_whitespace().collect::<Vec<_>>().join(" ");
    let is_word = |value: &str| {
        value.chars().filter(|ch| ch.is_alphabetic()).count() >= 3
            && value
                .chars()
                .all(|ch| ch.is_alphabetic() || matches!(ch, ' ' | '-' | '\''))
    };
    let lower = text.to_lowercase();
    if text.contains('/') {
        let parts = text.split('/').map(str::trim).collect::<Vec<_>>();
        let spaced = text.contains(" /") || text.contains("/ ");
        let clear = parts.iter().all(|part| {
            if spaced {
                !part.is_empty()
            } else {
                is_word(part) && !part.contains(' ')
            }
        });
        let worded = text.chars().any(char::is_alphabetic);
        if parts.len() > 1 && clear && worded && lower != "and/or" {
            return parts.into_iter().flat_map(expand_text_alternatives).collect();
        }
        return vec![text.to_string()];
    }
    if let Some((left, right)) = text.split_once(" or ").or_else(|| text.split_once(" OR ")) {
        let (left, right) = (left.trim(), right.trim());
        let simple = |value: &str| {
            !value.contains(' ')
                && (is_word(value)
                    || (value.len() == 1 && value.as_bytes()[0].is_ascii_uppercase()))
        };
        let idiom = matches!(
            lower.as_str(),
            "more or less" | "sooner or later" | "yes or no" | "now or never" | "all or nothing"
        );
        if simple(left) && simple(right) && !idiom {
            return vec![left.to_string(), right.to_string()];
        }
    }
    if let (Some(open), Some(close)) = (text.find('('), text.find(')')) {
        if open < close && text.matches('(').count() <= 3 {
            let inner = &text[open + 1..close];
            let (before, after) = (&text[..open], &text[close + 1..]);
            let has_rest = before
                .chars()
                .chain(after.chars())
                .any(char::is_alphanumeric);
            if has_rest && !inner.is_empty() && inner.chars().all(|ch| ch.is_alphabetic() || ch == ' ')
            {
                let with = collapse(&format!("{before}{inner}{after}"));
                let without = collapse(&format!("{before}{after}"));
                // Each further optional group multiplies the accepted forms.
                return [with, without]
                    .iter()
                    .flat_map(|form| expand_text_alternatives(form))
                    .collect();
            }
        }
    }
    vec![text.to_string()]
}

// ---------------------------------------------------------------------------
// Answer-key text parsing
// ---------------------------------------------------------------------------

/// Entries read from answer-key text, first occurrence of a number winning.
#[derive(Debug, Default)]
pub(crate) struct ParsedAnswerKey {
    pub entries: std::collections::BTreeMap<u32, String>,
    /// Numbers that appear again with a different answer (several tests or
    /// passages in one key).
    pub conflicts: std::collections::BTreeSet<u32>,
}

struct Token {
    text: String,
    line: usize,
    line_start: bool,
}

struct Marker {
    numbers: Vec<u32>,
    width: usize,
    delimited: bool,
}

const ANSWER_HEADINGS: &[&str] = &[
    "listening answer key",
    "reading answer key",
    "listening answers",
    "reading answers",
    "answer keys",
    "answer key",
    "answers",
    "key",
    "参考答案",
    "听力答案",
    "阅读答案",
    "答案",
];

/// Text following an answer heading at the start of `line`, or `None` when the
/// line is not one. `Write your answers in boxes` and `answers in boxes 1-5`
/// are instructions, not headings.
fn after_answer_heading(line: &str) -> Option<&str> {
    let line = line
        .trim()
        .trim_start_matches(|ch: char| matches!(ch, '#' | '【' | '[' | ' '));
    for heading in ANSWER_HEADINGS {
        let Some(head) = line.get(..heading.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(heading) {
            continue;
        }
        let tail = &line[heading.len()..];
        if heading.is_ascii() && tail.starts_with(|ch: char| ch.is_ascii_alphabetic()) {
            continue;
        }
        let rest = tail
            .trim_start_matches(|ch: char| matches!(ch, ':' | '：' | '】' | ']' | ' '));
        if rest.is_empty() {
            return Some(rest);
        }
        // `key` alone is an ordinary word; only the bare heading form counts.
        if *heading == "key" {
            return (tail.starts_with(':') || rest.starts_with(|ch: char| ch.is_ascii_digit()))
                .then_some(rest);
        }
        let lower = rest.to_ascii_lowercase();
        let continues_heading = rest.starts_with(|ch: char| {
            ch.is_ascii_digit() || matches!(ch, '-' | '–' | '—' | '(' | 'Q')
        }) || ["for ", "test", "passage", "section", "part", "reading", "listening", "and explanation"]
            .iter()
            .any(|prefix| lower.starts_with(prefix));
        return continues_heading.then_some(rest);
    }
    None
}

pub(crate) fn is_answer_heading_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    // `参考答案与解析` is a heading; `选出最佳答案。` is an instruction.
    let trimmed = line.trim_start_matches(['#', '【', ' ']);
    let chinese = ["参考答案", "答案", "听力答案", "阅读答案"]
        .iter()
        .any(|head| trimmed.starts_with(head))
        && trimmed.chars().count() <= 12;
    chinese
        || after_answer_heading(line).is_some()
        || (lower.contains("answer key") && line.split_whitespace().count() <= 8)
}

/// `Test 2`, `Reading Passage 1`, `Section 3`, `Questions 14-26` standing alone.
fn is_subheading_line(line: &str) -> bool {
    let lower = line.trim().trim_start_matches('#').trim().to_ascii_lowercase();
    let lower = lower.strip_prefix("reading ").unwrap_or(&lower);
    let lower = lower.strip_prefix("listening ").unwrap_or(lower);
    let Some(rest) = ["passage", "section", "part", "test", "questions", "question"]
        .iter()
        .find_map(|word| lower.strip_prefix(word))
    else {
        return false;
    };
    let rest = rest.trim();
    rest.starts_with(|ch: char| ch.is_ascii_digit())
        && rest
            .chars()
            .all(|ch| ch.is_ascii_digit() || matches!(ch, ' ' | '-' | '–' | '—' | '~' | ':' | '.'))
}

/// Cuts advertising, watermarks and pagination off a line.
fn strip_line_noise(line: &str) -> &str {
    let lower = line.to_ascii_lowercase();
    let cut = ["公众号", "微信", "扫码", "qq群", "qq:", "www.", "http", "©", "copyright"]
        .iter()
        .filter_map(|marker| lower.find(marker))
        .min()
        .unwrap_or(line.len());
    let kept = line[..cut].trim();
    let page = kept.to_ascii_lowercase();
    let dashed_folio = kept.starts_with('-')
        && kept.ends_with('-')
        && kept.chars().all(|ch| ch.is_ascii_digit() || ch == '-' || ch == ' ');
    let page_label = page
        .strip_prefix("page ")
        .is_some_and(|rest| rest.starts_with(|ch: char| ch.is_ascii_digit()));
    if dashed_folio || page_label {
        ""
    } else {
        kept
    }
}

fn push_line_tokens(line: &str, line_index: usize, tokens: &mut Vec<Token>) {
    let mut cleaned = line
        .chars()
        .map(crate::ielts_grammar::question_number::fold_width)
        .collect::<String>();
    cleaned = strip_question_prefix(&cleaned).to_string();
    cleaned = strip_order_notes(&cleaned);
    // Separate `1B,2C`, but keep the thousands separator of `1,500`.
    let chars = cleaned.chars().collect::<Vec<_>>();
    let mut spaced = String::with_capacity(cleaned.len());
    for (index, ch) in chars.iter().enumerate() {
        match ch {
            ';' | '；' => spaced.push(' '),
            ',' | '，' => {
                let thousands = index > 0
                    && chars[index - 1].is_ascii_digit()
                    && chars.len() > index + 3
                    && chars[index + 1..index + 4].iter().all(char::is_ascii_digit)
                    && !chars.get(index + 4).is_some_and(char::is_ascii_digit);
                spaced.push(*ch);
                if !thousands {
                    spaced.push(' ');
                }
            }
            _ => spaced.push(*ch),
        }
    }
    let mut line_start = true;
    for word in spaced.split_whitespace() {
        // `1.B`, `1、B`, `1)TRUE` are a number and an answer.
        for part in split_number_and_answer(word) {
            // `4 – B`, `27 = C`, `3 -> vii`: the sign only joins the two.
            if matches!(part, "-" | "–" | "—" | "=" | ":" | "->" | "=>" | "→")
                && tokens.last().is_some_and(|last| {
                    last.line == line_index && marker_core(&last.text).0.ends_with(|ch: char| ch.is_ascii_digit())
                })
            {
                continue;
            }
            tokens.push(Token {
                text: part.to_string(),
                line: line_index,
                line_start,
            });
            line_start = false;
        }
    }
}

/// Drops `(in any order)`, `(either order)`, `顺序不限` wherever they sit.
fn strip_order_notes(line: &str) -> String {
    let mut out = line.to_string();
    let mut from = 0;
    while let Some(open) = out[from..].find('(').map(|at| from + at) {
        let Some(close) = out[open..].find(')').map(|at| open + at) else {
            break;
        };
        let note = out[open..close].to_ascii_lowercase();
        if note.contains("order") || note.contains("顺序") {
            out.replace_range(open..=close, " ");
        } else {
            from = close + 1;
        }
    }
    for phrase in ["in either order", "in any order", "either order", "any order", "顺序不限"] {
        while let Some(start) = out.to_ascii_lowercase().find(phrase) {
            out.replace_range(start..start + phrase.len(), " ");
        }
    }
    out
}

/// `判断：1. T`, `填空: 5. starch`: a label ahead of the first number.
fn strip_row_label(line: &str) -> &str {
    let Some(at) = line.find([':', '：']) else {
        return line;
    };
    let (label, rest) = line.split_at(at);
    let rest = rest.trim_start_matches([':', '：', ' ', '\u{3000}']);
    let short = label.split_whitespace().count() <= 3 && label.chars().count() <= 24;
    if short
        && !label.chars().any(|ch| ch.is_numeric())
        && rest.starts_with(|ch: char| ch.is_ascii_digit())
    {
        rest
    } else {
        line
    }
}

/// The numbers of a grid's header row: `8 9 10 11`.
fn number_row(line: &str) -> Option<Vec<u32>> {
    let numbers = line
        .split_whitespace()
        .map(question_number_of)
        .collect::<Option<Vec<_>>>()?;
    (numbers.len() >= 3 && numbers.windows(2).all(|pair| pair[1] == pair[0] + 1)).then_some(numbers)
}

/// The cells of a grid's value row. `NOT GIVEN`, `(method of)` and `x / y`
/// each count as one.
fn grid_cells(line: &str) -> Vec<String> {
    let mut cells: Vec<String> = Vec::new();
    let mut words = line.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let mut cell = word.to_string();
        if cell.starts_with('(') {
            while !cell.contains(')') {
                let Some(next) = words.next() else { break };
                cell = format!("{cell} {next}");
            }
        } else if cell.eq_ignore_ascii_case("not")
            && words.peek().is_some_and(|next| next.eq_ignore_ascii_case("given"))
        {
            cell = format!("{cell} {}", words.next().unwrap_or_default());
        }
        while words.peek() == Some(&"/") {
            words.next();
            cell = format!("{cell} / {}", words.next().unwrap_or_default());
        }
        cells.push(cell);
    }
    cells
}

/// Rewrites a row of numbers above a row of values as `N value` rows. Returns
/// the lines consumed; a grid whose cells do not match its numbers yields none,
/// so nothing is guessed.
fn read_grid(lines: &[String]) -> Option<(usize, Vec<String>)> {
    let numbers = number_row(lines.first()?)?;
    let values = lines.get(1)?;
    if number_row(values).is_some() {
        return None;
    }
    let mut cells = grid_cells(values);
    if cells.len() != numbers.len() {
        return (!values.starts_with(|ch: char| ch.is_ascii_digit())).then(|| (2, Vec::new()));
    }
    let mut used = 2;
    // A wrapped cell: `(method of)` with `production` on the next line.
    let open = cells
        .iter()
        .enumerate()
        .filter(|(_, cell)| cell.starts_with('(') && cell.ends_with(')'))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if let (&[index], Some(next)) = (open.as_slice(), lines.get(2)) {
        if next.split_whitespace().count() == 1 && next.chars().all(char::is_alphabetic) {
            cells[index] = format!("{} {next}", cells[index]);
            used = 3;
        }
    }
    let rows = numbers
        .iter()
        .zip(cells)
        .map(|(number, cell)| format!("{number}. {cell}"))
        .collect();
    Some((used, rows))
}

fn expand_grids(text: &str) -> Vec<String> {
    let lines = join_wrapped_pairs(text)
        .iter()
        .map(|line| strip_row_label(strip_line_noise(line)).trim().to_string())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let mut out = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        match read_grid(&lines[index..]) {
            Some((used, rows)) => {
                out.extend(rows);
                index += used;
            }
            None => {
                out.push(lines[index].clone());
                index += 1;
            }
        }
    }
    out
}

/// `Question 27: B`, `Q27 B`, `第27题 B` all start with the question number.
fn strip_question_prefix(line: &str) -> &str {
    let line = line.trim_start();
    for prefix in ["questions", "question", "q", "第"] {
        let Some(head) = line.get(..prefix.len()) else {
            continue;
        };
        if head.eq_ignore_ascii_case(prefix) {
            let rest = line[prefix.len()..].trim_start_matches(['.', ' ']);
            if rest.starts_with(|ch: char| ch.is_ascii_digit()) {
                return rest;
            }
        }
    }
    line
}

/// `1.B`, `1、TRUE`, `1-D`, `1—4:ABCD` are a number (or range) and an answer.
fn split_number_and_answer(word: &str) -> Vec<&str> {
    let digits = |from: usize| {
        word[from..]
            .chars()
            .take_while(char::is_ascii_digit)
            .count()
    };
    let first = digits(0);
    if !(1..=3).contains(&first) {
        return vec![word];
    }
    let mut end = first;
    let dash = |ch: char| matches!(ch, '-' | '–' | '—' | '~');
    if let Some(joiner) = word[end..].chars().next().filter(|ch| dash(*ch)) {
        let after = end + joiner.len_utf8();
        let second = digits(after);
        if second > 0 {
            end = after + second;
        }
    }
    let Some(delimiter) = word[end..].chars().next() else {
        return vec![word];
    };
    let after = end + delimiter.len_utf8();
    let rest = &word[after..];
    if rest.is_empty() || rest.starts_with(|ch: char| ch.is_ascii_digit()) {
        return vec![word];
    }
    if matches!(delimiter, '.' | ')' | '、' | ':' | '=') {
        vec![&word[..after], rest]
    } else if dash(delimiter) && is_closed_answer(rest) {
        // `1-D`, but not `4-wheel`.
        vec![&word[..end], rest]
    } else {
        vec![word]
    }
}

fn question_number_of(text: &str) -> Option<u32> {
    if text.is_empty() || text.len() > 3 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|number| (1..=200).contains(number))
}

fn marker_core(text: &str) -> (&str, bool) {
    let trimmed = text.trim_end_matches(',');
    let core = trimmed.trim_end_matches(|ch: char| matches!(ch, '.' | ')' | '、' | ':' | '：' | '．'));
    let delimited = core.len() < trimmed.len();
    let core = core.trim_start_matches(['(', 'Q', 'q']);
    (core, delimited)
}

/// A question number, a range (`1-5`, `1 to 5`) or a pair (`23&24`, `23/24`,
/// `23 and 24`) starting at `index`.
fn marker_at(tokens: &[Token], index: usize) -> Option<Marker> {
    let (core, delimited) = marker_core(&tokens[index].text);
    let span = |first: u32, last: u32, pair: bool| {
        let valid = if pair {
            last == first + 1
        } else {
            last > first && last - first <= 13
        };
        valid.then(|| (first..=last).collect::<Vec<_>>())
    };
    for (separator, pair) in [('-', false), ('–', false), ('—', false), ('~', false), ('&', true), ('/', true)] {
        if let Some((left, right)) = core.split_once(separator) {
            let numbers = span(question_number_of(left)?, question_number_of(right)?, pair)?;
            return Some(Marker { numbers, width: 1, delimited });
        }
    }
    let first = question_number_of(core)?;
    // `8, 9, 10 A C E`: consecutive numbers listed before their answers.
    let mut listed = vec![first];
    let mut width = 1;
    while let Some(token) = tokens.get(index + width - 1) {
        let mut next = index + width;
        let joined_by_word = tokens
            .get(next)
            .is_some_and(|word| word.text == "&" || word.text.eq_ignore_ascii_case("and"));
        if joined_by_word {
            next += 1;
        } else if !token.text.ends_with(',') {
            break;
        }
        let follows = tokens.get(next).and_then(|token| {
            question_number_of(marker_core(&token.text).0)
                .filter(|number| Some(*number) == listed.last().map(|last| last + 1))
        });
        let Some(number) = follows else {
            break;
        };
        listed.push(number);
        width = next - index + 1;
    }
    if listed.len() > 1 && tokens.get(index + width).is_some() {
        return Some(Marker { numbers: listed, width, delimited });
    }
    if let (Some(joiner), Some(last)) = (tokens.get(index + 1), tokens.get(index + 2)) {
        let pair = matches!(joiner.text.to_ascii_lowercase().as_str(), "&" | "and" | "/");
        let range = matches!(joiner.text.to_ascii_lowercase().as_str(), "-" | "–" | "—" | "to" | "~");
        if (pair || range) && !delimited {
            let (last_core, last_delimited) = marker_core(&last.text);
            if let Some(numbers) =
                question_number_of(last_core).and_then(|last| span(first, last, pair))
            {
                return Some(Marker { numbers, width: 3, delimited: last_delimited });
            }
        }
    }
    Some(Marker { numbers: vec![first], width: 1, delimited })
}

/// An answer drawn from a closed vocabulary is complete on its own, so a number
/// after it starts the next entry rather than continuing this one.
fn is_closed_answer(value: &str) -> bool {
    let value = value.trim_matches(|ch: char| matches!(ch, '.' | ',' | ':' | ' '));
    if value.len() == 1 && value.as_bytes()[0].is_ascii_uppercase() {
        return true;
    }
    matches!(
        value.to_ascii_uppercase().as_str(),
        "TRUE" | "FALSE" | "YES" | "NO" | "NOT GIVEN" | "NOTGIVEN" | "NG" | "对" | "错" | "未提及"
            | "II" | "III" | "IV" | "VI" | "VII" | "VIII" | "IX" | "XI" | "XII"
    ) || matches!(value, "i" | "v" | "x")
}

/// Words that are normally followed by a number inside an answer.
fn takes_a_number(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().trim_end_matches('.'),
        "room" | "flat" | "number" | "no" | "gate" | "platform" | "bus" | "route" | "unit"
            | "block" | "floor" | "level" | "apartment" | "house" | "page" | "chapter" | "zone"
    )
}

fn joined(value: &[&str]) -> String {
    value
        .join(" ")
        .trim_start_matches(|ch: char| matches!(ch, ':' | '：' | '-' | '–' | ' '))
        .trim_end_matches(|ch: char| matches!(ch, '.' | ',' | ':' | ' '))
        .to_string()
}

/// Splits the answer of a range or pair into one answer per number, or `None`
/// when the text does not clearly contain that many.
fn split_group_value(value: &str, count: usize) -> Option<Vec<String>> {
    let letters = value.trim_end_matches('.');
    if letters.len() == count && letters.bytes().all(|byte| (b'A'..=b'N').contains(&byte)) {
        return Some(letters.chars().map(|ch| ch.to_string()).collect());
    }
    let words = value
        .split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | '/' | '&'))
        .filter(|word| !word.is_empty() && !word.eq_ignore_ascii_case("and"))
        .collect::<Vec<_>>();
    let mut items = Vec::new();
    let mut index = 0;
    while index < words.len() {
        if words[index].eq_ignore_ascii_case("not")
            && words.get(index + 1).is_some_and(|next| next.eq_ignore_ascii_case("given"))
        {
            items.push("NOT GIVEN".to_string());
            index += 2;
        } else {
            items.push(words[index].to_string());
            index += 1;
        }
    }
    if items.len() == count && items.iter().all(|item| is_closed_answer(item)) {
        return Some(items);
    }
    let pieces = value
        .split(|ch: char| matches!(ch, ',' | '/' | '&'))
        .map(str::trim)
        .filter(|piece| !piece.is_empty())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    (pieces.len() == count).then_some(pieces)
}

/// A letter or fixed word, or one for each number of a pair: nothing can follow.
fn is_finished_value(value: &str, count: usize) -> bool {
    is_closed_answer(value)
        || (count > 1
            && split_group_value(value, count)
                .is_some_and(|parts| parts.iter().all(|part| is_closed_answer(part))))
}

fn parse_segment(tokens: &[Token], result: &mut ParsedAnswerKey) {
    let mut accepted = std::collections::BTreeSet::<u32>::new();
    let mut numbers: Vec<u32> = Vec::new();
    let mut value: Vec<&str> = Vec::new();
    let mut closed_off = false;
    let mut skipped_line = None;
    let later = |from: usize, number: u32| {
        tokens[from.min(tokens.len())..]
            .iter()
            .position(|token| question_number_of(marker_core(&token.text).0) == Some(number))
            .map(|offset| from + offset)
    };
    let flush = |numbers: &[u32], value: &[&str], result: &mut ParsedAnswerKey| {
        let text = joined(value);
        if numbers.is_empty() || text.is_empty() {
            return;
        }
        let answers = if numbers.len() == 1 {
            vec![text]
        } else {
            match split_group_value(&text, numbers.len()) {
                Some(answers) => answers,
                None => return,
            }
        };
        for (number, answer) in numbers.iter().zip(answers) {
            match result.entries.get(number) {
                Some(existing) if !existing.eq_ignore_ascii_case(&answer) => {
                    result.conflicts.insert(*number);
                }
                Some(_) => {}
                None => {
                    result.entries.insert(*number, answer);
                }
            }
        }
    };
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if let Some(marker) = marker_at(tokens, index) {
            let number = marker.numbers[0];
            let next = tokens.get(index + marker.width);
            let current = numbers.last().copied();
            let is_anchor = match current {
                None => token.line_start && next.is_some(),
                Some(current) if value.is_empty() => {
                    number == current + 1 && (marker.delimited || marker.numbers.len() > 1)
                }
                Some(current) => {
                    // `Room 12  12 cash`, but not `1990  3  3 weeks`.
                    let repeats = next.and_then(|next| question_number_of(&next.text))
                        == Some(number)
                        && value.last().is_some_and(|word| takes_a_number(word));
                    let in_reach = number > current && number <= current + 10;
                    !repeats
                        && if marker.numbers.len() > 1 {
                            // `23&24` can sit left of `28` in a two-column key.
                            next.is_some()
                                && (number > current
                                    || (number > 1
                                        && accepted.contains(&(number - 1))
                                        && !accepted.contains(&number)))
                        } else if number == current + 1 {
                            // `11 Room 12  12 cash`: the first 12 is part of the answer.
                            token.line_start
                                || later(index + 1, number).map_or(true, |again| {
                                    again == index + 1
                                        || later(index + 1, number + 1)
                                            .is_some_and(|after| after < again)
                                })
                        } else {
                            (in_reach && (marker.delimited || token.line_start) && next.is_some())
                                // Row-major tables: `1 TRUE  14 vii / 2 FALSE  15 ii`.
                                || (number > 1
                                    && accepted.contains(&(number - 1))
                                    && !accepted.contains(&number))
                                || (number > current
                                    && later(index + 1, current + 1).is_some()
                                    && later(index + 1, number + 1).is_some())
                                || (number > current
                                    && number <= 60
                                    && next.is_some()
                                    && is_finished_value(&joined(&value), numbers.len()))
                                || (number == 1 && token.line_start && later(index + 1, 2).is_some())
                        }
                }
            };
            if is_anchor {
                flush(&numbers, &value, result);
                accepted.extend(marker.numbers.iter().copied());
                index += marker.width;
                numbers = marker.numbers;
                value.clear();
                closed_off = false;
                continue;
            }
        }
        if !numbers.is_empty() && !closed_off && skipped_line != Some(token.line) {
            // A following line continues an answer only when it reads like a
            // wrap; otherwise it is a footer or other page text.
            if token.line_start && !value.is_empty() {
                let line_words = tokens[index..]
                    .iter()
                    .take_while(|other| other.line == token.line)
                    .count();
                let so_far = joined(&value);
                let wraps = line_words <= 4
                    && !is_closed_answer(&so_far)
                    && token.text.starts_with(|ch: char| ch.is_lowercase() || matches!(ch, '(' | '/'));
                let filling_group =
                    numbers.len() > 1 && split_group_value(&so_far, numbers.len()).is_none();
                if !wraps && !filling_group {
                    closed_off = true;
                    skipped_line = Some(token.line);
                    index += 1;
                    continue;
                }
            }
            value.push(token.text.as_str());
        }
        index += 1;
    }
    flush(&numbers, &value, result);
}

/// A table cell can wrap `27 & 28 A, C` into `27 & A, C` and a lone `28`.
fn join_wrapped_pairs(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(number) = question_number_of(line.trim()).filter(|number| *number > 1) {
            let open = format!("{} &", number - 1);
            let target = lines.iter_mut().rev().take(2).find(|earlier| {
                earlier.find(&open).is_some_and(|at| {
                    !earlier[at + open.len()..]
                        .trim_start()
                        .starts_with(|ch: char| ch.is_ascii_digit())
                })
            });
            if let Some(earlier) = target {
                *earlier = earlier.replacen(&open, &format!("{open} {number}"), 1);
                continue;
            }
        }
        lines.push(line.to_string());
    }
    lines
}

type BlockBox = ([f64; 4], Option<u64>);

fn block_box(block: &Value) -> Option<BlockBox> {
    let values = block.get("bbox")?.as_array()?;
    let mut out = [0.0; 4];
    for (slot, value) in out.iter_mut().zip(values) {
        *slot = value.as_f64()?;
    }
    (!raw_block_text(block).contains('\n'))
        .then(|| (out, block.get("pageIndex").and_then(Value::as_u64)))
}

/// Two single-line blocks side by side on one baseline of one page.
fn beside_on_row((a, a_page): BlockBox, (b, b_page): BlockBox) -> bool {
    let overlap = a[3].max(a[1]).min(b[3].max(b[1])) - a[1].min(a[3]).max(b[1].min(b[3]));
    a_page == b_page
        && (a[0] >= b[2] || a[2] <= b[0])
        && overlap > (a[3] - a[1]).abs().min((b[3] - b[1]).abs()) * 0.5
}

/// Key text with the visual rows of a table rebuilt: blocks that sit side by
/// side on one baseline (cells split by a column gap) become one line.
pub(crate) fn answer_text_from_blocks(blocks: &[Value]) -> String {
    let mut rows: Vec<Vec<(Option<BlockBox>, String)>> = Vec::new();
    for block in blocks {
        let own = block_box(block);
        let row = own.and_then(|own| {
            rows.iter().position(|row| {
                row.iter()
                    .all(|(other, _)| other.is_some_and(|other| beside_on_row(own, other)))
            })
        });
        let cell = (own, raw_block_text(block));
        match row {
            Some(row) => rows[row].push(cell),
            None => rows.push(vec![cell]),
        }
    }
    rows.into_iter()
        .map(|mut row| {
            row.sort_by(|a, b| {
                let x = |cell: &(Option<BlockBox>, String)| cell.0.map(|(bbox, _)| bbox[0]);
                x(a).partial_cmp(&x(b)).unwrap_or(std::cmp::Ordering::Equal)
            });
            row.into_iter()
                .map(|(_, text)| text)
                .collect::<Vec<_>>()
                .join("  ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Reads answer-key text laid out as lines, columns, row-major tables, ranges
/// (`1-5 ABCDE`) or pairs (`23&24 B D`). Question numbers and their ordering
/// decide where one answer ends, so `20 miles` or `Room 12` stay whole.
pub(crate) fn parse_answer_key_text(text: &str) -> ParsedAnswerKey {
    let mut result = ParsedAnswerKey::default();
    let mut tokens = Vec::new();
    for (line_index, raw) in expand_grids(text).iter().enumerate() {
        let mut line = raw.as_str();
        if is_subheading_line(line) {
            // Numbering restarts per test; passages and sections carry on (and a
            // column layout prints their headings away from their rows).
            if line.to_ascii_lowercase().contains("test") {
                parse_segment(&tokens, &mut result);
                tokens.clear();
            }
            continue;
        }
        if let Some(rest) = after_answer_heading(line) {
            line = rest;
        }
        push_line_tokens(line, line_index, &mut tokens);
    }
    parse_segment(&tokens, &mut result);
    result
}

fn raw_block_text(block: &Value) -> String {
    block
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| crate::authoring_pipeline::dynamic_block_text(block))
}

fn is_answer_like_block(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let instruction = [
        "choose ", "write ", "complete ", "answer sheet", "do the following", "you should spend",
        "label the", "look at the", "answer the question", "which paragraph",
    ]
    .iter()
    .any(|cue| lower.contains(cue));
    // A block with answer blanks is a question, never a key row.
    let blanks = text.contains("__") || text.contains("......") || text.contains("……");
    if instruction || blanks {
        return false;
    }
    let words = text.split_whitespace().count();
    text.lines()
        .all(|line| line.split_whitespace().count() <= 8 && !line.trim_end().ends_with('?'))
        || words <= 4 * parse_answer_key_text(text).entries.len() + 6
}

/// Marks the blocks that follow an answer heading (PDF rows are often separate
/// blocks) as answers, up to the next passage or question instruction.
const BLANK_MARKS: &[&str] = &["__", "_ _", "......", "……", "[]", "[ ]"];

/// A short line that names an answer list, whatever its wording. Only supporting
/// evidence: the rows under it decide.
fn mentions_answers(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    line.split_whitespace().count() <= 8
        && !line.starts_with(|ch: char| ch.is_ascii_digit())
        && !["write", "choose", "answers in", "answers on", "answer the", "answer sheet"]
            .iter()
            .any(|cue| lower.contains(cue))
        && (lower.contains("answer")
            || lower.contains("solution")
            || lower.split(|ch: char| !ch.is_ascii_alphabetic()).any(|word| word == "key")
            || line.contains("答案"))
}

/// Whether question `number` was printed earlier as an item or a gap: a line it
/// starts, `(7)`, or `7 ______`. A range such as `Questions 1-7` does not count.
fn is_printed_question(lines: &[&str], number: u32) -> bool {
    let number = number.to_string();
    lines.iter().any(|line| {
        let head = line.trim_start_matches(['(', 'Q', 'q', ' ']);
        head.strip_prefix(&number)
            .is_some_and(|rest| !rest.starts_with(|ch: char| ch.is_ascii_digit()))
            || line.contains(&format!("({number})"))
            || BLANK_MARKS.iter().any(|blank| {
                line.contains(&format!("{number} {blank}")) || line.contains(&format!("{number}{blank}"))
            })
    })
}

/// Entries of `text` when every line of it reads as answer-key rows, with
/// whether a line names it as answers.
fn pure_key_rows(text: &str) -> Option<(ParsedAnswerKey, bool)> {
    let short_value = |value: &str| {
        value.chars().count() <= 40
            && value.split_whitespace().count() <= 6
            && !["paragraph ", "section ", "part "]
                .iter()
                .any(|label| value.to_ascii_lowercase().starts_with(label))
    };
    let mut named = false;
    for line in expand_grids(text) {
        let line = line.as_str();
        if BLANK_MARKS.iter().any(|blank| line.contains(blank)) || line.contains('?') {
            return None;
        }
        if is_subheading_line(line) {
            continue;
        }
        if mentions_answers(line) {
            named = true;
            continue;
        }
        let numbered = line
            .trim_start_matches(['(', 'Q', 'q', ' '])
            .starts_with(|ch: char| ch.is_ascii_digit());
        let row = parse_answer_key_text(line);
        if !numbered || row.entries.is_empty() || !row.entries.values().all(|value| short_value(value)) {
            return None;
        }
    }
    let key = parse_answer_key_text(text);
    (key.conflicts.is_empty() && key.entries.values().all(|value| short_value(value)))
        .then_some((key, named))
}

/// A key recognised by its shape: the paper ends in rows of question number and
/// short value, for questions printed before them.
fn mark_trailing_key(blocks: &mut [Value]) {
    let texts = blocks.iter().map(raw_block_text).collect::<Vec<_>>();
    let page = |index: usize| blocks[index].get("pageIndex").and_then(Value::as_u64);
    // Running footers repeat on every page and may follow the key.
    let furniture = |index: usize| {
        let text = texts[index].as_str();
        strip_line_noise(text).is_empty()
            || (text.chars().count() > 6
                && !text.starts_with(|ch: char| ch.is_ascii_digit())
                && !is_closed_answer(text)
                && (0..blocks.len())
                    .any(|other| page(other) != page(index) && texts[other] == text))
    };
    let body = (0..blocks.len()).filter(|index| !furniture(*index)).collect::<Vec<_>>();
    let mut found = None;
    for from in (body.len().saturating_sub(150)..body.len()).rev() {
        let first = &texts[body[from]];
        if BLANK_MARKS.iter().any(|blank| first.contains(blank)) {
            break;
        }
        let section = body[from..].iter().map(|index| blocks[*index].clone()).collect::<Vec<_>>();
        let Some((key, named)) = pure_key_rows(&answer_text_from_blocks(&section)) else {
            continue;
        };
        let earlier = texts[..body[from]]
            .iter()
            .flat_map(|text| text.lines())
            .collect::<Vec<_>>();
        let printed = key
            .entries
            .keys()
            .filter(|number| is_printed_question(&earlier, **number))
            .count();
        let terse = key
            .entries
            .values()
            .filter(|value| is_closed_answer(value) || value.split_whitespace().count() == 1)
            .count();
        let count = key.entries.len();
        if count >= 3 && printed * 5 >= count * 4 && (named || terse * 2 >= count) {
            found = Some(from);
        }
    }
    if let Some(from) = found {
        for index in &body[from..] {
            blocks[*index]["roleHint"] = json!("answer");
        }
    }
}

pub(crate) fn mark_answer_section(blocks: &mut [Value]) {
    let mut marked = false;
    let mut start = 0;
    while start < blocks.len() {
        let heading = raw_block_text(&blocks[start]);
        if !heading.lines().next().is_some_and(is_answer_heading_line) {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        let mut last_strong = start;
        let mut awaiting_value = false;
        while end < blocks.len() {
            let text = raw_block_text(&blocks[end]);
            if !is_answer_like_block(&text) {
                break;
            }
            // `5．surveyor`, `1-4 TRUE, …`, or a bare `7` whose answer follows.
            let numbered = !is_subheading_line(&text)
                && text
                    .trim_start_matches(['(', 'Q', 'q'])
                    .starts_with(|ch: char| ch.is_ascii_digit());
            if numbered
                || awaiting_value
                || is_closed_answer(&text)
                || !parse_answer_key_text(&text).entries.is_empty()
            {
                last_strong = end;
            }
            awaiting_value = numbered && text.chars().all(|ch| !ch.is_alphabetic());
            end += 1;
        }
        // Cells of a key table can follow in column order with no number of
        // their own (`power` beside `33 coal 37`).
        let trailing = (last_strong + 1..end)
            .filter(|index| {
                block_box(&blocks[*index]).is_some_and(|own| {
                    blocks[start..=last_strong]
                        .iter()
                        .filter_map(block_box)
                        .any(|other| beside_on_row(own, other))
                })
            })
            .collect::<Vec<_>>();
        let mut section_blocks = blocks[start..=last_strong].to_vec();
        section_blocks.extend(trailing.iter().map(|index| blocks[*index].clone()));
        let section = answer_text_from_blocks(&section_blocks);
        let explicit = heading.to_ascii_lowercase().contains("answer key") || heading.contains("参考答案");
        if explicit || parse_answer_key_text(&section).entries.len() >= 2 {
            for block in &mut blocks[start..=last_strong] {
                block["roleHint"] = json!("answer");
            }
            for index in trailing {
                blocks[index]["roleHint"] = json!("answer");
            }
            start = last_strong;
            marked = true;
        }
        start += 1;
    }
    if !marked {
        mark_trailing_key(blocks);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_truth_labels_are_stored_as_option_answers() {
        let answers = Map::from_iter([("q1".to_string(), json!("TRUE"))]);
        let result = answer_value_for_slot_with_option_labels(
            &answers,
            "q1",
            1,
            &[
                "TRUE".to_string(),
                "FALSE".to_string(),
                "NOT GIVEN".to_string(),
            ],
        );
        assert_eq!(
            result,
            json!({"kind":"option","labels":["TRUE"],"assignment":"per_slot"})
        );
    }

    #[test]
    fn fixed_truth_alias_uses_the_printed_option_label() {
        let answers = Map::from_iter([("q1".to_string(), json!("NOT STATED"))]);
        let result = answer_value_for_slot_with_option_labels(
            &answers,
            "q1",
            1,
            &[
                "TRUE".to_string(),
                "FALSE".to_string(),
                "NOT GIVEN".to_string(),
            ],
        );
        assert_eq!(
            result,
            json!({"kind":"option","labels":["NOT GIVEN"],"assignment":"per_slot"})
        );
    }

    #[test]
    fn pdf_spaced_fixed_truth_answer_uses_the_printed_option_label() {
        let answers = Map::from_iter([("q1".to_string(), json!("T R U E"))]);
        let result = answer_value_for_slot_with_option_labels(
            &answers,
            "q1",
            1,
            &[
                "TRUE".to_string(),
                "FALSE".to_string(),
                "NOT GIVEN".to_string(),
            ],
        );
        assert_eq!(
            result,
            json!({"kind":"option","labels":["TRUE"],"assignment":"per_slot"})
        );
    }

    #[test]
    fn answer_outside_the_choice_labels_keeps_its_text_shape() {
        let answers = Map::from_iter([("q1".to_string(), json!("eggs"))]);
        let result = answer_value_for_slot_with_option_labels(
            &answers,
            "q1",
            1,
            &[
                "TRUE".to_string(),
                "FALSE".to_string(),
                "NOT GIVEN".to_string(),
            ],
        );
        assert_eq!(
            result,
            json!({"kind":"text","values":["eggs"],"normalization":"ielts_default"})
        );
    }

    fn parsed(text: &str) -> Vec<(u32, String)> {
        parse_answer_key_text(text).entries.into_iter().collect()
    }

    fn expect(text: &str, answers: &[(u32, &str)]) {
        let expected = answers
            .iter()
            .map(|(number, answer)| (*number, answer.to_string()))
            .collect::<Vec<_>>();
        assert_eq!(parsed(text), expected, "input: {text:?}");
    }

    #[test]
    fn ranges_and_pairs_are_expanded() {
        let abcde: &[(u32, &str)] = &[(1, "A"), (2, "B"), (3, "C"), (4, "D"), (5, "E")];
        expect("1-5 ABCDE", abcde);
        expect("1-5: A B C D E", abcde);
        expect("Answers\n1\u{2013}5\nA\nB\nC\nD\nE", abcde);
        expect("23&24 B D", &[(23, "B"), (24, "D")]);
        expect("22 cat\n23/24 B, D (in either order)", &[(22, "cat"), (23, "B"), (24, "D")]);
        expect("23 and 24 B D", &[(23, "B"), (24, "D")]);
        // Not enough letters: nothing is guessed for either number.
        expect("22 x\n23&24 B", &[(22, "x")]);
    }

    #[test]
    fn delimited_numbers_and_skipped_numbers_split_answers() {
        expect("1.B 2.C", &[(1, "B"), (2, "C")]);
        expect("1\u{3001}B 2\u{3001}C", &[(1, "B"), (2, "C")]);
        expect("1 TRUE 3 FALSE", &[(1, "TRUE"), (3, "FALSE")]);
        expect(
            "1 TRUE 14 vii\n2 FALSE 15 ii",
            &[(1, "TRUE"), (2, "FALSE"), (14, "vii"), (15, "ii")],
        );
        expect("1 TRUE 14 vii 2 FALSE", &[(1, "TRUE"), (2, "FALSE"), (14, "vii")]);
        expect("1\nTRUE\n2\nNOT GIVEN", &[(1, "TRUE"), (2, "NOT GIVEN")]);
    }

    #[test]
    fn numbers_inside_answers_stay_with_their_question() {
        expect("1 20 miles 2 1990 3 3 weeks", &[(1, "20 miles"), (2, "1990"), (3, "3 weeks")]);
        expect("11 Room 12 12 cash", &[(11, "Room 12"), (12, "cash")]);
        expect("12 1,500\n13 24/7", &[(12, "1,500"), (13, "24/7")]);
        expect("3 about 4 weeks 4 cash", &[(3, "about 4 weeks"), (4, "cash")]);
    }

    #[test]
    fn footers_are_not_absorbed_into_the_last_answer() {
        expect("39 river\n40 bridge\n\u{5173}\u{6ce8}\u{516c}\u{4f17}\u{53f7}IELTS", &[(39, "river"), (40, "bridge")]);
        expect("40 bridge \u{516c}\u{4f17}\u{53f7}: abc", &[(40, "bridge")]);
        expect("40 bridge\nPage 7\nIELTS Practice Tests 12", &[(40, "bridge")]);
        expect("40 a large number\nof birds", &[(40, "a large number of birds")]);
    }

    #[test]
    fn several_tests_keep_the_first_set_and_report_the_conflict() {
        let key = parse_answer_key_text("Test 1\n1 A\n2 B\nTest 2\n1 C\n2 B");
        assert_eq!(key.entries[&1], "A");
        assert_eq!(key.conflicts.into_iter().collect::<Vec<_>>(), vec![1]);
        let merged = parse_answer_key_text("Passage 1\n1 A\nPassage 2\n14 B");
        assert_eq!(merged.entries.len(), 2);
        assert!(merged.conflicts.is_empty());
    }

    #[test]
    fn answer_section_covers_rows_split_from_the_heading() {
        let mut blocks = vec![
            json!({"text":"Questions 1-2 Do the following statements agree?"}),
            json!({"text":"1 The sea rose."}),
            json!({"text":"\u{53c2}\u{8003}\u{7b54}\u{6848}"}),
            json!({"text":"1"}),
            json!({"text":"TRUE"}),
            json!({"text":"2"}),
            json!({"text":"river bank"}),
            json!({"text":"READING PASSAGE 2"}),
            json!({"text":"Tea has been drunk for thousands of years and it is now the most popular drink in many countries around the world."}),
        ];
        mark_answer_section(&mut blocks);
        let marked = blocks
            .iter()
            .map(|block| block["roleHint"] == "answer")
            .collect::<Vec<_>>();
        assert_eq!(marked, vec![false, false, true, true, true, true, true, false, false]);
    }

    #[test]
    fn answer_section_keeps_full_width_numbered_rows() {
        let mut blocks = ["参考答案", "1-4 TRUE, NOT GIVEN, TRUE, FALSE", "5．surveyor", "6．pollination"]
            .map(|text| json!({"text": text}))
            .to_vec();
        mark_answer_section(&mut blocks);
        assert!(blocks.iter().all(|block| block["roleHint"] == "answer"));
    }

    #[test]
    fn blank_rows_after_a_key_are_not_answers() {
        let mut blocks = ["Answers 1 A 2 C", "6 ___ 7 ___ 8 ___"]
            .map(|text| json!({"text": text}))
            .to_vec();
        mark_answer_section(&mut blocks);
        assert!(blocks[1]["roleHint"] != "answer");
    }

    #[test]
    fn table_and_column_key_layouts_are_read_by_row() {
        let cell = |text: &str, x: f64, y: f64| {
            json!({"text": text, "pageIndex": 4, "bbox": [x, y, x + 60.0, y + 10.0]})
        };
        let blocks = [
            cell("Answer Key", 40.0, 700.0),
            cell("1 glacier", 40.0, 680.0),
            cell("2 basalt", 40.0, 660.0),
            cell("3 delta", 40.0, 640.0),
            cell("4 ochre", 180.0, 680.0),
            cell("5 flint", 180.0, 660.0),
            cell("6 amber", 180.0, 640.0),
            cell("7 quartz", 320.0, 680.0),
            cell("8 & C, E", 320.0, 660.0),
            cell("9", 320.0, 646.0),
        ];
        let key = parse_answer_key_text(&answer_text_from_blocks(&blocks));
        let got = key.entries.values().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(
            got,
            ["glacier", "basalt", "delta", "ochre", "flint", "amber", "quartz", "C", "E"]
        );
        expect("21 x\n22 & B, D\n23", &[(21, "x"), (22, "B"), (23, "D")]);
    }

    #[test]
    fn listed_hyphenated_prefixed_and_full_width_keys() {
        let all: &[(u32, &str)] = &[(14, "B"), (15, "D"), (16, "F")];
        expect("14, 15, 16 B D F (in any order)", all);
        expect("14, 15 and 16: B, D, F", all);
        expect("Question 14: B\nQuestion 15: D\nQ16 F", all);
        expect("14-B 15-D\n16-F", all);
        expect("14\u{2014}16\u{ff1a}BDF", all);
        expect("\u{ff11}\u{ff14}\u{ff0e} B\u{3000}\u{3000}15. D 16. F", all);
        expect("7 4-wheel drive 8 12 / twelve", &[(7, "4-wheel drive"), (8, "12 / twelve")]);
        assert_eq!(expand_text_alternatives("12 / twelve"), ["12", "twelve"]);
        assert_eq!(
            expand_text_alternatives("(the) harbour (wall)"),
            ["the harbour wall", "the harbour", "harbour wall", "harbour"]
        );
    }

    #[test]
    fn instructions_mentioning_answers_are_not_an_answer_section() {
        for text in [
            "Write your answers in boxes 1-5 on your answer sheet.",
            "answers in boxes 1-5 on your answer sheet.",
            "Key",
            "Key findings of the study",
        ] {
            let mut blocks = vec![
                json!({"text": text}),
                json!({"text":"1 The sea rose."}),
            ];
            mark_answer_section(&mut blocks);
            assert!(blocks.iter().all(|block| block["roleHint"] != "answer"), "{text}");
        }
    }

    #[test]
    fn abbreviated_truth_answers_use_the_groups_fixed_set() {
        let tfng = ["TRUE", "FALSE", "NOT GIVEN"].map(String::from);
        let ynng = ["YES", "NO", "NOT GIVEN"].map(String::from);
        let label = |raw: &str, set: &[String]| {
            let answers = Map::from_iter([("q1".to_string(), json!(raw))]);
            answer_value_for_slot_with_option_labels(&answers, "q1", 1, set)
        };
        for (raw, set, expected) in [
            ("T", &tfng, "TRUE"),
            ("f", &tfng, "FALSE"),
            ("NG", &tfng, "NOT GIVEN"),
            ("NOTGIVEN", &ynng, "NOT GIVEN"),
            ("Not Given", &ynng, "NOT GIVEN"),
            ("Y", &ynng, "YES"),
            ("N", &ynng, "NO"),
            ("\u{5bf9}", &tfng, "TRUE"),
            ("\u{9519}", &ynng, "NO"),
            ("\u{672a}\u{63d0}\u{53ca}", &tfng, "NOT GIVEN"),
        ] {
            assert_eq!(label(raw, set)["labels"], json!([expected]), "{raw}");
        }
        // `N` in a TRUE/FALSE group is ambiguous and stays visibly out of bank.
        assert_eq!(label("N", &tfng)["labels"], json!(["N"]));
    }

    #[test]
    fn printed_alternatives_become_separate_accepted_values() {
        let values = |raw: &str| expand_text_alternatives(raw);
        assert_eq!(values("colour/color"), ["colour", "color"]);
        assert_eq!(values("(the) library"), ["the library", "library"]);
        assert_eq!(values("book(s)"), ["books", "book"]);
        assert_eq!(values("bus or train"), ["bus", "train"]);
        assert_eq!(values("car park / parking lot"), ["car park", "parking lot"]);
        for literal in ["24/7", "km/h", "12/5", "and/or", "more or less", "(1990)"] {
            assert_eq!(values(literal), [literal]);
        }
    }

    fn section(lines: &[&str]) -> Vec<bool> {
        let mut blocks = lines
            .iter()
            .map(|text| json!({ "text": text }))
            .collect::<Vec<_>>();
        mark_answer_section(&mut blocks);
        blocks.iter().map(|block| block["roleHint"] == "answer").collect()
    }

    #[test]
    fn separators_labels_and_order_notes_are_not_part_of_answers() {
        expect("4 – B\n5 = C\n6 -> vii", &[(4, "B"), (5, "C"), (6, "vii")]);
        expect("判断：1. T\u{3000}2. NG", &[(1, "T"), (2, "NG")]);
        expect(
            "7&8 B / D (order does not matter)",
            &[(7, "B"), (8, "D")],
        );
        expect("9&10 C, E (顺序不限)", &[(9, "C"), (10, "E")]);
    }

    #[test]
    fn number_rows_above_value_rows_are_read_as_grids() {
        expect(
            "1 2 3\nNOT GIVEN FALSE harbour\n4 5 6\ncedar (made of) glass\nwool",
            &[
                (1, "NOT GIVEN"),
                (2, "FALSE"),
                (3, "harbour"),
                (4, "cedar"),
                (5, "(made of) wool"),
                (6, "glass"),
            ],
        );
        // Cells that do not match their numbers are not guessed.
        expect("1 2 3\nred kite two owls", &[]);
    }

    #[test]
    fn a_pair_beside_the_other_column_starts_its_own_answer() {
        expect(
            "5&6 A, B  11 dew\n7&8 C, D  12 frost\n9 hail  13 sleet\n10 mist  14 snow",
            &[
                (5, "A"), (6, "B"), (7, "C"), (8, "D"), (9, "hail"), (10, "mist"),
                (11, "dew"), (12, "frost"), (13, "sleet"), (14, "snow"),
            ],
        );
    }

    #[test]
    fn a_trailing_key_needs_no_known_heading() {
        let paper = [
            "Questions 1-3",
            "1 The ferry left at ______",
            "2 The captain was called ______",
            "3 The cargo was ______",
        ];
        for key in [
            &["Model responses", "1 noon", "2 Ibarra", "3 timber"][..],
            &["1 – noon", "2 – Ibarra", "3 – timber"],
            &["Here are the solutions", "1 2 3", "noon Ibarra timber"],
        ] {
            let lines = paper.iter().chain(key).copied().collect::<Vec<_>>();
            let marked = section(&lines);
            assert!(!marked[..4].contains(&true), "{lines:?}");
            assert!(marked[lines.len() - 2..].iter().all(|answer| *answer), "{lines:?}");
        }
    }

    #[test]
    fn trailing_questions_are_never_taken_for_a_key() {
        for lines in [
            // A list whose numbers were only announced as a range.
            &["Questions 1-3", "1 Paragraph A", "2 Paragraph B", "3 Paragraph C"][..],
            &["Questions 1-3", "Name the items.", "1 compass", "2 sextant", "3 anchor"],
            // Items that reuse numbers of earlier numbered notes, with gaps.
            &["1 Arrive early", "2 Bring boots", "3 Sign in", "1 ______", "2 ______", "3 ______"],
            // Options and short questions.
            &["Questions 4-6", "4 Where is it", "A north", "B south", "5 Who came", "6 What fell"],
            // Numbered notes after the questions, written as sentences.
            &[
                "1 ______ rose", "2 ______ fell", "3 ______ sank",
                "1 This refers to the first of the two voyages made",
                "2 The spelling follows the harbour records of that period",
                "3 Dates are given in the old calendar used at sea",
            ],
        ] {
            assert!(!section(lines).contains(&true), "{lines:?}");
        }
    }
}

