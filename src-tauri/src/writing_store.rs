//! 写作题库创作任务存储（镜像 job_store.rs，但独立模型，不污染阅读 ImportJob）。
//!
//! 存储：writing-jobs/<jobId>/writing-job.json
//! 复用 util::{safe_writing_job_dir, writing_job_dir, read_json, write_json, validate_path_segment}。

use crate::util::{
    read_json, safe_writing_job_dir, validate_path_segment, write_json, writing_job_dir,
};
use crate::CommandResult;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{cmp::Reverse, fs, path::Path};
use uuid::Uuid;

/// 写作任务状态。比阅读简单：无 PDF 解析中间态。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub(crate) enum WritingJobStatus {
    Draft,
    ExportReady,
    Exported,
}

impl Default for WritingJobStatus {
    fn default() -> Self {
        WritingJobStatus::Draft
    }
}

/// 写作任务（手输 prompt，无 passage/questionGroups/answerKey）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WritingJob {
    pub job_id: String,
    pub title: String,
    pub task_type: String, // "task1" | "task2"
    pub exam_id: String,
    pub prompt_text: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prompt_image: String,
    pub suggested_word_count: u32,
    #[serde(default)]
    pub status: WritingJobStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateWritingJobInput {
    pub title: Option<String>,
    pub task_type: Option<String>, // 默认 task1
    pub prompt_text: Option<String>,
    pub prompt_image: Option<String>,
    pub suggested_word_count: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WritingJobPatch {
    pub title: Option<String>,
    pub task_type: Option<String>,
    pub exam_id: Option<String>,
    pub prompt_text: Option<String>,
    pub prompt_image: Option<String>,
    pub suggested_word_count: Option<u32>,
    pub status: Option<WritingJobStatus>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WritingJobFilter {
    pub task_type: Option<String>,
    pub search: Option<String>,
}

fn normalize_task_type(value: Option<&str>) -> String {
    match value.map(|v| v.trim().to_lowercase()).as_deref() {
        Some("task2") => "task2".to_string(),
        _ => "task1".to_string(),
    }
}

fn default_suggested_word_count(task_type: &str) -> u32 {
    if task_type == "task2" {
        250
    } else {
        150
    }
}

fn default_exam_id(task_type: &str, now: &DateTime<Utc>) -> String {
    format!("wt-{}-{}", task_type, now.format("%Y%m%d%H%M%S"))
}

pub(crate) fn make_writing_job(input: CreateWritingJobInput) -> WritingJob {
    let now = Utc::now();
    let task_type = normalize_task_type(input.task_type.as_deref());
    let suggested_word_count = input
        .suggested_word_count
        .filter(|value| *value > 0)
        .unwrap_or_else(|| default_suggested_word_count(&task_type));
    let suffix = Uuid::new_v4().simple().to_string()[..8].to_string();
    WritingJob {
        job_id: format!("writing-{}-{}", now.format("%Y%m%d%H%M%S"), suffix),
        title: input
            .title
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("Untitled Writing {}", task_type)),
        exam_id: default_exam_id(&task_type, &now),
        task_type,
        prompt_text: input.prompt_text.unwrap_or_default(),
        prompt_image: input.prompt_image.unwrap_or_default(),
        suggested_word_count,
        status: WritingJobStatus::Draft,
        created_at: now,
        updated_at: now,
    }
}

pub(crate) fn load_writing_job(root: &Path, job_id: &str) -> CommandResult<WritingJob> {
    let dir = safe_writing_job_dir(root, job_id)?;
    read_json(&dir.join("writing-job.json"))
}

pub(crate) fn save_writing_job(root: &Path, job: &WritingJob) -> CommandResult<()> {
    validate_path_segment("writing_job_id", &job.job_id)?;
    validate_prompt_image(&job.prompt_image)?;
    write_json(
        &writing_job_dir(root, &job.job_id).join("writing-job.json"),
        job,
    )?;
    // 双写题库 DB（失败记日志但不阻断主流程）。
    if let Err(error) = crate::library_commands::upsert_writing_job(root, job) {
        eprintln!(
            "[library] upsert_writing_job failed for {}: {}",
            job.job_id, error
        );
    }
    Ok(())
}

pub(crate) fn update_writing_job(
    root: &Path,
    job_id: &str,
    mutator: impl FnOnce(&mut WritingJob),
) -> CommandResult<WritingJob> {
    let mut job = load_writing_job(root, job_id)?;
    mutator(&mut job);
    job.updated_at = Utc::now();
    save_writing_job(root, &job)?;
    Ok(job)
}

pub(crate) fn list_writing_jobs(
    root: &Path,
    filter: Option<WritingJobFilter>,
) -> CommandResult<Vec<WritingJob>> {
    let jobs_root = root.join("writing-jobs");
    let mut jobs = Vec::new();
    if let Ok(entries) = fs::read_dir(&jobs_root) {
        for entry in entries.flatten() {
            let path = entry.path().join("writing-job.json");
            if path.exists() {
                if let Ok(job) = read_json::<WritingJob>(&path) {
                    jobs.push(job);
                }
            }
        }
    }
    let filter = filter.unwrap_or_default();
    if let Some(task_type) = filter.task_type {
        let normalized = task_type.trim().to_lowercase();
        jobs.retain(|job| job.task_type == normalized);
    }
    if let Some(search) = filter.search.filter(|value| !value.trim().is_empty()) {
        let search = search.to_lowercase();
        jobs.retain(|job| {
            job.title.to_lowercase().contains(&search)
                || job.job_id.to_lowercase().contains(&search)
                || job.exam_id.to_lowercase().contains(&search)
        });
    }
    jobs.sort_by_key(|job| Reverse(job.updated_at));
    Ok(jobs)
}

pub(crate) fn delete_writing_job(root: &Path, job_id: &str) -> CommandResult<()> {
    let dir = safe_writing_job_dir(root, job_id)?;
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|error| format!("remove_writing_job_dir:{}", error))?;
    }
    // 同步删除题库 DB 中的记录（失败记日志但不阻断）。
    if let Err(error) = crate::db::delete_exam_by_id(root, job_id) {
        eprintln!(
            "[library] delete_exam_by_id failed for writing {}: {}",
            job_id, error
        );
    }
    Ok(())
}

/// 将 WritingJob 转成导出用 source（WritingExamSourceV1 形状，作为 serde_json::Value）。
pub(crate) fn writing_source(job: &WritingJob) -> Value {
    let mut source = serde_json::json!({
        "schemaVersion": "WritingExamSourceV1",
        "examId": job.exam_id,
        "taskType": job.task_type,
        "promptText": job.prompt_text,
        "suggestedWordCount": job.suggested_word_count,
        "meta": {
            "title": job.title,
            "taskType": job.task_type
        }
    });
    if job.task_type == "task1" && !job.prompt_image.is_empty() {
        source["promptImage"] = Value::String(job.prompt_image.clone());
    }
    source
}

/// Keep images self-contained so moving the original file cannot break a task.
pub(crate) fn validate_prompt_image(data: &str) -> CommandResult<()> {
    use base64::Engine;
    if data.is_empty() {
        return Ok(());
    }
    let (header, payload) = data.split_once(',').ok_or("writing_image_invalid_data")?;
    if payload.len() > 14 * 1024 * 1024 {
        return Err("writing_image_too_large".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|_| "writing_image_invalid_base64")?;
    if bytes.len() > 10 * 1024 * 1024 {
        return Err("writing_image_too_large".into());
    }
    let valid = match header {
        "data:image/png;base64" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "data:image/jpeg;base64" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "data:image/webp;base64" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    };
    if !valid {
        return Err("writing_image_invalid_format".into());
    }
    Ok(())
}

pub(crate) fn read_writing_image(path: &Path) -> CommandResult<String> {
    use base64::Engine;
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(10 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 10 * 1024 * 1024 {
        return Err("writing_image_too_large".into());
    }
    let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        return Err("writing_image_invalid_format".into());
    };
    Ok(format!(
        "data:{};base64,{}",
        mime,
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

#[cfg(test)]
mod image_tests {
    use super::*;
    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=";

    #[test]
    fn writing_image_round_trips_and_exports_with_its_task() {
        let mut job = make_writing_job(CreateWritingJobInput::default());
        job.prompt_image = PNG.into();
        validate_prompt_image(&job.prompt_image).unwrap();
        let encoded = serde_json::to_value(&job).unwrap();
        let restored: WritingJob = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(restored.prompt_image, PNG);
        assert_eq!(writing_source(&restored)["promptImage"], PNG);
        job.task_type = "task2".into();
        assert!(writing_source(&job).get("promptImage").is_none());
        let mut legacy = encoded;
        legacy.as_object_mut().unwrap().remove("promptImage");
        assert!(serde_json::from_value::<WritingJob>(legacy)
            .unwrap()
            .prompt_image
            .is_empty());
    }

    #[test]
    fn writing_images_reject_non_images_and_oversized_input() {
        assert!(validate_prompt_image("data:image/svg+xml;base64,PHN2Zz4=").is_err());
        assert!(validate_prompt_image("data:image/png;base64,aGVsbG8=").is_err());
        assert!(validate_prompt_image(&format!(
            "data:image/png;base64,{}",
            "A".repeat(14 * 1024 * 1024 + 1)
        ))
        .is_err());
    }
}
