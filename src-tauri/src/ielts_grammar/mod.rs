//! Phase 4 IELTS grammar and reliability shadow layer.
//!
//! The parser in this module consumes V1 split/authoring evidence and, when
//! available, the Phase 2/3 physical shadow lines.  It never writes either V1
//! artifact and it never calls an LLM.  The result is a separately validated
//! `IeltsAuthoringIRV2` shadow artifact that can be compared and reviewed before
//! any future promotion decision.

mod anchors;
pub(crate) mod answer_key;
mod completion;
mod diagram;
mod evidence;
pub(crate) mod instruction_signature;
pub(crate) mod structure;
pub(crate) mod instruction_zone;
pub(crate) mod issue_codes;
// Listening part boundaries (SECTION/PART 1–4).
pub(crate) mod listening_draft;
#[allow(dead_code)]
pub(crate) mod listening_parts;
mod option_bank;
mod option_run;
mod prompt_assembler;
pub(crate) mod quality;
pub(crate) mod question_number;
pub(crate) mod reading;
#[cfg(test)]
mod real_pdf_acceptance;
pub(crate) mod source_coverage;

pub(crate) use quality::evaluate_quality;

use crate::artifact_store::write_canonical_json_atomic;
use crate::schema::ielts_authoring_v2::{ExamModalityV2, QuestionNumberExpressionV2, TaskTypeV2};
use crate::schema::task_presentation::{
    rule_for as task_presentation_rule_for, GroupGranularity, OptionReusePolicy, OptionSource,
};
use crate::schema::IeltsAuthoringIRV2;
use crate::{CommandResult, ImportJob, SourceFile};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::Path;

use anchors::{detect_question_anchors, QuestionAnchor};
use answer_key::{answer_key_from_v1, answer_value_for_slot};
use completion::{
    answer_slot_node, completion_blanks_from_shadow, completion_context_nodes_with_slots,
    completion_flowchart_node, completion_placeholder, completion_table_node,
    recover_completion_structure_with_blanks, CompletionStructureCandidate,
};
use diagram::diagram_candidate;
use evidence::{anchor_from_value, source_anchor_from_job};
pub(crate) use instruction_signature::{
    classify_instruction_task_type, option_reuse_for_instruction, task_type_from_kind_hint,
};
use instruction_signature::{infer_instruction_signature_with_structure, is_completion_task, task_type_label};
use instruction_zone::{
    collect_instruction_zone, normalize_instruction_text, semantic_lines_from_v1_document,
    semantic_lines_from_v2_shadow, SemanticLine,
};
use option_bank::{detect_completion_option_bank, detect_option_bank, option_bank_value};
use option_run::{detect_option_runs, option_run_value, run_matches_alphabet, OptionRun};
use prompt_assembler::assemble_prompt;
use question_number::{expand_expression, parse_question_expression};
use reading::{is_paper_section_header, visual_passage_lines};

pub(crate) const SHADOW_ARTIFACT_FILE: &str = "authoring-ir-v2.shadow.json";
pub(crate) const SHADOW_COMPARE_FILE: &str = "authoring-ir-v2.shadow.compare.json";
pub(crate) const SHADOW_ERROR_FILE: &str = "authoring-ir-v2.shadow.error.json";

#[cfg(test)]
std::thread_local! {
    static AUTHORING_BUILD_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn authoring_build_count_for_test() -> usize {
    AUTHORING_BUILD_COUNT.with(std::cell::Cell::get)
}

pub(crate) fn write_authoring_v2_shadow(
    job_dir: &Path,
    job: &ImportJob,
    v1_authoring: &Value,
    split: &Value,
    v1_document: Option<&Value>,
    physical_shadow: Option<&Value>,
    output_path: &Path,
) -> CommandResult<Value> {
    write_authoring_v2_shadow_for_modality(
        job_dir,
        job,
        v1_authoring,
        split,
        v1_document,
        physical_shadow,
        output_path,
        ExamModalityV2::Reading,
    )
}

/// Same writer, with the paper's modality supplied by the caller (library row).
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_authoring_v2_shadow_for_modality(
    job_dir: &Path,
    job: &ImportJob,
    v1_authoring: &Value,
    split: &Value,
    v1_document: Option<&Value>,
    physical_shadow: Option<&Value>,
    output_path: &Path,
    modality: ExamModalityV2,
) -> CommandResult<Value> {
    let value = build_authoring_v2_shadow_for_modality(
        job,
        v1_authoring,
        split,
        v1_document,
        physical_shadow,
        modality,
    )?;
    write_canonical_json_atomic(output_path, &value)?;
    let compare = build_shadow_compare(job, v1_authoring, &value, physical_shadow);
    write_canonical_json_atomic(&job_dir.join(SHADOW_COMPARE_FILE), &compare)?;
    Ok(value)
}

pub(crate) fn build_authoring_v2_shadow(
    job: &ImportJob,
    v1_authoring: &Value,
    split: &Value,
    v1_document: Option<&Value>,
    physical_shadow: Option<&Value>,
) -> CommandResult<Value> {
    build_authoring_v2_shadow_for_modality(
        job,
        v1_authoring,
        split,
        v1_document,
        physical_shadow,
        ExamModalityV2::Reading,
    )
}

/// Same draft builder, but the caller supplies the paper's modality.
///
/// Modality is **not** inferred here: the library row the user confirmed at import is
/// the authority (`processing::commands::queue_import` writes it), and the pipeline
/// reads it back before building the draft. A listening paper gets a `listening`
/// structure and no `passage`; everything else is shared with reading.
pub(crate) fn build_authoring_v2_shadow_for_modality(
    job: &ImportJob,
    v1_authoring: &Value,
    split: &Value,
    v1_document: Option<&Value>,
    physical_shadow: Option<&Value>,
    modality: ExamModalityV2,
) -> CommandResult<Value> {
    #[cfg(test)]
    AUTHORING_BUILD_COUNT.with(|count| count.set(count.get() + 1));
    let listening = modality == ExamModalityV2::Listening;
    let source = job
        .source_files
        .iter()
        .find(|source| source.role.eq_ignore_ascii_case("mainquestion"))
        .or_else(|| job.source_files.first());
    let source_file_id = source
        .map(|file| file.file_id.as_str())
        .unwrap_or("unknown-source");
    let source_hash = source.map(|file| file.sha256.as_str()).unwrap_or("unknown");
    let source_type = source.map(|file| file.file_type.as_str()).unwrap_or("txt");
    let source_document_id = physical_shadow
        .and_then(|value| value.get("documentId"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            v1_document
                .and_then(|value| value.get("documentId"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .unwrap_or_else(|| format!("document-{}", job.job_id));

    let physical_lines = physical_shadow
        .map(semantic_lines_from_v2_shadow)
        .unwrap_or_default();
    let v1_lines = semantic_lines_from_v1_document(v1_document);
    let fallback_lines = if !physical_lines.is_empty() {
        physical_lines.clone()
    } else {
        v1_lines.clone()
    };
    let assets = physical_shadow
        .and_then(|value| value.get("assets"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Answer blanks the source draws as page geometry rather than text.  A
    // listening form prints its blanks as short horizontal rules and the text
    // layer carries no underscore glyph at all, so a marker scan alone finds
    // no host line and the whole completion group recovers zero slots.  The
    // drawn rules are the only evidence those pages give; hand them to the
    // recovery step so it can close the gaps it could not see in the text.
    let completion_blanks = physical_shadow
        .map(completion_blanks_from_shadow)
        .unwrap_or_default();
    let page_number_block_ids = crate::authoring_pipeline::dynamic_document_blocks(v1_document)
        .into_iter()
        .filter(crate::authoring_pipeline::is_dynamic_page_number_block)
        .map(|block| crate::authoring_pipeline::dynamic_block_id(&block))
        .collect::<BTreeSet<_>>();
    let passage = if listening {
        Value::Null
    } else {
        build_passage(
            job,
            v1_authoring,
            split,
            &v1_lines,
            &fallback_lines,
            &physical_lines,
            &assets,
            source_file_id,
            source_hash,
            source_type,
            &page_number_block_ids,
        )
    };
    let passage_presentation_source = passage.clone();
    let mut task_groups = Vec::new();
    let mut answer_slots = Map::new();
    let answer_key_v1 = answer_key_from_v1(v1_authoring);
    for (index, candidate) in split
        .get("questionGroupCandidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let task_id = candidate
            .get("groupId")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("task-{}", index + 1));
        let mut group_lines = group_lines(
            candidate,
            &v1_lines,
            &fallback_lines,
            &physical_lines,
            job,
            source,
        );
        option_run::restore_option_grid_rows(&mut group_lines);
        let heading = candidate
            .get("heading")
            .and_then(Value::as_str)
            .unwrap_or("Questions");
        let instruction_text = candidate
            .get("instructionText")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(heading);
        let expression = parse_question_expression(heading)
            .or_else(|| parse_question_expression(instruction_text))
            .or_else(|| expression_from_candidate(candidate));
        let Some(expression) = expression else {
            task_groups.push(unresolved_task_group(
                &task_id,
                heading,
                source_anchor_from_job(
                    source_file_id,
                    source_hash,
                    source_type,
                    candidate_block_ids(candidate),
                    0,
                    None,
                ),
            ));
            continue;
        };
        let expected_numbers = expand_expression(&expression);
        let heading_index = group_lines
            .iter()
            .position(|line| {
                line.text
                    .to_ascii_lowercase()
                    .contains(&heading.to_ascii_lowercase())
            })
            .unwrap_or(0);
        let zone = collect_instruction_zone(&group_lines, heading_index, &expected_numbers);
        let zone_text = if zone.text.trim().is_empty() {
            normalize_instruction_text(instruction_text)
        } else {
            zone.text.clone()
        };
        let kind_hint = candidate.get("kindHint").and_then(Value::as_str);
        let structure = structure::infer_structured_task_type(
            &group_lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
            &expected_numbers,
            instruction_signature::declares_option_alphabet(&zone_text),
        );
        let mut signature_result = infer_instruction_signature_with_structure(
            &zone_text,
            &expression,
            kind_hint,
            structure,
            valid_anchors(&zone.source_anchors),
        );
        let task_type = signature_result.signature.task_type.clone();
        let task_type_name = task_type_label(&task_type);
        let presentation_rule = task_presentation_rule_for(&task_type, true);
        let allow_option_reuse = option_reuse_from_rule(
            presentation_rule.option_reuse_policy,
            signature_result.signature.allow_option_reuse,
            presentation_rule.option_reuse_default,
        );
        signature_result.signature.allow_option_reuse = Some(allow_option_reuse);
        let question_anchors = detect_question_anchors(&group_lines, &expected_numbers);
        let v1_group = find_v1_group(v1_authoring, &task_id);
        let option_runs = detect_option_runs(&group_lines);
        let option_source_is_bank = presentation_rule.option_source == OptionSource::OptionBank;
        let option_bank = detect_option_bank(
            &group_lines,
            &zone_text,
            Some(allow_option_reuse),
            option_source_is_bank && !is_completion_task(&task_type),
            signature_result.signature.option_alphabet.as_deref(),
        )
        .or_else(|| {
            (is_completion_task(&task_type) && option_source_is_bank).then(|| {
                detect_completion_option_bank(
                    &group_lines,
                    &zone_text,
                    Some(allow_option_reuse),
                    expected_numbers.len(),
                )
            })?
        });
        let task_source_anchors = group_source_anchors(
            &zone.source_anchors,
            &question_anchors,
            &group_lines,
            &physical_lines,
            source_file_id,
            source_hash,
            source_type,
        );
        let mut option_bank_value = option_bank
            .filter(|_| option_source_is_bank)
            .as_ref()
            .map(|bank| option_bank_value(bank, &task_id))
            .or_else(|| {
                fixed_response_option_bank(
                    &task_id,
                    &task_type,
                    &signature_result.signature,
                    candidate,
                    v1_group,
                    &group_lines,
                    &task_source_anchors,
                )
            })
            .or_else(|| {
                map_letter_bank(
                    &task_id,
                    &task_type,
                    signature_result.signature.option_alphabet.as_deref(),
                    &zone_text,
                    &task_source_anchors,
                )
            });
        if let Some(bank) = option_bank_value.as_mut() {
            bank["allowReuse"] = json!(allow_option_reuse);
        }
        let option_bank_ref = option_bank_value
            .as_ref()
            .and_then(|bank| bank.get("optionBankId"))
            .and_then(Value::as_str);
        let completion_structure = is_completion_task(&task_type).then(|| {
            recover_completion_structure_with_blanks(
                &task_type,
                &group_lines,
                &zone.line_ids,
                &expected_numbers,
                &completion_blanks,
            )
        });
        let structured_completion_slots = completion_structure
            .as_ref()
            .is_some_and(|structure| structure.closes_slots(&expected_numbers));
        let (responses, mut slots, used_answers) = build_responses_and_slots(
            &task_id,
            &task_type,
            &signature_result.signature,
            &expected_numbers,
            &question_anchors,
            &group_lines,
            candidate,
            v1_group,
            option_bank_ref,
            &option_runs,
            &answer_key_v1,
            &task_source_anchors,
            &passage_presentation_source,
            structured_completion_slots,
            completion_structure
                .as_ref()
                .map(|structure| &structure.slot_line_ids),
        );
        let instructions = vec![paragraph_node(
            &format!("{task_id}-instructions"),
            &zone_text,
            task_source_anchors.clone(),
            Vec::new(),
        )];
        let stimulus = completion_structure.as_ref().and_then(|structure| {
            build_stimulus(
                &task_id,
                &task_type,
                &group_lines,
                &zone,
                &expected_numbers,
                &assets,
                structure,
            )
        });
        rehost_structured_slots(&task_id, &task_type, &mut slots);
        // Recognition warnings are the draft's non-blocking record of how the
        // group was read.  A completion group whose blanks the paper never
        // numbered gets one here, so the slot's origin is part of the draft
        // instead of being silently indistinguishable from extraction.
        let mut recognition_warnings = zone
            .warnings
            .iter()
            .chain(signature_result.warnings.iter())
            .cloned()
            .collect::<Vec<_>>();
        if let Some(warning) = completion_structure
            .as_ref()
            .and_then(CompletionStructureCandidate::slot_order_inferred_warning)
        {
            recognition_warnings.push(warning);
        }
        let mut group = json!({
            "taskId": task_id,
            "displayRange": expression,
            "taskType": task_type_name,
            "instructions": instructions,
            "instructionSignature": serde_json::to_value(&signature_result.signature).map_err(|error| error.to_string())?,
            "recognitionWarnings": recognition_warnings,
            "responseGroups": responses,
            "sourceAnchors": task_source_anchors,
            "quality": {"score": 0.0, "sourceCoverage": 0.0, "hardFailures": []},
            "reviewState": "unreviewed"
        });
        if let Some(stimulus) = stimulus {
            group["stimulus"] = Value::Array(stimulus);
        }
        if let Some(bank) = option_bank_value {
            group["optionBank"] = bank;
        }
        // A continuation row may be folded into the preceding paragraph or
        // list item by the geometry-backed completion renderer. Resolve the
        // final paragraph host from the canonical stimulus tree after it has
        // been built, so the answer-slot contract remains valid even when a
        // physical row no longer has a one-to-one node id.
        align_inline_completion_slot_hosts(&group, &mut slots);
        for (slot_id, slot) in slots {
            answer_slots.insert(slot_id, slot);
        }
        let _ = used_answers;
        task_groups.push(group);
    }

    let mut answer_key_v2 = answer_slots_answer_key(&answer_slots, &answer_key_v1, &task_groups);
    align_answer_key_assignments(&mut answer_key_v2, &task_groups);
    // P4-T02/P4-T04: consume the local recognition graph. It is derived from the same
    // physical facts, and its §6.8/§6.11 hard closures are recorded on the document so
    // the Ready gate reads one recognition verdict instead of re-deriving it. The gate
    // is staged separately (`recognition_blockers_gate_enabled`), so recording the
    // verdict never changes publishability on its own.
    let recognition_blockers = crate::recognition::blocking_issues_from_physical(physical_shadow);
    let recognition_blocker_targets =
        crate::recognition::blocking_issue_targets_from_physical(physical_shadow);
    let mut authoring = json!({
        "schemaVersion": "IeltsAuthoringIRV2",
        "jobId": job.job_id,
        "exam": exam_value(job, source),
        "modality": if listening { "listening" } else { "reading" },
        "taskGroups": task_groups,
        "answerSlots": answer_slots,
        "answerKey": answer_key_v2,
        "assets": assets,
        "sourceDocumentId": source_document_id,
        "quality": {},
        "audit": {
            "revision": 0,
            "source": "auto_extract",
            "humanVerified": false,
            "llmUsed": false,
            "updatedAt": job.updated_at.to_rfc3339(),
            "notes": ["Phase 4 grammar shadow; V1 remains authoritative."]
        }
    });
    if listening {
        // A listening paper has sections, not a passage. Section boundaries and the
        // part -> task-group assignment come from the recognised lines, so the draft
        // carries the same structure the runtime contract will check.
        let draft = listening_draft::build_listening_structure(
            &fallback_lines,
            authoring["taskGroups"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .as_slice(),
            source_file_id,
            source_hash,
            source_type,
        );
        for warning in &draft.warnings {
            if let Some(notes) = authoring
                .pointer_mut("/audit/notes")
                .and_then(Value::as_array_mut)
            {
                notes.push(Value::String(warning.clone()));
            }
        }
        authoring["listening"] = draft.structure;
    } else {
        authoring["passage"] = passage;
        authoring["exam"]["category"] = json!(
            crate::library::part_detection::import_reading_category(
                job,
                &json!({
                    "sourceLines": fallback_lines.iter().map(|line| line.text.as_str()).collect::<Vec<_>>(),
                    "document": authoring,
                }),
            )
        );
    }
    if !recognition_blockers.is_empty() {
        authoring["recognitionBlockers"] = json!(recognition_blockers);
    }
    if !recognition_blocker_targets.is_empty() {
        authoring["recognitionBlockerTargets"] = json!(recognition_blocker_targets);
    }
    let quality = quality::evaluate_quality(&authoring, physical_shadow);
    authoring["quality"] = quality.clone();
    refresh_group_quality(&mut authoring);
    serde_json::from_value::<IeltsAuthoringIRV2>(authoring.clone())
        .map_err(|error| format!("authoring_ir_v2_shadow_schema_validation_failed:{error}"))?;
    Ok(authoring)
}

fn build_passage(
    job: &ImportJob,
    v1_authoring: &Value,
    split: &Value,
    v1_lines: &[SemanticLine],
    fallback_lines: &[SemanticLine],
    physical_lines: &[SemanticLine],
    assets: &[Value],
    source_file_id: &str,
    source_hash: &str,
    source_type: &str,
    page_number_block_ids: &BTreeSet<String>,
) -> Value {
    let candidate = split
        .get("passageCandidates")
        .and_then(Value::as_array)
        .and_then(|items| items.first());
    let range = candidate
        .and_then(|value| value.get("range"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let range_ids = range.iter().cloned().collect::<BTreeSet<_>>();
    let passage_pages = v1_lines
        .iter()
        .filter(|line| range_ids.contains(&line.id))
        .map(|line| line.page_index)
        .collect::<BTreeSet<_>>();
    let question_pages = split
        .get("questionGroupCandidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|candidate| {
            candidate
                .get("sectionEvidence")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|evidence| evidence.get("pageIndex").and_then(Value::as_i64))
                .map(|page| if page > 0 { page - 1 } else { page } as i64)
                .filter_map(|page| i32::try_from(page).ok())
        })
        .collect::<BTreeSet<_>>();
    let mut passage_lines = v1_lines
        .iter()
        .filter(|line| {
            !page_number_block_ids.contains(&line.id)
                && !crate::authoring_pipeline::is_dynamic_passage_preamble_text(&line.text)
                && (range_ids.contains(&line.id)
                    || (passage_pages.contains(&line.page_index)
                        && !question_pages.contains(&line.page_index)))
        })
        .filter_map(|line| {
            let mut line = line.clone();
            if !range_ids.contains(&line.id) {
                line.text = trim_passage_preamble(&line.text);
            }
            (!line.text.trim().is_empty()).then_some(line)
        })
        .collect::<Vec<_>>();
    passage_lines.retain(|line| {
        !is_paper_section_header(&normalize_instruction_text(&line.text).to_ascii_lowercase())
    });
    if passage_lines.is_empty() {
        passage_lines = v1_authoring
            .pointer("/passage/htmlBlocks")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|block| {
                let text = block
                    .get("html")
                    .and_then(Value::as_str)
                    .map(strip_html)
                    .filter(|text| !text.is_empty())?;
                let id = block
                    .get("blockId")
                    .and_then(Value::as_str)
                    .unwrap_or("passage-block")
                    .to_string();
                Some(SemanticLine {
                    id: id.clone(),
                    text,
                    source_anchor: source_anchor_from_job(
                        source_file_id,
                        source_hash,
                        source_type,
                        vec![id],
                        0,
                        None,
                    ),
                    page_index: 0,
                    order: 0,
                    role: "passage".to_string(),
                    bbox: None,
                })
            })
            .collect();
    }
    if passage_lines.is_empty() {
        passage_lines = visual_passage_lines(fallback_lines);
    }
    rebind_lines_to_physical(&mut passage_lines, physical_lines);
    let recover_pdf_layout = source_type == "pdf" && !physical_lines.is_empty();
    if recover_pdf_layout && !reading::has_source_paragraph_markers(&passage_lines) {
        passage_lines = passage_physical_lines(&passage_lines, physical_lines);
    }
    let title = candidate
        .and_then(|value| value.get("title"))
        .and_then(Value::as_str)
        .unwrap_or(&job.title);
    let title = if crate::authoring_pipeline::is_dynamic_passage_preamble_text(title) {
        &job.title
    } else {
        title
    };
    let anchors = passage_lines
        .iter()
        .map(|line| line.source_anchor.clone())
        .collect::<Vec<_>>();
    let mut anchors = anchors;
    let passage_pages = passage_lines
        .iter()
        .map(|line| line.page_index)
        .collect::<std::collections::BTreeSet<_>>();
    anchors.extend(physical_span_anchors(&anchors, physical_lines));
    anchors.extend(passage_preamble_anchors(physical_lines, &passage_pages));
    let anchors = valid_anchors(&anchors);
    let mut content = reading::passage_nodes_with_layout(
        title,
        &passage_lines,
        anchors.clone(),
        recover_pdf_layout,
    );
    // The physical shadow can contain only passage pages. The recovered local
    // instruction zones remain source evidence even when those pages are absent.
    let mut instruction_parts = fallback_lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>();
    instruction_parts.extend(
        v1_authoring
            .get("groups")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .flat_map(|group| {
                group
                    .get("instruction")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
            })
            .filter_map(Value::as_str),
    );
    for group in split
        .get("questionGroupCandidates")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(text) = group.get("instructionText").and_then(Value::as_str) {
            instruction_parts.push(text);
        }
        instruction_parts.extend(
            group
                .get("sectionEvidence")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|evidence| evidence.get("textPreview").and_then(Value::as_str)),
        );
    }
    let instructions = instruction_parts.join(" ");
    reading::derive_declared_paragraph_labels(&mut content, &instructions);
    let paragraph_map = reading::paragraph_map_from_nodes(&content);
    for asset in assets.iter().filter(|asset| {
        asset.get("kind").and_then(Value::as_str) == Some("raster_image")
            && asset.get("extractionMode").and_then(Value::as_str) == Some("embedded")
            && asset
                .pointer("/sourceAnchor/pageIndex")
                .and_then(Value::as_u64)
                .is_some_and(|page| {
                    i32::try_from(page)
                        .ok()
                        .is_some_and(|page| passage_pages.contains(&page))
                })
    }) {
        let Some(asset_id) = asset.get("assetId").and_then(Value::as_str) else {
            continue;
        };
        let Some(source_anchor) = asset.get("sourceAnchor").cloned() else {
            continue;
        };
        content.push(json!({
            "type": "image",
            "id": format!("passage-image-{asset_id}"),
            "sourceAnchors": [source_anchor],
            "provenanceStatus": "source",
            "assetId": asset_id,
            "altText": asset.get("altText").and_then(Value::as_str).unwrap_or("Passage image"),
            "display": {}
        }));
    }
    json!({
        "title": title,
        "content": content,
        "paragraphMap": paragraph_map,
        "sourceAnchors": anchors
    })
}

fn trim_passage_preamble(text: &str) -> String {
    let normalized = normalize_instruction_text(text);
    let lower = normalized.to_ascii_lowercase();
    if !lower.starts_with("you should spend about") {
        return normalized;
    }
    lower
        .find("below")
        .and_then(|index| normalized.get(index + "below".len()..))
        .map(str::trim)
        .filter(|suffix| !suffix.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn group_lines(
    candidate: &Value,
    v1_lines: &[SemanticLine],
    fallback_lines: &[SemanticLine],
    physical_lines: &[SemanticLine],
    job: &ImportJob,
    source: Option<&SourceFile>,
) -> Vec<SemanticLine> {
    let block_ids = candidate_block_ids(candidate);
    // Section evidence carries a *preview* of the block text —
    // `dynamic_block_text_preview` (authoring_pipeline.rs) cuts it at 120
    // characters.  Chili group-1's TFNG legend block is 145 characters, so
    // the preview ends mid-sentence at "NOT GIVEN if there " and every
    // downstream text (instructions, signature matching) inherited the cut.
    // The parsed v1 document holds the full block text for the same block
    // id, so prefer it and keep the preview as fallback only.
    let full_v1_text_by_id = v1_lines
        .iter()
        .map(|line| (line.id.as_str(), line.text.as_str()))
        .collect::<std::collections::BTreeMap<&str, &str>>();
    let mut lines = candidate
        .get("sectionEvidence")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|evidence| {
            let id = evidence
                .get("blockId")
                .and_then(Value::as_str)
                .unwrap_or("evidence")
                .to_string();
            let text = full_v1_text_by_id
                .get(id.as_str())
                .map(|text| (*text).to_string())
                .or_else(|| {
                    evidence
                        .get("textPreview")
                        .and_then(Value::as_str)
                        .map(normalize_instruction_text)
                })
                .filter(|text| !text.is_empty())?;
            let page_index = evidence
                .get("pageIndex")
                .and_then(Value::as_i64)
                .map(|value| if value > 0 { value - 1 } else { value })
                .unwrap_or(0) as i32;
            let bbox = evidence
                .get("bbox")
                .and_then(Value::as_array)
                .filter(|items| items.len() == 4)
                .map(|items| {
                    [
                        items[0].as_f64().unwrap_or(0.0),
                        items[1].as_f64().unwrap_or(0.0),
                        items[2].as_f64().unwrap_or(0.0),
                        items[3].as_f64().unwrap_or(0.0),
                    ]
                });
            Some(SemanticLine {
                id: id.clone(),
                text,
                source_anchor: source_anchor_from_job(
                    source
                        .map(|file| file.file_id.as_str())
                        .unwrap_or("unknown-source"),
                    source.map(|file| file.sha256.as_str()).unwrap_or("unknown"),
                    source.map(|file| file.file_type.as_str()).unwrap_or("txt"),
                    vec![id],
                    page_index,
                    bbox,
                ),
                page_index,
                order: 0,
                role: "question".to_string(),
                bbox,
            })
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        lines = v1_lines
            .iter()
            .filter(|line| block_ids.contains(&line.id))
            .cloned()
            .collect();
    }
    if lines.is_empty() {
        lines = fallback_lines.to_vec();
    }
    rebind_lines_to_physical(&mut lines, physical_lines);
    for (index, line) in lines.iter_mut().enumerate() {
        line.order = index;
    }
    let _ = job;
    lines
}

fn rebind_lines_to_physical(lines: &mut [SemanticLine], physical_lines: &[SemanticLine]) {
    if physical_lines.is_empty() {
        return;
    }
    for line in lines {
        let key = physical_text_key(&line.text);
        if key.is_empty() {
            continue;
        }
        let page_lines = physical_lines
            .iter()
            .filter(|candidate| candidate.page_index == line.page_index)
            .filter(|candidate| !physical_text_key(&candidate.text).is_empty())
            .collect::<Vec<_>>();
        let mut matches = Vec::<Vec<&SemanticLine>>::new();
        for start in 0..page_lines.len() {
            let mut candidate_key = String::new();
            for end in start..page_lines.len() {
                candidate_key.push_str(&physical_text_key(&page_lines[end].text));
                if candidate_key == key {
                    matches.push(page_lines[start..=end].to_vec());
                    break;
                }
                if candidate_key.len() >= key.len() {
                    break;
                }
            }
        }
        let matched: Vec<&SemanticLine> = if let [matched] = matches.as_slice() {
            matched.clone()
        } else if let Some(bbox) = line.bbox {
            let overlapping = page_lines
                .iter()
                .filter(|candidate| {
                    candidate.bbox.is_some_and(|candidate_bbox| {
                        bbox_intersects(bbox, candidate_bbox)
                            || bbox_contains_center(bbox, candidate_bbox)
                    })
                })
                .copied()
                .collect::<Vec<_>>();
            if overlapping.is_empty() {
                continue;
            }
            // A section-evidence bbox is authoritative layout evidence when its
            // extracted preview is truncated or split differently than PDF lines.
            overlapping
        } else {
            continue;
        };
        line.source_anchor = merged_physical_anchor(&matched);
        line.bbox = union_line_bbox(&matched);
    }
}

/// Recover physical lines only when their text reconstructs the entire selected
/// source block. Never replace a truncated/ambiguous match or include nearby
/// question text merely because its rectangle overlaps the passage.
fn passage_physical_lines(
    lines: &[SemanticLine],
    physical_lines: &[SemanticLine],
) -> Vec<SemanticLine> {
    let mut result = Vec::new();
    let mut emitted = BTreeSet::new();
    for line in lines {
        let ids = line
            .source_anchor
            .get("nodeIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<BTreeSet<_>>();
        let matched = physical_lines
            .iter()
            .filter(|candidate| candidate.page_index == line.page_index)
            .filter(|candidate| {
                candidate
                    .source_anchor
                    .get("nodeIds")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|id| ids.contains(id))
            })
            .collect::<Vec<_>>();
        let key = matched
            .iter()
            .map(|candidate| physical_text_key(&candidate.text))
            .collect::<String>();
        if !matched.is_empty() && key == physical_text_key(&line.text) {
            let fragment_texts = split_source_text_at_physical_lines(&line.text, &matched);
            let source_heading = matched.len() == 1
                && line.text.chars().count() < 70
                && !line
                    .text
                    .trim_end()
                    .ends_with(['.', '!', '?', '。', '！', '？']);
            for (candidate, text) in matched.into_iter().zip(fragment_texts) {
                if emitted.insert((candidate.page_index, candidate.id.clone())) {
                    let mut recovered = candidate.clone();
                    // The glyph layer may put a space between every character.
                    // Borrow its geometry, never its spelling or whitespace.
                    recovered.text = text;
                    recovered.role = if source_heading {
                        "heading".into()
                    } else {
                        line.role.clone()
                    };
                    result.push(recovered);
                }
            }
        } else {
            let mut retained = line.clone();
            if retained.source_anchor["extractionMode"] == "manual" {
                retained.bbox = None;
            }
            result.push(retained);
        }
    }
    result
}

fn split_source_text_at_physical_lines(text: &str, lines: &[&SemanticLine]) -> Vec<String> {
    let mut cursor = 0;
    let mut result = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index + 1 == lines.len() {
            result.push(text[cursor..].trim().to_string());
            break;
        }
        let needed = physical_text_key(&line.text).chars().count();
        let mut consumed = 0;
        let mut boundary = cursor;
        for (offset, ch) in text[cursor..].char_indices() {
            if consumed == needed && (ch.is_alphanumeric() || ch.is_whitespace()) {
                break;
            }
            if ch.is_alphanumeric() {
                consumed += ch.to_lowercase().count();
            }
            boundary = cursor + offset + ch.len_utf8();
        }
        result.push(text[cursor..boundary].trim().to_string());
        cursor = boundary;
    }
    result
}

fn bbox_intersects(left: [f64; 4], right: [f64; 4]) -> bool {
    let left_right = left[0] + left[2];
    let right_right = right[0] + right[2];
    let left_bottom = left[1] + left[3];
    let right_bottom = right[1] + right[3];
    left[0] < right_right
        && right[0] < left_right
        && left[1] < right_bottom
        && right[1] < left_bottom
}

fn bbox_contains_center(container: [f64; 4], candidate: [f64; 4]) -> bool {
    let center_x = candidate[0] + candidate[2] / 2.0;
    let center_y = candidate[1] + candidate[3] / 2.0;
    center_x >= container[0]
        && center_x <= container[0] + container[2]
        && center_y >= container[1]
        && center_y <= container[1] + container[3]
}

fn merged_physical_anchor(lines: &[&SemanticLine]) -> Value {
    let mut anchor = lines[0].source_anchor.clone();
    let mut seen = BTreeSet::new();
    let node_ids = lines
        .iter()
        .flat_map(|line| {
            line.source_anchor
                .get("nodeIds")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(Value::as_str)
        .filter(|node_id| !node_id.trim().is_empty())
        .filter(|node_id| seen.insert((*node_id).to_string()))
        .map(|node_id| Value::String(node_id.to_string()))
        .collect::<Vec<_>>();
    anchor["nodeIds"] = Value::Array(node_ids);
    if let Some([x, y, width, height]) = union_line_bbox(lines) {
        anchor["bbox"] = json!({
            "x": x,
            "y": y,
            "width": width,
            "height": height,
            "unit": "pt",
            "origin": "top-left",
            "pageRotation": 0
        });
    }
    if lines.len() > 1 {
        if let Some(object) = anchor.as_object_mut() {
            for key in ["nativeBBox", "displayBBox", "pdfToDisplay", "charRange"] {
                object.remove(key);
            }
        }
    }
    anchor
}

fn union_line_bbox(lines: &[&SemanticLine]) -> Option<[f64; 4]> {
    let boxes = lines
        .iter()
        .filter_map(|line| line.bbox)
        .collect::<Vec<_>>();
    let first = boxes.first()?;
    let min_x = boxes.iter().map(|bbox| bbox[0]).fold(first[0], f64::min);
    let min_y = boxes.iter().map(|bbox| bbox[1]).fold(first[1], f64::min);
    let max_x = boxes
        .iter()
        .map(|bbox| bbox[0] + bbox[2])
        .fold(first[0] + first[2], f64::max);
    let max_y = boxes
        .iter()
        .map(|bbox| bbox[1] + bbox[3])
        .fold(first[1] + first[3], f64::max);
    Some([min_x, min_y, max_x - min_x, max_y - min_y])
}

fn physical_text_key(text: &str) -> String {
    normalize_instruction_text(text)
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn passage_preamble_anchors(
    physical_lines: &[SemanticLine],
    passage_pages: &BTreeSet<i32>,
) -> Vec<Value> {
    let mut anchors = Vec::new();
    for (start, line) in physical_lines.iter().enumerate() {
        if !passage_pages.contains(&line.page_index) {
            continue;
        }
        let key = physical_text_key(&line.text);
        if !key.starts_with("youshouldspendabout") || !key.contains("questions") {
            continue;
        }
        let mut candidate = Vec::new();
        // The "READING PASSAGE N" banner sits on the physical line directly
        // above the instruction line on the same page; anchor it to the passage
        // so the title region is not flagged as significant-but-unassigned.
        if let Some(previous) = start
            .checked_sub(1)
            .and_then(|index| physical_lines.get(index))
        {
            if previous.page_index == line.page_index {
                let previous_key = physical_text_key(&previous.text);
                if previous_key.starts_with("readingpassage")
                    || previous_key.starts_with("readingsection")
                    || previous_key.contains("passage")
                {
                    candidate.push(previous.source_anchor.clone());
                }
            }
        }
        for continuation in physical_lines.iter().skip(start).take(6) {
            if continuation.page_index != line.page_index {
                break;
            }
            candidate.push(continuation.source_anchor.clone());
            if physical_text_key(&continuation.text).ends_with("below") {
                break;
            }
        }
        // The "below" terminator can be wrapped onto a later physical line; when
        // the continuation does not end there, extend through the previous
        // candidate so the whole preamble (including the passage title banner)
        // is anchored to the passage and not flagged as unassigned.
        if !candidate.is_empty() {
            anchors.extend(candidate);
        }
    }
    valid_anchors(&anchors)
}

fn build_responses_and_slots(
    task_id: &str,
    task_type: &TaskTypeV2,
    signature: &crate::schema::ielts_authoring_v2::InstructionSignatureV2,
    expected_numbers: &[u32],
    question_anchors: &[QuestionAnchor],
    lines: &[SemanticLine],
    candidate: &Value,
    v1_group: Option<&Value>,
    option_bank_ref: Option<&str>,
    option_runs: &[OptionRun],
    answer_key: &Map<String, Value>,
    task_anchors: &[Value],
    passage: &Value,
    structured_completion_slots: bool,
    completion_slot_line_ids: Option<&std::collections::BTreeMap<u32, String>>,
) -> (Vec<Value>, Map<String, Value>, Map<String, Value>) {
    let mut responses = Vec::new();
    let mut slots = Map::new();
    let mut used_answers = Map::new();
    let exact_selection_count = signature
        .selection_cardinality
        .as_ref()
        .and_then(|cardinality| cardinality.exact);
    // A Choose TWO/THREE multiple-choice instruction defines one unordered
    // response budget for the whole task. Keep it shared even when the
    // recovered question range is inconsistent: the quality gate must expose
    // that mismatch instead of multiplying the instruction cardinality across
    // one response group per recovered slot.
    let option_bank_bound = option_bank_ref.is_some();
    let rule = task_presentation_rule_for(task_type, option_bank_bound);
    let task_granularity = rule.group_granularity;
    let allow_option_reuse = option_reuse_from_rule(
        rule.option_reuse_policy,
        signature.allow_option_reuse,
        rule.option_reuse_default,
    );
    let shared = matches!(task_type, TaskTypeV2::MultipleChoice)
        && task_granularity == GroupGranularity::TaskGroup
        && exact_selection_count.is_some();
    let shared_option_values = if let Some(run) = option_runs
        .iter()
        .find(|run| run_matches_alphabet(run, signature.option_alphabet.as_deref()))
    {
        option_run_value(run, &format!("{task_id}-option"))
    } else {
        let first_v1_question = v1_group
            .and_then(|group| group.get("questions"))
            .and_then(Value::as_array)
            .and_then(|questions| questions.first());
        fixed_choices_from_v1(
            task_id,
            candidate,
            v1_group,
            first_v1_question,
            task_anchors,
        )
    };
    let option_bank_ref = option_bank_ref.map(ToString::to_string);
    if shared {
        let group_id = format!("{task_id}-responses");
        let prompt_text = shared_prompt(v1_group, lines, expected_numbers.first().copied());
        let prompt_anchor = task_anchors.first().cloned();
        let prompt = vec![paragraph_node(
            &format!("{task_id}-shared-prompt"),
            &prompt_text,
            task_anchors.to_vec(),
            Vec::new(),
        )];
        let mut slot_ids = Vec::new();
        for number in expected_numbers {
            let slot_id = format!("q{number}");
            slot_ids.push(slot_id.clone());
            let anchor = question_anchor(question_anchors, *number)
                .map(|anchor| anchor.source_anchor.clone())
                .or_else(|| prompt_anchor.clone())
                .unwrap_or_else(|| task_anchors.first().cloned().unwrap_or_else(empty_anchor));
            let slot = slot_value(
                &slot_id,
                *number,
                task_type,
                &format!("{task_id}-shared-prompt"),
                anchor,
                signature,
                option_bank_ref.is_some(),
            );
            if let Some(value) = answer_value_for_slot(answer_key, &slot_id, *number).as_object() {
                used_answers.insert(slot_id.clone(), Value::Object(value.clone()));
            }
            slots.insert(slot_id, slot);
        }
        responses.push(response_value(
            &group_id,
            &task_response_kind(task_type, option_bank_ref.is_some()),
            prompt,
            slot_ids,
            if option_bank_ref.is_some() {
                None
            } else {
                Some(shared_option_values)
            },
            option_bank_ref,
            allow_option_reuse,
            signature,
            task_type,
            task_anchors,
        ));
        return (responses, slots, used_answers);
    }

    let aggregate_per_slot = task_granularity == GroupGranularity::TaskGroup;
    let mut aggregate_prompt = Vec::new();
    let mut aggregate_slot_ids = Vec::new();
    let mut aggregate_options = None;
    for (index, number) in expected_numbers.iter().enumerate() {
        let slot_id = format!("q{number}");
        let anchor = question_anchor(question_anchors, *number)
            .map(|anchor| anchor.source_anchor.clone())
            .or_else(|| task_anchors.first().cloned())
            .unwrap_or_else(empty_anchor);
        let candidate_question_value = candidate_question(candidate, *number);
        let v1_question = v1_group.and_then(|group| find_v1_question(group, *number));
        let candidate_prompt = candidate_question_value
            .and_then(|question| question.get("prompt"))
            .and_then(Value::as_str)
            .or_else(|| {
                v1_question
                    .and_then(|question| question.get("prompt"))
                    .and_then(Value::as_str)
            });
        let current_anchor = question_anchor(question_anchors, *number);
        let next_anchor = expected_numbers
            .get(index + 1)
            .and_then(|next| question_anchor(question_anchors, *next));
        let option_values = match rule.option_source {
            OptionSource::FixedTruthLabels => fixed_truth_options(task_id, rule, task_anchors),
            OptionSource::PerSlotOptions | OptionSource::GroupOptions => option_run_for_question(
                option_runs,
                lines,
                current_anchor,
                next_anchor,
                question_anchors,
                signature.option_alphabet.as_deref(),
            )
            .map(|run| option_run_value(run, &format!("{task_id}-option-{number}")))
            .unwrap_or_else(|| {
                fixed_choices_from_v1(
                    &format!("{task_id}-{number}"),
                    candidate,
                    v1_group,
                    v1_question,
                    task_anchors,
                )
            }),
            OptionSource::None | OptionSource::OptionBank | OptionSource::ParagraphMap => {
                Vec::new()
            }
        };
        let prompt_result = assemble_prompt(
            candidate_prompt,
            *number,
            current_anchor,
            next_anchor,
            lines,
            Some(anchor.clone()),
            !option_values.is_empty(),
        );
        let completion_fallback = if prompt_result.text.is_empty() && is_completion_task(task_type)
        {
            completion_prompt_fallback(lines)
        } else {
            None
        };
        let prompt_text = completion_fallback
            .as_ref()
            .map(|(text, _)| text.clone())
            .unwrap_or_else(|| prompt_result.text.clone());
        let prompt_anchors = completion_fallback
            .as_ref()
            .map(|(_, anchors)| anchors.clone())
            .unwrap_or_else(|| prompt_result.source_anchors.clone());
        // Table/flowchart completion is rendered from the recovered source
        // structure as a whole.  When there is no source-backed prompt, do
        // not synthesize a detached `qN` prompt from the question number;
        // that loses the table/flow geometry and makes a blocked task look
        // like a usable generic form.  But if the split evidence itself carries
        // a real table/flow layout (for example the DOCX table fixture), keep
        // its source-backed V1 row text in the V2 response.  A bare V1 prompt
        // is not enough: the incomplete-table regression fixture has text too,
        // but no structural source evidence and must remain prompt-less.
        let has_structural_source = structural_completion_source_present(candidate, task_type);
        let suppress_structural_completion_prompt = (structured_completion_slots
            || matches!(
                task_type,
                TaskTypeV2::TableCompletion | TaskTypeV2::FlowchartCompletion
            ))
            && !has_structural_source;
        let embed_completion_slot_in_prompt = is_completion_task(task_type)
            && !structured_completion_slots
            && !matches!(
                task_type,
                TaskTypeV2::TableCompletion
                    | TaskTypeV2::FlowchartCompletion
                    | TaskTypeV2::DiagramLabelCompletion
                    | TaskTypeV2::PlanMapLabelCompletion
            );
        let default_host_type = rule
            .host_types
            .first()
            .map(crate::schema::task_presentation::wire_name)
            .unwrap_or_else(|| "prompt".to_string());
        let mut host_id = if structured_completion_slots && is_completion_task(task_type) {
            completion_slot_line_ids
                .and_then(|line_ids| line_ids.get(number))
                .map(|line_id| format!("{task_id}-stimulus-{line_id}"))
                .unwrap_or_else(|| format!("{task_id}-prompt-{number}"))
        } else {
            format!("{task_id}-prompt-{number}")
        };
        let mut slot_host_type = default_host_type;
        let mut slot_anchor = anchor.clone();
        let heading_target = if matches!(task_type, TaskTypeV2::MatchingHeadings) {
            let label = paragraph_label_in_question(
                candidate_prompt.unwrap_or(prompt_result.text.as_str()),
            );
            label.and_then(|label| {
                let node_id = passage
                    .pointer(&format!("/paragraphMap/{label}"))
                    .and_then(Value::as_str)?;
                let node = passage
                    .get("content")
                    .and_then(Value::as_array)?
                    .iter()
                    .find(|node| node.get("id").and_then(Value::as_str) == Some(node_id))?;
                let source_anchor = node
                    .get("sourceAnchors")
                    .and_then(Value::as_array)
                    .and_then(|anchors| anchors.first())
                    .cloned();
                Some((node_id.to_string(), source_anchor))
            })
        } else {
            None
        };
        if matches!(task_type, TaskTypeV2::MatchingHeadings) {
            slot_host_type = "passage_paragraph".to_string();
            if let Some((node_id, source_anchor)) = heading_target {
                host_id = node_id;
                slot_anchor = source_anchor.unwrap_or(anchor.clone());
            }
        }
        // A heading response describes a target paragraph; it is a different
        // content node from that paragraph and must not reuse its identity.
        let prompt_id = if matches!(task_type, TaskTypeV2::MatchingHeadings) {
            format!("{task_id}-prompt-{number}")
        } else {
            host_id.clone()
        };
        let mut children = Vec::new();
        if !prompt_text.is_empty() {
            children.push(text_node(
                &format!("{prompt_id}-text"),
                &prompt_text,
                prompt_anchors
                    .first()
                    .cloned()
                    .or_else(|| Some(anchor.clone())),
            ));
        }
        if embed_completion_slot_in_prompt {
            children.push(answer_slot_node(
                &slot_id,
                &number.to_string(),
                anchor.clone(),
                completion_placeholder(task_type),
            ));
        }
        let prompt = if suppress_structural_completion_prompt && is_completion_task(task_type) {
            Vec::new()
        } else {
            vec![paragraph_node(
                &prompt_id,
                if prompt_text.is_empty() {
                    "[prompt pending review]"
                } else {
                    &prompt_text
                },
                prompt_anchors,
                children,
            )]
        };
        let mut slot = slot_value(
            &slot_id,
            *number,
            task_type,
            &host_id,
            slot_anchor,
            signature,
            option_bank_ref.is_some(),
        );
        slot["hostType"] = json!(slot_host_type);
        let answer = answer_value_for_slot(answer_key, &slot_id, *number);
        used_answers.insert(slot_id.clone(), answer);
        slots.insert(slot_id.clone(), slot);
        let group_kind = task_response_kind(task_type, option_bank_ref.is_some());
        if aggregate_per_slot {
            if !matches!(task_type, TaskTypeV2::MatchingHeadings) {
                aggregate_prompt.extend(prompt);
            }
            aggregate_slot_ids.push(slot_id);
            if !is_completion_task(task_type)
                && matches!(
                    rule.option_source,
                    OptionSource::PerSlotOptions
                        | OptionSource::GroupOptions
                        | OptionSource::FixedTruthLabels
                )
                && aggregate_options.is_none()
            {
                aggregate_options = Some(option_values);
            }
        } else {
            responses.push(response_value(
                &format!("{task_id}-response-{}", number),
                &group_kind,
                prompt,
                vec![slot_id],
                match rule.option_source {
                    OptionSource::PerSlotOptions
                    | OptionSource::GroupOptions
                    | OptionSource::FixedTruthLabels => Some(option_values),
                    OptionSource::None | OptionSource::OptionBank | OptionSource::ParagraphMap => {
                        None
                    }
                },
                option_bank_ref.clone(),
                allow_option_reuse,
                signature,
                task_type,
                task_anchors,
            ));
        }
    }
    if aggregate_per_slot && !aggregate_slot_ids.is_empty() {
        responses.push(response_value(
            &format!("{task_id}-responses"),
            &task_response_kind(task_type, option_bank_ref.is_some()),
            aggregate_prompt,
            aggregate_slot_ids,
            if option_bank_ref.is_some() {
                None
            } else {
                aggregate_options
            },
            option_bank_ref,
            allow_option_reuse,
            signature,
            task_type,
            task_anchors,
        ));
    }
    (responses, slots, used_answers)
}

fn structural_completion_source_present(candidate: &Value, task_type: &TaskTypeV2) -> bool {
    let layout_hint = candidate
        .pointer("/layout/layoutHint")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let template = candidate
        .pointer("/layout/template")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let evidence_has_layout = candidate
        .get("sectionEvidence")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|evidence| {
            evidence.get("tableRows").is_some()
                || evidence.get("tableCols").is_some()
                || evidence.get("flowSteps").is_some()
        });
    match task_type {
        TaskTypeV2::TableCompletion => {
            layout_hint.contains("table") || template.contains("table") || evidence_has_layout
        }
        TaskTypeV2::FlowchartCompletion => {
            layout_hint.contains("flow") || template.contains("flow") || evidence_has_layout
        }
        _ => false,
    }
}

fn response_value(
    response_id: &str,
    kind: &str,
    prompt: Vec<Value>,
    slot_ids: Vec<String>,
    options: Option<Vec<Value>>,
    option_bank_ref: Option<String>,
    option_bank_allow_reuse: bool,
    signature: &crate::schema::ielts_authoring_v2::InstructionSignatureV2,
    task_type: &TaskTypeV2,
    anchors: &[Value],
) -> Value {
    let exact = signature
        .selection_cardinality
        .as_ref()
        .and_then(|cardinality| cardinality.exact)
        .or_else(|| {
            (matches!(
                task_type,
                TaskTypeV2::SingleChoice
                    | TaskTypeV2::TrueFalseNotGiven
                    | TaskTypeV2::YesNoNotGiven
            ))
            .then_some(1)
        })
        .or(Some(1));
    let rule = task_presentation_rule_for(task_type, option_bank_ref.is_some());
    let assignment = crate::schema::task_presentation::wire_name(&rule.assignment);
    let mut response = json!({
        "responseGroupId": response_id,
        "kind": kind,
        "prompt": prompt,
        "slotIds": slot_ids,
        "cardinality": {"min": exact.unwrap_or(1), "max": exact.unwrap_or(1), "exact": exact},
        "assignment": assignment,
        "scoringPolicy": if assignment == "unordered_set" || is_completion_task(task_type) { "per_slot_ielts_normalized" } else { "per_slot_binary" },
        "duplicatePolicy": "reject_submission",
        "allowOptionReuse": option_bank_allow_reuse,
        "sourceAnchors": anchors
    });
    let object = response
        .as_object_mut()
        .expect("response group serialization must produce an object");
    if let Some(options) = options {
        object.insert("options".to_string(), Value::Array(options));
    }
    if let Some(option_bank_ref) = option_bank_ref {
        object.insert("optionBankRef".to_string(), Value::String(option_bank_ref));
    }
    response
}

fn slot_value(
    slot_id: &str,
    number: u32,
    task_type: &TaskTypeV2,
    host_node_id: &str,
    source_anchor: Value,
    signature: &crate::schema::ielts_authoring_v2::InstructionSignatureV2,
    option_bank_bound: bool,
) -> Value {
    let rule = task_presentation_rule_for(task_type, option_bank_bound);
    let interaction = crate::schema::task_presentation::wire_name(&rule.interaction);
    let host_type = rule
        .host_types
        .first()
        .map(crate::schema::task_presentation::wire_name)
        .unwrap_or_else(|| "prompt".to_string());
    let mut slot = json!({
        "slotId": slot_id,
        "questionNumber": number,
        "displayLabel": number.to_string(),
        "hostNodeId": host_node_id,
        "hostType": host_type,
        "interaction": interaction,
        "participation": "scoring",
        "sourceAnchors": [source_anchor],
        "confidence": signature.confidence
    });
    if let Some(word_limit) = &signature.word_limit {
        let mut constraints = json!({});
        if let Some(max_words) = word_limit.max_words {
            constraints["maxWords"] = json!(max_words);
        }
        if let Some(max_numbers) = word_limit.max_numbers {
            constraints["maxNumbers"] = json!(max_numbers);
        }
        slot["constraints"] = constraints;
    }
    slot
}

fn option_is_bare_label(option: &Value) -> bool {
    let label = option.get("label").and_then(Value::as_str);
    label.is_some_and(|label| label.len() == 1 || label.chars().all(|ch| "ivx".contains(ch)))
        && option.pointer("/content/0/text").and_then(Value::as_str) == label
}

/// V1 choices as per-question options. Labels without their wording are not
/// options: return none so the quality gate reports the missing list.
fn fixed_choices_from_v1(
    id_prefix: &str,
    candidate: &Value,
    v1_group: Option<&Value>,
    v1_question: Option<&Value>,
    anchors: &[Value],
) -> Vec<Value> {
    let options = fixed_options_from_v1(id_prefix, candidate, v1_group, v1_question, anchors);
    if options.iter().any(option_is_bare_label) {
        return Vec::new();
    }
    options
}

fn fixed_options_from_v1(
    id_prefix: &str,
    candidate: &Value,
    v1_group: Option<&Value>,
    v1_question: Option<&Value>,
    anchors: &[Value],
) -> Vec<Value> {
    let v1_question = v1_question.or_else(|| {
        v1_group
            .and_then(|group| group.get("questions"))
            .and_then(Value::as_array)
            .and_then(|questions| questions.first())
    });
    let candidate_labels = candidate
        .pointer("/classification/interaction/options")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|labels| !labels.is_empty());
    let v1_labels = v1_question
        .and_then(|question| question.pointer("/interaction/options"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|labels| !labels.is_empty());
    let labels = candidate_labels.or(v1_labels).unwrap_or_default();
    let option_texts = candidate
        .pointer("/classification/interaction/optionTexts")
        .or_else(|| v1_question.and_then(|question| question.pointer("/interaction/optionTexts")));
    labels
        .into_iter()
        .enumerate()
        .map(|(index, label)| {
            let anchor = anchors.first().cloned().unwrap_or_else(empty_anchor);
            let content_text = option_texts
                .and_then(|texts| texts.get(&label))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .unwrap_or(label.as_str());
            json!({
                "optionId": format!("{id_prefix}-fixed-option-{}", index + 1),
                "label": label,
                "content": [text_node(
                    &format!("{id_prefix}-fixed-option-text-{}", index + 1),
                    content_text,
                    Some(anchor.clone()),
                )],
                "sourceAnchors": [anchor]
            })
        })
        .collect()
}

fn fixed_response_option_bank(
    task_id: &str,
    task_type: &TaskTypeV2,
    signature: &crate::schema::ielts_authoring_v2::InstructionSignatureV2,
    candidate: &Value,
    v1_group: Option<&Value>,
    lines: &[SemanticLine],
    anchors: &[Value],
) -> Option<Value> {
    let rule = task_presentation_rule_for(task_type, true);
    if rule.option_source != OptionSource::OptionBank {
        return None;
    }
    let first_v1_question = v1_group
        .and_then(|group| group.get("questions"))
        .and_then(Value::as_array)
        .and_then(|questions| questions.first());
    let mut options =
        fixed_options_from_v1(task_id, candidate, v1_group, first_v1_question, anchors);
    if options.is_empty() {
        return None;
    }
    enrich_fixed_options_from_source_lines(task_id, &mut options, lines);
    // A bank of worded choices that only says `A`, `B`, `C` was not recovered.
    // Paragraph or map letters are legitimately their own text.
    // A completion task that declares no letter list has no bank at all: V1
    // choices attached to its blanks are incidental.
    let needs_wording = matches!(
        task_type,
        TaskTypeV2::MatchingFeatures
            | TaskTypeV2::MatchingHeadings
            | TaskTypeV2::MatchingSentenceEndings
    ) || (is_completion_task(task_type) && signature.option_alphabet.is_none());
    if needs_wording && options.iter().any(option_is_bare_label) {
        return None;
    }
    let title = lines
        .iter()
        .map(|line| {
            (
                normalize_instruction_text(&line.text),
                line.source_anchor.clone(),
            )
        })
        .find(|(text, _)| {
            let lower = text.to_ascii_lowercase();
            lower == "list of people"
                || lower == "list of headings"
                || lower == "list of features"
                || lower == "list of categories"
                || lower == "list of options"
        })
        .map(|(text, anchor)| {
            vec![text_node(
                &format!("{task_id}-option-bank-title"),
                &text,
                Some(anchor),
            )]
        });
    let allow_reuse = option_reuse_from_rule(
        rule.option_reuse_policy,
        signature.allow_option_reuse,
        rule.option_reuse_default,
    );
    let mut bank = json!({
        "optionBankId": format!("{task_id}-option-bank"),
        "scope": "task_group",
        "options": options,
        "allowReuse": allow_reuse,
        "sourceAnchors": anchors
    });
    if let Some(title) = title {
        bank["title"] = json!(title);
    }
    Some(bank)
}

/// Map and plan labelling answers with the letters printed on the figure, so
/// the range declared in the instruction (`the correct letter, A-H`) is the
/// whole choice set; there is no worded list to recover.
fn map_letter_bank(
    task_id: &str,
    task_type: &TaskTypeV2,
    option_alphabet: Option<&str>,
    instruction_text: &str,
    anchors: &[Value],
) -> Option<Value> {
    if !matches!(
        task_type,
        TaskTypeV2::DiagramLabelCompletion | TaskTypeV2::PlanMapLabelCompletion
    ) || !instruction_text.to_ascii_lowercase().contains("letter")
    {
        return None;
    }
    let anchor = anchors.first().cloned().unwrap_or_else(empty_anchor);
    let options = option_run::expected_option_labels(option_alphabet)?
        .into_iter()
        .enumerate()
        .map(|(index, label)| {
            json!({
                "optionId": format!("{task_id}-letter-option-{}", index + 1),
                "label": label,
                "content": [text_node(
                    &format!("{task_id}-letter-option-text-{}", index + 1),
                    &label,
                    Some(anchor.clone()),
                )],
                "sourceAnchors": [anchor]
            })
        })
        .collect::<Vec<_>>();
    Some(json!({
        "optionBankId": format!("{task_id}-option-bank"),
        "scope": "task_group",
        "options": options,
        "allowReuse": false,
        "sourceAnchors": anchors
    }))
}

fn enrich_fixed_options_from_source_lines(
    task_id: &str,
    options: &mut [Value],
    lines: &[SemanticLine],
) {
    let labels = options
        .iter()
        .filter_map(|option| option.get("label").and_then(Value::as_str))
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if labels.len() < 2 {
        return;
    }
    let Some((texts, anchor)) = lines.iter().find_map(|line| {
        split_inline_option_texts(&line.text, &labels)
            .map(|texts| (texts, line.source_anchor.clone()))
    }) else {
        return;
    };
    for (index, (option, text)) in options.iter_mut().zip(texts).enumerate() {
        option["content"] = json!([text_node(
            &format!("{task_id}-source-option-text-{}", index + 1),
            &text,
            Some(anchor.clone()),
        )]);
        option["sourceAnchors"] = json!([anchor.clone()]);
    }
}

fn split_inline_option_texts(text: &str, labels: &[String]) -> Option<Vec<String>> {
    let normalized = normalize_instruction_text(text);
    let mut positions = Vec::with_capacity(labels.len());
    let mut search_from = 0;
    for (index, label) in labels.iter().enumerate() {
        let position = normalized[search_from..]
            .match_indices(label)
            .map(|(offset, _)| search_from + offset)
            .find(|position| {
                let before_ok = *position == 0
                    || normalized[..*position]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_whitespace);
                let after = *position + label.len();
                let after_ok = normalized[after..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_whitespace() || matches!(ch, '.' | ')' | ':'));
                before_ok && after_ok && (index > 0 || *position == 0)
            })?;
        positions.push(position);
        search_from = position + label.len();
    }
    let mut values = Vec::with_capacity(labels.len());
    for (index, position) in positions.iter().enumerate() {
        let start = position + labels[index].len();
        let end = positions
            .get(index + 1)
            .copied()
            .unwrap_or(normalized.len());
        let value = normalized[start..end]
            .trim_start_matches(|ch: char| ch.is_whitespace() || matches!(ch, '.' | ')' | ':'))
            .trim()
            .to_string();
        if value.is_empty() {
            return None;
        }
        values.push(value);
    }
    Some(values)
}

fn shared_prompt(
    v1_group: Option<&Value>,
    lines: &[SemanticLine],
    first_number: Option<u32>,
) -> String {
    let v1_prompt = v1_group
        .and_then(|group| group.get("questions"))
        .and_then(Value::as_array)
        .and_then(|questions| questions.first())
        .and_then(|question| question.get("prompt"))
        .and_then(Value::as_str)
        .map(normalize_instruction_text)
        .filter(|text| !text.is_empty());
    v1_prompt
        .or_else(|| {
            first_number.and_then(|number| {
                lines
                    .iter()
                    .find(|line| diagram::starts_with_number(&line.text, number))
                    .map(|line| normalize_instruction_text(&line.text))
            })
        })
        .or_else(|| shared_prompt_from_lines(lines))
        .unwrap_or_else(|| "[shared prompt pending review]".to_string())
}

fn shared_prompt_from_lines(lines: &[SemanticLine]) -> Option<String> {
    let option_start = option_run::first_option_block_line_id(lines)
        .and_then(|line_id| lines.iter().position(|line| line.id == line_id))
        .unwrap_or(lines.len());
    let prompt = lines
        .iter()
        .take(option_start)
        .map(|line| normalize_instruction_text(&line.text))
        .filter(|text| !text.is_empty())
        .filter(|text| !is_shared_prompt_instruction(text))
        .collect::<Vec<_>>();
    (!prompt.is_empty()).then(|| prompt.join(" "))
}

fn is_shared_prompt_instruction(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    question_number::starts_with_question_heading(&lower)
        || lower.starts_with("choose ")
        || lower.starts_with("complete ")
        || lower.starts_with("look at ")
        || lower.starts_with("match each ")
        || lower.starts_with("write ")
        || lower.starts_with("in boxes ")
        || lower.starts_with("nb ")
}

fn completion_prompt_fallback(lines: &[SemanticLine]) -> Option<(String, Vec<Value>)> {
    let mut text = Vec::new();
    let mut anchors = Vec::new();
    for line in lines {
        let normalized = normalize_instruction_text(&line.text);
        if normalized.is_empty() || !is_completion_prompt_instruction(&normalized) {
            continue;
        }
        text.push(normalized);
        anchors.push(line.source_anchor.clone());
    }
    (!text.is_empty()).then(|| (text.join(" "), anchors))
}

fn is_completion_prompt_instruction(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("complete ")
        || lower.starts_with("choose ")
        || lower.starts_with("write ")
        || lower.starts_with("use no more than ")
        || lower.starts_with("fill ")
}

fn build_stimulus(
    task_id: &str,
    task_type: &TaskTypeV2,
    lines: &[SemanticLine],
    _zone: &instruction_zone::InstructionZone,
    expected_numbers: &[u32],
    assets: &[Value],
    structure: &CompletionStructureCandidate,
) -> Option<Vec<Value>> {
    if !is_completion_task(task_type) {
        return None;
    }
    let mut nodes = completion_context_nodes_with_slots(
        task_id,
        structure.container_kind,
        &structure.context_lines,
        &structure.slot_lines,
        expected_numbers,
        completion_placeholder(task_type),
        &structure.blank_slots,
    );
    if matches!(task_type, TaskTypeV2::TableCompletion) {
        if structure.closes_slots(expected_numbers) {
            if let Some(table) = completion_table_node(
                task_id,
                structure,
                expected_numbers,
                completion_placeholder(task_type),
            ) {
                return Some(vec![table]);
            }
        }
        // A table is only promoted when the physical source exposes answer
        // markers.  Keep the source-backed rows for manual repair otherwise;
        // the structured quality gate will block the task instead of showing
        // a fabricated table with guessed prompts.
        return (!nodes.is_empty()).then_some(nodes);
    }
    if matches!(task_type, TaskTypeV2::FlowchartCompletion) {
        if structure.closes_slots(expected_numbers) {
            if let Some(flowchart) = completion_flowchart_node(
                task_id,
                structure,
                expected_numbers,
                completion_placeholder(task_type),
            ) {
                return Some(vec![flowchart]);
            }
        }
        return (!nodes.is_empty()).then_some(nodes);
    }
    let diagram_asset_id = assets.iter().find_map(|asset| {
        asset
            .get("assetId")
            .and_then(Value::as_str)
            .filter(|asset_id| !asset_id.trim().is_empty())
    });
    if let Some(diagram) = diagram_candidate(
        task_type,
        lines,
        task_id,
        diagram_asset_id,
        expected_numbers,
    ) {
        nodes.insert(0, diagram);
    }
    (!nodes.is_empty()).then_some(nodes)
}

fn option_run_for_question<'a>(
    option_runs: &'a [OptionRun],
    lines: &[SemanticLine],
    current_anchor: Option<&QuestionAnchor>,
    next_anchor: Option<&QuestionAnchor>,
    question_anchors: &[QuestionAnchor],
    option_alphabet: Option<&str>,
) -> Option<&'a OptionRun> {
    let matching = option_runs
        .iter()
        .filter(|run| run_matches_alphabet(run, option_alphabet))
        .collect::<Vec<_>>();
    let start_line = |run: &OptionRun| {
        run.options
            .first()
            .and_then(|option| lines.iter().position(|line| line.id == option.line_id))
    };
    if let Some(current) = current_anchor {
        let end = next_anchor
            .map(|anchor| anchor.line_index)
            .unwrap_or(usize::MAX);
        if let Some(run) = matching.iter().copied().find(|run| {
            start_line(run)
                .is_some_and(|line_index| line_index > current.line_index && line_index < end)
        }) {
            return Some(run);
        }
    }
    // Only a single list printed before every question is shared by them. Any
    // other run belongs to some other question and must not be borrowed.
    let first_question_line = question_anchors.iter().map(|anchor| anchor.line_index).min();
    match matching.as_slice() {
        [run] if option_runs.iter().filter(|run| run.options.len() >= 2).count() == 1 => {
            start_line(run)
                .zip(first_question_line)
                .is_none_or(|(run_line, question_line)| run_line < question_line)
                .then_some(*run)
        }
        _ => None,
    }
}

fn rehost_structured_slots(task_id: &str, task_type: &TaskTypeV2, slots: &mut Map<String, Value>) {
    for slot in slots.values_mut() {
        let Some(slot_id) = slot
            .get("slotId")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        match task_type {
            TaskTypeV2::TableCompletion => {
                slot["hostNodeId"] = json!(format!("{task_id}-table-cell-{slot_id}"));
                slot["hostType"] = json!("table_cell");
            }
            TaskTypeV2::FlowchartCompletion => {
                slot["hostNodeId"] = json!(format!("{task_id}-flow-step-{slot_id}"));
                slot["hostType"] = json!("flow_step");
            }
            TaskTypeV2::DiagramLabelCompletion | TaskTypeV2::PlanMapLabelCompletion => {}
            _ => {}
        }
    }
}

fn align_inline_completion_slot_hosts(group: &Value, slots: &mut Map<String, Value>) {
    let task_type = group
        .get("taskType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(
        task_type,
        "sentence_completion" | "summary_completion" | "note_completion" | "form_completion"
    ) {
        return;
    }
    let Some(stimulus) = group.get("stimulus").and_then(Value::as_array) else {
        return;
    };
    let slot_ids = group
        .get("responseGroups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|response| response.get("slotIds").and_then(Value::as_array))
        .flatten()
        .filter_map(Value::as_str);
    for slot_id in slot_ids {
        let Some(host_id) = stimulus
            .iter()
            .find_map(|node| inline_slot_paragraph_host_id(node, slot_id))
        else {
            continue;
        };
        if let Some(slot) = slots.get_mut(slot_id) {
            slot["hostNodeId"] = Value::String(host_id);
            slot["hostType"] = Value::String("paragraph".to_string());
        }
    }
}

fn inline_slot_paragraph_host_id(node: &Value, slot_id: &str) -> Option<String> {
    let has_slot = node_contains_inline_slot(node, slot_id);
    if has_slot && node.get("type").and_then(Value::as_str) == Some("paragraph") {
        return node
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
    }
    ["children", "items", "rows", "cells", "steps"]
        .iter()
        .filter_map(|key| node.get(*key).and_then(Value::as_array))
        .flatten()
        .find_map(|child| inline_slot_paragraph_host_id(child, slot_id))
}

fn node_contains_inline_slot(node: &Value, slot_id: &str) -> bool {
    if node.get("type").and_then(Value::as_str) == Some("answer_slot")
        && node.get("slotId").and_then(Value::as_str) == Some(slot_id)
    {
        return true;
    }
    ["children", "items", "rows", "cells", "steps"]
        .iter()
        .filter_map(|key| node.get(*key).and_then(Value::as_array))
        .flatten()
        .any(|child| node_contains_inline_slot(child, slot_id))
}

fn paragraph_node(id: &str, text: &str, source_anchors: Vec<Value>, children: Vec<Value>) -> Value {
    let children = if children.is_empty() {
        vec![text_node(
            &format!("{id}-text"),
            text,
            source_anchors.first().cloned(),
        )]
    } else {
        children
    };
    json!({
        "type": "paragraph",
        "id": id,
        "sourceAnchors": source_anchors,
        "provenanceStatus": "derived",
        "children": children
    })
}

fn text_node(id: &str, text: &str, source_anchor: Option<Value>) -> Value {
    json!({
        "type": "text",
        "id": id,
        "sourceAnchors": source_anchor.into_iter().collect::<Vec<_>>(),
        "provenanceStatus": "source",
        "text": text
    })
}

fn exam_value(job: &ImportJob, _source: Option<&SourceFile>) -> Value {
    json!({
        "examId": format!("{}-{}", job.category.clone().unwrap_or_else(|| "P1".to_string()).to_ascii_lowercase(), &job.job_id[job.job_id.len().saturating_sub(8)..]),
        "title": job.title,
        "category": job.category.clone().unwrap_or_else(|| "P1".to_string()),
        "frequency": job.frequency.clone().unwrap_or_else(|| "medium".to_string()),
        "language": "en",
        "tags": job.tags,
        "sourceFiles": job.source_files.iter().map(|file| json!({
            "sourceFileId": file.file_id,
            "role": source_role(&file.role)
        })).collect::<Vec<_>>()
    })
}

fn source_role(role: &str) -> &'static str {
    let lower = role.to_ascii_lowercase();
    if lower.contains("answer") {
        "answer_key"
    } else if lower.contains("audio") {
        "audio"
    } else if lower.contains("transcript") {
        "transcript"
    } else if lower.contains("supplement") {
        "supplement"
    } else {
        "question_paper"
    }
}

fn answer_slots_answer_key(
    slots: &Map<String, Value>,
    v1_answer_key: &Map<String, Value>,
    task_groups: &[Value],
) -> Value {
    let mut answer_key = Map::new();
    for (slot_id, slot) in slots {
        let number = slot
            .get("questionNumber")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        answer_key.insert(
            slot_id.clone(),
            answer_key::answer_value_for_slot_with_option_labels(
                v1_answer_key,
                slot_id,
                number,
                &answer_key::option_labels_for_slot(task_groups, slot_id),
            ),
        );
    }
    Value::Object(answer_key)
}

fn align_answer_key_assignments(answer_key: &mut Value, task_groups: &[Value]) {
    let Some(entries) = answer_key.as_object_mut() else {
        return;
    };
    for response in task_groups
        .iter()
        .filter_map(|group| group.get("responseGroups").and_then(Value::as_array))
        .flatten()
        .filter(|response| {
            response.get("assignment").and_then(Value::as_str) == Some("unordered_set")
        })
    {
        for slot_id in response
            .get("slotIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let Some(answer) = entries.get_mut(slot_id) else {
                continue;
            };
            if answer.get("kind").and_then(Value::as_str) == Some("option") {
                answer["assignment"] = json!("unordered_set");
            }
        }
    }
}

fn find_v1_group<'a>(authoring: &'a Value, task_id: &str) -> Option<&'a Value> {
    authoring
        .get("groups")
        .and_then(Value::as_array)
        .and_then(|groups| {
            groups
                .iter()
                .find(|group| group.get("groupId").and_then(Value::as_str) == Some(task_id))
        })
}

fn candidate_question<'a>(candidate: &'a Value, number: u32) -> Option<&'a Value> {
    candidate
        .get("questions")
        .and_then(Value::as_array)
        .and_then(|questions| {
            questions.iter().find(|question| {
                question
                    .get("displayNumber")
                    .and_then(Value::as_str)
                    .and_then(|value| value.parse::<u32>().ok())
                    == Some(number)
            })
        })
}

fn find_v1_question<'a>(group: &'a Value, number: u32) -> Option<&'a Value> {
    group
        .get("questions")
        .and_then(Value::as_array)
        .and_then(|questions| {
            questions.iter().find(|question| {
                question
                    .get("displayNumber")
                    .and_then(Value::as_str)
                    .and_then(|value| value.parse::<u32>().ok())
                    == Some(number)
            })
        })
}

fn question_anchor<'a>(anchors: &'a [QuestionAnchor], number: u32) -> Option<&'a QuestionAnchor> {
    anchors
        .iter()
        .find(|anchor| anchor.question_number == number)
}

fn group_source_anchors(
    zone_anchors: &[Value],
    question_anchors: &[QuestionAnchor],
    lines: &[SemanticLine],
    physical_lines: &[SemanticLine],
    source_file_id: &str,
    source_hash: &str,
    source_type: &str,
) -> Vec<Value> {
    let mut values = zone_anchors.to_vec();
    values.extend(
        question_anchors
            .iter()
            .map(|anchor| anchor.source_anchor.clone()),
    );
    values.extend(lines.iter().map(|line| line.source_anchor.clone()));
    values.extend(physical_span_anchors(&values, physical_lines));
    if values.is_empty() {
        values.push(source_anchor_from_job(
            source_file_id,
            source_hash,
            source_type,
            Vec::new(),
            0,
            None,
        ));
    }
    valid_anchors(&values)
}

fn physical_span_anchors(anchors: &[Value], physical_lines: &[SemanticLine]) -> Vec<Value> {
    let anchored_node_ids = anchors
        .iter()
        .flat_map(anchor_node_ids)
        .collect::<BTreeSet<_>>();
    if anchored_node_ids.is_empty() {
        return Vec::new();
    }

    let mut matched_ranges = std::collections::BTreeMap::<i32, (usize, usize)>::new();
    for (index, line) in physical_lines.iter().enumerate() {
        if anchor_node_ids(&line.source_anchor)
            .iter()
            .any(|node_id| anchored_node_ids.contains(node_id))
        {
            matched_ranges
                .entry(line.page_index)
                .and_modify(|range| range.1 = index)
                .or_insert((index, index));
        }
    }

    matched_ranges
        .into_iter()
        .flat_map(|(page_index, (start, end))| {
            physical_lines[start..=end]
                .iter()
                .filter(move |line| line.page_index == page_index)
                .map(|line| line.source_anchor.clone())
        })
        .collect()
}

fn anchor_node_ids(anchor: &Value) -> Vec<String> {
    anchor
        .get("nodeIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|node_id| !node_id.trim().is_empty())
        .map(ToString::to_string)
        .collect()
}

fn valid_anchors(values: &[Value]) -> Vec<Value> {
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    for value in values {
        let Some(anchor) = anchor_from_value(value) else {
            continue;
        };
        let key = serde_json::to_string(&anchor).unwrap_or_default();
        if seen.insert(key) {
            result.push(anchor);
        }
    }
    result
}

fn candidate_block_ids(candidate: &Value) -> Vec<String> {
    candidate
        .get("blockIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(ToString::to_string)
        .collect()
}

fn expression_from_candidate(candidate: &Value) -> Option<QuestionNumberExpressionV2> {
    let values = candidate.get("questionRange").and_then(Value::as_array)?;
    let start = values.first()?.as_u64()? as u32;
    let end = values
        .get(1)
        .and_then(Value::as_u64)
        .unwrap_or(start as u64) as u32;
    if start == end {
        Some(QuestionNumberExpressionV2::Set {
            values: vec![start],
        })
    } else {
        Some(QuestionNumberExpressionV2::Range { start, end })
    }
}

fn task_response_kind(task_type: &TaskTypeV2, option_bank_bound: bool) -> String {
    let rule = task_presentation_rule_for(task_type, option_bank_bound);
    crate::schema::task_presentation::wire_name(&rule.response_kind)
}

fn option_reuse_from_rule(
    policy: OptionReusePolicy,
    instruction_value: Option<bool>,
    default: bool,
) -> bool {
    match policy {
        OptionReusePolicy::Always => true,
        OptionReusePolicy::Never | OptionReusePolicy::NotApplicable => false,
        OptionReusePolicy::InstructionControlled => instruction_value.unwrap_or(default),
    }
}

fn fixed_truth_options(
    task_id: &str,
    rule: &crate::schema::task_presentation::TaskPresentationRule,
    anchors: &[Value],
) -> Vec<Value> {
    let anchor = anchors.first().cloned().unwrap_or_else(empty_anchor);
    rule.fixed_option_labels
        .iter()
        .enumerate()
        .map(|(index, label)| {
            json!({
                "optionId": format!("{task_id}-fixed-option-{}", index + 1),
                "label": label,
                "content": [],
                "sourceAnchors": [anchor.clone()]
            })
        })
        .collect()
}

fn paragraph_label_in_question(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find("paragraph")? + "paragraph".len();
    let tail = text.get(start..)?.trim_start();
    let mut chars = tail.chars();
    let label = chars.next()?;
    let after = chars.next();
    (label.is_ascii_alphabetic()
        && after
            .is_none_or(|ch| ch.is_ascii_whitespace() || matches!(ch, ')' | ']' | ':' | '.' | ',')))
    .then(|| label.to_ascii_uppercase().to_string())
}

fn empty_anchor() -> Value {
    json!({
        "sourceFileId": "unknown-source",
        "pageIndex": -1,
        "nodeIds": [],
        "extractionMode": "manual",
        "sourceHash": "unknown"
    })
}

fn unresolved_task_group(task_id: &str, heading: &str, anchor: Value) -> Value {
    json!({
        "taskId": task_id,
        "displayRange": {"kind":"set","values":[]},
        "taskType": "short_answer",
        "instructions": [paragraph_node(
            &format!("{task_id}-instructions"),
            heading,
            vec![anchor.clone()],
            Vec::new(),
        )],
        "instructionSignature": {
            "normalizedText": heading,
            "taskType": "short_answer",
            "expectedQuestionNumbers": [],
            "expectedSlotCount": 0,
            "answerAssignment": "per_slot",
            "evidenceAnchors": [anchor.clone()],
            "confidence": 0.0
        },
        "responseGroups": [],
        "sourceAnchors": [anchor],
        "quality": {"score":0.0,"sourceCoverage":0.0,"hardFailures":["QUESTION_RANGE_UNPARSED"]},
        "reviewState": "unreviewed"
    })
}

fn refresh_group_quality(authoring: &mut Value) {
    let report = authoring
        .get("quality")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let scores = report
        .get("taskScores")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let issues = report
        .get("issues")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(groups) = authoring
        .get_mut("taskGroups")
        .and_then(Value::as_array_mut)
    {
        for group in groups {
            let task_id = group
                .get("taskId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let score = scores.get(&task_id).and_then(Value::as_f64).unwrap_or(0.0);
            let hard_failures = issues
                .iter()
                .filter(|issue| {
                    issue.get("targetId").and_then(Value::as_str) == Some(task_id.as_str())
                        && issue.get("severity").and_then(Value::as_str) == Some("blocking")
                })
                .filter_map(|issue| issue.get("code").and_then(Value::as_str))
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            group["quality"] = json!({
                "score": score,
                "sourceCoverage": if group.get("sourceAnchors").and_then(Value::as_array).is_some_and(|items| !items.is_empty()) { 1.0 } else { 0.0 },
                "hardFailures": hard_failures
            });
        }
    }
}

fn build_shadow_compare(
    job: &ImportJob,
    v1_authoring: &Value,
    v2_authoring: &Value,
    physical_shadow: Option<&Value>,
) -> Value {
    let v1_groups = v1_authoring
        .get("groups")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let v2_groups = v2_authoring
        .get("taskGroups")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let v1_slots = v1_authoring
        .get("questionOrder")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let v2_slots = v2_authoring
        .get("answerSlots")
        .and_then(Value::as_object)
        .map(Map::len)
        .unwrap_or(0);
    json!({
        "schemaVersion": "IeltsAuthoringIRV2CompareReportV1",
        "jobId": job.job_id,
        "status": "complete",
        "summary": {
            "v1GroupCount": v1_groups,
            "v2GroupCount": v2_groups,
            "v1SlotCount": v1_slots,
            "v2SlotCount": v2_slots,
            "v2QualityState": v2_authoring.pointer("/quality/state").cloned().unwrap_or(Value::Null)
        },
        "physicalShadowAvailable": physical_shadow.is_some(),
        "policy": {
            "v1RemainsAuthoritative": true,
            "v2EntersAuthoring": false,
            "v2EntersExport": false,
            "differencesRequireReview": true,
            "pdfPerQuestionLlmRepair": false
        }
    })
}

fn strip_html(input: &str) -> String {
    let mut output = String::new();
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                output.push(' ');
            }
            _ if !in_tag => output.push(ch),
            _ => {}
        }
    }
    normalize_instruction_text(&output)
}

#[cfg(test)]
mod tests {
    use super::instruction_signature::infer_instruction_signature;
    use super::*;
    use chrono::Utc;

    #[test]
    fn pdf_passage_layout_recovery_preserves_source_words_and_subheadings() {
        let mut source = semantic_line("source", "A sentence wraps onto its next line.", 0, "g1");
        source.source_anchor["nodeIds"] = json!(["g1", "g2"]);
        let mut first = semantic_line("line-1", "A s e n t e n c e w r a p s", 0, "g1");
        first.bbox = Some([72.0, 100.0, 300.0, 12.0]);
        let mut second = semantic_line("line-2", "o n t o i t s n e x t l i n e .", 0, "g2");
        second.bbox = Some([72.0, 116.0, 200.0, 12.0]);
        let mut heading = semantic_line("heading", "Short heading", 0, "g3");
        heading.bbox = Some([72.0, 88.0, 200.0, 12.0]);
        let physical = vec![heading.clone(), first, second];
        let restored = passage_physical_lines(&[heading, source], &physical);
        assert_eq!(restored[1].text, "A sentence wraps");
        assert_eq!(restored[2].text, "onto its next line.");
        let nodes = reading::passage_nodes_with_layout("", &restored, vec![], true);
        assert_eq!(
            nodes.len(),
            2,
            "a source subheading cannot merge with prose"
        );
        assert_eq!(
            nodes[1]["children"][0]["text"],
            "A sentence wraps onto its next line."
        );
        let lines = [
            semantic_line("a", "First sentence.", 0, "a"),
            semantic_line("b", "“Next sentence.”", 0, "b"),
        ];
        let split = split_source_text_at_physical_lines(
            "First sentence. “Next sentence.”",
            &[&lines[0], &lines[1]],
        );
        assert_eq!(split, vec!["First sentence.", "“Next sentence.”"]);
    }

    fn semantic_line(id: &str, text: &str, page_index: i32, node_id: &str) -> SemanticLine {
        SemanticLine {
            id: id.to_string(),
            text: text.to_string(),
            source_anchor: json!({"nodeIds":[node_id]}),
            page_index,
            order: 0,
            role: String::new(),
            bbox: None,
        }
    }

    fn anchored_semantic_line(
        id: &str,
        text: &str,
        page_index: i32,
        node_id: &str,
    ) -> SemanticLine {
        let mut line = semantic_line(id, text, page_index, node_id);
        line.source_anchor = json!({
            "sourceFileId":"source-1",
            "pageIndex":page_index,
            "nodeIds":[node_id],
            "extractionMode":"pdf_native",
            "sourceHash":"a".repeat(64)
        });
        line
    }

    #[test]
    fn passage_preamble_is_preserved_as_supporting_source_evidence() {
        let lines = vec![
            anchored_semantic_line(
                "line-1",
                "You should spend about 20 minutes on Questions 1-13, which are based on Reading",
                0,
                "g1",
            ),
            anchored_semantic_line("line-2", "Passage 1 below.", 0, "g2"),
            anchored_semantic_line("line-3", "Passage title", 0, "g3"),
        ];

        let anchors = passage_preamble_anchors(&lines, &BTreeSet::from([0]));

        assert_eq!(anchors.len(), 2);
        assert_eq!(anchors[0]["nodeIds"], json!(["g1"]));
        assert_eq!(anchors[1]["nodeIds"], json!(["g2"]));
    }

    #[test]
    fn task_group_source_evidence_includes_all_rebound_group_lines() {
        let lines = vec![
            anchored_semantic_line("line-1", "Questions 1-2", 0, "g1"),
            anchored_semantic_line("line-2", "A option", 0, "g2"),
            anchored_semantic_line("line-3", "2 final prompt", 0, "g3"),
        ];

        let anchors =
            group_source_anchors(&[], &[], &lines, &lines, "source-1", &"a".repeat(64), "pdf");
        let node_ids = anchors
            .iter()
            .flat_map(|anchor| {
                anchor
                    .get("nodeIds")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
            })
            .filter_map(Value::as_str)
            .collect::<Vec<_>>();

        assert_eq!(node_ids, vec!["g1", "g2", "g3"]);
    }

    #[test]
    fn shared_prompt_recovers_question_text_when_v1_prompt_is_empty() {
        let lines = vec![
            semantic_line("heading", "Questions 14 and 15", 0, "heading"),
            semantic_line("choose", "Choose TWO letters, A-E.", 0, "choose"),
            semantic_line(
                "write",
                "Write the correct letters in boxes 14 and 15.",
                0,
                "write",
            ),
            semantic_line(
                "question",
                "According to the writer, which TWO are characteristics of the approach?",
                0,
                "question",
            ),
            semantic_line("options", "A first option B second option", 0, "options"),
        ];
        let v1_group = json!({"questions":[{"prompt":""}]});

        assert_eq!(
            shared_prompt(Some(&v1_group), &lines, Some(14)),
            "According to the writer, which TWO are characteristics of the approach?"
        );
    }

    #[test]
    fn completion_prompt_fallback_preserves_source_instructions() {
        let lines = vec![
            semantic_line("heading", "Questions 24-26", 0, "heading"),
            semantic_line("complete", "Complete the summary below.", 0, "complete"),
            semantic_line(
                "choose",
                "Choose ONE WORD ONLY from the passage for each answer.",
                0,
                "choose",
            ),
            semantic_line("write", "Write your answers in boxes 24-26.", 0, "write"),
        ];

        let (text, anchors) = completion_prompt_fallback(&lines).expect("fallback prompt");
        assert_eq!(
            text,
            "Complete the summary below. Choose ONE WORD ONLY from the passage for each answer. Write your answers in boxes 24-26."
        );
        assert_eq!(anchors.len(), 3);
    }

    #[test]
    fn group_source_evidence_closes_same_page_physical_span_without_cross_page_leak() {
        let mut first = anchored_semantic_line("physical-1", "Question heading", 0, "g1");
        first.bbox = Some([10.0, 10.0, 100.0, 10.0]);
        let mut middle = anchored_semantic_line("physical-2", "Option legend", 0, "g2");
        middle.bbox = Some([10.0, 22.0, 100.0, 10.0]);
        let mut last = anchored_semantic_line("physical-3", "Question prompt", 0, "g3");
        last.bbox = Some([10.0, 34.0, 100.0, 10.0]);
        let other_page = anchored_semantic_line("physical-4", "Other page", 1, "g4");
        let physical = vec![first, middle, last, other_page];

        let anchors = group_source_anchors(
            &[
                physical[0].source_anchor.clone(),
                physical[2].source_anchor.clone(),
            ],
            &[],
            &[],
            &physical,
            "source-1",
            &"a".repeat(64),
            "pdf",
        );
        let node_ids = anchors
            .iter()
            .flat_map(anchor_node_ids)
            .collect::<BTreeSet<_>>();
        assert!(node_ids.contains("g1"));
        assert!(node_ids.contains("g2"));
        assert!(node_ids.contains("g3"));
        assert!(!node_ids.contains("g4"));
    }

    #[test]
    fn passage_preamble_does_not_cross_into_question_page() {
        let lines = vec![
            anchored_semantic_line(
                "line-1",
                "You should spend about 20 minutes on Questions 1-13, which are based on Reading",
                0,
                "g1",
            ),
            anchored_semantic_line("line-2", "Passage 1 below.", 0, "g2"),
            anchored_semantic_line("line-3", "Question page text", 1, "g3"),
        ];
        let anchors = passage_preamble_anchors(&lines, &BTreeSet::from([1]));
        assert!(anchors.is_empty());
    }

    #[test]
    fn v1_evidence_rebinds_only_to_a_unique_same_page_physical_line() {
        let physical = vec![
            semantic_line("physical-1", "Questions 1 - 2", 0, "g1"),
            semantic_line("physical-2", "Repeated", 0, "g2"),
            semantic_line("physical-3", "Repeated", 0, "g3"),
            semantic_line("physical-4", "Other page", 1, "g4"),
        ];
        let mut evidence = vec![
            semantic_line("b1", "Questions 1-2", 0, "b1"),
            semantic_line("b2", "Repeated", 0, "b2"),
            semantic_line("b3", "Other page", 0, "b3"),
        ];

        rebind_lines_to_physical(&mut evidence, &physical);

        assert_eq!(evidence[0].source_anchor["nodeIds"], json!(["g1"]));
        assert_eq!(evidence[1].source_anchor["nodeIds"], json!(["b2"]));
        assert_eq!(evidence[2].source_anchor["nodeIds"], json!(["b3"]));
    }

    #[test]
    fn v1_block_rebinds_to_every_line_in_a_unique_contiguous_physical_span() {
        let mut first = semantic_line("physical-1", "A long passage starts", 0, "g1");
        first.bbox = Some([10.0, 20.0, 100.0, 10.0]);
        let mut second = semantic_line("physical-2", "and continues here.", 0, "g2");
        second.bbox = Some([10.0, 32.0, 90.0, 10.0]);
        let physical = vec![first, second];
        let mut evidence = vec![semantic_line(
            "b1",
            "A long passage starts and continues here.",
            0,
            "b1",
        )];

        rebind_lines_to_physical(&mut evidence, &physical);

        assert_eq!(evidence[0].source_anchor["nodeIds"], json!(["g1", "g2"]));
        assert_eq!(evidence[0].bbox, Some([10.0, 20.0, 100.0, 22.0]));
        assert_eq!(evidence[0].source_anchor["bbox"]["height"], json!(22.0));
    }

    #[test]
    fn v1_evidence_bbox_fallback_rebinds_all_overlapping_physical_lines() {
        let mut first = semantic_line("physical-1", "First physical line", 0, "g1");
        first.bbox = Some([10.0, 20.0, 100.0, 10.0]);
        let mut second = semantic_line("physical-2", "Second physical line", 0, "g2");
        second.bbox = Some([10.0, 32.0, 90.0, 10.0]);
        let mut other_page = semantic_line("physical-3", "Other page", 1, "g3");
        other_page.bbox = Some([10.0, 20.0, 100.0, 22.0]);
        let physical = vec![first, second, other_page];
        let mut evidence = vec![semantic_line("b1", "Truncated preview", 0, "b1")];
        evidence[0].bbox = Some([5.0, 15.0, 120.0, 35.0]);

        rebind_lines_to_physical(&mut evidence, &physical);

        assert_eq!(evidence[0].source_anchor["nodeIds"], json!(["g1", "g2"]));
        assert_eq!(evidence[0].bbox, Some([10.0, 20.0, 100.0, 22.0]));
    }

    fn job() -> ImportJob {
        ImportJob {
            job_id: "phase4-test-job".to_string(),
            title: "Grammar fixture".to_string(),
            status: crate::JobStatus::Working,
            category: Some("P1".to_string()),
            frequency: Some("medium".to_string()),
            tags: vec!["fixture".to_string()],
            source_files: vec![SourceFile {
                file_id: "file-1".to_string(),
                original_name: "fixture.pdf".to_string(),
                stored_name: "fixture.pdf".to_string(),
                file_type: "pdf".to_string(),
                sha256: "a".repeat(64),
                size_bytes: 1,
                role: "MainQuestion".to_string(),
                imported_at: Utc::now(),
            }],
            active_llm_profile_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            current_step: crate::WorkflowStep::Authoring,
            issue_counts: crate::IssueCounts::default(),
        }
    }

    #[test]
    fn builds_typed_shadow_without_mutating_v1_shape() {
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{
                "groupId":"group-1",
                "questionRange":[1,3],
                "questions":[
                    {"id":"q1","displayNumber":"1","prompt":"First statement","interaction":{"options":["TRUE","FALSE","NOT GIVEN"]},"answer":"TRUE"},
                    {"id":"q2","displayNumber":"2","prompt":"Second statement","interaction":{"options":["TRUE","FALSE","NOT GIVEN"]},"answer":"FALSE"},
                    {"id":"q3","displayNumber":"3","prompt":"Third statement","interaction":{"options":["TRUE","FALSE","NOT GIVEN"]},"answer":"NOT GIVEN"}
                ]
            }],
            "answerKey":{"q1":"TRUE","q2":"FALSE","q3":"NOT GIVEN"},
            "passage":{"htmlBlocks":[]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 1-3",
                "instructionText":"Questions 1-3 Do the following statements agree? TRUE FALSE NOT GIVEN",
                "questionRange":[1,3],
                "kindHint":"true_false_not_given",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Questions 1-3 Do the following statements agree? TRUE FALSE NOT GIVEN","pageIndex":1},
                    {"blockId":"q1","textPreview":"1. First statement","pageIndex":1},
                    {"blockId":"q2","textPreview":"2. Second statement","pageIndex":1},
                    {"blockId":"q3","textPreview":"3. Third statement","pageIndex":1}
                ]
            }],
            "passageCandidates":[]
        });
        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        assert_eq!(
            value.get("schemaVersion").and_then(Value::as_str),
            Some("IeltsAuthoringIRV2")
        );
        assert_eq!(
            value
                .pointer("/taskGroups/0/instructionSignature/taskType")
                .and_then(Value::as_str),
            Some("true_false_not_given")
        );
        assert_eq!(
            value
                .get("answerSlots")
                .and_then(Value::as_object)
                .map(Map::len),
            Some(3)
        );
        assert!(value.pointer("/taskGroups/0/optionBank/title").is_none());
        assert_eq!(
            v1.get("schemaVersion").and_then(Value::as_str),
            Some("ReadingAuthoringIRV1")
        );
    }

    /// 判断题固定选项的语义完全由 label 承载；说明区解释文字属于 instructions。
    /// content 为空数组是识别契约（渲染器只显示 label），否则会出现 “TRUE TRUE”。
    fn flatten_ir_text(nodes: &Value) -> String {
        let mut out = Vec::new();
        fn walk(node: &Value, out: &mut Vec<String>) {
            if let Some(text) = node.get("text").and_then(Value::as_str) {
                out.push(text.to_string());
            }
            for key in ["children", "items", "rows", "cells"] {
                if let Some(children) = node.get(key).and_then(Value::as_array) {
                    for child in children {
                        walk(child, out);
                    }
                }
            }
        }
        if let Some(list) = nodes.as_array() {
            for node in list {
                walk(node, &mut out);
            }
        }
        out.join(" ")
    }

    fn tfng_shadow(instruction_text: &str, kind_hint: &str, option_labels: [&str; 3]) -> Value {
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{
                "groupId":"group-1",
                "questionRange":[1,3],
                "questions":[
                    {"id":"q1","displayNumber":"1","prompt":"First statement","interaction":{"options":option_labels},"answer":"TRUE"},
                    {"id":"q2","displayNumber":"2","prompt":"Second statement","interaction":{"options":option_labels},"answer":"FALSE"},
                    {"id":"q3","displayNumber":"3","prompt":"Third statement","interaction":{"options":option_labels},"answer":"NOT GIVEN"}
                ]
            }],
            "answerKey":{"q1":"TRUE","q2":"FALSE","q3":"NOT GIVEN"},
            "passage":{"htmlBlocks":[]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 1-3",
                "instructionText":instruction_text,
                "questionRange":[1,3],
                "kindHint":kind_hint,
                "sectionEvidence":[
                    {"blockId":"h","textPreview":instruction_text,"pageIndex":1},
                    {"blockId":"q1","textPreview":"1. First statement","pageIndex":1},
                    {"blockId":"q2","textPreview":"2. Second statement","pageIndex":1},
                    {"blockId":"q3","textPreview":"3. Third statement","pageIndex":1}
                ]
            }],
            "passageCandidates":[]
        });
        build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap()
    }

    #[test]
    fn tfng_fixed_options_carry_no_content_and_instructions_keep_explanation() {
        let instruction_text = "Questions 1-3 Do the following statements agree with the information given in the passage? TRUE if the statement agrees with the information FALSE if the statement contradicts the information NOT GIVEN if there is no information on this";
        let value = tfng_shadow(
            instruction_text,
            "true_false_not_given",
            ["TRUE", "FALSE", "NOT GIVEN"],
        );
        let group = &value["taskGroups"][0];
        assert!(
            group.get("optionBank").is_none(),
            "固定判断标签不是共享 option bank"
        );
        let responses = group["responseGroups"].as_array().unwrap();
        assert_eq!(responses.len(), 3, "每道判断题应有独立 response group");
        for response in responses {
            let options = response["options"].as_array().expect("判断题需要固定标签");
            let labels: Vec<_> = options
                .iter()
                .filter_map(|option| option.get("label").and_then(Value::as_str))
                .collect();
            assert_eq!(labels, vec!["TRUE", "FALSE", "NOT GIVEN"]);
            for option in options {
                assert_eq!(option["content"], json!([]));
            }
            assert_eq!(response["slotIds"].as_array().unwrap().len(), 1);
        }
        let instructions = flatten_ir_text(group.get("instructions").unwrap_or(&Value::Null));
        assert!(
            instructions.contains("TRUE if the statement agrees with the information"),
            "说明区必须保留 TRUE 的解释文字，实际：{instructions}"
        );
        assert!(
            instructions.contains("NOT GIVEN if there is no information on this"),
            "说明区必须保留 NOT GIVEN 的解释文字，实际：{instructions}"
        );
    }

    #[test]
    fn ynng_fixed_options_carry_no_content_and_instructions_keep_explanation() {
        let instruction_text = "Questions 1-3 Do the following statements agree with the views of the writer? YES if the statement agrees with the views of the writer NO if the statement contradicts the views of the writer NOT GIVEN if it is impossible to say what the writer thinks about this";
        let value = tfng_shadow(
            instruction_text,
            "yes_no_not_given",
            ["YES", "NO", "NOT GIVEN"],
        );
        let group = &value["taskGroups"][0];
        assert!(
            group.get("optionBank").is_none(),
            "固定判断标签不是共享 option bank"
        );
        let responses = group["responseGroups"].as_array().unwrap();
        assert_eq!(responses.len(), 3, "每道判断题应有独立 response group");
        for response in responses {
            let options = response["options"].as_array().expect("判断题需要固定标签");
            let labels: Vec<_> = options
                .iter()
                .filter_map(|option| option.get("label").and_then(Value::as_str))
                .collect();
            assert_eq!(labels, vec!["YES", "NO", "NOT GIVEN"]);
            for option in options {
                assert_eq!(option["content"], json!([]));
            }
            assert_eq!(response["slotIds"].as_array().unwrap().len(), 1);
        }
        let instructions = flatten_ir_text(group.get("instructions").unwrap_or(&Value::Null));
        assert!(
            instructions.contains("YES if the statement agrees with the views of the writer"),
            "说明区必须保留 YES 的解释文字，实际：{instructions}"
        );
        assert!(
            instructions
                .contains("NOT GIVEN if it is impossible to say what the writer thinks about this"),
            "说明区必须保留 NOT GIVEN 的解释文字，实际：{instructions}"
        );
    }

    #[test]
    fn paragraph_labels_use_recovered_instructions_without_physical_question_pages() {
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{"groupId":"group-1", "instruction":["The reading passage has ten paragraphs labelled A–J."],
                "questionRange":[1,1], "questions":[{"id":"q1", "displayNumber":"1", "prompt":"First statement", "interaction":{"options":[]}}]}],
            "answerKey":{"q1":"A"},
            "passage":{"htmlBlocks": (0..10).map(|i| json!({"blockId":format!("p{i}"), "html":format!("Body paragraph number {i}.")})).collect::<Vec<_>>()}
        });
        let split = json!({"questionGroupCandidates":[{
            "groupId":"group-1", "heading":"Questions 1-1", "questionRange":[1,1], "kindHint":"matching_information",
            "instructionText":"Which paragraph contains the following information? Write the correct letter A-J.",
            "sectionEvidence":[{"blockId":"h", "textPreview":"Which paragraph contains the following information? Write the correct letter A-J.","pageIndex":1},
                {"blockId":"q1","textPreview":"1 First statement", "pageIndex":1}]
        }], "passageCandidates":[]});
        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        assert_eq!(
            value["passage"]["paragraphMap"].as_object().unwrap().len(),
            10
        );
        assert!(value["passage"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["type"] == "paragraph")
            .all(|n| n["provenanceStatus"] == "derived"));
        assert_eq!(
            value["quality"]["issues"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|issue| issue["code"] == "PARAGRAPH_LABELS_DERIVED")
                .count(),
            1
        );
        let preview = crate::authoring_v2_commands::compile_authoring_preview_core(&value);
        assert_eq!(preview["ok"], true, "{preview}");
    }

    #[test]
    fn matching_information_uses_each_slot_and_real_paragraph_map() {
        let questions = (1..=2)
            .map(|number| {
                json!({
                    "id":format!("q{number}"),
                    "displayNumber":number.to_string(),
                    "prompt":format!("Statement {number}"),
                    "interaction":{"options":["A","B","C"]}
                })
            })
            .collect::<Vec<_>>();
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{"groupId":"group-1","questionRange":[1,2],"questions":questions}],
            "answerKey":{"q1":"A","q2":"C"},
            "passage":{"htmlBlocks":[
                {"blockId":"label-a","html":"A"},
                {"blockId":"paragraph-a","html":"The first source paragraph."},
                {"blockId":"label-b","html":"B"},
                {"blockId":"paragraph-b","html":"The second source paragraph."},
                {"blockId":"label-c","html":"C"},
                {"blockId":"paragraph-c","html":"The third source paragraph."}
            ]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 1-2",
                "instructionText":"Questions 1-2 Which paragraph contains the following information? Choose the correct letter, A-C.",
                "questionRange":[1,2],
                "kindHint":"matching_information",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Which paragraph contains the following information? Choose the correct letter, A-C.","pageIndex":1},
                    {"blockId":"q1","textPreview":"1 First statement","pageIndex":1},
                    {"blockId":"q2","textPreview":"2 Second statement","pageIndex":1}
                ]
            }],
            "passageCandidates":[]
        });
        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        let group = &value["taskGroups"][0];
        assert_eq!(group["responseGroups"].as_array().unwrap().len(), 2);
        assert!(group.get("optionBank").is_none());
        for response in group["responseGroups"].as_array().unwrap() {
            assert_eq!(response["kind"], json!("matching"));
            assert_eq!(response["slotIds"].as_array().unwrap().len(), 1);
            assert!(response.get("options").is_none());
            assert!(response.get("optionBankRef").is_none());
        }
        assert_eq!(value["answerSlots"]["q1"]["interaction"], json!("radio"));
        assert_eq!(value["answerSlots"]["q2"]["interaction"], json!("radio"));
        assert_eq!(
            value.pointer("/passage/paragraphMap/A"),
            Some(&json!("passage-paragraph-A"))
        );
        assert_eq!(
            value.pointer("/passage/paragraphMap/B"),
            Some(&json!("passage-paragraph-B"))
        );
        assert_eq!(
            value.pointer("/passage/paragraphMap/C"),
            Some(&json!("passage-paragraph-C"))
        );
    }

    #[test]
    fn heading_slots_reference_the_mapped_passage_paragraph_nodes() {
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{"groupId":"group-1","questionRange":[14,15],"questions":[
                {"id":"q14","displayNumber":"14","prompt":"Paragraph A","interaction":{"options":["i","ii"]}},
                {"id":"q15","displayNumber":"15","prompt":"Paragraph B","interaction":{"options":["i","ii"]}}
            ]}],
            "answerKey":{"q14":"i","q15":"ii"},
            "passage":{"htmlBlocks":[
                {"blockId":"label-a","html":"A"},
                {"blockId":"paragraph-a","html":"First paragraph text."},
                {"blockId":"label-b","html":"B"},
                {"blockId":"paragraph-b","html":"Second paragraph text."}
            ]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 14-15",
                "instructionText":"Questions 14-15 Which heading from the list below is most suitable for each paragraph?",
                "questionRange":[14,15],
                "kindHint":"matching_headings",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Which heading from the list below is most suitable for each paragraph?","pageIndex":1},
                    {"blockId":"q14","textPreview":"14 Paragraph A","pageIndex":1},
                    {"blockId":"q15","textPreview":"15 Paragraph B","pageIndex":1}
                ]
            }],
            "passageCandidates":[]
        });
        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        let group = &value["taskGroups"][0];
        assert_eq!(group["responseGroups"].as_array().unwrap().len(), 1);
        for prompt in group["responseGroups"][0]["prompt"].as_array().unwrap() {
            let prompt_id = prompt["id"].as_str().unwrap();
            assert!(
                !value["passage"]["paragraphMap"]
                    .as_object()
                    .unwrap()
                    .values()
                    .any(|host| host.as_str() == Some(prompt_id)),
                "heading prompt duplicates passage host {prompt_id}"
            );
        }
        assert_eq!(
            group.pointer("/responseGroups/0/slotIds"),
            Some(&json!(["q14", "q15"]))
        );
        for (slot, node_id, label) in [
            ("q14", "passage-paragraph-A", "A"),
            ("q15", "passage-paragraph-B", "B"),
        ] {
            assert_eq!(
                value["answerSlots"][slot]["hostType"],
                json!("passage_paragraph")
            );
            assert_eq!(value["answerSlots"][slot]["hostNodeId"], json!(node_id));
            assert_eq!(
                value.pointer(&format!("/passage/paragraphMap/{label}")),
                Some(&json!(node_id))
            );
        }
    }

    #[test]
    fn matching_people_uses_one_source_backed_bank_and_response_group() {
        let questions = (20..=25)
            .map(|number| {
                json!({
                    "id":format!("q{number}"),
                    "displayNumber":number.to_string(),
                    "prompt":format!("Statement {number}"),
                    "interaction":{"options":["A","B","C","D"]}
                })
            })
            .collect::<Vec<_>>();
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{"groupId":"group-1","questionRange":[20,25],"questions":questions}],
            "answerKey":{"q20":"A","q21":"B","q22":"C","q23":"D","q24":"A","q25":"B"},
            "passage":{"htmlBlocks":[]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 20-25",
                "instructionText":"Questions 20-25 Match each statement with the correct person, A, B, C or D. NB You may use any letter more than once.",
                "questionRange":[20,25],
                "kindHint":"matching_features",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Questions 20-25 Match each statement with the correct person, A, B, C or D. NB You may use any letter more than once.","pageIndex":4},
                    {"blockId":"q20","textPreview":"20 Statement 20","pageIndex":4},
                    {"blockId":"q21","textPreview":"21 Statement 21","pageIndex":4},
                    {"blockId":"q22","textPreview":"22 Statement 22","pageIndex":4},
                    {"blockId":"q23","textPreview":"23 Statement 23","pageIndex":4},
                    {"blockId":"q24","textPreview":"24 Statement 24","pageIndex":4},
                    {"blockId":"q25","textPreview":"25 Statement 25","pageIndex":4},
                    {"blockId":"title","textPreview":"List of People","pageIndex":4},
                    {"blockId":"people","textPreview":"A Alan Macfarlane B Professor Ludovic Vallier C Dr Meritxell Huch D Dr Madeline Lancaster","pageIndex":4}
                ]
            }],
            "passageCandidates":[]
        });
        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        let group = &value["taskGroups"][0];
        assert_eq!(
            group["optionBank"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|option| option.get("label").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            vec!["A", "B", "C", "D"]
        );
        assert_eq!(
            group.pointer("/optionBank/options/0/content/0/text"),
            Some(&json!("Alan Macfarlane"))
        );
        assert_eq!(group["responseGroups"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            group.pointer("/responseGroups/0/responseGroupId"),
            Some(&json!("group-1-responses"))
        );
        assert_eq!(
            group.pointer("/responseGroups/0/optionBankRef"),
            Some(&json!("group-1-option-bank"))
        );
        assert_eq!(
            group.pointer("/responseGroups/0/allowOptionReuse"),
            Some(&json!(true))
        );
        assert!(group.pointer("/responseGroups/0/options").is_none());
    }

    #[test]
    fn map_labelling_gets_the_declared_letters_as_its_choices() {
        let bank = map_letter_bank(
            "group-1",
            &TaskTypeV2::PlanMapLabelCompletion,
            Some("A-H"),
            "Label the map below. Write the correct letter, A-H.",
            &[],
        )
        .unwrap();
        assert_eq!(bank["options"].as_array().map(Vec::len), Some(8));
        assert_eq!(bank["options"][7]["label"], json!("H"));
        assert!(map_letter_bank(
            "group-1",
            &TaskTypeV2::DiagramLabelCompletion,
            None,
            "Label the diagram. Write ONE WORD.",
            &[],
        )
        .is_none());
    }

    #[test]
    fn completion_response_ignores_incidental_v1_choice_options() {
        let questions = (24..=26)
            .map(|number| {
                json!({
                    "id":format!("q{number}"),
                    "displayNumber":number.to_string(),
                    "prompt":format!("Sentence {number} ____"),
                    "interaction":{"options":["A","B","C","D"]}
                })
            })
            .collect::<Vec<_>>();
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{"groupId":"group-1","questionRange":[24,26],"questions":questions}],
            "answerKey":{"q24":"alpha","q25":"beta","q26":"gamma"},
            "passage":{"htmlBlocks":[]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 24-26",
                "instructionText":"Questions 24-26 Complete the sentences below. Choose NO MORE THAN TWO WORDS from the passage for each answer.",
                "questionRange":[24,26],
                "kindHint":"sentence_completion",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Questions 24-26 Complete the sentences below. Choose NO MORE THAN TWO WORDS.","pageIndex":1},
                    {"blockId":"q24","textPreview":"24 Sentence 24 ____","pageIndex":1},
                    {"blockId":"q25","textPreview":"25 Sentence 25 ____","pageIndex":1},
                    {"blockId":"q26","textPreview":"26 Sentence 26 ____","pageIndex":1}
                ]
            }],
            "passageCandidates":[]
        });

        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        let response = &value["taskGroups"][0]["responseGroups"][0];
        assert_eq!(
            value.pointer("/taskGroups/0/taskType"),
            Some(&json!("sentence_completion"))
        );
        assert_eq!(response["slotIds"], json!(["q24", "q25", "q26"]));
        assert!(response.get("options").is_none());
        assert!(response.get("optionBankRef").is_none());
        assert_eq!(response["prompt"], json!([]));
        assert_eq!(response["kind"], json!("text_entry"));
        assert_eq!(value["answerSlots"]["q24"]["interaction"], json!("text"));
        let stimulus = value["taskGroups"][0]["stimulus"].as_array().unwrap();
        let stimulus_slot_ids = stimulus
            .iter()
            .flat_map(|node| node.get("children").and_then(Value::as_array))
            .flatten()
            .filter(|node| node.get("type") == Some(&json!("answer_slot")))
            .filter_map(|node| node.get("slotId").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert_eq!(stimulus_slot_ids, vec!["q24", "q25", "q26"]);
    }

    #[test]
    fn fixed_options_from_v1_uses_the_question_specific_source_text() {
        let candidate = json!({
            "classification": {"interaction": {"options": ["A", "B"]}}
        });
        let v1_group = json!({
            "questions": [
                {
                    "displayNumber":"36",
                    "interaction":{"options":["A","B"],"optionTexts":{"A":"q36 A text","B":"q36 B text"}}
                },
                {
                    "displayNumber":"37",
                    "interaction":{"options":["A","B"],"optionTexts":{"A":"q37 A text","B":"q37 B text"}}
                }
            ]
        });
        let q37 = &v1_group["questions"][1];
        let options =
            fixed_options_from_v1("group-1-37", &candidate, Some(&v1_group), Some(q37), &[]);
        assert_eq!(options[0]["label"], "A");
        assert_eq!(options[0]["content"][0]["text"], "q37 A text");
        assert_eq!(options[1]["content"][0]["text"], "q37 B text");
    }

    #[test]
    fn completion_word_bank_is_bound_to_response_and_removed_from_stimulus() {
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{"groupId":"group-1","questionRange":[36,37],"questions":[
                {"id":"q36","displayNumber":"36","prompt":"One method would ______ asteroids at the planet.","interaction":{"options":["A","B","C","D","E","F","G","H","I"]}},
                {"id":"q37","displayNumber":"37","prompt":"The rockets would take years to ______ the distance.","interaction":{"options":["A","B","C","D","E","F","G","H","I"]}}
            ]}],
            "answerKey":{"q36":"C","q37":"E"},
            "passage":{"htmlBlocks":[]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 36-37",
                "instructionText":"Questions 36-37 Complete the summary using a word A-I from the box.",
                "questionRange":[36,37],
                "kindHint":"summary_completion",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Questions 36-37","pageIndex":5},
                    {"blockId":"instruction","textPreview":"Complete the summary using a word A-I from the box.","pageIndex":5},
                    {"blockId":"q36","textPreview":"One method would 36 ______ asteroids at the planet.","pageIndex":5},
                    {"blockId":"q37","textPreview":"The rockets would take years to 37 ______ the distance.","pageIndex":5},
                    {"blockId":"bank-title","textPreview":"List of words","pageIndex":5},
                    {"blockId":"bank-a","textPreview":"A cover","pageIndex":5},
                    {"blockId":"bank-g","textPreview":"G power","pageIndex":5},
                    {"blockId":"bank-d","textPreview":"D increase","pageIndex":5},
                    {"blockId":"bank-b","textPreview":"B create","pageIndex":5},
                    {"blockId":"bank-e","textPreview":"E land","pageIndex":5},
                    {"blockId":"bank-h","textPreview":"H rise","pageIndex":5},
                    {"blockId":"bank-c","textPreview":"C hit","pageIndex":5},
                    {"blockId":"bank-f","textPreview":"F drive","pageIndex":5},
                    {"blockId":"bank-i","textPreview":"I shoot","pageIndex":5}
                ]
            }],
            "passageCandidates":[]
        });
        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        let group = &value["taskGroups"][0];
        assert_eq!(
            group["optionBank"]["options"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|option| option.get("label").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            vec!["A", "B", "C", "D", "E", "F", "G", "H", "I"]
        );
        assert_eq!(
            group.pointer("/responseGroups/0/optionBankRef"),
            Some(&json!("group-1-option-bank"))
        );
        assert_eq!(group["responseGroups"][0]["kind"], json!("matching"));
        assert_eq!(group["responseGroups"][0]["allowOptionReuse"], json!(false));
        assert_eq!(
            value["answerSlots"]["q36"]["interaction"],
            json!("dragdrop")
        );
        let stimulus_json = serde_json::to_string(&group["stimulus"]).unwrap();
        assert!(!stimulus_json.contains("cover"));
        assert!(!stimulus_json.contains("shoot"));
    }

    #[test]
    fn resolved_completion_bank_reuse_reaches_response_contract() {
        let expression = QuestionNumberExpressionV2::Range { start: 1, end: 4 };
        let signature = infer_instruction_signature(
            "Complete the notes using a word A-C from the box.",
            &expression,
            Some("note_completion"),
            Vec::new(),
        )
        .signature;
        let response = response_value(
            "task-responses",
            "matching",
            Vec::new(),
            vec!["q1".to_string(), "q2".to_string()],
            None,
            Some("task-option-bank".to_string()),
            true,
            &signature,
            &TaskTypeV2::NoteCompletion,
            &[],
        );
        assert_eq!(response["allowOptionReuse"], json!(true));
    }

    #[test]
    fn incomplete_table_does_not_fabricate_per_question_prompts() {
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{"groupId":"group-1","questionRange":[1,2],"questions":[
                {"id":"q1","displayNumber":"1","prompt":"First table row","interaction":{"options":[]}},
                {"id":"q2","displayNumber":"2","prompt":"Second table row","interaction":{"options":[]}}
            ]}],
            "answerKey":{"q1":"alpha","q2":"beta"},
            "passage":{"htmlBlocks":[]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 1-2",
                "instructionText":"Questions 1-2 Complete the table below. Write NO MORE THAN TWO WORDS for each answer.",
                "questionRange":[1,2],
                "kindHint":"table_completion",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Questions 1-2","pageIndex":1},
                    {"blockId":"instruction","textPreview":"Complete the table below. Write NO MORE THAN TWO WORDS for each answer.","pageIndex":1},
                    {"blockId":"q1","textPreview":"1 First table row","pageIndex":1},
                    {"blockId":"q2","textPreview":"2 Second table row","pageIndex":1}
                ]
            }],
            "passageCandidates":[]
        });
        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        let group = &value["taskGroups"][0];
        assert_eq!(group["taskType"], json!("table_completion"));
        assert!(!group
            .get("stimulus")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|node| node.get("type").and_then(Value::as_str) == Some("table")));
        assert_eq!(group["responseGroups"][0]["prompt"], json!([]));
    }

    #[test]
    fn choose_two_aligns_unordered_answer_assignment_and_compiles() {
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{
                "groupId":"group-1",
                "questionRange":[14,15],
                "questions":[
                    {"id":"q14","displayNumber":"14","prompt":"and","interaction":{"options":["A","B","C","D","E"]}},
                    {"id":"q15","displayNumber":"15","prompt":"and","interaction":{"options":["A","B","C","D","E"]}}
                ]
            }],
            "answerKey":{"q14":"A","q15":"D"},
            "passage":{"htmlBlocks":[]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 14 and 15",
                "instructionText":"Questions 14 and 15 Choose TWO letters, A-E.",
                "questionRange":[14,15],
                "kindHint":"multi_choice",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Questions 14 and 15 Choose TWO letters, A-E.","pageIndex":4},
                    {"blockId":"prompt","textPreview":"Which TWO characteristics apply?","pageIndex":4},
                    {"blockId":"options","textPreview":"A First B Second C Third D Fourth E Fifth","pageIndex":4}
                ]
            }],
            "passageCandidates":[]
        });
        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        assert_eq!(
            value.pointer("/taskGroups/0/responseGroups/0/responseGroupId"),
            Some(&json!("group-1-responses"))
        );
        assert_eq!(
            value.pointer("/taskGroups/0/responseGroups/0/assignment"),
            Some(&json!("unordered_set"))
        );
        assert_eq!(
            value.pointer("/taskGroups/0/responseGroups/0/scoringPolicy"),
            Some(&json!("per_slot_ielts_normalized"))
        );
        assert_eq!(
            value.pointer("/answerKey/q14/assignment"),
            Some(&json!("unordered_set"))
        );
        assert_eq!(
            value.pointer("/answerKey/q15/assignment"),
            Some(&json!("unordered_set"))
        );
        assert_eq!(
            value.pointer("/quality/compilerProbes/v2Runtime/status"),
            Some(&json!("passed"))
        );
        assert_eq!(
            value.pointer("/quality/compilerProbes/v1Compatibility/status"),
            Some(&json!("skipped"))
        );
    }

    #[test]
    fn malformed_choose_two_range_keeps_one_shared_budget_and_fails_closed() {
        let v1 = json!({
            "schemaVersion":"ReadingAuthoringIRV1",
            "groups":[{
                "groupId":"group-1",
                "questionRange":[14,16],
                "questions":[
                    {"id":"q14","displayNumber":"14","prompt":"shared","interaction":{"options":["A","B","C","D","E"]}},
                    {"id":"q15","displayNumber":"15","prompt":"shared","interaction":{"options":["A","B","C","D","E"]}},
                    {"id":"q16","displayNumber":"16","prompt":"shared","interaction":{"options":["A","B","C","D","E"]}}
                ]
            }],
            "answerKey":{"q14":"A","q15":"D","q16":"B"},
            "passage":{"htmlBlocks":[]}
        });
        let split = json!({
            "questionGroupCandidates":[{
                "groupId":"group-1",
                "heading":"Questions 14-16",
                "instructionText":"Questions 14-16 Choose TWO letters, A-E.",
                "questionRange":[14,16],
                "kindHint":"multi_choice",
                "sectionEvidence":[
                    {"blockId":"h","textPreview":"Questions 14-16 Choose TWO letters, A-E.","pageIndex":4},
                    {"blockId":"prompt","textPreview":"Which TWO characteristics apply?","pageIndex":4},
                    {"blockId":"options","textPreview":"A First B Second C Third D Fourth E Fifth","pageIndex":4}
                ]
            }],
            "passageCandidates":[]
        });

        let value = build_authoring_v2_shadow(&job(), &v1, &split, None, None).unwrap();
        let responses = value["taskGroups"][0]["responseGroups"].as_array().unwrap();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0]["slotIds"], json!(["q14", "q15", "q16"]));
        assert_eq!(responses[0]["cardinality"]["exact"], json!(2));
        assert_eq!(responses[0]["assignment"], json!("unordered_set"));
        assert_eq!(
            value.pointer("/quality/compilerProbes/v2Runtime/status"),
            Some(&json!("failed"))
        );
    }

    #[test]
    fn checked_in_complex_fixture_projects_question_groups_and_slots() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("fixtures/golden/baseline/v1/parser-complex-reading.json");
        let wrapper: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let payload = wrapper.get("payload").unwrap();
        let value = build_authoring_v2_shadow(
            &job(),
            payload.get("authoringIr").unwrap(),
            payload.get("splitCandidates").unwrap(),
            payload.get("documentIr"),
            None,
        )
        .unwrap();
        assert_eq!(
            value
                .get("taskGroups")
                .and_then(Value::as_array)
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(
            value
                .get("answerSlots")
                .and_then(Value::as_object)
                .map(Map::len),
            Some(5)
        );
        assert_eq!(
            value
                .pointer("/taskGroups/0/instructionSignature/taskType")
                .and_then(Value::as_str),
            Some("true_false_not_given")
        );
        assert_eq!(
            value
                .pointer("/taskGroups/1/instructionSignature/taskType")
                .and_then(Value::as_str),
            Some("table_completion")
        );
    }

    #[test]
    fn phase4_fixture_matrix_covers_expression_signature_and_fallback_rules() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("fixtures/golden/synthetic/ielts/phase4-grammar-fixtures.json");
        let matrix: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();

        for case in matrix
            .get("questionExpressions")
            .and_then(Value::as_array)
            .unwrap()
        {
            let text = case.get("text").and_then(Value::as_str).unwrap();
            let parsed = parse_question_expression(text);
            if case
                .get("accepted")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                let expression = parsed.expect("accepted question expression should parse");
                assert_eq!(
                    serde_json::to_value(&expression).unwrap(),
                    case.get("expression").cloned().unwrap()
                );
                assert_eq!(
                    expand_expression(&expression),
                    case.get("numbers")
                        .and_then(Value::as_array)
                        .unwrap()
                        .iter()
                        .filter_map(Value::as_u64)
                        .map(|number| number as u32)
                        .collect::<Vec<_>>()
                );
            } else {
                assert!(parsed.is_none(), "unexpected expression parse for {text}");
            }
        }

        for case in matrix
            .get("instructionSignatures")
            .and_then(Value::as_array)
            .unwrap()
        {
            let expression =
                parse_question_expression(case.get("expression").and_then(Value::as_str).unwrap())
                    .expect("fixture signature expression should parse");
            let result = infer_instruction_signature(
                case.get("text").and_then(Value::as_str).unwrap(),
                &expression,
                case.get("kindHint").and_then(Value::as_str),
                Vec::new(),
            );
            assert_eq!(
                task_type_label(&result.signature.task_type),
                case.get("taskType").and_then(Value::as_str).unwrap()
            );
            assert_eq!(
                result.signature.expected_question_numbers.len(),
                case.get("expectedQuestionCount")
                    .and_then(Value::as_u64)
                    .unwrap() as usize
            );
            if let Some(expected) = case.get("selectionCardinality").and_then(Value::as_u64) {
                assert_eq!(
                    result
                        .signature
                        .selection_cardinality
                        .and_then(|value| value.exact),
                    Some(expected as u32)
                );
            }
            if let Some(expected) = case.get("allowOptionReuse").and_then(Value::as_bool) {
                assert_eq!(result.signature.allow_option_reuse, Some(expected));
            }
            if let Some(expected) = case.get("maxWords").and_then(Value::as_u64) {
                assert_eq!(
                    result
                        .signature
                        .word_limit
                        .as_ref()
                        .and_then(|limit| limit.max_words),
                    Some(expected as u32)
                );
            }
            if let Some(expected) = case.get("maxNumbers").and_then(Value::as_u64) {
                assert_eq!(
                    result
                        .signature
                        .word_limit
                        .as_ref()
                        .and_then(|limit| limit.max_numbers),
                    Some(expected as u32)
                );
            }
        }

        let bank_case = matrix
            .get("semanticScenarios")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .find(|case| {
                case.get("id").and_then(Value::as_str) == Some("matching_people_option_bank")
            })
            .unwrap();
        let lines = bank_case
            .get("lines")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .enumerate()
            .map(|(order, line)| SemanticLine {
                id: line.get("id").and_then(Value::as_str).unwrap().to_string(),
                text: line
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap()
                    .to_string(),
                source_anchor: json!({"nodeIds":[line.get("id").and_then(Value::as_str).unwrap()]}),
                page_index: 0,
                order,
                role: String::new(),
                bbox: None,
            })
            .collect::<Vec<_>>();
        let bank = detect_option_bank(
            &lines,
            bank_case
                .get("instruction")
                .and_then(Value::as_str)
                .unwrap(),
            Some(false),
            true,
            None,
        )
        .expect("matching people fixture should have a closed option bank");
        assert_eq!(
            bank.run.options.len(),
            bank_case
                .get("expectedOptionCount")
                .and_then(Value::as_u64)
                .unwrap() as usize
        );
    }
}

#[cfg(test)]
mod listening_draft_builder_tests {
    use super::*;
    use crate::schema::ielts_authoring_v2::ExamModalityV2;
    use chrono::Utc;

    fn job() -> ImportJob {
        ImportJob {
            job_id: "listening-draft-job".to_string(),
            title: "Listening fixture".to_string(),
            status: crate::JobStatus::Working,
            category: Some("P1".to_string()),
            frequency: Some("medium".to_string()),
            tags: vec![],
            source_files: vec![SourceFile {
                file_id: "file-1".to_string(),
                original_name: "listening.pdf".to_string(),
                stored_name: "listening.pdf".to_string(),
                file_type: "pdf".to_string(),
                sha256: "a".repeat(64),
                size_bytes: 1,
                role: "MainQuestion".to_string(),
                imported_at: Utc::now(),
            }],
            active_llm_profile_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            current_step: crate::WorkflowStep::Authoring,
            issue_counts: crate::IssueCounts::default(),
        }
    }

    const LAYOUT: [(u32, [(u32, u32); 3]); 4] = [
        (1, [(1, 4), (5, 7), (8, 10)]),
        (2, [(11, 16), (17, 20), (0, 0)]),
        (3, [(21, 25), (26, 30), (0, 0)]),
        (4, [(31, 40), (0, 0), (0, 0)]),
    ];

    fn groups() -> Vec<(u32, u32)> {
        LAYOUT
            .iter()
            .flat_map(|(_, ranges)| ranges.iter().copied())
            .filter(|(start, end)| *end > *start)
            .collect()
    }

    fn listening_document() -> Value {
        let mut blocks = vec![json!({"blockId": "title", "text": "Listening"})];
        for (section, ranges) in LAYOUT {
            blocks.push(json!({"blockId": format!("section-{section}"), "text": format!("SECTION {section}")}));
            for (start, end) in ranges {
                if end > start {
                    blocks.push(json!({"blockId": format!("questions-{start}"), "text": format!("Questions {start}-{end}")}));
                }
            }
        }
        json!({"pages": [{"pageIndex": 1, "blocks": blocks}]})
    }

    fn listening_split() -> Value {
        let candidates = groups()
            .iter()
            .enumerate()
            .map(|(index, (start, end))| {
                json!({
                    "groupId": format!("g{}", index + 1),
                    "heading": format!("Questions {start}-{end}"),
                    "instructionText": format!("Questions {start}-{end} Complete the notes below."),
                    "questionRange": [start, end],
                    "kindHint": "note_completion",
                    "sectionEvidence": [{
                        "blockId": format!("questions-{start}"),
                        "textPreview": format!("Questions {start}-{end} Complete the notes below."),
                        "pageIndex": 1
                    }]
                })
            })
            .collect::<Vec<_>>();
        json!({"questionGroupCandidates": candidates, "passageCandidates": []})
    }

    fn build(modality: ExamModalityV2) -> Value {
        build_authoring_v2_shadow_for_modality(
            &job(),
            &json!({"schemaVersion": "ReadingAuthoringIRV1", "groups": []}),
            &listening_split(),
            Some(&listening_document()),
            None,
            modality,
        )
        .expect("draft must build")
    }

    #[test]
    fn a_listening_import_builds_four_sections_and_no_passage() {
        let authoring = build(ExamModalityV2::Listening);
        assert_eq!(authoring["modality"], json!("listening"));
        assert!(
            authoring.get("passage").is_none() || authoring["passage"].is_null(),
            "a listening paper has no passage: {}",
            authoring["passage"]
        );
        let parts = authoring["listening"]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 4, "{authoring}");
        assert_eq!(authoring["listening"]["scope"], json!("complete_exam"));
        assert_eq!(
            parts
                .iter()
                .map(|part| part["partId"].as_str().unwrap().to_string())
                .collect::<Vec<_>>(),
            vec!["part-1", "part-2", "part-3", "part-4"]
        );
        assert_eq!(
            parts
                .iter()
                .map(|part| part["displayLabel"].as_str().unwrap().to_string())
                .collect::<Vec<_>>(),
            vec!["SECTION 1", "SECTION 2", "SECTION 3", "SECTION 4"]
        );
        // Every task group lands in exactly one section, in order.
        let assigned = parts
            .iter()
            .flat_map(|part| part["taskIds"].as_array().unwrap().iter())
            .map(|task_id| task_id.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            assigned,
            vec!["g1", "g2", "g3", "g4", "g5", "g6", "g7", "g8"]
        );
        assert_eq!(
            parts[0]["expectedQuestionNumbers"],
            json!([1, 2, 3, 4, 5, 6, 7, 8, 9, 10])
        );
        assert_eq!(
            parts[3]["expectedQuestionNumbers"],
            json!((31..=40).collect::<Vec<u32>>())
        );
        // Every declared question number appears exactly once across the parts.
        let mut numbers = parts
            .iter()
            .flat_map(|part| part["expectedQuestionNumbers"].as_array().unwrap().iter())
            .map(|value| value.as_u64().unwrap() as u32)
            .collect::<Vec<_>>();
        numbers.sort_unstable();
        assert_eq!(numbers, (1..=40).collect::<Vec<u32>>());
    }

    #[test]
    fn a_listening_draft_without_audio_reports_one_missing_audio_issue_per_part() {
        let authoring = build(ExamModalityV2::Listening);
        let issues = authoring["quality"]["issues"].as_array().unwrap();
        let audio = issues
            .iter()
            .filter(|issue| {
                issue["code"] == json!(crate::ielts_grammar::issue_codes::LISTENING_AUDIO_MISSING)
            })
            .collect::<Vec<_>>();
        assert_eq!(audio.len(), 4, "{issues:?}");
        assert!(audio
            .iter()
            .all(|issue| issue["severity"] == json!("blocking")));
        assert!(authoring["quality"]["hardFailures"]
            .as_array()
            .unwrap()
            .iter()
            .any(|code| code == crate::ielts_grammar::issue_codes::LISTENING_AUDIO_MISSING));
    }

    #[test]
    fn the_reading_path_is_unchanged_by_the_listening_branch() {
        let authoring = build(ExamModalityV2::Reading);
        assert_eq!(authoring["modality"], json!("reading"));
        assert!(authoring.get("listening").is_none() || authoring["listening"].is_null());
        assert!(authoring.get("passage").is_some());
        let issues = authoring["quality"]["issues"].as_array().unwrap();
        assert!(!issues.iter().any(|issue| issue["code"]
            == json!(crate::ielts_grammar::issue_codes::LISTENING_AUDIO_MISSING)));
    }

    #[test]
    fn a_blocked_probe_turns_the_missing_audio_issue_into_a_probe_issue() {
        use crate::listening_audio::canonical_media::apply_bindings_to_authoring;
        use crate::listening_audio::store::ListeningAudioAssetV1;

        let mut authoring = build(ExamModalityV2::Listening);
        let binding = |ordinal: i64, playable: bool| ListeningAudioAssetV1 {
            item_id: "listening-draft-job".to_string(),
            part_ordinal: ordinal,
            managed_path: format!("/tmp/section-{ordinal}.wav"),
            sha256: format!("{:064x}", ordinal),
            size_bytes: 2048,
            mime: Some("audio/wav".to_string()),
            duration_ms: Some(1000),
            probe: json!({
                "sha256": format!("{:064x}", ordinal),
                "mime": "audio/wav",
                "durationMs": 1000,
                "probe": {
                    "status": if playable { "passed" } else { "blocked" },
                    "provider": "symphonia",
                    "providerVersion": "0.6.0",
                    "probedAt": "2026-09-22T00:00:00Z",
                    "issueCodes": if playable { json!([]) } else { json!(["AUDIO_NEAR_SILENT"]) }
                }
            }),
            original_name: format!("section-{ordinal}.wav"),
            created_at: "2026-09-22T00:00:00Z".to_string(),
            playable,
            issue_codes: if playable {
                Vec::new()
            } else {
                vec!["AUDIO_NEAR_SILENT".to_string()]
            },
        };
        let bindings = vec![binding(1, true), binding(2, false)];
        apply_bindings_to_authoring(&mut authoring, &bindings);
        // 这两段音频是用户上传的：它们的资产判据是受管台账，不是 PDF shadow。这台测试没有
        // 台账，就把「台账核对通过」如实喂进去——否则门禁会按「无法核对」fail closed。
        let verified = bindings
            .iter()
            .map(|binding| {
                (
                    crate::listening_audio::canonical_media::audio_asset_id(&binding.sha256),
                    crate::ielts_grammar::quality::ManagedAudioCheckV1::Verified,
                )
            })
            .collect();
        let quality = crate::ielts_grammar::quality::evaluate_quality_with_managed_audio(
            &authoring,
            None,
            Some(&crate::ielts_grammar::quality::ManagedAudioFactsV1::new(
                verified,
            )),
        );
        authoring["quality"] = quality;
        let issues = authoring["quality"]["issues"].as_array().unwrap();
        let codes = |code: &str| {
            issues
                .iter()
                .filter(|issue| issue["code"] == json!(code))
                .collect::<Vec<_>>()
        };
        // Part 1 is bound and passed: no issue. Part 2 probed blocked: its own code.
        // Parts 3 and 4 are still unbound: still `LISTENING_AUDIO_MISSING`.
        assert_eq!(
            codes(crate::ielts_grammar::issue_codes::LISTENING_AUDIO_PROBE_BLOCKED).len(),
            1
        );
        assert_eq!(
            codes(crate::ielts_grammar::issue_codes::LISTENING_AUDIO_MISSING).len(),
            2
        );
        assert!(
            codes(crate::ielts_grammar::issue_codes::LISTENING_AUDIO_PROBE_BLOCKED)[0]["targetId"]
                == json!("part-2")
        );
        // 台账核对通过的这两段音频不该再被拿去和 PDF 的 shadow 比。
        assert!(
            codes(crate::ielts_grammar::issue_codes::ASSET_REFERENCE_MISSING).is_empty(),
            "{:?}",
            codes(crate::ielts_grammar::issue_codes::ASSET_REFERENCE_MISSING)
        );
    }
}
