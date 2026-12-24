//! Public recognition benchmark for the LOCAL RULE ENGINE (no AI, no network).
//!
//! Fixtures and expectations live in `fixtures/rule-benchmark/` and are produced by
//! `scripts/recognition/generate-rule-benchmark.py` (original text, real IELTS
//! instruction wording and layouts). Each case follows the product path:
//! batch import -> `run_auto_pipeline_core` (localOnly, editableDraft) -> initial
//! canonical seeding (as the scheduler does) -> the authoring V2 session the editor
//! loads. Only that document is scored.
//!
//! Run:   cargo test --manifest-path src-tauri/Cargo.toml --lib rule_benchmark -- --nocapture
//! Env:   RULE_BENCH_ONLY=substr   run matching cases only, dump recognised groups,
//!                                 floors are NOT asserted
//!        RULE_BENCH_OUT=prefix    write results to prefix.<set>.json
//!        RULE_BENCH_DUMP=dir      write each case's authoring V2, V1 draft and
//!                                 parser blocks as JSON
//!
//! The floors below equal the measured baseline. Raise them when the engine improves;
//! never lower them to hide a regression.

use crate::authoring_v2_commands::get_authoring_v2_core;
use crate::auto_pipeline::run_auto_pipeline_core;
use crate::library::migration::ensure_initial_canonical;
use crate::processing::commands::{import_files_at_root, ImportFileInput, ImportFilesInput};
use crate::util::ensure_app_dirs;
use crate::AutoPipelineInput;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use uuid::Uuid;

/// Minimum number of passing checks per dimension (current baseline).
const FLOORS: &[(&str, usize)] = &[
    ("answers", 248),
    ("group_found", 67),
    ("key_not_leaked", 38),
    ("no_spurious_groups", 42),
    ("noise_free", 1),
    ("option_labels", 27),
    ("passage_clean", 35),
    ("passage_text", 64),
    ("pipeline", 42),
    ("question_count", 67),
    ("question_text", 168),
    ("task_type", 67),
];

const HOLDOUT_FLOORS: &[(&str, usize)] = &[
    ("answers", 270),
    ("group_found", 56),
    ("key_not_leaked", 24),
    ("no_spurious_groups", 25),
    ("noise_free", 4),
    ("option_labels", 27),
    ("passage_clean", 22),
    ("passage_text", 54),
    ("pipeline", 25),
    ("question_count", 56),
    ("question_text", 302),
    ("task_type", 56),
];

/// Third set, first scored after the engine work was finished (57/201 answers);
/// it guided the structural inference that followed.
const BLIND2_FLOORS: &[(&str, usize)] = &[
    ("answers", 200),
    ("group_found", 43),
    ("key_not_leaked", 18),
    ("no_spurious_groups", 18),
    ("noise_free", 1),
    ("option_labels", 22),
    ("passage_clean", 13),
    ("passage_text", 30),
    ("pipeline", 18),
    ("question_count", 43),
    ("question_text", 217),
    ("task_type", 43),
];

/// Fourth set: scored once, never used to change the engine. Its misses are
/// known gaps, not accepted behaviour.
const BLIND3_FLOORS: &[(&str, usize)] = &[
    ("answers", 156),
    ("group_found", 38),
    ("key_not_leaked", 20),
    ("no_spurious_groups", 19),
    ("noise_free", 0),
    ("option_labels", 15),
    ("passage_clean", 16),
    ("passage_text", 41),
    ("pipeline", 24),
    ("question_count", 37),
    ("question_text", 193),
    ("task_type", 34),
];

#[derive(Deserialize)]
struct Manifest {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    file: String,
    modality: String,
    groups: Vec<ExpectedGroup>,
    #[serde(default)]
    answers: BTreeMap<String, Value>,
    #[serde(default)]
    snippets: Vec<String>,
    #[serde(default)]
    passage_snippets: Vec<String>,
    #[serde(default)]
    forbidden: Vec<String>,
    #[serde(default)]
    key_lines: Vec<String>,
    /// Import with the drawer's "split into passages" choice (its default when
    /// several passages are detected); the resulting items are scored together.
    #[serde(default)]
    split_passages: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedGroup {
    start: u32,
    end: u32,
    task_type: String,
    #[serde(default)]
    option_labels: Option<Vec<String>>,
}

#[derive(Default)]
struct Score {
    /// dimension -> (passed, total)
    dims: BTreeMap<&'static str, (usize, usize)>,
    misses: Vec<(&'static str, String)>,
    dump: String,
}

impl Score {
    fn check(&mut self, dim: &'static str, ok: bool, reason: impl FnOnce() -> String) {
        let entry = self.dims.entry(dim).or_default();
        entry.1 += 1;
        if ok {
            entry.0 += 1;
        } else {
            self.misses.push((dim, reason()));
        }
    }
}

struct Recognised {
    numbers: BTreeSet<u32>,
    task_type: String,
    labels: Vec<Vec<String>>,
}

fn collect_text(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => items.iter().for_each(|item| collect_text(item, out)),
        Value::Object(map) => {
            for (key, item) in map {
                match (key.as_str(), item) {
                    ("text", Value::String(text)) => out.push_str(text),
                    _ => collect_text(item, out),
                }
            }
        }
        _ => {}
    }
}

fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn flat(value: &Value) -> String {
    let mut out = String::new();
    collect_text(value, &mut out);
    squash(&out)
}

fn labels_of(options: Option<&Value>) -> Option<Vec<String>> {
    let labels: Vec<String> = options?
        .as_array()?
        .iter()
        .filter_map(|option| option["label"].as_str().map(str::to_string))
        .collect();
    (!labels.is_empty()).then_some(labels)
}

fn recognised_groups(doc: &Value) -> Vec<Recognised> {
    let slots = &doc["answerSlots"];
    doc["taskGroups"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|group| {
            let responses: Vec<&Value> = group["responseGroups"]
                .as_array()
                .into_iter()
                .flatten()
                .collect();
            let numbers = responses
                .iter()
                .flat_map(|r| r["slotIds"].as_array().into_iter().flatten())
                .filter_map(|id| slots[id.as_str()?]["questionNumber"].as_u64())
                .map(|n| n as u32)
                .collect();
            // The editor and the student runtime derive paragraph letters from
            // `paragraphMap` (paragraphOptionsV2.ts); no options are stored.
            let paragraph_letters = (group["taskType"] == "matching_information")
                .then(|| {
                    group
                        .get("benchParagraphMap")
                        .or_else(|| doc.pointer("/passage/paragraphMap"))?
                        .as_object()
                })
                .flatten()
                .map(|map| map.keys().cloned().collect::<BTreeSet<_>>())
                .filter(|letters| !letters.is_empty())
                .map(|letters| letters.into_iter().collect::<Vec<_>>());
            let labels = match labels_of(group.pointer("/optionBank/options")).or(paragraph_letters) {
                Some(bank) => vec![bank],
                None => responses
                    .iter()
                    .map(|r| labels_of(r.get("options")).unwrap_or_default())
                    .collect(),
            };
            Recognised {
                numbers,
                task_type: group["taskType"].as_str().unwrap_or("?").to_string(),
                labels,
            }
        })
        .collect()
}

/// Answer values recorded for one question number, upper-cased.
fn answer_for(doc: &Value, number: u32) -> Vec<String> {
    let Some(slots) = doc["answerSlots"].as_object() else {
        return Vec::new();
    };
    slots
        .iter()
        .filter(|(_, slot)| slot["questionNumber"].as_u64() == Some(number as u64))
        .flat_map(|(id, _)| {
            let answer = &doc["answerKey"][id];
            ["labels", "values"]
                .iter()
                .flat_map(|key| answer[*key].as_array().into_iter().flatten())
                .filter_map(|v| v.as_str().map(|s| s.trim().to_uppercase()))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn score_document(case: &Case, doc: &Value, score: &mut Score) {
    let groups = recognised_groups(doc);
    for expected in &case.groups {
        let range = format!("Q{}-{}", expected.start, expected.end);
        let want: BTreeSet<u32> = (expected.start..=expected.end).collect();
        // "Found" = one recognised group mostly coincides with the expected range
        // (overlap / union > 1/2), so a catch-all group does not count.
        let best = groups
            .iter()
            .max_by_key(|g| g.numbers.intersection(&want).count())
            .filter(|g| g.numbers.intersection(&want).count() * 2 > g.numbers.union(&want).count());
        score.check("group_found", best.is_some(), || {
            format!("{range} not found")
        });
        score.check(
            "task_type",
            best.is_some_and(|g| g.task_type == expected.task_type),
            || {
                format!(
                    "{range} expected {} got {}",
                    expected.task_type,
                    best.map_or("<none>", |g| g.task_type.as_str())
                )
            },
        );
        score.check(
            "question_count",
            best.is_some_and(|g| g.numbers == want),
            || format!("{range} got numbers {:?}", best.map(|g| &g.numbers)),
        );
        if let Some(labels) = &expected.option_labels {
            let norm = |l: &[String]| l.iter().map(|s| s.to_uppercase()).collect::<Vec<_>>();
            let ok = best.is_some_and(|g| {
                !g.labels.is_empty() && g.labels.iter().all(|l| norm(l) == norm(labels))
            });
            score.check("option_labels", ok, || {
                format!(
                    "{range} expected {labels:?} got {:?}",
                    best.map(|g| &g.labels)
                )
            });
        }
    }
    for (question, expected) in &case.answers {
        let numbers: Vec<u32> = question.split('&').filter_map(|n| n.parse().ok()).collect();
        let want: BTreeSet<String> = match expected {
            Value::Array(items) => items
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_uppercase)
                .collect(),
            other => other.as_str().map(str::to_uppercase).into_iter().collect(),
        };
        let got: BTreeSet<String> = numbers.iter().flat_map(|n| answer_for(doc, *n)).collect();
        for number in &numbers {
            score.check("answers", got == want, || {
                format!("Q{number} expected {want:?} got {got:?}")
            });
        }
    }
    let questions = flat(&doc["taskGroups"]);
    let passage = flat(&doc["passage"]);
    for snippet in &case.snippets {
        score.check(
            "question_text",
            questions.contains(&squash(snippet)),
            || format!("missing from questions: {snippet:?}"),
        );
    }
    if !case.passage_snippets.is_empty() {
        for snippet in &case.passage_snippets {
            score.check("passage_text", passage.contains(&squash(snippet)), || {
                format!("missing from passage: {snippet:?}")
            });
        }
        let leaked: Vec<&String> = case
            .snippets
            .iter()
            .filter(|s| s.chars().count() > 18 && passage.contains(&squash(s)))
            .collect();
        let markers: Vec<&str> = ["AnswerKey", "参考答案", "Questions1", "NOTGIVENifthere"]
            .into_iter()
            .filter(|m| passage.contains(m))
            .collect();
        score.check(
            "passage_clean",
            !passage.is_empty() && leaked.is_empty() && markers.is_empty(),
            || {
                format!(
                    "question/answer material in passage: {markers:?} {leaked:?} (len {})",
                    passage.len()
                )
            },
        );
    }
    if !case.forbidden.is_empty() {
        let leaked: Vec<&String> = case
            .forbidden
            .iter()
            .filter(|f| passage.contains(&squash(f)) || questions.contains(&squash(f)))
            .collect();
        score.check(
            "noise_free",
            !questions.is_empty() && leaked.is_empty(),
            || format!("noise survived: {leaked:?}"),
        );
    }
    if !case.key_lines.is_empty() {
        // Answer-key lines must never end up in student-visible text. Adjacent
        // pairs are searched so that short entries cannot match by accident.
        let lines: Vec<String> = case.key_lines.iter().map(|l| squash(l)).collect();
        let needles: Vec<String> = if lines.len() == 1 {
            lines
        } else {
            lines.windows(2).map(|w| w.concat()).collect()
        };
        let in_questions = needles.iter().any(|n| questions.contains(n));
        let in_passage = needles.iter().any(|n| passage.contains(n));
        // An empty document proves nothing, so it does not pass.
        let produced = !questions.is_empty();
        score.check(
            "key_not_leaked",
            produced && !in_questions && !in_passage,
            || format!("answer key shown in questions={in_questions} passage={in_passage}"),
        );
    }
    let spurious: Vec<String> = groups
        .iter()
        .filter(|g| {
            !case
                .groups
                .iter()
                .any(|e| g.numbers == (e.start..=e.end).collect::<BTreeSet<_>>())
        })
        .map(|g| format!("{} {:?}", g.task_type, g.numbers))
        .collect();
    score.check(
        "no_spurious_groups",
        !groups.is_empty() && spurious.is_empty(),
        || format!("unexpected: {spurious:?}"),
    );
}

fn dump_document(doc: &Value) -> String {
    let mut out = String::new();
    for (index, group) in recognised_groups(doc).iter().enumerate() {
        out += &format!(
            "    group {index}: {} numbers={:?} options={:?}\n",
            group.task_type, group.numbers, group.labels
        );
        for number in &group.numbers {
            out += &format!("      answer {number}: {:?}\n", answer_for(doc, *number));
        }
        let text: String = flat(&doc["taskGroups"][index]).chars().take(600).collect();
        out += &format!("      text: {text}\n");
    }
    let passage: String = flat(&doc["passage"]).chars().take(400).collect();
    out += &format!("    passage: {passage}\n");
    out
}

/// The product path for one file, returning the authoring document the editor shows.
fn recognise(root: &Path, fixture: &Path, case: &Case) -> Result<Value, String> {
    ensure_app_dirs(root)?;
    let name = fixture.file_name().unwrap().to_string_lossy().to_string();
    let imported = import_files_at_root(
        root,
        ImportFilesInput {
            files: vec![ImportFileInput {
                path: fixture.to_string_lossy().to_string(),
                name,
                size_bytes: fs::metadata(fixture).map_err(|e| e.to_string())?.len(),
                title_hint: None,
                answer_files: Vec::new(),
                split_passages: case.split_passages,
            }],
            cloud_enabled: Some(false),
            cloud_profile_id: None,
            modality: Some(case.modality.clone()),
            cloud_token_budget: None,
            pipeline_mode: None,
        },
    )?;
    if imported.created.is_empty() {
        return Err("import rejected the file".to_string());
    }
    let mut merged: Option<Value> = None;
    for item in &imported.created {
        let doc = recognise_item(root, fixture, &item.item_id)?;
        match merged.as_mut() {
            None => merged = Some(doc),
            Some(all) => merge_documents(all, doc),
        }
    }
    merged.ok_or_else(|| "no document".to_string())
}

/// Scores a split import as one paper: groups and slots are concatenated.
fn keep_paragraph_map(doc: &mut Value) {
    let map = doc.pointer("/passage/paragraphMap").cloned().unwrap_or(Value::Null);
    for group in doc["taskGroups"].as_array_mut().into_iter().flatten() {
        if group.get("benchParagraphMap").is_none() {
            group["benchParagraphMap"] = map.clone();
        }
    }
}

fn merge_documents(all: &mut Value, mut part: Value) {
    keep_paragraph_map(all);
    keep_paragraph_map(&mut part);
    if let (Some(a), Some(b)) = (
        all["taskGroups"].as_array_mut(),
        part["taskGroups"].as_array(),
    ) {
        a.extend(b.iter().cloned());
    }
    for key in ["answerSlots", "answerKey"] {
        if let (Some(a), Some(b)) = (all[key].as_object_mut(), part[key].as_object()) {
            a.extend(b.clone());
        }
    }
    let first = all["passage"].take();
    all["passage"] = json!([first, part["passage"]]);
}

fn recognise_item(root: &Path, fixture: &Path, job_id: &str) -> Result<Value, String> {
    run_auto_pipeline_core(
        root,
        job_id,
        Some(AutoPipelineInput {
            profile_id: None,
            confidence_threshold: Some(0.85),
            parse_mode: None,
            execution_mode: Some("localOnly".to_string()),
            target: Some("editableDraft".to_string()),
            allow_overwrite: Some(true),
        }),
    )?;
    if !ensure_initial_canonical(root, job_id)? {
        let error = fs::read_to_string(
            crate::util::job_dir(root, job_id).join("authoring-v2-shadow.error.json"),
        )
        .unwrap_or_default();
        return Err(format!("no authoring draft produced {error}"));
    }
    if let Ok(dump_dir) = std::env::var("RULE_BENCH_DUMP") {
        let _ = fs::create_dir_all(&dump_dir);
        let job = crate::util::job_dir(root, job_id);
        let name = fixture.file_name().unwrap().to_string_lossy().to_string();
        let _ = fs::copy(
            job.join("authoring-ir.json"),
            Path::new(&dump_dir).join(format!("{name}.authoring-ir.json")),
        );
        // The pipeline cleans up its parser output, so parse again for the dump.
        let record = crate::job_store::load_job(root, job_id)?;
        if let Some(source) = crate::main_source_file(&record) {
            let _ = crate::parser::parse_source_document(
                &record,
                source,
                &job.join("uploads").join(&source.stored_name),
                &Path::new(&dump_dir).join(format!("{name}.document-ir.json")),
                "auto",
            );
        }
    }
    let mut session = get_authoring_v2_core(root, job_id)?;
    Ok(session["authoring"].take())
}

fn run_case(dir: &Path, case: &Case) -> Score {
    let mut score = Score::default();
    let root = std::env::temp_dir().join(format!("rule-bench-{}", Uuid::new_v4().simple()));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        recognise(&root, &dir.join(&case.file), case)
    }))
    .unwrap_or_else(|_| Err("pipeline panicked".to_string()));
    let doc = match outcome {
        Ok(doc) => {
            score.check("pipeline", true, String::new);
            doc
        }
        Err(error) => {
            score.check("pipeline", false, || error.chars().take(400).collect());
            // Every expectation still counts (as missed) against an empty document.
            json!({})
        }
    };
    score_document(case, &doc, &mut score);
    score.dump = dump_document(&doc);
    if let Ok(dump_dir) = std::env::var("RULE_BENCH_DUMP") {
        let _ = fs::create_dir_all(&dump_dir);
        let _ = fs::write(
            Path::new(&dump_dir).join(format!("{}.json", case.file)),
            serde_json::to_vec_pretty(&doc).unwrap(),
        );
    }
    let _ = fs::remove_dir_all(&root);
    score
}

#[test]
fn rule_engine_recognition_benchmark() {
    run_set("rule-benchmark", FLOORS);
}

/// Second set, written independently of the engine work
/// (`scripts/recognition/generate-rule-holdout.py`). It was blind when first
/// scored; it is a regression set now.
#[test]
fn rule_engine_recognition_holdout() {
    run_set("rule-holdout", HOLDOUT_FLOORS);
}

#[test]
fn rule_engine_recognition_blind2() {
    run_set("rule-blind2", BLIND2_FLOORS);
}

#[test]
fn rule_engine_recognition_blind3() {
    run_set("rule-blind3", BLIND3_FLOORS);
}

fn run_set(set: &str, floors: &[(&str, usize)]) {
    assert!(
        crate::pdf_geometry::pdfium_library_path().is_some(),
        "rule benchmark needs pdfium: run `npm run fetch:pdfium` or set EPIC8_PDFIUM_LIB"
    );
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../fixtures").join(set);
    let manifest: Manifest = serde_json::from_slice(
        &fs::read(dir.join("manifest.json")).expect("benchmark manifest.json"),
    )
    .expect("manifest must parse");
    let filter = std::env::var("RULE_BENCH_ONLY")
        .ok()
        .filter(|f| !f.is_empty());
    let cases: Vec<&Case> = manifest
        .cases
        .iter()
        .filter(|c| filter.as_ref().is_none_or(|f| c.file.contains(f.as_str())))
        .collect();
    assert!(!cases.is_empty(), "no benchmark case matches {filter:?}");

    let next = AtomicUsize::new(0);
    let results: Mutex<BTreeMap<usize, Score>> = Mutex::new(BTreeMap::new());
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get() * 3)
        .min(16);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::SeqCst);
                let Some(case) = cases.get(index) else { break };
                let score = run_case(&dir, case);
                results.lock().unwrap().insert(index, score);
            });
        }
    });
    let results = results.into_inner().unwrap();
    assert_eq!(results.len(), cases.len(), "every case must be scored");

    let dims: Vec<&str> = FLOORS.iter().map(|(d, _)| *d).collect();
    let mut totals: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut report = Vec::new();
    println!("\ncolumns: {}", dims.join(" | "));
    for (index, score) in &results {
        let case = cases[*index];
        let row: Vec<String> = dims
            .iter()
            .map(|d| {
                score
                    .dims
                    .get(d)
                    .map_or("-".into(), |(p, t)| format!("{p}/{t}"))
            })
            .collect();
        println!("{:<34} {}", case.file, row.join(" | "));
        for (dim, (passed, total)) in &score.dims {
            let entry = totals.entry(dim).or_default();
            entry.0 += passed;
            entry.1 += total;
        }
        for (dim, reason) in &score.misses {
            println!("    MISS [{dim}] {reason}");
        }
        if filter.is_some() {
            println!("{}", score.dump);
        }
        report.push(json!({
            "file": case.file,
            "dimensions": score.dims.iter().map(|(d, (p, t))| (d.to_string(), json!([p, t]))).collect::<serde_json::Map<_, _>>(),
            "misses": score.misses.iter().map(|(d, r)| json!({"dimension": d, "reason": r})).collect::<Vec<_>>(),
        }));
    }
    println!("\nTOTALS");
    for dim in &dims {
        let (passed, total) = totals.get(dim).copied().unwrap_or_default();
        let percent = if total == 0 {
            0.0
        } else {
            passed as f64 * 100.0 / total as f64
        };
        println!("  {dim:<20} {passed:>4}/{total:<4} {percent:>5.1}%");
    }
    if let Ok(out) = std::env::var("RULE_BENCH_OUT") {
        let out = format!("{out}.{set}.json");
        let summary: serde_json::Map<String, Value> = totals
            .iter()
            .map(|(d, (p, t))| (d.to_string(), json!([p, t])))
            .collect();
        fs::write(
            &out,
            serde_json::to_vec_pretty(&json!({"totals": summary, "cases": report})).unwrap(),
        )
        .expect("write RULE_BENCH_OUT");
    }
    if filter.is_some() {
        println!("RULE_BENCH_ONLY set: floors not asserted");
        return;
    }
    let regressions: Vec<String> = floors
        .iter()
        .filter_map(|(dim, floor)| {
            let passed = totals.get(dim).map_or(0, |v| v.0);
            (passed < *floor).then(|| format!("{dim}: {passed} < floor {floor}"))
        })
        .collect();
    assert!(
        regressions.is_empty(),
        "recognition regressed: {regressions:?}"
    );
}
