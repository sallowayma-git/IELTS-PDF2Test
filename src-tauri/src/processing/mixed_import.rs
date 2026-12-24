//! Coarse subject routing before reading passage fan-out / listening aggregation.
//! Original sources, plans, page mappings and partial commit results are durable.
use super::commands::{ImportFileInput, ImportFilesInput};
use crate::job_store::{make_job, save_job};
use crate::util::{job_dir, read_json, safe_job_dir, write_json};
use crate::{CommandResult, CreateJobInput};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SubjectSection {
    #[serde(default)]
    pub id: String,
    pub modality: String,
    pub pages: Vec<u32>,
    #[serde(default)]
    pub label: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MixedPlan {
    pub plan_id: String,
    pub source_name: String,
    pub page_count: u32,
    pub sections: Vec<SubjectSection>,
    pub warnings: Vec<String>,
    pub cloud_enabled: bool,
    pub cloud_profile_id: Option<String>,
    pub cloud_token_budget: u64,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanInput {
    pub files: Vec<ImportFileInput>,
    #[serde(default)]
    pub cloud_enabled: bool,
    pub cloud_profile_id: Option<String>,
    pub cloud_token_budget: Option<u64>,
    #[serde(default)]
    pub classify_with_ai: bool,
    #[serde(default)]
    pub skip_classification: bool,
}
#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanResult {
    pub plans: Vec<MixedPlan>,
    pub rejected: Vec<Rejection>,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct Rejection {
    pub name: String,
    pub reason: String,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommitPlan {
    pub plan_id: String,
    pub sections: Vec<SubjectSection>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommitInput {
    pub plans: Vec<CommitPlan>,
    #[serde(default)]
    pub use_ai_writing: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreatedItem {
    pub item_id: String,
    pub title: String,
    pub modality: String,
}
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommitResult {
    pub created: Vec<CreatedItem>,
    pub rejected: Vec<Rejection>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub completed_sections: Vec<String>,
}

fn heading_subject(line: &str) -> Option<&'static str> {
    let text = line.trim().to_ascii_uppercase();
    let text = text.trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace());
    if text == "LISTENING"
        || text.starts_with("LISTENING TEST")
        || text.starts_with("IELTS LISTENING")
    {
        return Some("listening");
    }
    if text == "READING"
        || text.starts_with("READING PASSAGE")
        || text.starts_with("ACADEMIC READING")
        || text.starts_with("GENERAL TRAINING READING")
    {
        return Some("reading");
    }
    if text == "WRITING"
        || text.starts_with("WRITING TASK")
        || text.starts_with("ACADEMIC WRITING")
        || text.starts_with("GENERAL TRAINING WRITING")
    {
        return Some("writing");
    }
    None
}

pub(crate) fn local_sections(pages: &[String]) -> Vec<SubjectSection> {
    let mut sections: Vec<SubjectSection> = Vec::new();
    let mut current = "unknown";
    for (index, text) in pages.iter().enumerate() {
        let headings = text.lines().filter_map(heading_subject).collect::<Vec<_>>();
        // A page can straddle two subjects. Preserve it in both scopes.
        let mut subjects = Vec::new();
        for heading in headings {
            if subjects.last().copied() != Some(heading) {
                subjects.push(heading);
            }
        }
        if subjects.is_empty() {
            subjects.push(current);
        }
        for subject in subjects {
            if sections.last().is_none_or(|s| s.modality != subject) {
                sections.push(SubjectSection {
                    id: format!("section-{}", sections.len() + 1),
                    modality: subject.into(),
                    pages: Vec::new(),
                    label: String::new(),
                });
            }
            let section = sections.last_mut().unwrap();
            let page = index as u32 + 1;
            if !section.pages.contains(&page) {
                section.pages.push(page);
            }
            current = subject;
        }
    }
    sections
}

/// Heading-based scopes are sufficient for readable continuation pages. Only
/// unassigned or text-poor pages need optional subject-level AI assistance.
fn uncertain_pages(texts: &[String], sections: &[SubjectSection], count: u32) -> Vec<u32> {
    (1..=count)
        .filter(|page| {
            let scopes = sections
                .iter()
                .filter(|s| s.pages.contains(page))
                .collect::<Vec<_>>();
            if scopes.is_empty() || scopes.iter().any(|s| s.modality == "unknown") {
                return true;
            }
            let text = texts
                .get(*page as usize - 1)
                .map(String::as_str)
                .unwrap_or("");
            let strong = text.lines().any(|line| {
                heading_subject(line).is_some()
                    || scopes.iter().any(|s| s.modality == "listening")
                        && crate::ielts_grammar::listening_parts::parse_part_heading(line).is_some()
            });
            !strong && text.chars().filter(|c| !c.is_whitespace()).count() < 80
        })
        .collect()
}

fn printed_test(label: &str) -> Option<u32> {
    let upper = label.to_ascii_uppercase();
    upper.match_indices("TEST").find_map(|(index, _)| {
        if upper[..index]
            .chars()
            .last()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        {
            return None;
        }
        let rest = upper[index + 4..]
            .trim_start_matches(|c: char| c.is_whitespace() || c == '_' || c == '-');
        let digits = rest
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>();
        digits.parse().ok()
    })
}

fn normalize_sections(
    mut sections: Vec<SubjectSection>,
    count: u32,
    warnings: &mut Vec<String>,
) -> Vec<SubjectSection> {
    let mut claimed = BTreeSet::new();
    let mut out: Vec<SubjectSection> = Vec::new();
    for section in &mut sections {
        section.modality = section.modality.trim().to_ascii_lowercase();
        if !["reading", "listening", "writing", "unknown"].contains(&section.modality.as_str()) {
            section.modality = "unknown".into();
            warnings.push("无法确定的科目已保留为待分类，可人工选择后继续。".into());
        }
        section.pages.retain(|p| *p > 0 && *p <= count);
        section.pages.sort_unstable();
        section.pages.dedup();
        if section.pages.is_empty() {
            continue;
        }
        if section.pages.iter().any(|p| claimed.contains(p)) {
            warnings.push("部分页面同时涉及多个科目，已保留在相应片段中，请核对共享页。".into());
        }
        claimed.extend(section.pages.iter().copied());
        if let Some(previous) = out.last_mut() {
            let different_tests = matches!((printed_test(&previous.label),printed_test(&section.label)),(Some(a),Some(b)) if a!=b);
            let adjacent = previous
                .pages
                .last()
                .zip(section.pages.first())
                .is_some_and(|(last, first)| *first <= last.saturating_add(1));
            if previous.modality == section.modality
                && section.modality != "unknown"
                && !different_tests
                && adjacent
            {
                previous.pages.extend(section.pages.iter().copied());
                previous.pages.sort_unstable();
                previous.pages.dedup();
                let test = printed_test(&previous.label)
                    .or_else(|| printed_test(&section.label))
                    .map(|n| format!("Test {n} · "))
                    .unwrap_or_default();
                previous.label = format!(
                    "{test}{}整段",
                    match section.modality.as_str() {
                        "listening" => "听力",
                        "reading" => "阅读",
                        _ => "写作",
                    }
                );
                continue;
            }
        }
        section.id = format!("section-{}", out.len() + 1);
        out.push(section.clone());
    }
    let missing = (1..=count)
        .filter(|p| !claimed.contains(p))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        warnings.push("未确定科目的页面已单独保留为待分类，没有丢弃。".into());
        out.push(SubjectSection {
            id: format!("section-{}", out.len() + 1),
            modality: "unknown".into(),
            pages: missing,
            label: "待分类页面".into(),
        });
    }
    out
}

pub(crate) fn plan_at_root(root: &Path, input: PlanInput) -> CommandResult<PlanResult> {
    let mut result = PlanResult::default();
    let budget = super::commands::normalize_cloud_token_budget(input.cloud_token_budget)?;
    for file in input.files {
        let planned = (|| -> CommandResult<MixedPlan> {
            if !file.name.to_ascii_lowercase().ends_with(".pdf") {
                return Err("整卷粗切目前支持 PDF，其他文档请使用分类导入入口。".into());
            }
            if std::fs::metadata(&file.path)
                .map_err(|e| e.to_string())?
                .len()
                > 128 * 1024 * 1024
            {
                return Err("PDF 超过 128 MB 导入上限。".into());
            }
            let pdf =
                lopdf::Document::load(&file.path).map_err(|e| format!("PDF 无法读取：{e}"))?;
            let count = pdf.get_pages().len() as u32;
            if count == 0 {
                return Err("PDF 没有可读取的页面。".into());
            }
            let job = make_job(CreateJobInput {
                title: Some(format!("{} · 整卷粗切", file.name)),
                category: None,
                frequency: None,
                tags: None,
                llm_profile_id: input.cloud_profile_id.clone(),
            });
            write_json(
                &job_dir(root, &job.job_id).join("mixed-import-internal.json"),
                &json!({"kind":"mixed_subject_source"}),
            )?;
            save_job(root, &job)?;
            let staged = crate::job_commands::stage_source_file(
                root,
                &job.job_id,
                &file.path,
                "MainQuestion",
            )?;
            write_json(
                &job_dir(root, &job.job_id).join(super::commands::CLOUD_TOKEN_BUDGET_FILE),
                &json!({"tokenBudget":budget}),
            )?;
            let mut warnings = vec![
                "粗切结果可人工调整；未知页面和原始 PDF 会保留，分类不确定不阻止建立题稿。".into(),
            ];
            let texts = crate::pdf_geometry::extract_text_by_pages_guarded(&file.path).unwrap_or_default();
            let mut sections = if input.skip_classification {
                Vec::new()
            } else {
                local_sections(&texts)
            };
            let uncertain = uncertain_pages(&texts, &sections, count);
            if !input.skip_classification
                && input.cloud_enabled
                && input.classify_with_ai
                && !uncertain.is_empty()
            {
                if let Some(profile) = input.cloud_profile_id.as_deref() {
                    let review = uncertain.iter().take(6).copied().collect::<Vec<_>>();
                    let mut scope = review.clone();
                    for page in [
                        review[0].saturating_sub(1),
                        review[review.len() - 1].saturating_add(1),
                    ] {
                        if scope.len() < 6 && page > 0 && page <= count && !scope.contains(&page) {
                            scope.push(page);
                        }
                    }
                    scope.sort_unstable();
                    write_json(
                        &job_dir(root, &job.job_id).join("coarse-review-pages.json"),
                        &json!({"pages":scope}),
                    )?;
                    let cache_key = coarse_cache_key(
                        &staged.sha256,
                        &scope,
                        profile,
                        &crate::llm_profiles::find_profile(root, profile).unwrap_or_default(),
                    );
                    let cache = root
                        .join("cache/mixed-subjects")
                        .join(format!("{cache_key}.json"));
                    let cached = read_json::<Value>(&cache).ok();
                    let raw = if let Some(raw) = cached {
                        warnings.push("已复用该文件的科目核对结果，本次未调用粗切 AI。".into());
                        Ok(raw)
                    } else {
                        crate::cloud_direct::run_import_evidence_mode(
                            root,
                            &job.job_id,
                            profile,
                            "modality_manifest",
                        )
                    };
                    match raw {
                        Ok(raw) => match serde_json::from_value::<Vec<SubjectSection>>(
                            raw["sections"].clone(),
                        ) {
                            Ok(ai) if !ai.is_empty() => {
                                let mut claimed = BTreeSet::new();
                                let mut refined = Vec::new();
                                for mut section in ai {
                                    section.pages.retain(|p| review.contains(p));
                                    if !section.pages.is_empty() {
                                        claimed.extend(section.pages.iter().copied());
                                        refined.push(section);
                                    }
                                }
                                let cacheable = refined.iter().any(|s| {
                                    matches!(
                                        s.modality.to_ascii_lowercase().as_str(),
                                        "reading" | "listening" | "writing"
                                    )
                                });
                                for section in &mut sections {
                                    section.pages.retain(|p| !claimed.contains(p));
                                }
                                sections.extend(refined);
                                sections.retain(|s| !s.pages.is_empty());
                                sections.sort_by_key(|s| {
                                    s.pages.iter().min().copied().unwrap_or(u32::MAX)
                                });
                                if cacheable {
                                    let _ = write_json(&cache, &raw);
                                }
                                warnings.push(format!("AI 只辅助核对不确定页 {:?}，其余沿用本地分类；超出本次少量核对范围的页面可人工处理。",review));
                                warnings.extend(
                                    raw["warnings"]
                                        .as_array()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(Value::as_str)
                                        .map(str::to_string),
                                );
                            }
                            _ => warnings.push(
                                "AI 未给出可用分类，已保留本地结果，可人工调整或跳过。".into(),
                            ),
                        },
                        Err(error) => warnings.push(format!(
                            "AI 粗切未完成，已保留本地分类与原文件：{}",
                            error.chars().take(160).collect::<String>()
                        )),
                    }
                }
            }
            let sections = normalize_sections(sections, count, &mut warnings);
            let plan = MixedPlan {
                plan_id: job.job_id,
                source_name: file.name.clone(),
                page_count: count,
                sections,
                warnings,
                cloud_enabled: input.cloud_enabled,
                cloud_profile_id: input.cloud_profile_id.clone(),
                cloud_token_budget: budget,
            };
            write_json(
                &job_dir(root, &plan.plan_id).join("mixed-import-plan.json"),
                &plan,
            )?;
            Ok(plan)
        })();
        match planned {
            Ok(plan) => result.plans.push(plan),
            Err(reason) => result.rejected.push(Rejection {
                name: file.name,
                reason,
            }),
        }
    }
    Ok(result)
}

/// A cached classification is only the answer of the model that produced it.
fn coarse_cache_key(sha256: &str, scope: &[u32], profile_id: &str, profile: &Value) -> String {
    use sha2::{Digest, Sha256};
    let identity = serde_json::json!([
        profile_id,
        profile["model"],
        profile["baseUrl"],
        profile["protocol"]
    ]);
    format!(
        "{:x}",
        Sha256::digest(
            format!(
                "coarse-v3:{sha256}:{scope:?}:{identity}:{}",
                include_str!("../../resources/cloud-direct/mixed/sections.md")
            )
            .as_bytes()
        )
    )
}

fn section_pdf(
    root: &Path,
    plan: &MixedPlan,
    section: &SubjectSection,
) -> CommandResult<std::path::PathBuf> {
    let job = crate::job_store::load_job(root, &plan.plan_id)?;
    let (_, original) = crate::auto_pipeline::main_source_for_cloud(root, &job)?;
    let output = safe_job_dir(root, &plan.plan_id)?
        .join("subject-sections")
        .join(format!("{}.pdf", section.id));
    std::fs::create_dir_all(output.parent().unwrap()).map_err(|e| e.to_string())?;
    let segment = super::pdf_split::PdfSplitSegment {
        label: section.label.clone(),
        test: None,
        passage: 1,
        pages: section.pages.clone(),
        shares_start_page: false,
        question_range: None,
        signals: vec![],
        confidence: "medium".into(),
        answers: vec![],
        fallback_answer_pages: vec![],
    };
    let pdf_plan = super::pdf_split::PdfSplitPlan {
        page_count: plan.page_count,
        ..Default::default()
    };
    super::pdf_split::write_segment_pdf(&original, &pdf_plan, &segment, &output)?;
    Ok(output)
}

fn local_writing_tasks(text: &str) -> Vec<Value> {
    let mut tasks: Vec<Value> = Vec::new();
    for line in text.lines() {
        let normalized = line.trim().to_ascii_uppercase().replace(' ', "");
        let task_type = if normalized.starts_with("WRITINGTASK1") || normalized == "TASK1" {
            Some("task1")
        } else if normalized.starts_with("WRITINGTASK2") || normalized == "TASK2" {
            Some("task2")
        } else {
            None
        };
        if let Some(kind) = task_type {
            tasks.push(json!({"taskType":kind,"promptText":line,"sourcePages":[]}));
        } else if let Some(task) = tasks.last_mut() {
            let old = task["promptText"].as_str().unwrap_or("");
            task["promptText"] = json!(format!("{old}\n{line}"));
        }
    }
    tasks
}

fn import_writing(
    root: &Path,
    plan: &MixedPlan,
    section: &SubjectSection,
    pdf: &Path,
    use_ai: bool,
) -> CommandResult<Vec<CreatedItem>> {
    let source_job = make_job(CreateJobInput {
        title: Some(format!("{} · 写作提取", plan.source_name)),
        category: None,
        frequency: None,
        tags: None,
        llm_profile_id: plan.cloud_profile_id.clone(),
    });
    write_json(
        &job_dir(root, &source_job.job_id).join("mixed-import-internal.json"),
        &json!({"kind":"writing_source_evidence"}),
    )?;
    save_job(root, &source_job)?;
    crate::job_commands::stage_source_file(
        root,
        &source_job.job_id,
        &pdf.to_string_lossy(),
        "MainQuestion",
    )?;
    write_json(
        &job_dir(root, &source_job.job_id).join(super::commands::CLOUD_TOKEN_BUDGET_FILE),
        &json!({"tokenBudget":plan.cloud_token_budget}),
    )?;
    let text = crate::pdf_geometry::extract_text_by_pages_guarded(pdf).unwrap_or_default().join("\n");
    let mut tasks = local_writing_tasks(&text);
    let mut warnings = Vec::new();
    if use_ai && plan.cloud_enabled {
        if let Some(profile) = plan.cloud_profile_id.as_deref() {
            match crate::cloud_direct::run_import_evidence_mode(
                root,
                &source_job.job_id,
                profile,
                "writing_tasks",
            ) {
                Ok(raw) => {
                    if let Some(ai) = raw["tasks"].as_array().filter(|items| !items.is_empty()) {
                        tasks = ai.clone();
                    }
                    warnings.extend(
                        raw["warnings"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(str::to_string),
                    );
                }
                Err(error) => {
                    warnings.push(format!("AI 提取未完成，保留本地文字或待填写草稿：{error}"))
                }
            }
        }
    }
    if tasks.is_empty() {
        tasks.push(json!({"taskType":"task1","promptText":text,"warnings":["未能确定 Task 边界，请核对原 PDF 并补充。"]}));
    }
    let mut created = Vec::new();
    for task in tasks {
        let mut task_warnings = warnings.clone();
        let kind = match task["taskType"].as_str() {
            Some("task2") => "task2",
            _ => "task1",
        };
        let title = task["title"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("{} · {}", plan.source_name, kind));
        let mut job =
            crate::writing_store::make_writing_job(crate::writing_store::CreateWritingJobInput {
                title: Some(title),
                task_type: Some(kind.into()),
                prompt_text: Some(task["promptText"].as_str().unwrap_or("").into()),
                ..Default::default()
            });
        use sha2::{Digest, Sha256};
        let identity = format!(
            "{}:{}:{}:{}",
            plan.plan_id,
            section.id,
            serde_json::to_string(&section.pages).unwrap_or_default(),
            created.len()
        );
        job.job_id =
            format!("writing-mixed-{:x}", Sha256::digest(identity.as_bytes()))[..46].to_string();
        if let Ok(existing) = crate::writing_store::load_writing_job(root, &job.job_id) {
            created.push(CreatedItem {
                item_id: existing.job_id,
                title: existing.title,
                modality: "writing".into(),
            });
            continue;
        }
        if kind == "task1" {
            if let Some(page) = task["imagePage"].as_u64() {
                if let Ok((images, _)) = crate::auto_pipeline::main_pdf_vision_extraction(
                    root,
                    &crate::job_store::load_job(root, &source_job.job_id)?,
                ) {
                    let path = images["pages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|p| p["pageIndex"].as_u64() == Some(page))
                        .and_then(|p| p["images"].as_array())
                        .and_then(|imgs| imgs.iter().find_map(|img| img["path"].as_str()));
                    if let Some(path) = path {
                        match crate::writing_store::read_writing_image(Path::new(path)) {
                            Ok(image) => job.prompt_image = image,
                            Err(e) => task_warnings
                                .push(format!("图表保留在来源 PDF 中，请手动补充：{e}")),
                        }
                    }
                }
            }
        }
        let dir = crate::util::writing_job_dir(root, &job.job_id);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        std::fs::copy(pdf, dir.join("source.pdf")).map_err(|e| e.to_string())?;
        if job.task_type == "task1" && job.prompt_image.is_empty() {
            task_warnings.push(
                "Task 1 图表尚未提取，可打开保留的来源 PDF 核对，并手动上传、拖入或粘贴图表。"
                    .into(),
            );
        }
        write_json(
            &dir.join("source-import.json"),
            &json!({"planId":plan.plan_id,"sourceJobId":source_job.job_id,"originalName":plan.source_name,"originalPages":section.pages,"task":task,"warnings":task_warnings}),
        )?;
        crate::writing_store::save_writing_job(root, &job)?;
        created.push(CreatedItem {
            item_id: job.job_id,
            title: job.title,
            modality: "writing".into(),
        });
    }
    Ok(created)
}

pub(crate) fn commit_at_root(root: &Path, input: CommitInput) -> CommandResult<CommitResult> {
    let mut total = CommitResult::default();
    for requested in input.plans {
        let folder = safe_job_dir(root, &requested.plan_id)?;
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(folder.join("mixed-commit.lock"))
            .map_err(|e| e.to_string())?;
        fs2::FileExt::lock_exclusive(&lock_file).map_err(|e| e.to_string())?;
        let mut plan: MixedPlan = read_json(&folder.join("mixed-import-plan.json"))?;
        let mut warnings = plan.warnings.clone();
        // Reassign IDs and recover omitted pages; client input never controls file paths.
        plan.sections = normalize_sections(requested.sections, plan.page_count, &mut warnings);
        let journal = folder.join("mixed-import-result.json");
        let mut result: CommitResult = if journal.exists() {
            read_json(&journal)?
        } else {
            CommitResult::default()
        };
        result.rejected.clear();
        result.warnings.extend(warnings);
        result.warnings.sort();
        result.warnings.dedup();
        for section in &plan.sections {
            use sha2::{Digest, Sha256};
            let fingerprint = format!(
                "{:x}",
                Sha256::digest(
                    serde_json::to_vec(&json!({"modality":section.modality,"pages":section.pages}))
                        .map_err(|e| e.to_string())?
                )
            );
            if result.completed_sections.contains(&fingerprint) {
                continue;
            }
            let attempt = (|| -> CommandResult<Vec<CreatedItem>> {
                let pdf = section_pdf(root, &plan, section)?;
                if section.modality == "writing" {
                    return import_writing(root, &plan, section, &pdf, input.use_ai_writing);
                }
                let modality = if section.modality == "listening" {
                    "listening"
                } else {
                    "reading"
                };
                if section.modality == "unknown" {
                    result.warnings.push(
                        "待分类片段已暂存到阅读待确认队列，请核对科目；原始 PDF 已保留。".into(),
                    );
                }
                let title = format!(
                    "{} · {}",
                    plan.source_name,
                    if section.modality == "unknown" {
                        "待分类"
                    } else {
                        modality
                    }
                );
                let split = modality == "reading"
                    && !plan.cloud_enabled
                    && super::pdf_split::plan_pdf_file(&pdf).is_multi();
                let imported = super::commands::import_files_at_root(
                    root,
                    ImportFilesInput {
                        files: vec![ImportFileInput {
                            path: pdf.to_string_lossy().into_owned(),
                            name: format!("{}-{modality}.pdf", section.id),
                            size_bytes: 0,
                            title_hint: Some(title),
                            answer_files: vec![],
                            split_passages: split,
                        }],
                        cloud_enabled: Some(plan.cloud_enabled),
                        cloud_profile_id: plan.cloud_profile_id.clone(),
                        modality: Some(modality.into()),
                        cloud_token_budget: Some(plan.cloud_token_budget),
                        pipeline_mode: Some("direct".into()),
                    },
                )?;
                result
                    .rejected
                    .extend(imported.rejected.into_iter().map(|r| Rejection {
                        name: r.name,
                        reason: r.reason,
                    }));
                for item in &imported.created {
                    if let Err(error) = write_json(
                        &job_dir(root, &item.item_id).join("mixed-import-source.json"),
                        &json!({"planId":plan.plan_id,"originalName":plan.source_name,"originalPages":section.pages,"modality":section.modality}),
                    ) {
                        result
                            .warnings
                            .push(format!("题稿已建立，来源映射未能附加：{error}"));
                    }
                }
                Ok(imported
                    .created
                    .into_iter()
                    .map(|item| CreatedItem {
                        item_id: item.item_id,
                        title: item.title,
                        modality: modality.into(),
                    })
                    .collect())
            })();
            match attempt {
                Ok(items) if !items.is_empty() => {
                    result.created.extend(items);
                    result.completed_sections.push(fingerprint);
                }
                Ok(_) => {}
                Err(reason) => result.rejected.push(Rejection {
                    name: format!("{} · {}", plan.source_name, section.modality),
                    reason,
                }),
            }
            write_json(&journal, &result)?;
        }
        total.created.extend(result.created);
        total.rejected.extend(result.rejected);
        total.warnings.extend(result.warnings);
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn root() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("mixed-import-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }
    fn input(path: &Path, skip: bool) -> PlanInput {
        PlanInput {
            files: vec![ImportFileInput {
                path: path.to_string_lossy().into(),
                name: "mixed.pdf".into(),
                size_bytes: 0,
                title_hint: None,
                answer_files: vec![],
                split_passages: false,
            }],
            cloud_enabled: false,
            cloud_profile_id: None,
            cloud_token_budget: Some(300_000),
            classify_with_ai: false,
            skip_classification: skip,
        }
    }
    #[test]
    fn mixed_pdf_routes_reading_passages_one_listening_exam_and_two_writing_drafts() {
        let root = root();
        let pdf = root.join("mixed.pdf");
        let bytes=super::super::pdf_split::minimal_text_pdf(&[
            &["LISTENING", "PART 1", "Questions 1-10"],
            &["PART 2", "Questions 11-20"], &["PART 3", "Questions 21-30"], &["PART 4", "Questions 31-40"],
            &["READING PASSAGE 1", "You should spend about 20 minutes on Questions 1-13, which are based on Reading Passage 1 below.", "Questions 1-13"],
            &["READING PASSAGE 2", "You should spend about 20 minutes on Questions 14-26, which are based on Reading Passage 2 below.", "Questions 14-26"],
            &["READING PASSAGE 3", "You should spend about 20 minutes on Questions 27-40, which are based on Reading Passage 3 below.", "Questions 27-40"],
            &["WRITING TASK 1", "The chart below shows transport use. Summarise the information."],
            &["WRITING TASK 2", "Some people prefer public transport. Discuss both views."],
        ]);
        std::fs::write(&pdf, bytes).unwrap();
        let response = plan_at_root(&root, input(&pdf, false)).unwrap();
        assert!(response.rejected.is_empty());
        let plan = response.plans.first().unwrap();
        assert_eq!(
            plan.sections
                .iter()
                .map(|s| s.modality.as_str())
                .collect::<Vec<_>>(),
            vec!["listening", "reading", "writing"]
        );
        assert_eq!(plan.sections[0].pages, vec![1, 2, 3, 4]);
        let commit = || CommitInput {
            plans: vec![CommitPlan {
                plan_id: plan.plan_id.clone(),
                sections: plan.sections.clone(),
            }],
            use_ai_writing: false,
        };
        let result = commit_at_root(&root, commit()).unwrap();
        assert!(result.rejected.is_empty(), "{:?}", result.rejected);
        assert_eq!(
            result
                .created
                .iter()
                .filter(|c| c.modality == "listening")
                .count(),
            1
        );
        assert_eq!(
            result
                .created
                .iter()
                .filter(|c| c.modality == "reading")
                .count(),
            3
        );
        assert_eq!(
            result
                .created
                .iter()
                .filter(|c| c.modality == "writing")
                .count(),
            2
        );
        let visible = crate::job_store::list_saved_jobs(&root, None).unwrap();
        assert_eq!(
            visible.len(),
            4,
            "internal source jobs must stay out of the import queue"
        );
        assert!(!visible.iter().any(|job| job.job_id == plan.plan_id));
        crate::library::migration::migrate_existing_items(&root).unwrap();
        let library = crate::library::repository::open_library_connection(&root).unwrap();
        assert!(
            crate::library::repository::get_item(&library, &plan.plan_id)
                .unwrap()
                .is_none()
        );
        let listening = result
            .created
            .iter()
            .find(|c| c.modality == "listening")
            .unwrap();
        let job = crate::job_store::load_job(&root, &listening.item_id).unwrap();
        let (_, source) = crate::auto_pipeline::main_source_for_cloud(&root, &job).unwrap();
        assert_eq!(lopdf::Document::load(source).unwrap().get_pages().len(), 4);
        let provenance: Value =
            read_json(&job_dir(&root, &listening.item_id).join("mixed-import-source.json"))
                .unwrap();
        assert_eq!(provenance["originalPages"], json!([1, 2, 3, 4]));
        let conn = crate::library::repository::open_library_connection(&root).unwrap();
        let queued = crate::processing::queue::get_job(&conn, &listening.item_id)
            .unwrap()
            .unwrap();
        assert_eq!(queued.progress["pipelineMode"], "direct");
        for item in result.created.iter().filter(|c| c.modality == "writing") {
            let writing = crate::writing_store::load_writing_job(&root, &item.item_id).unwrap();
            assert!(!writing.prompt_text.trim().is_empty());
            assert!(crate::util::writing_job_dir(&root, &item.item_id)
                .join("source.pdf")
                .exists());
        }
        let repeated = commit_at_root(&root, commit()).unwrap();
        assert_eq!(
            repeated
                .created
                .iter()
                .map(|c| &c.item_id)
                .collect::<Vec<_>>(),
            result
                .created
                .iter()
                .map(|c| &c.item_id)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            crate::writing_store::list_writing_jobs(&root, None)
                .unwrap()
                .len(),
            2
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn mixed_ai_uses_shared_gateway_for_manifest_and_writing_with_scoped_source_evidence() {
        use std::io::{Read, Write};
        let root = root();
        let path = root.join("ai-mixed.pdf");
        std::fs::write(
            &path,
            super::super::pdf_split::minimal_text_pdf(&[
                &["Questions 1-10"],
                &["PART 2", "Questions 11-20"],
                &["PART 3", "Questions 21-30"],
                &["PART 4", "Questions 31-40"],
                &["READING PASSAGE 1", "Questions 1-13"],
                &["WRITING TASK 1", "Describe the chart."],
                &["WRITING TASK 2", "Discuss public transport."],
            ]),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let replies = vec![
            json!({"sections":[{"modality":"listening","pages":[1,2,3,4],"label":"Listening Test 1"},{"modality":"reading","pages":[5]},{"modality":"writing","pages":[6,7]}],"warnings":[]}),
            json!({"tasks":[{"taskType":"task1","promptText":"WRITING TASK 1\nDescribe the chart.","sourcePages":[1]},{"taskType":"task2","promptText":"WRITING TASK 2\nDiscuss public transport.","sourcePages":[2]}],"warnings":[]}),
        ];
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for reply in replies {
                let started = std::time::Instant::now();
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(
                                started.elapsed().as_secs() < 30,
                                "mock gateway request missing"
                            );
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(error) => panic!("{error}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0_u8; 8192];
                let (header_end, length) = loop {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&bytes[..end]);
                        let length = header
                            .lines()
                            .find_map(|line| {
                                line.split_once(':')
                                    .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                            })
                            .unwrap();
                        break (end + 4, length);
                    }
                };
                while bytes.len() < header_end + length {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    bytes.extend_from_slice(&buffer[..count]);
                }
                requests.push(
                    serde_json::from_slice::<Value>(&bytes[header_end..header_end + length])
                        .unwrap(),
                );
                let body=json!({"choices":[{"message":{"content":reply.to_string()},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":20,"total_tokens":30}}).to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
            }
            requests
        });
        crate::llm_profiles::save_profiles(&root,&[json!({"profileId":"mixed-ai-test","provider":"OpenAiCompatible","baseUrl":format!("http://{address}/v1"),"model":"fixture-model","enabled":true,"forceJson":true})]).unwrap();
        let mut request = input(&path, false);
        request.cloud_enabled = true;
        request.classify_with_ai = true;
        request.cloud_profile_id = Some("mixed-ai-test".into());
        let planned = plan_at_root(&root, request).unwrap();
        assert!(planned.rejected.is_empty());
        let plan = &planned.plans[0];
        assert_eq!(plan.sections.len(), 3);
        let mut repeated = input(&path, false);
        repeated.cloud_enabled = true;
        repeated.classify_with_ai = true;
        repeated.cloud_profile_id = Some("mixed-ai-test".into());
        let reused = plan_at_root(&root, repeated).unwrap();
        assert!(reused.plans[0].warnings.iter().any(|w| w.contains("复用")));

        let imported = commit_at_root(
            &root,
            CommitInput {
                plans: vec![CommitPlan {
                    plan_id: plan.plan_id.clone(),
                    sections: plan.sections.clone(),
                }],
                use_ai_writing: true,
            },
        )
        .unwrap();
        assert!(imported.rejected.is_empty(), "{:?}", imported.rejected);
        assert_eq!(
            imported
                .created
                .iter()
                .filter(|i| i.modality == "listening")
                .count(),
            1
        );
        let writings = crate::writing_store::list_writing_jobs(&root, None).unwrap();
        assert_eq!(writings.len(), 2);
        assert!(writings
            .iter()
            .any(|job| job.task_type == "task2"
                && job.prompt_text.contains("Discuss public transport.")));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0]["max_tokens"].as_u64().unwrap() <= 1500);
        assert!(!requests[0]["messages"][1]["content"]
            .to_string()
            .contains("WRITING TASK 2"));

        assert!(requests[0]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Partition an IELTS PDF"));
        assert!(requests[1]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Extract Writing tasks"));
        let writing_evidence = requests[1]["messages"][1]["content"].to_string();
        assert!(writing_evidence.contains("WRITING TASK 1"));
        assert!(!writing_evidence.contains("READING PASSAGE 1"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn coarse_classification_cache_key_depends_on_model_profile_and_endpoint() {
        let base = serde_json::json!({"model":"a","baseUrl":"https://one/v1"});
        let key = |id: &str, profile: &Value| coarse_cache_key("sha", &[1, 2], id, profile);
        let original = key("p", &base);
        assert_eq!(original, key("p", &base));
        assert_ne!(original, key("q", &base));
        for (field, value) in [("model", "b"), ("baseUrl", "https://two/v1")] {
            let mut changed = base.clone();
            changed[field] = value.into();
            assert_ne!(original, key("p", &changed));
        }
    }

    #[test]
    fn clear_local_subject_headings_do_not_call_ai_even_when_assistance_is_enabled() {
        let root = root();
        let path = root.join("clear.pdf");
        std::fs::write(
            &path,
            super::super::pdf_split::minimal_text_pdf(&[
                &["LISTENING", "PART 1"],
                &["READING PASSAGE 1"],
                &["WRITING TASK 1"],
            ]),
        )
        .unwrap();
        let mut request = input(&path, false);
        request.cloud_enabled = true;
        request.classify_with_ai = true;
        request.cloud_profile_id = Some("not-configured".into());
        let result = plan_at_root(&root, request).unwrap();
        assert!(result.rejected.is_empty());
        assert_eq!(result.plans[0].sections.len(), 3);
        let folder = job_dir(&root, &result.plans[0].plan_id);
        assert!(!folder.join("coarse-review-pages.json").exists());
        assert!(!result.plans[0]
            .warnings
            .iter()
            .any(|w| w.contains("AI 粗切未完成")));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ai_part_fragments_are_merged_into_one_listening_exam_but_distinct_tests_stay_separate() {
        let parts = (1..=4)
            .map(|n| SubjectSection {
                id: String::new(),
                modality: "listening".into(),
                pages: vec![n],
                label: format!("Test 1 Part {n}"),
            })
            .collect();
        let grouped = normalize_sections(parts, 4, &mut Vec::new());
        assert_eq!(grouped.len(), 1);
        assert_eq!(grouped[0].pages, vec![1, 2, 3, 4]);
        let tests = vec![
            SubjectSection {
                id: "1".into(),
                modality: "listening".into(),
                pages: vec![1],
                label: "Test 1".into(),
            },
            SubjectSection {
                id: "2".into(),
                modality: "listening".into(),
                pages: vec![2],
                label: "Test 2".into(),
            },
        ];
        assert_eq!(normalize_sections(tests, 2, &mut Vec::new()).len(), 2);
    }
    #[test]
    fn ambiguous_shared_and_missing_pages_are_preserved_without_a_classification_gate() {
        let mut warnings = Vec::new();
        let sections = normalize_sections(
            vec![
                SubjectSection {
                    id: "unsafe/id".into(),
                    modality: "reading".into(),
                    pages: vec![1, 2, 99],
                    label: "".into(),
                },
                SubjectSection {
                    id: "x".into(),
                    modality: "writing".into(),
                    pages: vec![2],
                    label: "".into(),
                },
            ],
            4,
            &mut warnings,
        );
        assert_eq!(sections[0].id, "section-1");
        assert_eq!(sections[2].modality, "unknown");
        assert_eq!(sections[2].pages, vec![3, 4]);
        assert!(warnings.len() >= 2);
    }
    #[test]
    fn skip_classification_keeps_the_whole_original_available_for_manual_routing() {
        let root = root();
        let path = root.join("skip.pdf");
        std::fs::write(
            &path,
            super::super::pdf_split::minimal_text_pdf(&[
                &["READING PASSAGE 1"],
                &["WRITING TASK 1"],
            ]),
        )
        .unwrap();
        let result = plan_at_root(&root, input(&path, true)).unwrap();
        assert_eq!(result.plans[0].sections.len(), 1);
        assert_eq!(result.plans[0].sections[0].modality, "unknown");
        assert_eq!(result.plans[0].sections[0].pages, vec![1, 2]);
        let source = crate::job_store::load_job(&root, &result.plans[0].plan_id).unwrap();
        assert!(!source.source_files.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn folder_batch_continues_after_a_bad_pdf() {
        let root = root();
        let path = root.join("good.pdf");
        std::fs::write(
            &path,
            super::super::pdf_split::minimal_text_pdf(&[&["LISTENING", "PART 1"]]),
        )
        .unwrap();
        let mut batch = input(&path, false);
        let mut missing = ImportFileInput {
            path: root.join("missing.pdf").to_string_lossy().into(),
            name: "missing.pdf".into(),
            size_bytes: 0,
            title_hint: None,
            answer_files: vec![],
            split_passages: false,
        };
        std::mem::swap(&mut batch.files[0], &mut missing);
        batch.files.push(missing);
        let result = plan_at_root(&root, batch).unwrap();
        assert_eq!(result.rejected.len(), 1);
        assert_eq!(result.plans.len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }
}
