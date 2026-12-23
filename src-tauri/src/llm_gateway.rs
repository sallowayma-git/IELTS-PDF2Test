use crate::{
    processing::commands::{
        DEFAULT_CLOUD_TOKEN_BUDGET, MAX_CLOUD_TOKEN_BUDGET, MIN_CLOUD_TOKEN_BUDGET,
    },
    util::{append_text, job_dir, write_json},
    validator::allowed_question_kind,
    CommandResult,
};
use base64::{engine::general_purpose, Engine as _};
use chrono::Utc;
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
    thread,
    time::{Duration, Instant},
};

const MAX_LLM_IMAGE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_LLM_PDF_BYTES: u64 = 128 * 1024 * 1024;
const MAX_LLM_INLINE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_LLM_RESPONSE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LLM_ATTEMPTS: usize = 3;
/// Upper bound of the per-call timeout. It matches the Settings page maximum
/// (600000 ms): a value the user can type must be the value that takes effect,
/// never a silent clamp.
const LLM_TIMEOUT_MAX_MS: u64 = 600_000;
/// Default output-token cap sent as `max_tokens` when the profile does not set
/// `maxOutputTokens`. An explicit cap makes `finish_reason = length`
/// interpretable: a truncated reply is reported as `llm_output_truncated`
/// instead of masquerading as `llm_json_parse_failed`.
const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 16_384;
/// Longest error string kept verbatim in a call record.
const RECORD_ERROR_MAX_CHARS: usize = 8_000;
const RETAINED_LLM_CALL_RECORDS: usize = 200;
const RETAINED_LLM_CALL_LOG_BYTES: usize = 512 * 1024;
const LLM_TOKEN_BUDGET_FILE: &str = "llm-token-budget.json";
const LLM_TOKEN_USAGE_TOTAL_FILE: &str = "llm-token-usage-total.json";

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LlmTokenUsageTotal {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    /// Provider-reported total without an input/output split.
    #[serde(default)]
    unattributed_tokens: u64,
    #[serde(default)]
    cache_hit_tokens: u64,
    #[serde(default)]
    cache_miss_tokens: u64,
    #[serde(default)]
    call_count: u64,
    #[serde(default)]
    unknown_usage_calls: u64,
    #[serde(default)]
    unknown_cache_usage_calls: u64,
}

impl LlmTokenUsageTotal {
    fn total_tokens(&self) -> u64 {
        self.prompt_tokens
            .saturating_add(self.completion_tokens)
            .saturating_add(self.unattributed_tokens)
    }

    fn record(&mut self, usage: &Value) {
        self.call_count = self.call_count.saturating_add(1);
        let prompt = usage.get("prompt_tokens").and_then(Value::as_u64);
        let completion = usage.get("completion_tokens").and_then(Value::as_u64);
        let reported_total = usage.get("total_tokens").and_then(Value::as_u64);
        if let Some(tokens) = prompt {
            self.prompt_tokens = self.prompt_tokens.saturating_add(tokens);
        }
        if let Some(tokens) = completion {
            self.completion_tokens = self.completion_tokens.saturating_add(tokens);
        }
        let split_total = prompt.unwrap_or(0).saturating_add(completion.unwrap_or(0));
        self.unattributed_tokens = self
            .unattributed_tokens
            .saturating_add(reported_total.unwrap_or(0).saturating_sub(split_total));
        if reported_total.is_none() && (prompt.is_none() || completion.is_none()) {
            self.unknown_usage_calls = self.unknown_usage_calls.saturating_add(1);
        }
        let cache_hit = usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64);
        let cache_miss = usage
            .get("prompt_cache_miss_tokens")
            .and_then(Value::as_u64);
        if let Some(tokens) = cache_hit {
            self.cache_hit_tokens = self.cache_hit_tokens.saturating_add(tokens);
        }
        if let Some(tokens) = cache_miss {
            self.cache_miss_tokens = self.cache_miss_tokens.saturating_add(tokens);
        }
        if cache_hit.is_none() || cache_miss.is_none() {
            self.unknown_cache_usage_calls = self.unknown_cache_usage_calls.saturating_add(1);
        }
    }
}

/// Per-call transport trace. Every gateway call runs synchronously on one
/// thread, so a thread-local collects what the HTTP layer saw (attempts,
/// statuses, request size, usage, finish reason, raw reply) without threading
/// a context argument through every command body. `run_llm_gateway` resets it
/// before dispatch and drains it into the `llm-calls.jsonl` record afterwards.
#[derive(Default)]
struct LlmCallTrace {
    command_name: String,
    attempts: Vec<Value>,
    request_bytes: u64,
    max_tokens: Option<u64>,
    pdf_bytes: Option<u64>,
    image_count: Option<usize>,
    image_fallback: bool,
    direct_pdf_error: Option<String>,
    http_status: Option<u16>,
    usage: Option<Value>,
    finish_reason: Option<String>,
    raw_content: Option<String>,
    response_bytes: u64,
    system_bytes: u64,
    user_text_bytes: u64,
    media_bytes: u64,
    /// 校核包（`repair_authoring_step`）专属：这一轮问的是**哪个包**、升到了哪一级、
    /// 包里带了哪些页、包自己估了多少 token。没有这四个字段，「输入量下降」就只是一句
    /// 感觉——有了它们，逐包逐轮都能对账（见任务书 §4.5）。
    packet_id: Option<String>,
    escalation_level: Option<u32>,
    pages_included: Option<Vec<u64>>,
    estimated_input_tokens: Option<usize>,
    /// 同一次调用里被重试掉、但服务端已报过 usage 的尝试；仍要计入 token 预算。
    retried_usage: Vec<Value>,
}

/// Which job the gateway call on this thread belongs to. Set for the duration of
/// one `run_llm_gateway` call only; [`CallSessionGuard`] restores it on every
/// exit path so a reused worker thread cannot carry job A's identity into job B.
#[derive(Clone)]
struct CallSession {
    root: PathBuf,
    job_id: String,
    family: &'static str,
}

struct CallSessionGuard(Option<CallSession>);

impl CallSessionGuard {
    fn enter(root: &Path, job_id: &str, command_name: &str) -> Self {
        let session = CallSession {
            root: root.to_path_buf(),
            job_id: job_id.to_string(),
            family: purpose_family(command_name),
        };
        Self(CALL_SESSION.with(|slot| slot.borrow_mut().replace(session)))
    }
}

impl Drop for CallSessionGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        CALL_SESSION.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Commands that share a prompt prefix (and whose retries continue one another).
fn purpose_family(command_name: &str) -> &'static str {
    match command_name {
        "generate_exam_direct" => "direct",
        "generate_authoring_candidate" => "candidate",
        "repair_authoring_step" => "repair",
        "transcribe_pdf_images" | "extract_pdf_image_answers" => "vision",
        "adjudicate_divergence" | "verify_source_answers" => "review",
        "classify_group" | "extract_group" | "generate_pdf_reading_outline" => "structure",
        _ => "other",
    }
}

/// Opaque, UUID-shaped cache/session key for the current call, or `None` outside
/// `run_llm_gateway`.
///
/// Prompt prefixes such as the system prompt are identical across jobs, so one
/// shared key would give slightly better cache reuse for that prefix. We isolate
/// per job anyway: the same value is sent as a session id, and unrelated jobs,
/// accounts or profiles must never look like one conversation to the backend.
/// Only the digest leaves the machine; no names, e-mail addresses or paths.
fn session_key(profile: &Value, account: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    CALL_SESSION.with(|slot| {
        let slot = slot.borrow();
        let session = slot.as_ref()?;
        let mut hash = Sha256::new();
        for part in [
            "pdf2test-session-v1",
            profile["baseUrl"].as_str().unwrap_or_default(),
            profile["profileId"].as_str().unwrap_or_default(),
            account,
            profile["model"].as_str().unwrap_or_default(),
            session.job_id.as_str(),
            session.family,
        ] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&hash.finalize()[..16]);
        Some(uuid::Builder::from_random_bytes(bytes).into_uuid().to_string())
    })
}

/// Unknown body fields can be rejected by OpenAI-compatible third parties, so
/// API-key profiles only get `prompt_cache_key` on OpenAI's own host.
fn is_official_openai_host(profile: &Value) -> bool {
    llm_base_url(profile)
        .and_then(|url| reqwest::Url::parse(&url).ok())
        .is_some_and(|url| url.scheme() == "https" && url.host_str() == Some("api.openai.com"))
}

/// Session-affinity headers of codex-rs for the ChatGPT backend
/// (`codex-api/src/requests/headers.rs` `build_session_headers` and
/// `codex-api/src/endpoint/responses.rs`); for a root thread all three carry the
/// same id as the body's `prompt_cache_key`.
const CODEX_SESSION_HEADERS: [&str; 3] = ["session-id", "thread-id", "x-client-request-id"];

/// Whether the user asked to stop the job this call belongs to. Read-only, and
/// false whenever that cannot be determined.
fn call_cancel_requested() -> bool {
    let Some(session) = CALL_SESSION.with(|slot| slot.borrow().clone()) else {
        return false;
    };
    rusqlite::Connection::open_with_flags(
        crate::db::db_path(&session.root),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .and_then(|conn| {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM processing_jobs_v2 WHERE id = ?1 AND cancel_requested_at IS NOT NULL)",
            [&session.job_id],
            |row| row.get::<_, bool>(0),
        )
    })
    .unwrap_or(false)
}

/// Sleep before a retry, giving up early (`false`) when the job is cancelled.
fn wait_before_retry(delay: Duration) -> bool {
    let until = Instant::now() + delay;
    loop {
        if call_cancel_requested() {
            return false;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        thread::sleep(left.min(Duration::from_millis(200)));
    }
}

thread_local! {
    static CALL_SESSION: RefCell<Option<CallSession>> = const { RefCell::new(None) };
    static LLM_CALL_TRACE: RefCell<LlmCallTrace> = RefCell::new(LlmCallTrace::default());
    // Operational repair state, separate from opt-in request/response diagnostics.
    // The synchronous candidate caller consumes this on the same worker thread.
    static REJECTED_CANDIDATE: RefCell<Option<(PathBuf, String, String, Value)>> = const { RefCell::new(None) };
}

#[cfg(test)]
#[derive(Default)]
struct DryRunRequestCapture {
    requests_dir: PathBuf,
    call_index: u64,
    command_name: String,
    request_index: u32,
}

#[cfg(test)]
thread_local! {
    static DRY_RUN_REQUEST_CAPTURE: RefCell<Option<DryRunRequestCapture>> = RefCell::new(None);
}

fn with_trace<F: FnOnce(&mut LlmCallTrace)>(update: F) {
    LLM_CALL_TRACE.with(|trace| update(&mut trace.borrow_mut()));
}

fn take_trace() -> LlmCallTrace {
    LLM_CALL_TRACE.with(|trace| std::mem::take(&mut *trace.borrow_mut()))
}

#[cfg(test)]
fn capture_dry_run_request(body: &[u8]) -> CommandResult<Option<String>> {
    DRY_RUN_REQUEST_CAPTURE.with(|capture| {
        let mut slot = capture.borrow_mut();
        let Some(state) = slot.as_mut() else {
            return Ok(None);
        };
        state.request_index = state.request_index.saturating_add(1);
        fs::create_dir_all(&state.requests_dir)
            .map_err(|error| format!("llm_dry_run_dir_create_failed:{error}"))?;
        let file_name = format!(
            "request-{:06}-{:02}.bin",
            state.call_index, state.request_index
        );
        fs::write(state.requests_dir.join(&file_name), body)
            .map_err(|error| format!("llm_dry_run_body_write_failed:{error}"))?;
        let metadata = json!({
            "fileName": file_name,
            "callIndex": state.call_index,
            "stepIndex": state.call_index,
            "commandName": state.command_name.clone(),
            "requestIndex": state.request_index,
        });
        let line = serde_json::to_string(&metadata)
            .map_err(|error| format!("llm_dry_run_metadata_encode_failed:{error}"))?;
        let manifest = state
            .requests_dir
            .parent()
            .unwrap_or(&state.requests_dir)
            .join("requests.jsonl");
        append_text(&manifest, &format!("{line}\n"))
            .map_err(|error| format!("llm_dry_run_metadata_write_failed:{error}"))?;
        Ok(Some("llm_dry_run_request_captured".to_string()))
    })
}

fn truncate_for_record(text: &str) -> String {
    if text.chars().count() <= RECORD_ERROR_MAX_CHARS {
        text.to_string()
    } else {
        let mut kept = text
            .chars()
            .take(RECORD_ERROR_MAX_CHARS)
            .collect::<String>();
        kept.push_str("...[truncated]");
        kept
    }
}

fn next_llm_call_index(root: &Path, job_id: &str) -> CommandResult<u64> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "llm_call_sequence_lock_poisoned".to_string())?;
    let path = job_dir(root, job_id).join("llm-usage-sequence");
    let current = match fs::read_to_string(&path) {
        Ok(value) => value
            .trim()
            .parse::<u64>()
            .map_err(|error| format!("llm_call_sequence_invalid:{error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(format!("llm_call_sequence_read_failed:{error}")),
    };
    let next = current.saturating_add(1);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("llm_call_sequence_write_failed:{error}"))?;
    }
    fs::write(&path, next.to_string())
        .map_err(|error| format!("llm_call_sequence_write_failed:{error}"))?;
    Ok(next)
}

fn json_value_size(value: Option<&Value>) -> CommandResult<u64> {
    value
        .map(|value| {
            serde_json::to_vec(value)
                .map(|bytes| bytes.len() as u64)
                .map_err(|error| format!("llm_metrics_encode_failed:{error}"))
        })
        .unwrap_or(Ok(0))
}

fn sum_json_value_sizes(values: &[Option<&Value>]) -> CommandResult<u64> {
    values.iter().try_fold(0u64, |sum, value| {
        Ok(sum.saturating_add(json_value_size(*value)?))
    })
}

fn normalized_usage_fields(usage: &Value) -> Value {
    let prompt_tokens = usage.get("prompt_tokens").and_then(Value::as_u64);
    let completion_tokens = usage.get("completion_tokens").and_then(Value::as_u64);
    let reported_hit = usage
        .get("prompt_cache_hit_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64)
        });
    let reported_miss = usage
        .get("prompt_cache_miss_tokens")
        .and_then(Value::as_u64);
    let derived_miss = prompt_tokens
        .zip(reported_hit)
        .map(|(prompt, hit)| prompt.saturating_sub(hit));
    json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": usage.get("total_tokens").and_then(Value::as_u64),
        "prompt_cache_hit_tokens": reported_hit,
        "prompt_cache_miss_tokens": reported_miss.or(derived_miss),
        "prompt_cache_miss_is_derived": reported_miss.is_none() && derived_miss.is_some(),
    })
}

fn summarize_llm_input(input: &Value, step_index: u64) -> Value {
    let keys = input
        .as_object()
        .map(|object| {
            object
                .keys()
                .filter(|key| !matches!(key.as_str(), "apiKey" | "authorization" | "token"))
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let context = input.get("context").unwrap_or(&Value::Null);
    let groups = context
        .pointer("/draftSlice/taskGroups")
        .and_then(Value::as_array)
        .map(Vec::len)
        .or_else(|| {
            input
                .pointer("/taskGroups")
                .and_then(Value::as_array)
                .map(Vec::len)
        })
        .unwrap_or(0);
    let questions = context
        .get("questionNumbers")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    json!({
        "keys": keys,
        "stepIndex": step_index,
        "contextMode": context.get("contextMode").cloned().unwrap_or(Value::Null),
        "packetId": context.get("packetId").cloned().unwrap_or(Value::Null),
        "taskGroupCount": groups,
        "questionCount": questions,
        "observationCount": input.get("observations").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
    })
}

fn summarize_llm_output(output: &CommandResult<Value>, trace: &LlmCallTrace) -> Value {
    let mut summary = json!({
        "ok": output.is_ok(),
        "responseBytes": trace.response_bytes,
        "contentBytes": trace.raw_content.as_ref().map(|content| content.len()).unwrap_or(0),
    });
    if let Ok(value) = output {
        let keys = value
            .as_object()
            .map(|object| object.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        summary["keys"] = json!(keys);
        summary["taskGroupCount"] = json!(value
            .get("taskGroups")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0));
        summary["answerSlotCount"] = json!(value
            .get("answerSlots")
            .and_then(Value::as_object)
            .map(serde_json::Map::len)
            .unwrap_or(0));
        summary["commandCount"] = json!(value
            .get("commands")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0));
        summary["tool"] = value.get("tool").cloned().unwrap_or(Value::Null);
    }
    summary
}

fn call_segment_sizes(input: &Value, trace: &LlmCallTrace) -> CommandResult<Value> {
    let context = input.get("context");
    let source_sizes = [
        input.get("sourceFile"),
        input.get("sourceText"),
        input.get("pages"),
        input.get("sourceParagraphs"),
        context.and_then(|value| value.get("paperMap")),
        context.and_then(|value| value.get("scope")),
        context.and_then(|value| value.get("scopeManifest")),
        context.and_then(|value| value.get("sourceEvidence")),
    ];
    let draft_sizes = [
        context.and_then(|value| value.get("draftSlice")),
        context.and_then(|value| value.get("candidateSlice")),
        context.and_then(|value| value.get("localSnapshotSlice")),
        context.and_then(|value| value.get("differences")),
        context.and_then(|value| value.get("blockingIssues")),
        input.get("localNodeTargets"),
    ];
    let rule_sizes = [input.get("rules"), input.get("outputContract")];
    let tool_sizes = [input.get("tools"), input.get("allowedOps")];
    Ok(json!({
        "system": trace.system_bytes,
        // Actual transmitted text after prompt scoping, excluding PDF/image payloads.
        "promptText": trace.system_bytes.saturating_add(trace.user_text_bytes),
        "rules": sum_json_value_sizes(&rule_sizes)?,
        "tools": sum_json_value_sizes(&tool_sizes)?,
        "source": sum_json_value_sizes(&source_sizes)?,
        "draft": sum_json_value_sizes(&draft_sizes)?,
        "observations": json_value_size(input.get("observations"))?,
        "images": trace.media_bytes,
    }))
}

fn append_retained_llm_usage_record(
    root: &Path,
    job_id: &str,
    record: &Value,
) -> CommandResult<()> {
    let path = job_dir(root, job_id).join("llm-usage.jsonl");
    let line = serde_json::to_string(record).map_err(|error| error.to_string())?;
    let new_line_bytes = line.len().saturating_add(1);
    if new_line_bytes > RETAINED_LLM_CALL_LOG_BYTES {
        return Err("llm_usage_record_exceeds_retention_limit".to_string());
    }
    let existing = match fs::read_to_string(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("llm_usage_log_read_failed:{error}")),
    };
    let mut retained = Vec::<String>::new();
    let mut retained_bytes = new_line_bytes;
    for old in existing.lines().rev().filter(|old| !old.is_empty()) {
        if retained.len() + 1 >= RETAINED_LLM_CALL_RECORDS {
            break;
        }
        let old_bytes = old.len().saturating_add(1);
        if retained_bytes.saturating_add(old_bytes) > RETAINED_LLM_CALL_LOG_BYTES {
            break;
        }
        retained.push(old.to_string());
        retained_bytes = retained_bytes.saturating_add(old_bytes);
    }
    retained.reverse();
    retained.push(line);
    fs::write(&path, format!("{}\n", retained.join("\n")))
        .map_err(|error| format!("llm_usage_log_write_failed:{error}"))
}

fn llm_budget_job_lock(root: &Path, job_id: &str) -> CommandResult<Arc<Mutex<()>>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let path = job_dir(root, job_id);
    let mut locks = LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_| "llm_budget_lock_map_poisoned".to_string())?;
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&path).and_then(Weak::upgrade) {
        return Ok(lock);
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(path, Arc::downgrade(&lock));
    Ok(lock)
}

fn cloud_token_budget(root: &Path, job_id: &str) -> CommandResult<u64> {
    let path = job_dir(root, job_id).join(LLM_TOKEN_BUDGET_FILE);
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(DEFAULT_CLOUD_TOKEN_BUDGET)
        }
        Err(error) => return Err(format!("llm_token_budget_read_failed:{error}")),
    };
    let value: Value = serde_json::from_str(&content)
        .map_err(|error| format!("llm_token_budget_parse_failed:{error}"))?;
    let budget = value
        .get("tokenBudget")
        .and_then(Value::as_u64)
        .ok_or_else(|| "llm_token_budget_value_missing".to_string())?;
    if !(MIN_CLOUD_TOKEN_BUDGET..=MAX_CLOUD_TOKEN_BUDGET).contains(&budget) {
        return Err("llm_token_budget_value_out_of_range".to_string());
    }
    Ok(budget)
}

fn retained_usage_total(root: &Path, job_id: &str) -> CommandResult<LlmTokenUsageTotal> {
    let path = job_dir(root, job_id).join("llm-usage.jsonl");
    let content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(format!("llm_usage_log_read_failed:{error}")),
    };
    let mut total = LlmTokenUsageTotal::default();
    for line in content.lines().filter(|line| !line.trim().is_empty()) {
        let record: Value = serde_json::from_str(line)
            .map_err(|error| format!("llm_usage_log_parse_failed:{error}"))?;
        if record.get("providerCall").and_then(Value::as_bool) == Some(false)
            || record.get("usageAccounted").and_then(Value::as_bool) == Some(false)
        {
            continue;
        }
        total.record(record.get("usage").unwrap_or(&Value::Null));
    }
    Ok(total)
}

fn read_llm_token_usage_total(root: &Path, job_id: &str) -> CommandResult<LlmTokenUsageTotal> {
    let path = job_dir(root, job_id).join(LLM_TOKEN_USAGE_TOTAL_FILE);
    match fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|error| format!("llm_token_usage_total_parse_failed:{error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            retained_usage_total(root, job_id)
        }
        Err(error) => Err(format!("llm_token_usage_total_read_failed:{error}")),
    }
}

fn write_llm_token_usage_total(
    root: &Path,
    job_id: &str,
    total: &LlmTokenUsageTotal,
) -> CommandResult<()> {
    let path = job_dir(root, job_id).join(LLM_TOKEN_USAGE_TOTAL_FILE);
    let value = serde_json::to_value(total)
        .map_err(|error| format!("llm_token_usage_total_encode_failed:{error}"))?;
    crate::artifact_store::write_canonical_json_atomic(&path, &value)
        .map(|_| ())
        .map_err(|error| format!("llm_token_usage_total_write_failed:{error}"))
}

fn budget_block_reason(total: &LlmTokenUsageTotal, budget: u64) -> Option<String> {
    // 软上限（cloud-direct 方案 §2.3）：用量未知**不再锁死任务**——拿不到 usage 的
    // 调用按请求体估算记账（见 `estimated_usage_fields`），估算值同样计入总量，
    // 于是「未知」不再是不可观测的洞。只有达到设置上限才停止后续云端请求。
    if total.total_tokens() >= budget {
        Some(format!(
            "cloud_token_budget_exceeded:{}:{};云端识别已停止：本任务累计已使用 {} 个 token（含此前的识别与重试），达到设置上限 {}。可在设置中调高上限后重新导入。",
            total.total_tokens(), budget, total.total_tokens(), budget
        ))
    } else {
        None
    }
}

/// 服务未返回 usage 时按请求体估算记账（约 4 字符/token 的粗口径）。
/// 估算值带 `usageEstimated: true`，写入 llm-usage.jsonl 供对账区分实测与估算。
fn estimated_usage_fields(trace: &LlmCallTrace) -> Value {
    let prompt_tokens = trace
        .estimated_input_tokens
        .map(|tokens| tokens as u64)
        .unwrap_or_else(|| trace.request_bytes.div_ceil(4));
    let completion_tokens = trace
        .raw_content
        .as_deref()
        .map(|content| (content.chars().count() as u64).div_ceil(4))
        .unwrap_or_else(|| trace.response_bytes.div_ceil(4));
    json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": prompt_tokens.saturating_add(completion_tokens),
        "prompt_cache_hit_tokens": Value::Null,
        "prompt_cache_miss_tokens": Value::Null,
        "prompt_cache_miss_is_derived": false,
        "usageEstimated": true
    })
}

pub(crate) fn llm_usage_summary(root: &Path, job_id: &str) -> CommandResult<Value> {
    let budget = cloud_token_budget(root, job_id)?;
    let total = read_llm_token_usage_total(root, job_id)?;
    Ok(json!({
        "tokenBudget": budget,
        "promptTokens": total.prompt_tokens,
        "completionTokens": total.completion_tokens,
        "unattributedTokens": total.unattributed_tokens,
        "totalTokens": total.total_tokens(),
        "cacheHitTokens": total.cache_hit_tokens,
        "cacheMissTokens": total.cache_miss_tokens,
        "callCount": total.call_count,
        "usageAvailable": total.call_count > 0 && total.unknown_usage_calls == 0,
        "cacheUsageAvailable": total.call_count > 0 && total.unknown_cache_usage_calls == 0,
        "unknownUsageCalls": total.unknown_usage_calls,
        "budgetReached": budget_block_reason(&total, budget).is_some(),
    }))
}

fn error_for_call_record(error: &str, raw_reply: Option<&str>, diagnostics: bool) -> String {
    if diagnostics {
        return truncate_for_record(error);
    }
    let summary = match raw_reply.filter(|raw| !raw.is_empty()) {
        Some(raw) => error.replace(raw, "[reply omitted]"),
        None => error.to_string(),
    };
    summary.chars().take(1000).collect()
}

/// Rejected requests and connection failures did not produce a completion.
/// Timeouts and broken responses remain uncertain and still stop the budget.
fn should_account_usage(trace: &LlmCallTrace) -> bool {
    trace.usage.is_some()
        || trace.attempts.iter().any(|attempt| {
            if let Some(status) = attempt.get("httpStatus").and_then(Value::as_u64) {
                return (200..300).contains(&status);
            }
            let error = attempt.get("error").and_then(Value::as_str).unwrap_or("");
            !error.starts_with("llm_http_connect_failed:")
                && !error.starts_with("llm_http_client_failed:")
        })
}

pub(crate) fn run_llm_gateway(
    root: &Path,
    job_id: &str,
    command_name: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    run_llm_gateway_with_diagnostics(
        root,
        job_id,
        command_name,
        input,
        api_key,
        std::env::var("IELTS_LLM_DIAGNOSTICS").as_deref() == Ok("1"),
    )
}

fn run_llm_gateway_with_diagnostics(
    root: &Path,
    job_id: &str,
    command_name: &str,
    input: &Value,
    api_key: Option<&str>,
    diagnostics: bool,
) -> CommandResult<Value> {
    let budget_lock = llm_budget_job_lock(root, job_id)?;
    let _budget_guard = budget_lock
        .lock()
        .map_err(|_| "llm_budget_job_lock_poisoned".to_string())?;
    let budget = cloud_token_budget(root, job_id)?;
    let mut usage_total = read_llm_token_usage_total(root, job_id)?;
    let usage_before = usage_total.total_tokens();
    let blocked_reason = budget_block_reason(&usage_total, budget);
    let mut request_input = input.clone();
    if blocked_reason.is_none() {
        if let Some(profile) = request_input
            .get_mut("profile")
            .and_then(Value::as_object_mut)
        {
            let configured_max = profile
                .get("maxOutputTokens")
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
            profile.insert(
                "maxOutputTokens".to_string(),
                json!(configured_max.min(budget.saturating_sub(usage_before))),
            );
        }
    }
    let step_index = next_llm_call_index(root, job_id)?;
    let cache_dir = job_dir(root, job_id).join("cache").join("llm");
    let stamp = Utc::now().timestamp_millis();
    let input_path = cache_dir.join(format!(
        "{}-input-{}-{:06}.json",
        command_name, stamp, step_index
    ));
    let output_path = cache_dir.join(format!(
        "{}-output-{}-{:06}.json",
        command_name, stamp, step_index
    ));
    if blocked_reason.is_none() && diagnostics {
        write_json(&input_path, &redact_llm_input_for_cache(&request_input))?;
    }
    let _stale = take_trace();
    let _session = CallSessionGuard::enter(root, job_id, command_name);
    with_trace(|trace| trace.command_name = command_name.to_string());
    REJECTED_CANDIDATE.with(|candidate| *candidate.borrow_mut() = None);
    let started = std::time::Instant::now();
    let output = if let Some(reason) = blocked_reason.as_ref() {
        Err(reason.clone())
    } else {
        dispatch_llm_command(root, job_id, command_name, &request_input, api_key)
    };
    // Per-call observability record: every gateway invocation (success or
    // failure) lands in llm-calls.jsonl with latency, attempt metadata, sizes,
    // usage and errors. Full request/reply artifacts are opt-in diagnostics.
    let trace = take_trace();
    if command_name == "generate_authoring_candidate" {
        if let (Err(error), Some(raw)) = (&output, &trace.raw_content) {
            if candidate_missing_field_pointer(error).is_some() {
                if let Ok(value) = parse_llm_json_content(raw) {
                    REJECTED_CANDIDATE.with(|candidate| {
                        *candidate.borrow_mut() =
                            Some((root.to_path_buf(), job_id.to_string(), error.clone(), value));
                    });
                }
            }
        }
    }
    let rejected_path = match (&output, &trace.raw_content) {
        (Err(error), Some(raw)) if diagnostics => {
            let path = cache_dir.join(format!(
                "{}-rejected-{}-{:06}.json",
                command_name, stamp, step_index
            ));
            let saved = json!({
                "commandName": command_name,
                "error": error,
                "rawContent": raw,
                "usage": trace.usage.clone().unwrap_or(Value::Null),
                "finishReason": trace.finish_reason.clone(),
                "httpStatus": trace.http_status,
                "recordedAt": Utc::now().to_rfc3339()
            });
            write_json(&path, &saved)
                .ok()
                .map(|_| path.to_string_lossy().to_string())
        }
        _ => None,
    };
    let usage = trace.usage.clone().unwrap_or(Value::Null);
    // 软上限记账：Provider 没给 usage 但请求确曾到达服务端（2xx）时，按请求体估算，
    // 不再记「未知」——未知既不锁死任务，也不该让预算出现观测黑洞。
    let usage_is_empty = usage.get("total_tokens").and_then(Value::as_u64).is_none()
        && usage.get("prompt_tokens").and_then(Value::as_u64).is_none()
        && usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .is_none();
    let provider_succeeded = trace.attempts.iter().any(|attempt| {
        attempt
            .get("httpStatus")
            .and_then(Value::as_u64)
            .is_some_and(|status| (200..300).contains(&status))
    });
    let usage_fields = if usage_is_empty && provider_succeeded {
        estimated_usage_fields(&trace)
    } else {
        normalized_usage_fields(&usage)
    };
    let provider_call = blocked_reason.is_none();
    let usage_accounted = provider_call && should_account_usage(&trace);
    let redacted_input = redact_llm_input_for_cache(&request_input);
    let input_bytes = json_value_size(Some(&redacted_input))?;
    let segments = call_segment_sizes(&request_input, &trace)?;
    let input_summary = summarize_llm_input(&request_input, step_index);
    if usage_accounted {
        usage_total.record(&usage_fields);
    }
    for retried in &trace.retried_usage {
        usage_total.record(retried);
    }
    if usage_accounted || !trace.retried_usage.is_empty() {
        write_llm_token_usage_total(root, job_id, &usage_total)?;
    }
    let budget_reached = budget_block_reason(&usage_total, budget).is_some();
    let output_summary = summarize_llm_output(&output, &trace);
    let mut call_record = json!({
        "recordType": "llm_call",
        "commandName": command_name,
        "jobId": job_id,
        "stepIndex": step_index,
        "providerCall": provider_call,
        "usageAccounted": usage_accounted,
        "model": input.get("profile").and_then(|profile| profile.get("model")).cloned().unwrap_or(Value::Null),
        "ok": output.is_ok(),
        "latencyMs": started.elapsed().as_millis() as u64,
        "errorClass": match &output {
            Ok(_) => Value::Null,
            Err(error) => json!(error.split(':').next().unwrap_or("unknown")),
        },
        "error": match &output {
            Ok(_) => Value::Null,
            Err(error) => json!(error_for_call_record(error, trace.raw_content.as_deref(), diagnostics)),
        },
        "attempts": trace.attempts,
        "requestBytes": trace.request_bytes,
        "inputBytes": input_bytes,
        "segments": segments,
        "responseBytes": trace.response_bytes,
        "inputSummary": input_summary,
        "outputSummary": output_summary,
        "cloudTokenBudget": budget,
        "cloudTokensBefore": usage_before,
        "cloudTokensAfter": usage_total.total_tokens(),
        "cloudBudgetReached": budget_reached,
        "maxTokens": trace.max_tokens,
        "pdfBytes": trace.pdf_bytes,
        "imageCount": trace.image_count,
        "imageFallback": trace.image_fallback,
        "directPdfError": trace.direct_pdf_error.as_deref().map(truncate_for_record),
        "httpStatus": trace.http_status,
        "usage": usage,
        "prompt_tokens": usage_fields.get("prompt_tokens").cloned().unwrap_or(Value::Null),
        "completion_tokens": usage_fields.get("completion_tokens").cloned().unwrap_or(Value::Null),
        "prompt_cache_hit_tokens": usage_fields.get("prompt_cache_hit_tokens").cloned().unwrap_or(Value::Null),
        "prompt_cache_miss_tokens": usage_fields.get("prompt_cache_miss_tokens").cloned().unwrap_or(Value::Null),
        "prompt_cache_miss_is_derived": usage_fields.get("prompt_cache_miss_is_derived").cloned().unwrap_or(json!(false)),
        "finishReason": trace.finish_reason,
        // 非包模式的调用留 null：这些字段只在「这一轮问的是一个包」时才有意义。
        "packetId": trace.packet_id,
        "escalationLevel": trace.escalation_level,
        "pagesIncluded": trace.pages_included,
        "estimatedInputTokens": trace.estimated_input_tokens,
        "rejectedPath": rejected_path,
        "recordedAt": Utc::now().to_rfc3339()
    });
    if let Some(guides) = request_input.get("listeningGuides") {
        call_record["listeningGuides"] = guides.clone();
        if let Some(names) = request_input.pointer("/guideLookup/names") {
            call_record["requestedListeningGuides"] = names.clone();
        }
    }
    call_record["usageEstimated"] = usage_fields
        .get("usageEstimated")
        .cloned()
        .unwrap_or(json!(false));
    call_record["sourcePagesIncluded"] = request_input
        .pointer("/chunk/sourcePageMap")
        .cloned()
        .unwrap_or(Value::Null);
    call_record["sourcePageCount"] = request_input
        .pointer("/chunk/originalPageCount")
        .cloned()
        .unwrap_or(Value::Null);
    call_record["evidenceScope"] = request_input
        .pointer("/chunk/evidenceScope")
        .cloned()
        .unwrap_or(Value::Null);
    call_record["evidenceScopeReason"] = request_input
        .pointer("/chunk/evidenceScopeReason")
        .cloned()
        .unwrap_or(Value::Null);
    let mut metrics_record = json!({
        "recordType": "llm_usage",
        "commandName": command_name,
        "jobId": job_id,
        "stepIndex": step_index,
        "providerCall": provider_call,
        "usageAccounted": usage_accounted,
        "model": call_record.get("model").cloned().unwrap_or(Value::Null),
        "ok": call_record.get("ok").cloned().unwrap_or(json!(false)),
        "latencyMs": call_record.get("latencyMs").cloned().unwrap_or(json!(0)),
        "requestBytes": trace.request_bytes,
        "inputBytes": input_bytes,
        "segments": segments,
        "responseBytes": trace.response_bytes,
        "usage": usage_fields,
        "prompt_tokens": call_record.get("prompt_tokens").cloned().unwrap_or(Value::Null),
        "completion_tokens": call_record.get("completion_tokens").cloned().unwrap_or(Value::Null),
        "prompt_cache_hit_tokens": call_record.get("prompt_cache_hit_tokens").cloned().unwrap_or(Value::Null),
        "prompt_cache_miss_tokens": call_record.get("prompt_cache_miss_tokens").cloned().unwrap_or(Value::Null),
        "prompt_cache_miss_is_derived": call_record.get("prompt_cache_miss_is_derived").cloned().unwrap_or(json!(false)),
        "finishReason": trace.finish_reason,
        "packetId": trace.packet_id,
        "escalationLevel": trace.escalation_level,
        "pagesIncluded": trace.pages_included,
        "imageCount": trace.image_count,
        "estimatedInputTokens": trace.estimated_input_tokens,
        "inputSummary": input_summary,
        "outputSummary": output_summary,
        "cloudTokenBudget": budget,
        "cloudTokensBefore": usage_before,
        "cloudTokensAfter": usage_total.total_tokens(),
        "cloudBudgetReached": budget_reached,
        "recordedAt": call_record.get("recordedAt").cloned().unwrap_or(Value::Null),
    });
    metrics_record["sourcePagesIncluded"] = call_record["sourcePagesIncluded"].clone();
    metrics_record["sourcePageCount"] = call_record["sourcePageCount"].clone();
    metrics_record["evidenceScope"] = call_record["evidenceScope"].clone();
    metrics_record["evidenceScopeReason"] = call_record["evidenceScopeReason"].clone();
    append_retained_llm_usage_record(root, job_id, &metrics_record)?;
    append_llm_call_record(root, job_id, &call_record)?;
    let output = output?;
    if diagnostics {
        write_json(&output_path, &output)?;
    }
    Ok(output)
}

fn dispatch_llm_command(
    root: &Path,
    job_id: &str,
    command_name: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    match command_name {
        "classify_group" | "extract_group" | "test_profile" => {
            run_openai_compatible_group_llm(command_name, input, api_key)
        }
        "transcribe_pdf_images" => run_openai_compatible_vision_llm(root, job_id, input, api_key),
        "extract_pdf_image_answers" => {
            run_openai_compatible_vision_answer_llm(root, job_id, input, api_key)
        }
        "generate_pdf_reading_outline" => {
            run_openai_compatible_cloud_outline_llm(root, job_id, input, api_key)
        }
        "generate_authoring_candidate" => {
            run_openai_compatible_authoring_candidate_llm(root, job_id, input, api_key)
        }
        "generate_exam_direct" => {
            run_openai_compatible_generate_exam_direct_llm(root, job_id, input, api_key)
        }
        "repair_authoring_step" => {
            run_openai_compatible_repair_step_llm(root, job_id, input, api_key)
        }
        "adjudicate_divergence" => {
            run_openai_compatible_adjudication_llm(root, job_id, input, api_key)
        }
        "verify_source_answers" => {
            run_openai_compatible_source_verification_llm(root, job_id, input, api_key)
        }
        _ => Err(format!("unsupported_llm_gateway_command:{}", command_name)),
    }
}

fn append_llm_call_record(root: &Path, job_id: &str, record: &Value) -> CommandResult<()> {
    let line = serde_json::to_string(record).map_err(|error| error.to_string())?;
    append_text(
        &job_dir(root, job_id).join("llm-calls.jsonl"),
        &format!(
            "{}
",
            line
        ),
    )
}

pub(crate) fn redact_llm_input_for_cache(input: &Value) -> Value {
    let mut redacted = input.clone();
    if let Some(obj) = redacted.as_object_mut() {
        obj.remove("apiKey");
        obj.insert("apiKeySource".to_string(), json!("process-env"));
    }
    redacted
}

fn llm_profile(input: &Value) -> &Value {
    input.get("profile").unwrap_or(&Value::Null)
}

fn llm_base_url(profile: &Value) -> Option<String> {
    profile
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_end_matches('/').to_string())
}

fn llm_model(profile: &Value) -> Option<String> {
    profile
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn llm_temperature(profile: &Value) -> f64 {
    profile
        .get("temperature")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

fn llm_timeout(profile: &Value, default_ms: u64) -> Duration {
    Duration::from_millis(
        profile
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(default_ms)
            .clamp(1_000, LLM_TIMEOUT_MAX_MS),
    )
}

fn llm_force_json(profile: &Value) -> bool {
    profile.get("forceJson").and_then(Value::as_bool) != Some(false)
}

fn require_openai_compatible_provider(profile: &Value) -> CommandResult<()> {
    crate::llm_responses::validate_profile(profile)?;
    let provider = profile
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "llm_provider_missing".to_string())?;
    // Ollama exposes the OpenAI-compatible `/v1/chat/completions` contract.
    // Other configured provider labels do not have a protocol-specific route
    // here, so rejecting them is safer than silently sending the wrong wire
    // format to an endpoint that may accept it.
    if !matches!(provider, "OpenAiCompatible" | "Ollama") {
        return Err(format!(
            "llm_provider_unsupported_for_openai_route:{}",
            provider
        ));
    }
    Ok(())
}

fn openai_chat_completions_endpoint(profile: &Value) -> CommandResult<String> {
    require_openai_compatible_provider(profile)?;
    let base_url =
        llm_base_url(profile).ok_or_else(|| "llm_profile_base_url_missing".to_string())?;
    let parsed = reqwest::Url::parse(&base_url)
        .map_err(|error| format!("llm_profile_base_url_invalid:{}", error))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().filter(|host| !host.is_empty()).is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err("llm_profile_base_url_invalid:unsupported_url_shape".to_string());
    }
    if parsed.scheme() == "http" {
        let host = parsed.host_str().unwrap_or_default().trim_end_matches('.');
        let local_http = host == "localhost"
            || host == "host.docker.internal"
            || host.ends_with(".local")
            || host
                .parse::<std::net::IpAddr>()
                .ok()
                .map(|ip| {
                    ip.is_loopback()
                        || match ip {
                            std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
                            std::net::IpAddr::V6(ip) => ip.is_unicast_link_local(),
                        }
                })
                .unwrap_or(false);
        if !local_http {
            return Err(format!("llm_profile_base_url_insecure_http:{}", host));
        }
    }
    Ok(format!("{}/{}", base_url, if crate::llm_responses::is_responses(profile) { "responses" } else { "chat/completions" }))
}

/// Output-token cap for a request: the profile's `maxOutputTokens` when set,
/// otherwise [`DEFAULT_MAX_OUTPUT_TOKENS`].
fn llm_max_output_tokens(profile: &Value) -> u64 {
    profile
        .get("maxOutputTokens")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
}

/// Extract the assistant content and record usage / finish reason / the raw
/// reply on the call trace. `finish_reason = length` means the reply was cut
/// at the output-token cap; it is reported as `llm_output_truncated` because a
/// truncated JSON object would otherwise surface as `llm_json_parse_failed`
/// and send diagnosis down the wrong path.
fn openai_chat_content(payload: &Value) -> CommandResult<String> {
    let response_bytes = serde_json::to_vec(payload)
        .map_err(|error| format!("llm_response_measure_failed:{error}"))?
        .len() as u64;
    let usage = payload.get("usage").cloned();
    let finish_reason = payload
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(str::to_string);
    let content = payload
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let mut max_tokens = None;
    with_trace(|trace| {
        trace.response_bytes = response_bytes;
        trace.usage = usage.clone();
        trace.finish_reason = finish_reason.clone();
        trace.raw_content = content.clone();
        max_tokens = trace.max_tokens;
    });
    if finish_reason.as_deref() == Some("length") {
        return Err(format!(
            "llm_output_truncated:finish_reason=length:max_tokens={}:completion_tokens={}:content_chars={}",
            max_tokens
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unset".to_string()),
            usage
                .as_ref()
                .and_then(|usage| usage.get("completion_tokens"))
                .and_then(Value::as_u64)
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            content.as_deref().map(|text| text.chars().count()).unwrap_or(0)
        ));
    }
    content.ok_or_else(|| "llm_empty_content".to_string())
}

fn message_role_content_bytes(body: &Value, role: &str) -> u64 {
    body.get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some(role))
        .map(|message| match message.get("content") {
            Some(Value::String(content)) => content.len() as u64,
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .map(|text| text.len() as u64)
                .sum(),
            _ => 0,
        })
        .sum()
}

fn embedded_media_bytes(value: &Value) -> u64 {
    match value {
        Value::String(text)
            if text.starts_with("data:image/")
                || text.starts_with("data:application/pdf")
                || text.starts_with("data:audio/") =>
        {
            text.len() as u64
        }
        Value::Array(items) => items.iter().map(embedded_media_bytes).sum(),
        Value::Object(object) => object.values().map(embedded_media_bytes).sum(),
        _ => 0,
    }
}

/// Fail-closed confidence normalization. A non-numeric or out-of-range
/// confidence collapses to 0.0 and gets a warning appended, so a pathological
/// model output can never satisfy an auto-apply threshold. Missing required
/// fields are rejected by the command-specific validators before this runs.
fn normalize_confidence_fail_closed(obj: &mut serde_json::Map<String, Value>) {
    let raw = obj.get("confidence").cloned();
    let in_range = raw
        .as_ref()
        .and_then(Value::as_f64)
        .map(|value| (0.0..=1.0).contains(&value))
        .unwrap_or(false);
    if !in_range {
        obj.insert("confidence".to_string(), json!(0.0));
        if let Some(warnings) = obj.get_mut("warnings").and_then(Value::as_array_mut) {
            warnings.push(json!(format!("confidence_out_of_range:{:?}", raw)));
        }
    }
}

pub(crate) fn parse_llm_json_content(content: &str) -> CommandResult<Value> {
    let first_error = match serde_json::from_str::<Value>(content) {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let mut candidates = Vec::<(usize, usize, Value)>::new();
    for (start, byte) in content.bytes().enumerate() {
        if !matches!(byte, b'{' | b'[') {
            continue;
        }
        let Some(end) = balanced_json_end(content, start) else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<Value>(&content[start..end]) {
            candidates.push((start, end, value));
        }
    }
    let outermost = candidates
        .iter()
        .filter(|(start, end, _)| {
            !candidates.iter().any(|(other_start, other_end, _)| {
                other_start <= start && other_end >= end && (other_start < start || other_end > end)
            })
        })
        .collect::<Vec<_>>();
    match outermost.as_slice() {
        [(_, _, value)] => Ok((*value).clone()),
        [] => Err(format!("llm_json_parse_failed:{}", first_error)),
        _ => Err("llm_json_parse_failed:ambiguous_wrapped_json".to_string()),
    }
}

fn balanced_json_end(content: &str, start: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    let mut stack = Vec::<u8>::new();
    let mut in_string = false;
    let mut escaped = false;
    for index in start..bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => stack.push(byte),
            b'}' => {
                if stack.pop() != Some(b'{') {
                    return None;
                }
            }
            b']' => {
                if stack.pop() != Some(b'[') {
                    return None;
                }
            }
            _ => {}
        }
        if stack.is_empty() {
            return Some(index + 1);
        }
    }
    None
}

/// DeepSeek Flash defaults to high thinking, which can consume the entire
/// output cap before emitting any JSON. Transcription needs the source text;
/// source adjudication retains bounded thinking. Other providers are untouched.
///
/// 匹配用**包含/前缀**而不是全等：官方端点换个路径后缀（`/v1`、`/v1/chat`）或
/// 模型家族带日期后缀（`deepseek-flash-20260101`）都仍然是同一个提供方，
/// 精确字符串匹配会让这些配置静默丢掉「关思考」保护。
fn apply_provider_task_defaults(profile: &Value, body: &mut Value, command: &str) {
    let official = profile
        .get("baseUrl")
        .and_then(Value::as_str)
        .and_then(|url| reqwest::Url::parse(url).ok())
        .is_some_and(|url| {
            url.host_str()
                .is_some_and(|host| host == "api.deepseek.com" || host.ends_with(".deepseek.com"))
        });
    let flash_family = profile
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|model| model.starts_with("deepseek-flash"));
    if !official || !flash_family {
        return;
    }
    let Some(body) = body.as_object_mut() else {
        return;
    };
    if matches!(
        command,
        "generate_authoring_candidate"
            | "generate_exam_direct"
            | "extract_pdf_image_answers"
            | "transcribe_pdf_images"
            | "extract_group"
            | "classify_group"
            | "test_profile"
    ) {
        body.entry("thinking").or_insert(json!({"type":"disabled"}));
    } else if !command.is_empty() {
        body.entry("reasoning_effort").or_insert(json!("low"));
    }
}

fn openai_post(profile: &Value, api_key: Option<&str>, mut body: Value) -> CommandResult<Value> {
    with_trace(|trace| apply_provider_task_defaults(profile, &mut body, &trace.command_name));
    if body.get("max_tokens").is_none() {
        body["max_tokens"] = json!(llm_max_output_tokens(profile));
    }
    let max_tokens = if crate::llm_responses::is_oauth(profile) { None } else { body.get("max_tokens").and_then(Value::as_u64) };
    let mut wire_body = if crate::llm_responses::is_responses(profile) { crate::llm_responses::encode(&body, crate::llm_responses::is_oauth(profile))? } else { body.clone() };
    let oauth = crate::llm_responses::is_oauth(profile);
    // The account is part of the key: a profile re-signed into another account
    // (or given another API key) must not continue the previous session.
    let account = if oauth {
        crate::chatgpt_auth::account_identity(profile["profileId"].as_str().unwrap_or_default())
            .unwrap_or_default()
    } else {
        api_key.unwrap_or_default().to_string()
    };
    let session = session_key(profile, &account);
    if let Some(key) = session.as_deref() {
        if oauth || is_official_openai_host(profile) {
            wire_body["prompt_cache_key"] = json!(key);
        }
    }
    let session_header = session.filter(|_| oauth);
    let body_bytes =
        serde_json::to_vec(&wire_body).map_err(|error| format!("llm_request_encode_failed:{error}"))?;
    let request_bytes = body_bytes.len() as u64;
    with_trace(|trace| {
        trace.request_bytes = trace.request_bytes.saturating_add(request_bytes);
        trace.system_bytes = trace
            .system_bytes
            .saturating_add(message_role_content_bytes(&body, "system"));
        trace.user_text_bytes = trace
            .user_text_bytes
            .saturating_add(message_role_content_bytes(&body, "user"));
        trace.media_bytes = trace
            .media_bytes
            .saturating_add(embedded_media_bytes(&body));
        trace.max_tokens = max_tokens;
    });
    #[cfg(test)]
    if let Some(error) = capture_dry_run_request(&body_bytes)? {
        return Err(error);
    }
    let mut last_error = String::new();
    let deadline = Instant::now() + llm_timeout(profile, 60_000);
    for attempt in 0..MAX_LLM_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("llm_timeout_budget_exhausted".to_string());
        }
        let attempt_started = Instant::now();
        with_trace(|trace| trace.http_status = None);
        let result = openai_post_once(profile, api_key, session_header.as_deref(), &body_bytes, remaining);
        with_trace(|trace| {
            trace.attempts.push(json!({
                "attempt": trace.attempts.len() + 1,
                "requestBytes": request_bytes,
                "httpStatus": trace.http_status,
                "latencyMs": attempt_started.elapsed().as_millis() as u64,
                "error": result.as_ref().err().map(|error| truncate_for_record(error)),
            }));
        });
        match result {
            Ok(payload) => return Ok(payload),
            Err(error) => {
                if crate::llm_responses::is_oauth(profile) && (error.contains("usage_limit_reached") || error.contains("subscription_sharing_usage_limit_exceeded")) {
                    crate::chatgpt_auth::pause(profile["profileId"].as_str().unwrap_or_default());
                }
                let retryable = is_retryable_llm_http_error(&error);
                last_error = error;
                if !retryable || attempt + 1 == MAX_LLM_ATTEMPTS {
                    break;
                }
                let retry_after_ms = retry_after_ms_from_error(&last_error);
                let backoff_ms = 400 * (attempt as u64 + 1);
                let delay = Duration::from_millis(retry_after_ms.max(backoff_ms));
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining <= delay {
                    // Retrying before the server's Retry-After only burns attempts;
                    // report what the server actually said.
                    if retry_after_ms > backoff_ms {
                        return Err(last_error);
                    }
                    return Err(format!("llm_timeout_budget_exhausted:{}", last_error));
                }
                if !wait_before_retry(delay) {
                    break;
                }
                with_trace(|trace| {
                    trace.finish_reason = None;
                    let fields = trace.usage.take().map(|usage| normalized_usage_fields(&usage));
                    if let Some(fields) = fields.filter(|fields| fields["total_tokens"].as_u64().is_some()) {
                        trace.retried_usage.push(fields);
                    }
                });
            }
        }
    }
    Err(last_error)
}

fn is_retryable_llm_http_error(error: &str) -> bool {
    if error.contains("usage_limit_reached") || error.contains("subscription_sharing_usage_limit_exceeded") || error.contains("insufficient_quota") { return false; }
    if is_transient_stream_failure(error) {
        return true;
    }
    if error == "llm_responses_stream_interrupted"
        || error.starts_with("llm_http_transport_failed:")
        || error.starts_with("llm_http_timeout:")
        || error.starts_with("llm_http_connect_failed:")
        || error.starts_with("llm_http_body_failed:")
    {
        return true;
    }
    let Some(status) = error
        .strip_prefix("llm_http_")
        .and_then(|value| value.split(':').next())
        .and_then(|value| value.parse::<u16>().ok())
    else {
        return false;
    };
    matches!(status, 408 | 425 | 429) || (500..=599).contains(&status)
}

/// A `response.failed` / `error` event whose machine code says "try later".
/// Only `code` / `type` are inspected, never the free-text message.
fn is_transient_stream_failure(error: &str) -> bool {
    let Some(payload) = error
        .strip_prefix("llm_responses_failed:")
        .or_else(|| error.strip_prefix("llm_responses_error:"))
    else {
        return false;
    };
    let Some(Ok(value)) = serde_json::Deserializer::from_str(payload)
        .into_iter::<Value>()
        .next()
    else {
        return false;
    };
    [&value, &value["error"]].iter().any(|node| {
        ["code", "type"].iter().any(|key| {
            matches!(
                node[*key].as_str(),
                Some(
                    "server_error"
                        | "server_is_overloaded"
                        | "overloaded_error"
                        | "overloaded"
                        | "slow_down"
                        | "rate_limit_exceeded"
                        | "rate_limit_error"
                )
            )
        })
    })
}

/// In-stream rate limits carry no header, only "Please try again in 11.054s".
fn retry_after_ms_from_message(error: &str) -> u64 {
    let Some((_, rest)) = error.split_once("try again in ") else {
        return 0;
    };
    let number: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let Ok(value) = number.trim_end_matches('.').parse::<f64>() else {
        return 0;
    };
    let unit_ms = if rest[number.len()..].starts_with("ms") {
        1.0
    } else {
        1_000.0
    };
    ((value * unit_ms) as u64).min(MAX_RETRY_AFTER_MS)
}

const MAX_RETRY_AFTER_MS: u64 = 60_000;

/// Honor a server-provided Retry-After (seconds), capped so a hostile or
/// misconfigured endpoint cannot stall the pipeline for minutes per retry.
fn retry_after_ms_from_error(error: &str) -> u64 {
    if let Some(milliseconds) = error
        .rsplit(";retry_after_ms=")
        .next()
        .and_then(|suffix| suffix.split(';').next())
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return milliseconds.min(MAX_RETRY_AFTER_MS);
    }
    error
        .rsplit(";retry_after=")
        .next()
        .and_then(|suffix| suffix.split(';').next())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| seconds.saturating_mul(1000).min(MAX_RETRY_AFTER_MS))
        .unwrap_or_else(|| retry_after_ms_from_message(error))
}

fn retry_after_ms_from_header(value: &str) -> u64 {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return seconds.saturating_mul(1000).min(MAX_RETRY_AFTER_MS);
    }
    let Ok(date) = chrono::DateTime::parse_from_rfc2822(value.trim()) else {
        return 0;
    };
    let delay = date
        .with_timezone(&Utc)
        .signed_duration_since(Utc::now())
        .num_milliseconds()
        .max(0) as u64;
    delay.min(MAX_RETRY_AFTER_MS)
}

fn openai_post_once(
    profile: &Value,
    api_key: Option<&str>,
    session: Option<&str>,
    body: &[u8],
    timeout: Duration,
) -> CommandResult<Value> {
    let endpoint = openai_chat_completions_endpoint(profile)?;
    let started = Instant::now();
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("llm_http_client_failed:{}", error))?;
    let mut request = client
        .post(endpoint)
        .header("content-type", "application/json")
        .body(body.to_vec());
    if let Some(id) = session {
        for name in CODEX_SESSION_HEADERS {
            request = request.header(name, id);
        }
    }
    // Clone before signing so a 401 retry never carries both bearer tokens.
    let mut retry = None;
    if crate::llm_responses::is_oauth(profile) {
        let unsigned = request.try_clone().ok_or("llm_request_clone_failed")?;
        let (signed, token) = crate::chatgpt_auth::inference_request(request, profile, None)?;
        request = signed;
        retry = Some((unsigned, token));
    } else if let Some(secret) = api_key.filter(|value| !value.trim().is_empty()) {
        request = request.bearer_auth(secret);
    }
    let mut response = request.timeout(timeout.saturating_sub(started.elapsed()).max(Duration::from_millis(1))).send().map_err(|error| {
        if error.is_timeout() {
            format!("llm_http_timeout:{}", error)
        } else if error.is_connect() {
            format!("llm_http_connect_failed:{}", error)
        } else {
            format!("llm_http_transport_failed:{}", error)
        }
    })?;
    if response.status().as_u16() == 401 {
        if let Some((unsigned, rejected)) = retry {
            drop(response);
            with_trace(|trace| trace.attempts.push(json!({"httpStatus":401,"error":"chatgpt_refresh_after_401"})));
            let (signed, _) = crate::chatgpt_auth::inference_request(unsigned, profile, Some(&rejected))?;
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() { return Err("llm_timeout_budget_exhausted".into()); }
            response = signed.timeout(remaining).send().map_err(|_| "chatgpt_retry_network_failed")?;
            with_trace(|trace| trace.request_bytes = trace.request_bytes.saturating_add(body.len() as u64));
        }
    }
    let status = response.status();
    let sse = response.headers().get("content-type").and_then(|h| h.to_str().ok()).is_some_and(|h| h.contains("text/event-stream"));
    with_trace(|trace| trace.http_status = Some(status.as_u16()));
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .map(retry_after_ms_from_header)
        .unwrap_or(0);
    if response.content_length().unwrap_or(0) > MAX_LLM_RESPONSE_BYTES {
        return Err("llm_http_response_too_large".to_string());
    }
    let mut body_reader = response.take(MAX_LLM_RESPONSE_BYTES.saturating_add(1));
    let mut body_bytes = Vec::new();
    body_reader
        .read_to_end(&mut body_bytes)
        .map_err(|error| format!("llm_http_body_failed:{}", error))?;
    if body_bytes.len() as u64 > MAX_LLM_RESPONSE_BYTES {
        return Err("llm_http_response_too_large".to_string());
    }
    let text = String::from_utf8(body_bytes)
        .map_err(|error| format!("llm_http_body_invalid_utf8:{}", error))?;
    if !status.is_success() {
        let retry_suffix = if retry_after > 0 {
            format!(";retry_after_ms={retry_after}")
        } else {
            String::new()
        };
        let payload = serde_json::from_str::<Value>(&text)
            .unwrap_or_else(|_| json!({"raw": text.chars().take(300).collect::<String>()}));
        return Err(format!(
            "llm_http_{}:{}{}",
            status.as_u16(),
            payload,
            retry_suffix
        ));
    }
    if crate::llm_responses::is_responses(profile) {
        let sse = sse || crate::llm_responses::looks_like_sse(&text);
        let decoded = crate::llm_responses::decode(&text, sse)?;
        with_trace(|trace| {
            trace.response_bytes = text.len() as u64;
            trace.usage = Some(crate::llm_responses::usage(&decoded));
            trace.finish_reason = decoded["status"].as_str().map(str::to_string);
        });
        return crate::llm_responses::normalize(&decoded);
    }
    let payload = match serde_json::from_str::<Value>(&text) {
        Ok(payload) => payload,
        Err(error) => {
            let message = format!("llm_http_json_failed:{}:{}", error, text);
            with_trace(|trace| trace.raw_content = Some(text));
            return Err(message);
        }
    };
    Ok(payload)
}

fn llm_prompt(input: &Value, mode: &str) -> String {
    let allowed = [
        "single_choice",
        "multi_choice",
        "true_false_not_given",
        "yes_no_not_given",
        "matching",
        "heading_matching",
        "matching_information",
        "classification",
        "summary_completion",
        "table_completion",
        "diagram_completion",
        "short_answer",
        "sentence_completion",
    ]
    .join(", ");
    format!(
        "You are an IELTS Reading authoring assistant.\nReturn JSON only. Do not return Markdown, HTML, JavaScript, ReadingExamSource, final export files, or explanations.\nReturn exactly one JSON object with this shape: {{\"kind\":\"short_answer\",\"confidence\":0.0,\"patch\":[],\"questions\":[],\"warnings\":[],\"evidence\":{{\"sourceBlockIds\":[],\"quotes\":[]}}}}.\nThe kind value MUST be one of the allowed group kinds. patch, questions, warnings, evidence.sourceBlockIds, and evidence.quotes MUST be arrays.\nEach questions[] item has this shape: {{\"id\":\"q1\",\"prompt\":\"question text\",\"interaction\":{{\"type\":\"text\"}}}}; id is required and must be an id of a question in the input group; prompt (string) and interaction (object with a non-empty type) are optional.\nEach patch[] item has this shape: {{\"op\":\"replace\",\"path\":\"/kind\",\"value\":\"short_answer\"}}.\nOnly emit JSON Patch-like objects with op=replace and path in repairContract.allowedPatchPaths. Do not create new paths.\nNever invent passage facts or answers. Suggest structure only.\nUse repairContext.sectionEvidence, continuationEdges, table dimensions, heading/numbering metadata, normalized bbox/page rotation, and reviewWarnings to decide whether the current group kind/layout should be repaired.\nEvidence is required: include evidence.sourceBlockIds copied from the input group.sourceBlockIds and evidence.quotes as [{{\"blockId\":\"...\",\"text\":\"...\"}}] using short source excerpts that justify the suggestion.\nEvery evidence.sourceBlockIds entry and evidence.quotes[].blockId MUST be present in group.sourceBlockIds. If you cannot cite the source blocks, return confidence below 0.85.\nTask: {}.\nAllowed group kinds: {}.\nRepair contract JSON: {}.\nRepair context JSON: {}.\nGroup JSON: {}",
        mode,
        allowed,
        serde_json::to_string(input.get("repairContract").unwrap_or(&Value::Null))
            .unwrap_or_default(),
        serde_json::to_string(input.get("repairContext").unwrap_or(&Value::Null))
            .unwrap_or_default(),
        serde_json::to_string(input.get("group").unwrap_or(&Value::Null)).unwrap_or_default()
    )
}

fn vision_prompt(input: &Value) -> String {
    format!(
        "You are transcribing an IELTS Reading PDF page image for an authoring workflow.\nReturn JSON only with shape {{\"text\":\"...\",\"confidence\":0.0,\"warnings\":[]}}.\nTranscribe all visible passage text, question headings, question prompts, options, tables, labels, and answer keys if present.\nPreserve useful structural headings such as READING PASSAGE, Questions 1-5, and Answers.\nDo not invent missing words or answers. If a region is unclear, write [unclear] and lower confidence.\nJob: {}",
        serde_json::to_string(input.get("job").unwrap_or(&Value::Null)).unwrap_or_default()
    )
}

fn vision_answer_prompt(input: &Value) -> String {
    let mut prompt = format!(
        "You are extracting the answer key from scanned/image-only IELTS Reading answer-page images.\nReturn JSON only. Do not return Markdown, explanations, HTML, JavaScript, or prose outside JSON.\nReturn exactly one JSON object with this shape: {{\"answers\":{{\"8\":\"answer text\",\"9\":\"answer text\"}},\"confidence\":0.0,\"warnings\":[],\"evidence\":[{{\"questionNumber\":\"8\",\"pageIndex\":1,\"quote\":\"short visible source text\"}}]}}.\nUse question number strings without q prefix. Normalize TRUE/FALSE/NOT GIVEN/YES/NO to uppercase. Uppercase A-Z option letters only when the printed answer is a single-letter option from a Latin-letter bank; preserve lowercase Roman labels such as i, iv, and viii exactly as printed. Multi-answer questions may use arrays. Do not invent answers; omit uncertain numbers and add a warning. Only use answers visibly printed on the supplied answer pages. answers must contain at least one entry and evidence at least one item: a reply without any answer is rejected and recorded as \"no answer key found\" — that is the honest outcome when the pages show no readable answer key, so never fill answers from anywhere else. Every emitted answer must have a non-empty visible quote and the one-based rendered image pageIndex where it appears.\nJob JSON: {}\nOutput contract JSON: {}",
        serde_json::to_string(input.get("job").unwrap_or(&Value::Null)).unwrap_or_default(),
        serde_json::to_string(input.get("outputContract").unwrap_or(&Value::Null)).unwrap_or_default()
    );
    let pages: Vec<u64> = input
        .get("pages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|page| page.get("pageIndex").and_then(Value::as_u64))
        .collect();
    prompt.push_str(&format!("\nSupplied ORIGINAL source page indexes: {pages:?}. evidence.pageIndex MUST use the Page N label shown before each image, NOT the attachment order. Never renumber selected pages starting at 1."));
    if let Some(note) = input.get("repairNote").and_then(Value::as_str) {
        prompt.push_str(&format!("\nYour previous answer-page reply was rejected: {note}. Return the complete answer JSON with corrected source page references, using only the supplied images."));
    }
    prompt
}

fn cloud_outline_prompt(input: &Value) -> String {
    format!(
        "You are creating a comparison-only outline from an IELTS Reading PDF.\nReturn JSON only. Do not return JavaScript, HTML, Markdown, or final export files.\nReturn exactly one JSON object with this shape: {{\"title\":\"paper title\",\"groups\":[{{\"range\":[1,2],\"kind\":\"true_false_not_given\",\"layoutHint\":\"list\",\"questionIds\":[\"q1\",\"q2\"],\"notesText\":\"\",\"confidence\":0.0,\"evidence\":{{\"quotes\":[{{\"pageIndex\":1,\"text\":\"short visible source excerpt\"}}]}}}}],\"answerKey\":{{\"1\":\"TRUE\"}},\"confidence\":0.0,\"warnings\":[]}}.\nThis output is used only to compare against a local deterministic draft; it must not overwrite the local draft. Use only visible PDF evidence. Do not invent missing groups or answers. Allowed kind values are single_choice, multi_choice, true_false_not_given, yes_no_not_given, matching, heading_matching, matching_information, classification, summary_completion, table_completion, diagram_completion, short_answer, sentence_completion. If your internal label is note_completion, output summary_completion or sentence_completion and preserve layoutHint/notesText. layoutHint is required on every group: inline_completion, table, or list (use list when neither of the others applies). notesText is required on every group: the continuous notes text for completion groups, otherwise an empty string \"\".\nCritical notes-completion rule: if the PDF says Complete the notes below, note completion, notes, or contains numbered blank/ellipsis markers such as 8……… or 8 ______, keep the entire range as one group, set layoutHint=inline_completion, include every qN in questionIds, and copy the continuous notes text into notesText. Never rewrite this structure into independent list items.\nEvidence rule: every group must include at least one evidence.quotes item (pageIndex >= 1, non-empty text) with a short visible PDF excerpt supporting the range, instructions, layout, and blank markers. A group without a quote is rejected: if you cannot quote a group, leave that group out and say so in warnings.\nJob JSON: {}\nSource file JSON: {}\nOutput contract JSON: {}",
        serde_json::to_string(input.get("job").unwrap_or(&Value::Null)).unwrap_or_default(),
        serde_json::to_string(input.get("sourceFile").unwrap_or(&Value::Null)).unwrap_or_default(),
        serde_json::to_string(input.get("outputContract").unwrap_or(&Value::Null)).unwrap_or_default()
    )
}

fn read_llm_file(
    root: &Path,
    job_id: &str,
    raw_path: &str,
    max_bytes: u64,
    kind: &str,
) -> CommandResult<(PathBuf, Vec<u8>)> {
    let path = PathBuf::from(raw_path.trim());
    if !path.is_absolute() {
        return Err(format!("llm_{}_path_must_be_absolute", kind));
    }
    let root = fs::canonicalize(root)
        .map_err(|error| format!("llm_{}_root_unavailable:{}", kind, error))?;
    let path = fs::canonicalize(&path)
        .map_err(|error| format!("llm_{}_path_unavailable:{}:{}", kind, path.display(), error))?;
    if !path.starts_with(&root) {
        return Err(format!(
            "llm_{}_path_outside_app_root:{}:{}",
            kind,
            job_id,
            path.display()
        ));
    }
    let metadata = fs::metadata(&path)
        .map_err(|error| format!("llm_{}_metadata_failed:{}:{}", kind, path.display(), error))?;
    if !metadata.is_file() {
        return Err(format!("llm_{}_path_not_file:{}", kind, path.display()));
    }
    if metadata.len() > max_bytes {
        return Err(format!(
            "llm_{}_too_large:max_bytes={}:size_bytes={}",
            kind,
            max_bytes,
            metadata.len()
        ));
    }
    let bytes = fs::read(&path)
        .map_err(|error| format!("llm_{}_read_failed:{}:{}", kind, path.display(), error))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "llm_{}_too_large:max_bytes={}:size_bytes={}",
            kind,
            max_bytes,
            bytes.len()
        ));
    }
    Ok((path, bytes))
}

fn data_url_for_image(root: &Path, job_id: &str, image: &Value) -> CommandResult<String> {
    let raw_path = image
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "vision_image_path_missing".to_string())?;
    let (_path, bytes) = read_llm_file(root, job_id, raw_path, MAX_LLM_IMAGE_BYTES, "image")?;
    let mime_type = image
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    Ok(format!(
        "data:{};base64,{}",
        mime_type,
        general_purpose::STANDARD.encode(bytes)
    ))
}

/// Shared direct-exam transport encoding. Keep the original asset untouched;
/// only the model attachment is grayscale JPEG (1400px long edge, quality 60).
fn compact_direct_jpeg(bytes: &[u8]) -> CommandResult<Vec<u8>> {
    let (width, height, channels, pixels) = if bytes.starts_with(b"\x89PNG") {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder
            .read_info()
            .map_err(|e| format!("direct_image_decode:{e}"))?;
        if u64::from(reader.info().width) * u64::from(reader.info().height) > 64_000_000 {
            return Err("direct_image_dimensions_too_large".into());
        }
        let mut pixels = vec![0; reader.output_buffer_size()];
        let info = reader
            .next_frame(&mut pixels)
            .map_err(|e| format!("direct_image_decode:{e}"))?;
        pixels.truncate(info.buffer_size());
        let channels = match info.color_type {
            png::ColorType::Grayscale => 1,
            png::ColorType::GrayscaleAlpha => 2,
            png::ColorType::Rgb => 3,
            png::ColorType::Rgba => 4,
            _ => return Err("direct_image_color_unsupported".into()),
        };
        (info.width as usize, info.height as usize, channels, pixels)
    } else {
        let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(bytes));
        decoder
            .read_info()
            .map_err(|e| format!("direct_image_decode:{e}"))?;
        let info = decoder.info().ok_or("direct_image_info_missing")?;
        if u64::from(info.width) * u64::from(info.height) > 64_000_000 {
            return Err("direct_image_dimensions_too_large".into());
        }
        let channels = match info.pixel_format {
            jpeg_decoder::PixelFormat::L8 => 1,
            jpeg_decoder::PixelFormat::RGB24 => 3,
            _ => return Err("direct_image_color_unsupported".into()),
        };
        let pixels = decoder
            .decode()
            .map_err(|e| format!("direct_image_decode:{e}"))?;
        (info.width as usize, info.height as usize, channels, pixels)
    };
    if width == 0 || height == 0 {
        return Err("direct_image_dimensions_invalid".into());
    }
    let gray = pixels
        .chunks_exact(channels)
        .map(|pixel| {
            let value = if channels < 3 {
                u32::from(pixel[0])
            } else {
                (u32::from(pixel[0]) * 299 + u32::from(pixel[1]) * 587 + u32::from(pixel[2]) * 114)
                    / 1000
            };
            let alpha = if channels == 2 || channels == 4 {
                u32::from(pixel[channels - 1])
            } else {
                255
            };
            ((value * alpha + 255 * (255 - alpha)) / 255) as u8
        })
        .collect::<Vec<_>>();
    let longest = width.max(height);
    let scale = 1400.0 / longest.max(1400) as f64;
    let out_width = (width as f64 * scale).round().max(1.0) as usize;
    let out_height = (height as f64 * scale).round().max(1.0) as usize;
    let mut resized = Vec::with_capacity(out_width * out_height);
    for y in 0..out_height {
        for x in 0..out_width {
            let left = x * width / out_width;
            let right = ((x + 1) * width / out_width).max(left + 1);
            let top = y * height / out_height;
            let bottom = ((y + 1) * height / out_height).max(top + 1);
            let mut sum = 0u64;
            for sy in top..bottom {
                for sx in left..right {
                    sum += u64::from(gray[sy * width + sx]);
                }
            }
            resized.push((sum / ((right - left) * (bottom - top)) as u64) as u8);
        }
    }
    let mut encoded = Vec::new();
    jpeg_encoder::Encoder::new(&mut encoded, 60)
        .encode(
            &resized,
            out_width as u16,
            out_height as u16,
            jpeg_encoder::ColorType::Luma,
        )
        .map_err(|e| format!("direct_image_encode:{e}"))?;
    Ok(encoded)
}

fn direct_image_data_url(root: &Path, job_id: &str, image: &Value) -> CommandResult<String> {
    let raw_path = image
        .get("path")
        .and_then(Value::as_str)
        .ok_or("vision_image_path_missing")?;
    let (_, bytes) = read_llm_file(root, job_id, raw_path, MAX_LLM_IMAGE_BYTES, "image")?;
    let encoded = compact_direct_jpeg(&bytes)?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        general_purpose::STANDARD.encode(encoded)
    ))
}

/// PDF 渲染出的黑白页常以 RGB PNG 存储，直接附上会把每张页图膨胀到数百 KB。
/// 包模式的文本层已经保留逐行内容；对近灰度 PNG 将像素转成灰度、把整页最长边缩到
/// 600 像素以内，再用较强 DEFLATE 压缩。页面结构图仍随首包提供，细节不足时模型可以
/// 通过 `read_page_region` 再取原尺寸范围，避免一张整页图抵消包模式省下的上下文。
fn compact_packet_grayscale_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut decoded = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut decoded).ok()?;
    if info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let (input_channels, output_color, output_channels) = match info.color_type {
        png::ColorType::Grayscale => (1usize, png::ColorType::Grayscale, 1usize),
        png::ColorType::GrayscaleAlpha => (2usize, png::ColorType::GrayscaleAlpha, 2usize),
        png::ColorType::Rgb => (3usize, png::ColorType::Grayscale, 1usize),
        png::ColorType::Rgba => (4usize, png::ColorType::GrayscaleAlpha, 2usize),
        png::ColorType::Indexed => return None,
    };
    let expected_line_size = info.width as usize * input_channels;
    if info.line_size != expected_line_size {
        return None;
    }
    let pixels = &decoded[..info.buffer_size()];
    let mut compacted =
        Vec::with_capacity(info.width as usize * info.height as usize * output_channels);
    for pixel in pixels.chunks_exact(input_channels) {
        match input_channels {
            1 => compacted.push(pixel[0]),
            2 => compacted.extend_from_slice(pixel),
            3 | 4 => {
                let red = pixel[0];
                let green = pixel[1];
                let blue = pixel[2];
                let spread = red.max(green).max(blue) - red.min(green).min(blue);
                // 有明确颜色的题图保留原样；近灰度渲染的抗锯齿差异仅有 1–2 个色阶。
                if spread > 2 {
                    return None;
                }
                let gray = ((u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114)
                    / 1000) as u8;
                compacted.push(gray);
                if input_channels == 4 {
                    compacted.push(pixel[3]);
                }
            }
            _ => return None,
        }
    }

    let max_dimension = 600u32;
    let longest = info.width.max(info.height);
    let (output_width, output_height) = if longest > max_dimension {
        let scale = f64::from(max_dimension) / f64::from(longest);
        (
            (f64::from(info.width) * scale).round().max(1.0) as u32,
            (f64::from(info.height) * scale).round().max(1.0) as u32,
        )
    } else {
        (info.width, info.height)
    };
    let output_pixels = if (output_width, output_height) == (info.width, info.height) {
        compacted
    } else {
        let mut resized =
            Vec::with_capacity(output_width as usize * output_height as usize * output_channels);
        for target_y in 0..output_height {
            let top =
                (u64::from(target_y) * u64::from(info.height) / u64::from(output_height)) as u32;
            let bottom = ((((u64::from(target_y) + 1) * u64::from(info.height)
                + u64::from(output_height)
                - 1)
                / u64::from(output_height))
            .min(u64::from(info.height))) as u32;
            for target_x in 0..output_width {
                let left =
                    (u64::from(target_x) * u64::from(info.width) / u64::from(output_width)) as u32;
                let right = ((((u64::from(target_x) + 1) * u64::from(info.width)
                    + u64::from(output_width)
                    - 1)
                    / u64::from(output_width))
                .min(u64::from(info.width))) as u32;
                let mut sums = [0u64; 2];
                let mut samples = 0u64;
                for source_y in top..bottom.max(top + 1) {
                    for source_x in left..right.max(left + 1) {
                        let offset = (source_y as usize * info.width as usize + source_x as usize)
                            * output_channels;
                        sums[0] += u64::from(compacted[offset]);
                        if output_channels == 2 {
                            sums[1] += u64::from(compacted[offset + 1]);
                        }
                        samples += 1;
                    }
                }
                resized.push((sums[0] / samples.max(1)) as u8);
                if output_channels == 2 {
                    resized.push((sums[1] / samples.max(1)) as u8);
                }
            }
        }
        resized
    };

    let mut encoded = Vec::new();
    {
        let cursor = std::io::Cursor::new(&mut encoded);
        let mut encoder = png::Encoder::new(cursor, output_width, output_height);
        encoder.set_color(output_color);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Best);
        encoder.set_filter(png::FilterType::Paeth);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&output_pixels).ok()?;
        writer.finish().ok()?;
    }
    (encoded.len() < bytes.len()).then_some(encoded)
}

/// 包模式优先压缩黑白页图；其余图片仍按原字节发送。
fn packet_image_data_url(root: &Path, job_id: &str, image: &Value) -> CommandResult<String> {
    let raw_path = image
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "vision_image_path_missing".to_string())?;
    let (_path, bytes) = read_llm_file(root, job_id, raw_path, MAX_LLM_IMAGE_BYTES, "image")?;
    let mime_type = image
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream");
    let compacted = if mime_type == "image/png" {
        compact_packet_grayscale_png(&bytes).unwrap_or(bytes)
    } else {
        bytes
    };
    Ok(format!(
        "data:{};base64,{}",
        mime_type,
        general_purpose::STANDARD.encode(compacted)
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PdfInputMode {
    PageImages,
    FileDataBase64,
    FileDataUrl,
}

fn pdf_input_mode(profile: &Value) -> PdfInputMode {
    let model = profile
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let base_url = profile
        .get("baseUrl")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let host = base_url
        .split_once("://")
        .map(|(_, remainder)| remainder)
        .unwrap_or(&base_url)
        .split('/')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default();

    if model.starts_with("deepseek") || host == "api.deepseek.com" {
        PdfInputMode::PageImages
    } else if host == "new.xkool.cfd" {
        PdfInputMode::FileDataBase64
    } else {
        PdfInputMode::FileDataUrl
    }
}

fn data_url_for_pdf(
    root: &Path,
    job_id: &str,
    input: &Value,
    profile: &Value,
) -> CommandResult<Option<Value>> {
    let Some(raw_path) = input.get("pdfPath").and_then(Value::as_str) else {
        return Ok(None);
    };
    let (_path, bytes) = read_llm_file(root, job_id, raw_path, MAX_LLM_PDF_BYTES, "pdf")?;
    let pdf_bytes = bytes.len() as u64;
    with_trace(|trace| trace.pdf_bytes = Some(pdf_bytes));
    let filename = input
        .pointer("/sourceFile/originalName")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("source.pdf");
    let encoded = general_purpose::STANDARD.encode(bytes);
    let file_data = match pdf_input_mode(profile) {
        PdfInputMode::FileDataBase64 => encoded,
        PdfInputMode::PageImages | PdfInputMode::FileDataUrl => {
            format!("data:application/pdf;base64,{encoded}")
        }
    };
    Ok(Some(json!({
        "type": "file",
        "file": {
            "filename": filename,
            "file_data": file_data
        }
    })))
}

fn append_pdf_images_to_content(
    root: &Path,
    job_id: &str,
    content: &mut Vec<Value>,
    input: &Value,
) -> CommandResult<usize> {
    let mut image_count = 0usize;
    let mut inline_bytes = 0u64;
    for page in input
        .get("pages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let page_index = page.get("pageIndex").and_then(Value::as_u64).unwrap_or(0);
        for (image_index, image) in page
            .get("images")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let mut label = format!("Page {}, image {}", page_index, image_index + 1);
            if input["modality"] == "listening" {
                label.push_str(if image["renderedFallback"] == true {
                    " (full PDF page; sourceVisual coordinates use this frame)"
                } else {
                    " (embedded image; do not estimate page coordinates here)"
                });
            }
            content.push(json!({"type":"text","text":label}));
            let image_data_url = if input.get("mode").and_then(Value::as_str)
                == Some(crate::cloud_direct::DIRECT_COMMAND_NAME)
            {
                direct_image_data_url(root, job_id, image)?
            } else {
                data_url_for_image(root, job_id, image)?
            };
            inline_bytes = inline_bytes.saturating_add(image_data_url.len() as u64);
            if inline_bytes > MAX_LLM_INLINE_BYTES {
                return Err("vision_inline_payload_too_large".to_string());
            }
            let mut image_url=json!({"url":image_data_url});
            if input["outputMode"]=="modality_manifest" {image_url["detail"]=json!("low");}
            content.push(json!({"type": "image_url", "image_url": image_url}));
            image_count += 1;
        }
    }
    with_trace(|trace| trace.image_count = Some(image_count));
    Ok(image_count)
}

fn profile_requires_pdf_images(profile: &Value) -> bool {
    pdf_input_mode(profile) == PdfInputMode::PageImages
}

/// Whether a failed direct-PDF request is worth a second request that carries
/// the rendered page images instead.
///
/// Only a client-side rejection of the request itself qualifies: a 4xx other
/// than auth / timeout / rate limit, typically "file parts unsupported" or
/// "payload too large". A timeout means the server was computing: an image
/// request would compute again from a fresh budget and time out again — that
/// is how a 120 s profile produced 134 s / 144 s whole-paper failures.
/// Connect failures, 5xx and exhausted budgets would equally fail again
/// against the same server.
fn direct_pdf_error_permits_image_fallback(error: &str) -> bool {
    let Some(status) = error
        .strip_prefix("llm_http_")
        .and_then(|value| value.split(':').next())
        .and_then(|value| value.parse::<u16>().ok())
    else {
        return false;
    };
    (400..500).contains(&status) && !matches!(status, 401 | 403 | 408 | 425 | 429)
}

/// Send `body`; when it carried the original PDF and the provider rejected the
/// request itself, retry ONCE with the rendered page images as the evidence.
///
/// The direct-PDF error is never swallowed: it is kept on the call trace, as a
/// warning on success, and appended to the error when the fallback also fails.
#[allow(clippy::too_many_arguments)]
fn post_with_pdf_image_fallback(
    root: &Path,
    job_id: &str,
    profile: &Value,
    api_key: Option<&str>,
    body: Value,
    had_pdf: bool,
    input: &Value,
    fallback_prompt: String,
    no_images_error: &str,
    warnings: &mut Vec<String>,
) -> CommandResult<Value> {
    if had_pdf && profile_requires_pdf_images(profile) {
        let structured_evidence = body
            .get("messages")
            .and_then(Value::as_array)
            .is_some_and(|messages| messages.len() >= 3);
        let mut image_content = if structured_evidence {
            body.pointer("/messages/1/content")
                .and_then(Value::as_array)
                .and_then(|content| content.first())
                .cloned()
                .into_iter()
                .collect()
        } else {
            vec![json!({"type": "text", "text": fallback_prompt.replace(
                "The direct PDF file request failed, so",
                "This provider requires rendered page images, so",
            )})]
        };
        let image_count = append_pdf_images_to_content(root, job_id, &mut image_content, input)?;
        if image_count == 0 {
            return Err(no_images_error.to_string());
        }
        with_trace(|trace| trace.image_fallback = true);
        let mut image_body = body;
        image_body["messages"][1]["content"] = Value::Array(image_content);
        return openai_post(profile, api_key, image_body);
    }

    let pdf_error = match openai_post(profile, api_key, body.clone()) {
        Ok(payload) => return Ok(payload),
        Err(error) => error,
    };
    if !had_pdf || !direct_pdf_error_permits_image_fallback(&pdf_error) {
        return Err(pdf_error);
    }
    with_trace(|trace| trace.direct_pdf_error = Some(pdf_error.clone()));
    let structured_evidence = body
        .get("messages")
        .and_then(Value::as_array)
        .is_some_and(|messages| messages.len() >= 3);
    let mut image_content = if structured_evidence {
        body.pointer("/messages/1/content")
            .and_then(Value::as_array)
            .and_then(|content| content.first())
            .cloned()
            .into_iter()
            .collect()
    } else {
        vec![json!({"type": "text", "text": fallback_prompt})]
    };
    let image_count = append_pdf_images_to_content(root, job_id, &mut image_content, input)
        .map_err(|error| format!("{error};direct_pdf_request_failed={pdf_error}"))?;
    if image_count == 0 {
        return Err(format!("{no_images_error}:{pdf_error}"));
    }
    with_trace(|trace| trace.image_fallback = true);
    let mut fallback_body = body;
    fallback_body["messages"][1]["content"] = Value::Array(image_content);
    if structured_evidence {
        let messages = fallback_body["messages"]
            .as_array_mut()
            .ok_or_else(|| "llm_messages_not_array".to_string())?;
        messages.push(json!({
            "role": "user",
            "content": "The provider rejected a direct PDF attachment. Use the supplied rendered page images as the only source evidence."
        }));
    }
    let payload = openai_post(profile, api_key, fallback_body).map_err(|fallback_error| {
        format!("{fallback_error};direct_pdf_request_failed={pdf_error}")
    })?;
    warnings.push(format!("direct_pdf_request_failed:{pdf_error}"));
    Ok(payload)
}

fn run_openai_compatible_group_llm(
    command_name: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    let mut body = json!({
        "model": model,
        "temperature": llm_temperature(profile),
        "messages": [
            {"role": "system", "content": "Return valid JSON only."},
            {"role": "user", "content": llm_prompt(input, command_name)}
        ]
    });
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }
    let payload = openai_post(profile, api_key, body)?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    validate_llm_suggestion_output(&mut parsed, command_name, profile, &payload)?;
    Ok(parsed)
}

fn run_openai_compatible_vision_llm(
    root: &Path,
    job_id: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    let mut content = vec![json!({"type": "text", "text": vision_prompt(input)})];
    let image_count = append_pdf_images_to_content(root, job_id, &mut content, input)?;
    if image_count == 0 {
        return Err("vision_transcription_no_images".to_string());
    }
    let mut body = json!({
        "model": model,
        "temperature": llm_temperature(profile),
        "messages": [
            {"role": "system", "content": "Return valid JSON only."},
            {"role": "user", "content": content}
        ]
    });
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }
    let payload = openai_post(profile, api_key, body)?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    validate_vision_transcription_output(&mut parsed, profile, &payload)?;
    Ok(parsed)
}

fn run_openai_compatible_vision_answer_llm(
    root: &Path,
    job_id: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    let mut content = vec![json!({"type": "text", "text": vision_answer_prompt(input)})];
    let image_count = append_pdf_images_to_content(root, job_id, &mut content, input)?;
    if image_count == 0 {
        return Err("vision_answer_extraction_no_images".to_string());
    }
    let mut body = json!({
        "model": model,
        "temperature": llm_temperature(profile),
        "messages": [
            {"role": "system", "content": "Return valid JSON only."},
            {"role": "user", "content": content}
        ]
    });
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }
    let payload = openai_post(profile, api_key, body)?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    validate_vision_answer_output(&mut parsed, profile, &payload)?;
    validate_vision_answer_source_pages(&parsed, input)?;
    Ok(parsed)
}

fn validate_vision_answer_source_pages(output: &Value, input: &Value) -> CommandResult<()> {
    let pages: std::collections::BTreeSet<u64> = input
        .get("pages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|page| page.get("pageIndex").and_then(Value::as_u64))
        .collect();
    for (index, evidence) in output
        .get("evidence")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        let page = evidence
            .get("pageIndex")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if !pages.contains(&page) {
            return Err(format!(
                "vision_answer_evidence_page_not_supplied:{index}:{page}:allowed={pages:?}"
            ));
        }
    }
    Ok(())
}

fn run_openai_compatible_cloud_outline_llm(
    root: &Path,
    job_id: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    let mut warnings = Vec::<String>::new();
    let mut content = vec![json!({"type": "text", "text": cloud_outline_prompt(input)})];
    let pdf_part = data_url_for_pdf(root, job_id, input, profile)?;
    let had_pdf = pdf_part.is_some();
    if let Some(pdf_part) = pdf_part {
        content.push(pdf_part);
    } else if let Some(source_text) = input
        .get("sourceText")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        // DOCX 等非 PDF 来源没有页图可附：用本地抽取的原文文本作为唯一证据面。
        // 这样 DOCX 也走完整云端链路，而不是被静默跳过（任务书第二/九项）。
        content.push(json!({
            "type": "text",
            "text": format!(
                "The original file is not a PDF, so no page image is attached. \
        The extracted source text below is the ONLY evidence you may use; do not invent content.\n\
        --- SOURCE TEXT BEGIN ---\n{source_text}\n--- SOURCE TEXT END ---"
            )
        }));
    } else {
        warnings.push("cloud_outline_pdf_file_unavailable".to_string());
    }
    let mut body = json!({
        "model": model,
        "temperature": llm_temperature(profile),
        "messages": [
            {"role": "system", "content": "Return valid JSON only."},
            {"role": "user", "content": content}
        ]
    });
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }

    let payload = post_with_pdf_image_fallback(
        root,
        job_id,
        profile,
        api_key,
        body,
        had_pdf,
        input,
        format!("{}\nThe direct PDF file request failed, so compare using the supplied rendered/extracted page images.", cloud_outline_prompt(input)),
        "cloud_outline_direct_pdf_failed_and_no_images",
        &mut warnings,
    )?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    validate_cloud_outline_output(&mut parsed, profile, &payload)?;
    if !warnings.is_empty() {
        if let Some(items) = parsed.get_mut("warnings").and_then(Value::as_array_mut) {
            for warning in warnings {
                items.push(json!(warning));
            }
        }
    }
    Ok(parsed)
}

/// 云端完整候选识别的 prompt。
///
/// 契约文字与 `make_cloud_authoring_candidate_input` 的 `outputContract` 是**同一套规则**：
/// 「模型该返回什么」与「我们会校验什么」各写一份，两者迟早漂移，而漂移的代价是模型
/// 产出被静默拒绝、用户看到「识别失败」却无从解释。
///
/// 缺项补充只改变最后的请求尾部，稳定规则与原卷证据仍留在缓存前缀。
fn authoring_candidate_prompt_parts(input: &Value) -> (String, String) {
    let modality = crate::llm_suggestions::candidate_modality(
        input
            .get("modality")
            .and_then(Value::as_str)
            .unwrap_or("reading"),
    );
    let paper = ielts_paper_label(modality);
    let chunk_rules = input
        .get("chunk")
        .and_then(|chunk| {
            let label = chunk.get("label").and_then(Value::as_str)?;
            Some(format!(
                "Chunk scope: {label}. Recognise ONLY its questions; every answerSlots.questionNumber must be in that chunk.\n"
            ))
        })
        .unwrap_or_default();
    let source_paragraphs = serde_json::to_string(
        input
            .get("sourceParagraphs")
            .unwrap_or(&json!({"paragraphMap": {}, "paragraphs": []})),
    )
    .unwrap_or_default();
    let mut local_targets = input
        .get("localNodeTargets")
        .cloned()
        .unwrap_or_else(|| json!({"taskGroups": []}));
    if let Some(numbers) = input
        .pointer("/chunk/questionNumbers")
        .and_then(Value::as_array)
    {
        let allowed: std::collections::BTreeSet<u64> =
            numbers.iter().filter_map(Value::as_u64).collect();
        if !allowed.is_empty() {
            if let Some(groups) = local_targets
                .get_mut("taskGroups")
                .and_then(Value::as_array_mut)
            {
                // Unknown ranges remain available; only definitely unrelated local hints are omitted.
                groups.retain(|group| {
                    group
                        .get("questionNumbers")
                        .and_then(Value::as_array)
                        .map(|numbers| {
                            numbers.is_empty()
                                || numbers.iter().any(|number| {
                                    number
                                        .as_u64()
                                        .map(|number| allowed.contains(&number))
                                        .unwrap_or(true)
                                })
                        })
                        .unwrap_or(true)
                });
                for group in groups {
                    if let Some(prompts) = group
                        .get_mut("questionPrompts")
                        .and_then(Value::as_array_mut)
                    {
                        prompts.retain(|prompt| {
                            prompt
                                .get("questionNumbers")
                                .and_then(Value::as_array)
                                .map(|numbers| {
                                    numbers.is_empty()
                                        || numbers.iter().any(|number| {
                                            number
                                                .as_u64()
                                                .map(|number| allowed.contains(&number))
                                                .unwrap_or(true)
                                        })
                                })
                                .unwrap_or(true)
                        });
                    }
                }
            }
        }
    }
    let local_node_targets = serde_json::to_string(&local_targets).unwrap_or_default();
    let (envelope_extra, modality_rules) = if modality == "listening" {
        (
            ", \"listeningParts\"",
            "- This is a Listening question paper: you see the printed questions, not the audio. There is no reading passage.\n- Organise task groups by Part (Part 1-4) and list every Part in listeningParts with displayLabel, expectedQuestionNumbers, and taskIds that refer to taskIds you defined.\n",
        )
    } else {
        ("", "")
    };
    let mut output_contract = input.get("outputContract").cloned().unwrap_or(Value::Null);
    if let Some(contract) = output_contract.as_object_mut() {
        contract.remove("taskPresentationRules");
        contract.remove("presentationExamples");
        // Unique details only; transcription / evidence / identity rules are above.
        contract.insert("rules".into(), json!([
            "displayRange: {kind:range,start,end} or {kind:set,values}.",
            "answerKey values: {kind:text,values:[string]}, {kind:option,labels:[string],assignment:per_slot|unordered_set|ordered}, or {kind:unresolved}.",
            "optionBank needs optionBankId, scope, options, allowReuse; each option needs optionId, label, content array. Fixed truth choices belong in responseGroup.options with the same option shape.",
            "Content paragraph, heading, list_item and table_cell nodes need children.",
            "Optional sourceAnchors: {sourceFileId,pageIndex,nodeIds}; pages are 1-based.",
            "unresolvedRegions entries need sourceFileId, 1-based pageIndex, reason and detail. Never hide coverage gaps."
        ]));
        if let Some(shape) = contract.get_mut("shape") {
            if let Some(response) = shape
                .pointer_mut("/taskGroups/0/responseGroups/0")
                .and_then(Value::as_object_mut)
            {
                for field in ["kind", "assignment", "cardinality", "allowOptionReuse"] {
                    response.remove(field);
                }
            }
            if let Some(slot) = shape
                .pointer_mut("/answerSlots/cloud-q1")
                .and_then(Value::as_object_mut)
            {
                for field in ["slotId", "displayLabel", "interaction"] {
                    slot.remove(field);
                }
            }
        }
    }
    let prefix = format!(
        "Recognise the supplied ORIGINAL FILE as an {paper} paper. Return JSON matching the request contract.\n\
{modality_rules}\
- Apply system taskPresentationRules; they are defaults, not restrictions on source task types.\n\
- Transcribe full question prompts, instructions, option labels/text and question stimulus (notes, tables, forms, diagrams). Do not transcribe reading passage or audio script body. Preserve punctuation and surrounding text.\n\
- Completion blanks require inline answer_slot nodes: type, id, slotId matching answerSlots, displayLabel, inline:true.\n\
- Fixed choices: TRUE / FALSE / NOT GIVEN or YES / NO / NOT GIVEN, in responseGroup.options, never optionBank. Choose-two uses unordered_set.\n\
- matching_headings needs every printed heading in a task-group optionBank; responseGroup uses matching, optionBankRef, slotIds. Slots use passage_paragraph, dragdrop, and hostNodeId from sourceParagraphs.paragraphMap (for example Paragraph A). Missing mapping is a coverage gap; never invent passage ids.\n\
- Reuse equivalent local taskId/content nodeId and mapped passage nodeIds. Match prompts by question number, instructions/stimulus by content. Create temporary ids only for missing targets.\n\
- Each group requires taskId, displayRange, taskType, instructions, stimulus, responseGroups. Each responseGroup requires responseGroupId, slotIds, scoringPolicy, duplicatePolicy. Backend supplies omitted kind/assignment/interaction from taskType and optionBank, slotId from map key, displayLabel from questionNumber, cardinality=1 only for one-slot per_slot, and fixed reuse defaults. Supply instruction-controlled cardinality/reuse; explicit values are validated.\n\
- Each slot requires questionNumber, hostType, participation, confidence; examples use participation:example. Each content node needs type/id; headings need non-empty children, text nodes need text.\n\
- Every question needs answerKey: use {{\"kind\":\"unresolved\"}} unless the original prints its answer. answerPageEvidence cites only visibly printed answer-key lines, with exact quote and 1-based pageIndex; otherwise [].\n\
- Use outputContract.enums. Report unreadable areas in unresolvedRegions and coverage gaps in sourceCoverageNotes. Backend owns jobId, schemaVersion, exam, quality, audit, reviewState, sourceDocumentId, provenanceStatus and publish/verification flags; omit them.\n\
Output contract JSON: {}",
        serde_json::to_string(&output_contract).unwrap_or_default()
    );
    let response_mode = if let Some(fields) =
        input.get("repairMissingFields").and_then(Value::as_array)
    {
        format!(
            "Response mode: missing-field patch. Return only {{\"missingFields\":{{<JSON pointer>:<value>}}}} with exactly these JSON pointers and no complete candidate: {}. Existing values are preserved by the backend.",
            serde_json::to_string(fields).unwrap_or_default()
        )
    } else {
        format!(
            "Response mode: complete candidate. Return one object with top-level keys \"taskGroups\", \"answerSlots\", \"answerKey\", \"answerPageEvidence\", \"unresolvedRegions\", \"sourceCoverageNotes\", and \"warnings\"{envelope_extra}; follow outputContract.shape exactly. This is a complete transcription for rendering, not an outline or comparison summary."
        )
    };
    let repair = input
        .get("repairNote")
        .and_then(Value::as_str)
        .filter(|note| !note.trim().is_empty())
        .map(|note| format!("\nPrevious validation issue: {note}"))
        .unwrap_or_default();
    let page_scope = input.pointer("/chunk/sourcePageMap").map(|map| format!(
        "\nSCOPED ORIGINAL EVIDENCE: this attachment is a subset of the original PDF. Its 1-based attachment pages map to original source pages as {}. In ALL response pageIndex fields (answerPageEvidence, sourceAnchors, unresolvedRegions), use the ATTACHMENT page number; the backend restores original source pages. The rendered-image fallback uses the same attachment numbering. Do not claim omitted pages were inspected. No visible answer key means unresolved answers.\n", map)).unwrap_or_default();
    let tail = format!(
        "{response_mode}{page_scope}\nRequest-specific data:\nJob JSON: {}\nSource file JSON: {}\nSource paragraph targets: {}\nLocal node targets: {}\n{chunk_rules}{repair}",
        serde_json::to_string(input.get("job").unwrap_or(&Value::Null)).unwrap_or_default(),
        serde_json::to_string(input.get("sourceFile").unwrap_or(&Value::Null)).unwrap_or_default(),
        source_paragraphs,
        local_node_targets,
    );
    (prefix, tail)
}

fn authoring_candidate_prompt(input: &Value) -> String {
    let (prefix, tail) = authoring_candidate_prompt_parts(input);
    format!("{}\n{prefix}\n{tail}", shared_authoring_system_prompt())
}

fn shared_authoring_system_prompt() -> String {
    let rules = crate::schema::task_presentation::rules_prompt_table();
    format!(
        "You are an IELTS paper authoring assistant. The supplied original file is the authority.\n\
Return exactly one valid JSON object only: no Markdown, explanations, or text outside JSON.\n\
Use the request's output contract and allowed tools exactly. Never invent source content, answers, or identifiers.\n\
Authoritative taskPresentationRules (shared by recognition and repair):\n{rules}"
    )
}

fn repair_system_prompt(input: &Value) -> String {
    let context = input.get("context").unwrap_or(&Value::Null);
    if context.get("contextMode").and_then(Value::as_str) != Some("packets") {
        return shared_authoring_system_prompt();
    }
    let mut types = std::collections::BTreeSet::new();
    let mut unknown = false;
    for slice in ["draftSlice", "candidateSlice", "localSnapshotSlice"] {
        for group in context
            .get(slice)
            .and_then(|v| v.get("taskGroups"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match group.get("taskType").and_then(Value::as_str) {
                Some(kind)
                    if crate::schema::task_presentation::presentation_rules()
                        .iter()
                        .any(|rule| {
                            crate::schema::task_presentation::wire_name(&rule.task_type) == kind
                        }) =>
                {
                    types.insert(kind.to_string());
                }
                _ => unknown = true,
            }
        }
    }
    // A type / structure dispute may require a third type, so retain the full table.
    let structural = context
        .get("differences")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|difference| {
            difference
                .get("field")
                .and_then(Value::as_str)
                .map(|field| {
                    let field = field.replace('_', "").to_ascii_lowercase();
                    field.contains("tasktype") || field.contains("responsegroup")
                })
                .unwrap_or(false)
        });
    let blocked = context
        .get("blockingIssues")
        .and_then(Value::as_array)
        .map(|issues| !issues.is_empty())
        .unwrap_or(false);
    if unknown || types.is_empty() || structural || blocked {
        return shared_authoring_system_prompt();
    }
    let scoped = crate::schema::task_presentation::rules_prompt_table_for(
        &types.into_iter().collect::<Vec<_>>(),
    );
    shared_authoring_system_prompt().replace(
        &crate::schema::task_presentation::rules_prompt_table(),
        &scoped,
    )
}

fn repair_llm_messages(
    input: &Value,
    prefix: &str,
    evidence: Vec<Value>,
    tail: String,
) -> Vec<Value> {
    let system = repair_system_prompt(input);
    let marker = "Authoritative taskPresentationRules (shared by recognition and repair):";
    let (header, rules) = system
        .split_once(marker)
        .expect("authoring system rule marker");
    // Type-specific rules follow the stable operation/tool prefix so different packet
    // types can still reuse that prefix. Evidence and observations stay at the tail.
    let mut content =
        vec![json!({"type":"text", "text":"Original source evidence for this request:"})];
    content.extend(evidence);
    vec![
        json!({"role":"system", "content":format!("{header}{prefix}\n{marker}{rules}")}),
        json!({"role":"user", "content":content}),
        json!({"role":"user", "content":tail}),
    ]
}

fn ordered_llm_messages(prefix: &str, evidence: Vec<Value>, request_tail: String) -> Vec<Value> {
    let mut evidence_content = vec![json!({"type": "text", "text": prefix})];
    evidence_content.extend(evidence);
    vec![
        json!({"role": "system", "content": shared_authoring_system_prompt()}),
        json!({"role": "user", "content": evidence_content}),
        json!({"role": "user", "content": request_tail}),
    ]
}

fn split_prompt_at_marker(prompt: &str, marker: &str) -> (String, String) {
    let Some(offset) = prompt.find(marker) else {
        return (prompt.to_string(), String::new());
    };
    (
        prompt[..offset].trim_end().to_string(),
        prompt[offset..].to_string(),
    )
}

/// "IELTS Reading" / "IELTS Listening" for the candidate and repair prompts.
fn ielts_paper_label(modality: &str) -> &'static str {
    if crate::llm_suggestions::candidate_modality(modality) == "listening" {
        "IELTS Listening"
    } else {
        "IELTS Reading"
    }
}

/// 云端完整候选识别的执行体。
///
/// 证据面规则与云端大纲识别一致（模型看到的必须是**原文件**）：
/// - PDF：附原文件本身，失败回退到渲染页图；
/// - 非 PDF：附 `DocumentIRV2` 独立抽出的原文文本（`sourceText`），绝不读本地识别产物。
fn run_openai_compatible_authoring_candidate_llm(
    root: &Path,
    job_id: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    let mut warnings = Vec::<String>::new();
    let (prefix, request_tail) = authoring_candidate_prompt_parts(input);
    let mut evidence = Vec::new();
    let pdf_part = data_url_for_pdf(root, job_id, input, profile)?;
    let had_pdf = pdf_part.is_some();
    if let Some(pdf_part) = pdf_part {
        evidence.push(pdf_part);
    } else if let Some(source_text) = input
        .get("sourceText")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        evidence.push(json!({
            "type": "text",
            "text": format!(
                "The original file is not a PDF, so no page image is attached. \
        The extracted source text below is the ONLY evidence you may use; do not invent content.\n\
        --- SOURCE TEXT BEGIN ---\n{source_text}\n--- SOURCE TEXT END ---"
            )
        }));
    } else {
        warnings.push("cloud_authoring_candidate_source_unavailable".to_string());
    }
    let mut body = json!({
        "model": model,
        "temperature": llm_temperature(profile),
        "messages": ordered_llm_messages(&prefix, evidence, request_tail)
    });
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }

    let payload = post_with_pdf_image_fallback(
        root,
        job_id,
        profile,
        api_key,
        body,
        had_pdf,
        input,
        format!("{prefix}\nThe direct PDF file request failed, so use the supplied rendered page images as the only evidence."),
        "cloud_authoring_candidate_direct_pdf_failed_and_no_images",
        &mut warnings,
    )?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    if let Some(fields) = input.get("repairMissingFields").and_then(Value::as_array) {
        return validate_candidate_missing_fields_patch(parsed, fields);
    }
    validate_authoring_candidate_output_for_chunk_with_source_paragraphs(
        &mut parsed,
        input
            .get("modality")
            .and_then(Value::as_str)
            .unwrap_or("reading"),
        input.get("chunk"),
        input.get("sourceParagraphs"),
    )?;
    if !warnings.is_empty() {
        if let Some(items) = parsed.get_mut("warnings").and_then(Value::as_array_mut) {
            for warning in warnings {
                items.push(json!(warning));
            }
        }
    }
    Ok(parsed)
}

/// 云端直出（cloud-direct P1）：一次调用把整份 PDF 转成完整题稿 JSON。
///
/// 证据面 = 每页文字层（`pageTexts`）+ 扫描页渲染图（`pages`，无文字层的页）；
/// 契约 = 主线程验证过的直出 system prompt + taskPresentationRules + 范例。
/// 与云端候选的关键区别：**不传** `sourceParagraphs` / `localNodeTargets`——
/// 模型是唯一生产者，ID 全部自取，正文由它转录。
fn run_openai_compatible_generate_exam_direct_llm(
    root: &Path,
    job_id: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    require_openai_compatible_provider(profile)?;
    let listening = input["modality"] == "listening"
        && input.get("listeningGuides").is_some()
        && crate::cloud_direct::import_mode_system(input["outputMode"].as_str().unwrap_or("")).is_none();
    let prefix = if listening {
        crate::cloud_direct::listening_guides::packet(&input["listeningGuides"])
    } else {
        exam_direct_prompt(input)
    };
    let mut content = Vec::new();
    if !prefix.is_empty() {
        content.push(json!({"type":"text","text":prefix}));
    }
    // 每页文字层。
    for page in input
        .get("pageTexts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let page_index = page.get("pageIndex").and_then(Value::as_u64).unwrap_or(0);
        let text = page.get("text").and_then(Value::as_str).unwrap_or("");
        content.push(json!({
            "type": "text",
            "text": format!("=== PAGE {page_index} (text layer) ===\n{text}")
        }));
    }
    // 扫描页渲染图（有文字层的页不发图，控制成本）。
    let image_count = append_pdf_images_to_content(root, job_id, &mut content, input)?;
    let text_pages = input
        .get("pageTexts")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if text_pages == 0 && image_count == 0 {
        return Err("exam_direct_no_evidence".to_string());
    }
    let mut messages = vec![
        json!({"role":"system", "content":crate::cloud_direct::import_mode_system(input["outputMode"].as_str().unwrap_or("")).unwrap_or_else(|| if input["modality"] == "listening" {crate::cloud_direct::listening_system_prompt()} else {crate::cloud_direct::direct_system_prompt()})}),
        json!({"role":"user", "content":content}),
    ];
    if listening {
        let allow = input["allowGuideLookup"] == true;
        let action = if allow {
            "If essential instructions for this paper are missing, you may instead reply exactly once with {\"requestGuides\":[...]} naming needed guides from layout, choices, visual. Otherwise return the exam now."
        } else { "Return the complete exam JSON now." };
        messages.push(json!({"role":"user","content":action}));
    }
    // Repair continues the same conversation: the evidence prefix above stays
    // byte-identical (prompt cache), the output to fix is the model's own
    // previous turn, and only the issue list is new user content.
    if listening {
        if let Some(note) = input.get("jsonNote").and_then(Value::as_str) {
            messages.push(json!({"role":"user","content":note}));
        }
        if let Some(lookup) = input.get("guideLookup") {
            messages.push(json!({"role":"assistant","content":lookup["request"].to_string()}));
            let guides = crate::cloud_direct::listening_guides::packet(&lookup["names"]);
            messages.push(json!({"role":"user","content":format!("{guides}\nLookup complete. Return the complete exam JSON now.")}));
        }
    }
    if let Some(current) = input.pointer("/repair/currentOutput") {
        messages.push(json!({"role":"assistant", "content": serde_json::to_string(current).unwrap_or_default()}));
    }
    let tail = exam_direct_tail(input);
    if !tail.is_empty() {
        messages.push(json!({"role":"user", "content":tail}));
    }
    let mut body =
        json!({"model":model,"temperature":llm_temperature(profile),"messages":messages});
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }
    let payload = openai_post(profile, api_key, body)?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    if listening && parsed.get("requestGuides").is_some() {
        if input["allowGuideLookup"] != true || input.get("repair").is_some() || input.get("guideLookup").is_some()
            || parsed.as_object().is_none_or(|obj| obj.len()!=1)
            || crate::cloud_direct::listening_guides::requested(&parsed, &input["listeningGuides"]).is_none() {
            return Err("listening_guide_request_invalid".into());
        }
        return Ok(parsed);
    }
    if crate::cloud_direct::import_mode_system(input["outputMode"].as_str().unwrap_or("")).is_none() {
        validate_exam_direct_output(&mut parsed)?;
    }
    Ok(parsed)
}

/// 直出请求的用户消息前缀：题型规则表 + 范例 + 输出契约要点。
fn exam_direct_prompt(input: &Value) -> String {
    if let Some(instructions) = crate::cloud_direct::import_mode_system(input["outputMode"].as_str().unwrap_or("")) {
        return instructions.to_string();
    }
    let rules = input
        .get("taskPresentationRules")
        .and_then(Value::as_str)
        .unwrap_or("");
    let example = input.get("example").cloned().unwrap_or(Value::Null);
    let example_text = serde_json::to_string(&example).unwrap_or_default();
    // 补充范例（TFNG/单选、表格/流程图填空）：每份独立成段，覆盖主范例没有的
    // 题型与宿主差异（prompt 宿主 vs table_cell/flow_step 宿主）。
    let extra_examples = input
        .get("examples")
        .and_then(Value::as_array)
        .map(|examples| {
            examples
                .iter()
                .skip(1)
                .filter_map(|entry| {
                    let name = entry.get("name").and_then(Value::as_str)?;
                    let document = entry.get("document")?;
                    let text = serde_json::to_string(document).ok()?;
                    Some(format!("ADDITIONAL COMPLETE EXAMPLE — {name}:\n{text}"))
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default();
    let mut prompt = format!(
        "Convert the ONE IELTS Reading test PDF below into one complete exam JSON object.\n\
The original file is supplied per page: pages with a text layer arrive as \
\"=== PAGE n (text layer) ===\"; scanned pages (for example the answer key) arrive as \
images. Text layers lose layout, so reconstruct tables, flow-charts and word banks from context.\n\
You are the only producer: nothing is merged with your output.\n\n\
TASK PRESENTATION RULES (single source of truth for response kinds, hosts and option sources):\n\
{rules}\n\n\
ONE COMPLETE STANDARD EXAMPLE (guidance only, do not copy its content):\n\
{example_text}\n\n\
{extra_examples}\n\n\
Return the single JSON object described in the system prompt (meta, passage, taskGroups, \
answerSlots, answerKey, warnings). JSON only, no Markdown, no code fences."
    );
    if input["modality"] == "listening" {
        prompt = prompt
            .replace("IELTS Reading", "IELTS Listening")
            .replace("meta, passage, taskGroups", "meta, parts, taskGroups");
        prompt.push_str("\nSupplementary ANSWER KEY pages, if supplied below, are printed answer evidence. Without such evidence every answer must be unresolved. Never guess from questions.");
    } else {
        prompt = prompt.replace("Convert the ONE IELTS Reading test PDF below into one complete exam JSON object.",
            "Convert all reading passages in this PDF evidence into separate complete document bodies, returned in the documents envelope.");
        if let Some(at) =
            prompt.rfind("Return the single JSON object described in the system prompt")
        {
            prompt.truncate(at);
        }
        // The examples above are individual document bodies, not the envelope.
        prompt.push_str("\nOUTPUT CONTRACT: return {\"documents\":[{\"sourcePages\":[1],\"answerPages\":[],\"testLabel\":\"\",\"document\":<one complete example-shaped body>}],\"warnings\":[]}. Include every passage in source order. Never merge different tests by their repeated q1/q2 keys. Examples demonstrate each document body. If outputMode=document_manifest is requested, omit document bodies and return only article page boundaries and titles.");
    }
    prompt
}

fn exam_direct_tail(input: &Value) -> String {
    let mut prompt = String::new();
    if input["outputMode"] == "document_manifest" {
        prompt.push_str("\nOUTPUT MODE OVERRIDE: document_manifest. Return only the short documents manifest requested below; do not transcribe article or question bodies.");
    }
    let repair = input.get("repair");
    if let Some(chunk_note) = input.get("chunkNote").and_then(Value::as_str) {
        prompt.push_str(&format!("\n\n=== PAGE RANGE NOTE ===\n{chunk_note}"));
    }
    if let Some(json_note) = input.get("jsonNote").filter(|_| input.get("listeningGuides").is_none()).and_then(Value::as_str) {
        prompt.push_str(&format!("\n\n=== FORMAT NOTE ===\n{json_note}"));
    }
    if let Some(repair) = repair {
        let issues = serde_json::to_string(repair.get("compilerIssues").unwrap_or(&Value::Null))
            .unwrap_or_default();
        let instruction = repair
            .get("instruction")
            .and_then(Value::as_str)
            .unwrap_or("Fix the listed structural problems.");
        prompt.push_str(&format!(
            "\n\n=== REPAIR ROUND ===\nYour previous reply is the assistant message above.\n{instruction}\n\
COMPILER ISSUES:\n{issues}"
        ));
    }
    prompt
}

/// 直出产物的形状收敛：**只补不拒**（方案：归一化不得以"拒收"为先）。
///
/// 顶层键缺失或类型不对手一律补默认值——空题组 / 空正文由后端归一化按
/// 「无题组 / 无正文」判定回退，其余形状缺口（缺 meta、缺 answerKey……）
/// 都是可补的默认值，不是拒收理由。内容级问题交给后端归一化与 Rust 编译
/// 校验（修复回合）。
fn validate_exam_direct_output(output: &mut Value) -> CommandResult<()> {
    let Some(object) = output.as_object_mut() else {
        return Err("exam_direct_output_not_object".to_string());
    };
    if let Some(documents) = object.get_mut("documents") {
        // An empty list is a valid coverage follow-up answer ("nothing missed");
        // the batch normalizer still requires at least one usable article.
        let documents = documents
            .as_array_mut()
            .ok_or("cloud_direct_batch_documents_empty")?;
        for entry in documents {
            if !entry.is_object() {
                return Err("cloud_direct_batch_entry_invalid".into());
            }
            if let Some(document) = entry.get_mut("document") {
                validate_exam_direct_output(document)?;
            } else if entry.get("taskGroups").is_some() {
                validate_exam_direct_output(entry)?;
            }
        }
        return Ok(());
    }
    if !object.get("meta").is_some_and(Value::is_object) {
        object.insert("meta".to_string(), json!({"title": "", "language": "en"}));
    }
    if !object.get("passage").is_some_and(Value::is_object) {
        object.insert(
            "passage".to_string(),
            json!({"content": [], "paragraphMap": {}}),
        );
    }
    if !object.get("taskGroups").is_some_and(Value::is_array) {
        object.insert("taskGroups".to_string(), json!([]));
    }
    if !object.get("answerSlots").is_some_and(Value::is_object) {
        object.insert("answerSlots".to_string(), json!({}));
    }
    if !object.get("answerKey").is_some_and(Value::is_object) {
        object.insert("answerKey".to_string(), json!({}));
    }
    if !object.contains_key("warnings") {
        object.insert("warnings".to_string(), json!([]));
    }
    Ok(())
}

fn validate_candidate_missing_fields_patch(
    output: Value,
    fields: &[Value],
) -> CommandResult<Value> {
    let requested = fields
        .iter()
        .filter_map(Value::as_str)
        .collect::<std::collections::BTreeSet<_>>();
    let Some(object) = output.as_object() else {
        return Err("cloud_authoring_patch_not_object".to_string());
    };
    let Some(patch) = object.get("missingFields").and_then(Value::as_object) else {
        return Err("cloud_authoring_patch_missing_fields_missing".to_string());
    };
    if requested.is_empty()
        || object.len() != 1
        || requested.len() != fields.len()
        || patch.len() != requested.len()
        || patch.keys().any(|key| !requested.contains(key.as_str()))
        || requested.iter().any(|key| !patch.contains_key(*key))
    {
        return Err("cloud_authoring_patch_fields_mismatch".to_string());
    }
    Ok(output)
}

pub(crate) fn candidate_missing_field_pointer(error: &str) -> Option<String> {
    let (code, detail) = error.split_once(':').unwrap_or((error, ""));
    let parts = detail.split(':').collect::<Vec<_>>();
    let pointer = |segments: &[&str]| {
        format!(
            "/{}",
            segments
                .iter()
                .map(|part| part.replace('~', "~0").replace('/', "~1"))
                .collect::<Vec<_>>()
                .join("/")
        )
    };
    let index = |position: usize| {
        parts
            .get(position)
            .copied()
            .filter(|value| value.parse::<u64>().is_ok())
    };
    match code {
        "cloud_authoring_output_content_node_field_missing" => {
            let (location, field) = detail.rsplit_once(':')?;
            location
                .starts_with('/')
                .then(|| format!("{location}/{field}"))
        }
        // /taskGroups 与 /answerSlots 整体缺失或为空不是「叶子字段缺失」——让模型用补丁补一整
        // 组题目没有意义，多半是它答非所问（返回了别的模式的应答）。这两种情况不进补丁流程，
        // 直接判定本次候选失败（最多整份重试一次），不在可补指针集合里。
        "cloud_authoring_output_group_task_id_missing" => {
            Some(pointer(&["taskGroups", index(0)?, "taskId"]))
        }
        "cloud_authoring_output_group_range_missing" => {
            Some(pointer(&["taskGroups", index(0)?, "displayRange"]))
        }
        "cloud_authoring_output_group_task_type_missing" => {
            Some(pointer(&["taskGroups", index(0)?, "taskType"]))
        }
        "cloud_authoring_output_group_instructions_missing" => {
            Some(pointer(&["taskGroups", index(0)?, "instructions"]))
        }
        "cloud_authoring_output_group_response_groups_missing" => {
            Some(pointer(&["taskGroups", index(0)?, "responseGroups"]))
        }
        "cloud_authoring_output_response_group_id_missing" => Some(pointer(&[
            "taskGroups",
            index(0)?,
            "responseGroups",
            index(1)?,
            "responseGroupId",
        ])),
        "cloud_authoring_output_response_group_field_missing" => Some(pointer(&[
            "taskGroups",
            index(0)?,
            "responseGroups",
            index(1)?,
            parts.get(2).copied()?,
        ])),
        "cloud_authoring_output_response_group_slot_ids_missing"
        | "cloud_authoring_output_response_group_slot_ids_empty" => Some(pointer(&[
            "taskGroups",
            index(0)?,
            "responseGroups",
            index(1)?,
            "slotIds",
        ])),
        "cloud_authoring_output_slot_question_number_missing" => Some(pointer(&[
            "answerSlots",
            parts.first().copied()?,
            "questionNumber",
        ])),
        "cloud_authoring_output_slot_field_missing" => Some(pointer(&[
            "answerSlots",
            parts.first().copied()?,
            parts.get(1).copied()?,
        ])),
        "cloud_authoring_output_slot_passage_host_node_missing" => Some(pointer(&[
            "answerSlots",
            parts.first().copied()?,
            "hostNodeId",
        ])),
        "cloud_authoring_output_option_bank_field_missing" => Some(pointer(&[
            "taskGroups",
            index(0)?,
            "optionBank",
            parts.get(1).copied()?,
        ])),
        "cloud_authoring_output_option_field_missing" => Some(pointer(&[
            "taskGroups",
            index(0)?,
            "optionBank",
            "options",
            index(1)?,
            parts.get(2).copied()?,
        ])),
        "cloud_authoring_output_listening_part_label_missing" => {
            Some(pointer(&["listeningParts", index(0)?, "displayLabel"]))
        }
        "cloud_authoring_output_listening_part_task_ids_missing" => {
            Some(pointer(&["listeningParts", index(0)?, "taskIds"]))
        }
        _ => None,
    }
}

pub(crate) fn read_rejected_authoring_candidate(
    root: &Path,
    job_id: &str,
    error: &str,
) -> CommandResult<Option<Value>> {
    let retained = REJECTED_CANDIDATE.with(|candidate| {
        candidate.borrow_mut().take().and_then(
            |(retained_root, retained_job, retained_error, value)| {
                (retained_root == root && retained_job == job_id && retained_error == error)
                    .then_some(value)
            },
        )
    });
    if retained.is_some() {
        return Ok(retained);
    }
    let cache_dir = job_dir(root, job_id).join("cache").join("llm");
    let entries = match fs::read_dir(&cache_dir) {
        Ok(entries) => entries,
        Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(read_error) => {
            return Err(format!(
                "candidate_rejection_cache_read_failed:{read_error}"
            ))
        }
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|read_error| format!("candidate_rejection_entry_read_failed:{read_error}"))?;
    paths.retain(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("generate_authoring_candidate-rejected-"))
    });
    paths.sort();
    for path in paths.into_iter().rev() {
        let content = fs::read_to_string(&path)
            .map_err(|read_error| format!("candidate_rejection_read_failed:{read_error}"))?;
        let record: Value = serde_json::from_str(&content)
            .map_err(|parse_error| format!("candidate_rejection_parse_failed:{parse_error}"))?;
        if record.get("error").and_then(Value::as_str) != Some(error) {
            continue;
        }
        let raw = record
            .get("rawContent")
            .and_then(Value::as_str)
            .ok_or_else(|| "candidate_rejection_raw_content_missing".to_string())?;
        return parse_llm_json_content(raw).map(Some);
    }
    Ok(None)
}

pub(crate) fn merge_authoring_candidate_supplement(
    mut candidate: Value,
    supplement: Value,
    input: &Value,
) -> CommandResult<Value> {
    let fields = input
        .get("repairMissingFields")
        .and_then(Value::as_array)
        .ok_or_else(|| "cloud_authoring_patch_request_fields_missing".to_string())?;
    let patches = supplement
        .get("missingFields")
        .and_then(Value::as_object)
        .ok_or_else(|| "cloud_authoring_patch_fields_missing".to_string())?;
    for field in fields.iter().filter_map(Value::as_str) {
        let value = patches
            .get(field)
            .ok_or_else(|| "cloud_authoring_patch_fields_mismatch".to_string())?;
        set_missing_candidate_pointer(&mut candidate, field, value.clone())?;
    }
    validate_authoring_candidate_output_for_chunk_with_source_paragraphs(
        &mut candidate,
        input
            .get("modality")
            .and_then(Value::as_str)
            .unwrap_or("reading"),
        input.get("chunk"),
        input.get("sourceParagraphs"),
    )?;
    Ok(candidate)
}

fn set_missing_candidate_pointer(
    root: &mut Value,
    pointer: &str,
    value: Value,
) -> CommandResult<()> {
    let segments = pointer
        .strip_prefix('/')
        .ok_or_else(|| "cloud_authoring_patch_pointer_invalid".to_string())?
        .split('/')
        .map(|part| part.replace("~1", "/").replace("~0", "~"))
        .collect::<Vec<_>>();
    let (last, parents) = segments
        .split_last()
        .ok_or_else(|| "cloud_authoring_patch_pointer_invalid".to_string())?;
    let mut cursor = root;
    for segment in parents {
        cursor = match cursor {
            Value::Array(items) => {
                let index = segment
                    .parse::<usize>()
                    .map_err(|_| "cloud_authoring_patch_pointer_invalid".to_string())?;
                items
                    .get_mut(index)
                    .ok_or_else(|| "cloud_authoring_patch_pointer_parent_missing".to_string())?
            }
            Value::Object(object) => object
                .get_mut(segment)
                .ok_or_else(|| "cloud_authoring_patch_pointer_parent_missing".to_string())?,
            _ => return Err("cloud_authoring_patch_pointer_parent_invalid".to_string()),
        };
    }
    let existing = match cursor {
        Value::Array(items) => {
            let index = last
                .parse::<usize>()
                .map_err(|_| "cloud_authoring_patch_pointer_invalid".to_string())?;
            let target = items
                .get_mut(index)
                .ok_or_else(|| "cloud_authoring_patch_pointer_target_missing".to_string())?;
            if !candidate_value_is_missing(target) {
                return Err("cloud_authoring_patch_would_overwrite_value".to_string());
            }
            *target = value;
            return Ok(());
        }
        Value::Object(object) => object.get(last).cloned(),
        _ => return Err("cloud_authoring_patch_pointer_parent_invalid".to_string()),
    };
    if existing
        .as_ref()
        .is_some_and(|target| !candidate_value_is_missing(target))
    {
        return Err("cloud_authoring_patch_would_overwrite_value".to_string());
    }
    match cursor {
        Value::Object(object) => {
            object.insert(last.clone(), value);
        }
        _ => return Err("cloud_authoring_patch_pointer_parent_invalid".to_string()),
    }
    Ok(())
}

fn candidate_value_is_missing(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(object) => object.is_empty(),
        _ => false,
    }
}

/// Fill omitted deterministic fields, preserving explicit values and all source-dependent content.
fn fill_candidate_structural_defaults(output: &mut Value) {
    use crate::schema::ielts_authoring_v2::TaskTypeV2;
    use crate::schema::task_presentation::{rule_for, wire_name, OptionReusePolicy};
    let mut interactions = std::collections::BTreeMap::new();
    if let Some(groups) = output.get_mut("taskGroups").and_then(Value::as_array_mut) {
        for group in groups {
            let Some(kind) = group
                .get("taskType")
                .and_then(Value::as_str)
                .and_then(|kind| serde_json::from_value::<TaskTypeV2>(json!(kind)).ok())
            else {
                continue;
            };
            let rule = rule_for(
                &kind,
                group
                    .get("optionBank")
                    .map(|v| !v.is_null())
                    .unwrap_or(false),
            );
            if let Some(responses) = group
                .get_mut("responseGroups")
                .and_then(Value::as_array_mut)
            {
                for response in responses {
                    let Some(map) = response.as_object_mut() else {
                        continue;
                    };
                    map.entry("kind")
                        .or_insert(json!(wire_name(&rule.response_kind)));
                    map.entry("assignment")
                        .or_insert(json!(wire_name(&rule.assignment)));
                    if rule.option_reuse_policy != OptionReusePolicy::InstructionControlled {
                        map.entry("allowOptionReuse")
                            .or_insert(json!(rule.option_reuse_default));
                    }
                    if wire_name(&rule.assignment) == "per_slot"
                        && map.get("assignment").and_then(Value::as_str) == Some("per_slot")
                        && map
                            .get("slotIds")
                            .and_then(Value::as_array)
                            .is_some_and(|slots| !slots.is_empty())
                    {
                        map.entry("cardinality")
                            .or_insert(json!({"min":1,"max":1,"exact":1}));
                    }
                    for slot in map
                        .get("slotIds")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        interactions
                            .entry(slot.to_string())
                            .or_insert_with(std::collections::BTreeSet::new)
                            .insert(wire_name(&rule.interaction));
                    }
                }
            }
        }
    }
    if let Some(slots) = output.get_mut("answerSlots").and_then(Value::as_object_mut) {
        for (key, slot) in slots {
            let Some(map) = slot.as_object_mut() else {
                continue;
            };
            map.entry("slotId").or_insert(json!(key));
            if let Some(number) = map.get("questionNumber").and_then(Value::as_u64) {
                map.entry("displayLabel")
                    .or_insert(json!(number.to_string()));
            }
            if let Some(choices) = interactions.get(key).filter(|choices| choices.len() == 1) {
                map.entry("interaction")
                    .or_insert(json!(choices.first().unwrap()));
            }
        }
    }
}

/// 云端完整候选输出的**结构**校验。
///
/// 只校验「形状是否可用」：内容对不对是模型结合原文的语义判断，程序替代不了。
/// 但形状不对必须**具体**报错——原因会原样回给模型，让它定向修好再交一次。
/// 这里刻意**不**校验 quality / audit / 身份字段：那些由后端生成，模型写什么都不采信。
/// Chunked candidate requests (see `reconcile::candidate::plan_candidate_chunks`)
/// may only answer for their own question numbers: two chunks that both
/// "helpfully" recognised a neighbour's question would put it in the merged
/// candidate twice. The prompt states the same limit.
fn validate_authoring_candidate_output_for_chunk(
    output: &mut Value,
    modality: &str,
    chunk: Option<&Value>,
) -> CommandResult<()> {
    validate_authoring_candidate_output_for_chunk_with_source_paragraphs(
        output, modality, chunk, None,
    )
}

fn validate_authoring_candidate_output_for_chunk_with_source_paragraphs(
    output: &mut Value,
    modality: &str,
    chunk: Option<&Value>,
    source_paragraphs: Option<&Value>,
) -> CommandResult<()> {
    fill_candidate_structural_defaults(output);
    crate::candidate_evidence::restore_source_pages(output, chunk)?;
    if let Some(allowed) = chunk
        .and_then(|chunk| chunk.get("questionNumbers"))
        .and_then(Value::as_array)
        .map(|numbers| {
            numbers
                .iter()
                .filter_map(Value::as_u64)
                .collect::<std::collections::BTreeSet<u64>>()
        })
        .filter(|allowed| !allowed.is_empty())
    {
        for (key, slot) in output
            .get("answerSlots")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            if let Some(number) = slot.get("questionNumber").and_then(Value::as_u64) {
                if !allowed.contains(&number) {
                    return Err(format!(
                        "cloud_authoring_output_slot_outside_chunk:{key}:{number}:allowed={}..{}",
                        allowed.iter().next().copied().unwrap_or(0),
                        allowed.iter().next_back().copied().unwrap_or(0)
                    ));
                }
            }
        }
    }
    validate_authoring_candidate_output_with_source_paragraphs(output, modality, source_paragraphs)
}

fn validate_authoring_candidate_output(output: &mut Value, modality: &str) -> CommandResult<()> {
    validate_authoring_candidate_output_with_source_paragraphs(output, modality, None)
}

fn validate_authoring_candidate_output_with_source_paragraphs(
    output: &mut Value,
    modality: &str,
    source_paragraphs: Option<&Value>,
) -> CommandResult<()> {
    let modality = crate::llm_suggestions::candidate_modality(modality);
    let Some(object) = output.as_object() else {
        return Err("cloud_authoring_output_not_object".to_string());
    };
    let Some(groups) = object.get("taskGroups").and_then(Value::as_array) else {
        return Err("cloud_authoring_output_task_groups_missing".to_string());
    };
    if groups.is_empty() {
        return Err("cloud_authoring_output_task_groups_empty".to_string());
    }
    let slot_keys: std::collections::BTreeSet<String> = object
        .get("answerSlots")
        .and_then(Value::as_object)
        .map(|slots| slots.keys().cloned().collect())
        .unwrap_or_default();
    let mut output_node_ids = std::collections::BTreeSet::<String>::new();
    collect_authoring_candidate_node_ids(output, &mut output_node_ids);
    let mut source_paragraph_ids = source_paragraphs
        .map(candidate_source_paragraph_ids)
        .unwrap_or_default();
    source_paragraph_ids
        .extend(crate::reconcile::candidate::canonical_passage_paragraph_ids(output));
    if let Some(content) = output.pointer("/passage/content").and_then(Value::as_array) {
        validate_candidate_nodes(content, "/passage/content")?;
    }
    if slot_keys.is_empty() {
        return Err("cloud_authoring_output_answer_slots_empty".to_string());
    }

    let mut task_ids = std::collections::BTreeSet::<String>::new();
    for (index, group) in groups.iter().enumerate() {
        let Some(group_object) = group.as_object() else {
            return Err(format!("cloud_authoring_output_group_not_object:{index}"));
        };
        let task_id = non_empty_str(group_object.get("taskId"))
            .ok_or_else(|| format!("cloud_authoring_output_group_task_id_missing:{index}"))?;
        task_ids.insert(task_id.to_string());
        let Some(range) = group_object.get("displayRange").and_then(Value::as_object) else {
            return Err(format!(
                "cloud_authoring_output_group_range_missing:{index}"
            ));
        };
        validate_candidate_display_range(range).map_err(|problem| {
            format!("cloud_authoring_output_group_range_invalid:{index}:{problem}")
        })?;
        if non_empty_str(group_object.get("taskType")).is_none() {
            return Err(format!(
                "cloud_authoring_output_group_task_type_missing:{index}"
            ));
        }
        let Some(instructions) = group_object.get("instructions").and_then(Value::as_array) else {
            return Err(format!(
                "cloud_authoring_output_group_instructions_missing:{index}"
            ));
        };
        validate_candidate_nodes(instructions, &format!("/taskGroups/{index}/instructions"))?;
        if let Some(stimulus) = group_object.get("stimulus") {
            let Some(stimulus) = stimulus.as_array() else {
                return Err(format!(
                    "cloud_authoring_output_group_stimulus_invalid:{index}"
                ));
            };
            validate_candidate_nodes(stimulus, &format!("/taskGroups/{index}/stimulus"))?;
        }
        if let Some(bank) = group_object
            .get("optionBank")
            .filter(|bank| !bank.is_null())
        {
            validate_candidate_option_bank(bank, index)?;
        }
        let Some(response_groups) = group_object.get("responseGroups").and_then(Value::as_array)
        else {
            return Err(format!(
                "cloud_authoring_output_group_response_groups_missing:{index}"
            ));
        };
        for (position, response_group) in response_groups.iter().enumerate() {
            let Some(response_object) = response_group.as_object() else {
                return Err(format!(
                    "cloud_authoring_output_response_group_not_object:{index}:{position}"
                ));
            };
            if non_empty_str(response_object.get("responseGroupId")).is_none() {
                return Err(format!(
                    "cloud_authoring_output_response_group_id_missing:{index}:{position}"
                ));
            }
            for field in ["kind", "assignment", "scoringPolicy", "duplicatePolicy"] {
                if non_empty_str(response_object.get(field)).is_none() {
                    return Err(format!(
                        "cloud_authoring_output_response_group_field_missing:{index}:{position}:{field}"
                    ));
                }
            }
            if !response_object
                .get("allowOptionReuse")
                .map(Value::is_boolean)
                .unwrap_or(false)
            {
                return Err(format!(
                    "cloud_authoring_output_response_group_field_missing:{index}:{position}:allowOptionReuse"
                ));
            }
            let cardinality_ok = response_object
                .get("cardinality")
                .and_then(Value::as_object)
                .map(|cardinality| {
                    cardinality.get("min").map(Value::is_u64).unwrap_or(false)
                        && cardinality.get("max").map(Value::is_u64).unwrap_or(false)
                })
                .unwrap_or(false);
            if !cardinality_ok {
                return Err(format!(
                    "cloud_authoring_output_response_group_cardinality_invalid:{index}:{position}:expected {{\"min\":1,\"max\":1}}"
                ));
            }
            if let Some(prompt) = response_object
                .get("prompt")
                .filter(|prompt| !prompt.is_null())
            {
                let Some(prompt) = prompt.as_array() else {
                    return Err(format!(
                        "cloud_authoring_output_response_group_prompt_invalid:{index}:{position}"
                    ));
                };
                validate_candidate_nodes(
                    prompt,
                    &format!("/taskGroups/{index}/responseGroups/{position}/prompt"),
                )?;
            }
            let Some(slot_ids) = response_object.get("slotIds").and_then(Value::as_array) else {
                return Err(format!(
                    "cloud_authoring_output_response_group_slot_ids_missing:{index}:{position}"
                ));
            };
            if slot_ids.is_empty() {
                return Err(format!(
                    "cloud_authoring_output_response_group_slot_ids_empty:{index}:{position}"
                ));
            }
            for slot_id in slot_ids {
                let Some(slot_id) = slot_id.as_str().filter(|value| !value.trim().is_empty())
                else {
                    return Err(format!(
                        "cloud_authoring_output_response_group_slot_id_invalid:{index}:{position}"
                    ));
                };
                if !slot_keys.contains(slot_id) {
                    return Err(format!(
                        "cloud_authoring_output_slot_reference_dangling:{index}:{position}:{slot_id}"
                    ));
                }
            }
        }
    }

    if let Some(slots) = object.get("answerSlots").and_then(Value::as_object) {
        for (key, slot) in slots {
            let Some(slot_object) = slot.as_object() else {
                return Err(format!("cloud_authoring_output_slot_not_object:{key}"));
            };
            if slot_object
                .get("questionNumber")
                .and_then(Value::as_u64)
                .is_none()
            {
                return Err(format!(
                    "cloud_authoring_output_slot_question_number_missing:{key}"
                ));
            }
            for field in [
                "slotId",
                "displayLabel",
                "hostType",
                "interaction",
                "participation",
            ] {
                if non_empty_str(slot_object.get(field)).is_none() {
                    return Err(format!(
                        "cloud_authoring_output_slot_field_missing:{key}:{field}"
                    ));
                }
            }
            let host_type = slot_object.get("hostType").and_then(Value::as_str);
            let host_node_id = slot_object.get("hostNodeId").and_then(Value::as_str);
            if host_type == Some("passage_paragraph") {
                let Some(host_node_id) = host_node_id else {
                    return Err(format!(
                        "cloud_authoring_output_passage_host_node_missing:{key}"
                    ));
                };
                if !source_paragraph_ids.contains(host_node_id) {
                    return Err(format!(
                        "cloud_authoring_output_passage_host_node_unknown:{key}:{host_node_id}"
                    ));
                }
            } else if let Some(host_node_id) = host_node_id {
                if !output_node_ids.contains(host_node_id) {
                    return Err(format!(
                        "cloud_authoring_output_host_node_unknown:{key}:{host_node_id}"
                    ));
                }
            }
            if !slot_object
                .get("confidence")
                .and_then(Value::as_f64)
                .map(|value| (0.0..=1.0).contains(&value))
                .unwrap_or(false)
            {
                return Err(format!(
                    "cloud_authoring_output_slot_field_missing:{key}:confidence (a number in [0,1])"
                ));
            }
        }
    }
    if let Some(keys) = object.get("answerKey").and_then(Value::as_object) {
        for (key, value) in keys {
            if !slot_keys.contains(key) {
                return Err(format!("cloud_authoring_output_answer_key_dangling:{key}"));
            }
            validate_candidate_answer_value(value).map_err(|problem| {
                format!("cloud_authoring_output_answer_key_invalid:{key}:{problem}")
            })?;
        }
    }
    if let Some(regions) = object.get("unresolvedRegions") {
        let Some(regions) = regions.as_array() else {
            return Err("cloud_authoring_output_unresolved_regions_invalid".to_string());
        };
        for (index, region) in regions.iter().enumerate() {
            let Some(region_object) = region.as_object() else {
                return Err(format!(
                    "cloud_authoring_output_unresolved_region_invalid:{index}"
                ));
            };
            if non_empty_str(region_object.get("sourceFileId")).is_none() {
                return Err(format!(
                    "cloud_authoring_output_unresolved_region_source_missing:{index}"
                ));
            }
            // 页索引 0 在本产品里是无效来源定位（见 `cloud_outline_group_quote_invalid`）。
            match region_object.get("pageIndex").and_then(Value::as_i64) {
                Some(page) if page >= 1 => {}
                _ => {
                    return Err(format!(
                        "cloud_authoring_output_unresolved_region_page_invalid:{index}"
                    ))
                }
            }
            for field in ["reason", "detail"] {
                if non_empty_str(region_object.get(field)).is_none() {
                    return Err(format!(
                        "cloud_authoring_output_unresolved_region_field_missing:{index}:{field}"
                    ));
                }
            }
        }
    }
    if modality == "listening" {
        if let Some(parts) = object
            .get("listeningParts")
            .filter(|parts| !parts.is_null())
        {
            let Some(parts) = parts.as_array() else {
                return Err("cloud_authoring_output_listening_parts_invalid".to_string());
            };
            for (index, part) in parts.iter().enumerate() {
                if non_empty_str(part.get("displayLabel")).is_none() {
                    return Err(format!(
                        "cloud_authoring_output_listening_part_label_missing:{index}"
                    ));
                }
                let Some(part_task_ids) = part.get("taskIds").and_then(Value::as_array) else {
                    return Err(format!(
                        "cloud_authoring_output_listening_part_task_ids_missing:{index}"
                    ));
                };
                for task_id in part_task_ids {
                    let task_id = task_id.as_str().unwrap_or_default();
                    if !task_ids.contains(task_id) {
                        return Err(format!(
                            "cloud_authoring_output_listening_part_task_dangling:{index}:{task_id}"
                        ));
                    }
                }
            }
        }
    }

    // 最后一道闸：用占位身份把回复**真的**标准化 + 反序列化一遍。上面逐字段的检查给模型
    // 具体的原因；这一步保证「网关放行 ⇒ finalize 必然成功」——任何 serde 在 finalize
    // 时才会发现的问题（未知枚举值、节点缺必填字段……）都在这里、在还能受约束重试的
    // 时候暴露，而不是在 finalize 里变成一次没有重试机会的整份失败。
    dry_run_candidate_finalize(output, modality)
        .map_err(|error| format!("cloud_authoring_output_schema_invalid:{error}"))
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn validate_candidate_display_range(range: &serde_json::Map<String, Value>) -> Result<(), String> {
    match range.get("kind").and_then(Value::as_str) {
        Some("range") => {
            let start = range.get("start").and_then(Value::as_u64);
            let end = range.get("end").and_then(Value::as_u64);
            match (start, end) {
                (Some(start), Some(end)) if start >= 1 && end >= start => Ok(()),
                _ => Err("range needs start >= 1 and end >= start".to_string()),
            }
        }
        Some("set") => {
            let ok = range
                .get("values")
                .and_then(Value::as_array)
                .map(|values| !values.is_empty() && values.iter().all(Value::is_u64))
                .unwrap_or(false);
            if ok {
                Ok(())
            } else {
                Err("set needs a non-empty values array of question numbers".to_string())
            }
        }
        Some("mixed") => {
            if range.get("values").map(Value::is_array).unwrap_or(false) {
                Ok(())
            } else {
                Err("mixed needs a values array".to_string())
            }
        }
        _ => Err("kind must be range or set".to_string()),
    }
}

/// 内容节点的最小形状：每个节点都要有 `type` 与 `id`，子节点递归检查。
fn validate_candidate_nodes(nodes: &[Value], location: &str) -> CommandResult<()> {
    for (position, node) in nodes.iter().enumerate() {
        let Some(node_object) = node.as_object() else {
            return Err(format!(
                "cloud_authoring_output_content_node_invalid:{location}:{position}"
            ));
        };
        for field in ["type", "id"] {
            if non_empty_str(node_object.get(field)).is_none() {
                return Err(format!(
                    "cloud_authoring_output_content_node_field_missing:{location}/{position}:{field}"
                ));
            }
        }
        let required = match node_object.get("type").and_then(Value::as_str) {
            Some(
                "doc" | "paragraph" | "heading" | "list_item" | "table_cell" | "figcaption"
                | "flow_step",
            ) => Some("children"),
            Some("bullet_list" | "ordered_list") => Some("items"),
            Some("table") => Some("rows"),
            Some("table_row") => Some("cells"),
            Some("flowchart") => Some("steps"),
            _ => None,
        };
        if let Some(field) = required {
            if !node_object.contains_key(field) || node_object.get(field) == Some(&Value::Null) {
                return Err(format!("cloud_authoring_output_content_node_field_missing:{location}/{position}:{field}"));
            }
        }
        for child_key in ["children", "items", "rows", "cells", "caption", "steps"] {
            if let Some(children) = node_object.get(child_key).and_then(Value::as_array) {
                validate_candidate_nodes(children, &format!("{location}/{position}/{child_key}"))?;
            }
        }
    }
    Ok(())
}

fn collect_authoring_candidate_node_ids(
    value: &Value,
    ids: &mut std::collections::BTreeSet<String>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_authoring_candidate_node_ids(item, ids);
            }
        }
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str).is_some() {
                if let Some(id) = object.get("id").and_then(Value::as_str) {
                    ids.insert(id.to_string());
                }
            }
            for child in object.values() {
                collect_authoring_candidate_node_ids(child, ids);
            }
        }
        _ => {}
    }
}

fn candidate_source_paragraph_ids(source_paragraphs: &Value) -> std::collections::BTreeSet<String> {
    let Some(paragraph_map) = source_paragraphs
        .get("paragraphMap")
        .and_then(Value::as_object)
    else {
        return std::collections::BTreeSet::new();
    };
    source_paragraphs
        .get("paragraphs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|paragraph| {
            let label = paragraph.get("label").and_then(Value::as_str)?;
            let node_id = paragraph.get("nodeId").and_then(Value::as_str)?;
            (paragraph_map.get(label).and_then(Value::as_str) == Some(node_id))
                .then(|| node_id.to_string())
        })
        .collect()
}

fn validate_candidate_option_bank(bank: &Value, index: usize) -> CommandResult<()> {
    let Some(bank) = bank.as_object() else {
        return Err(format!(
            "cloud_authoring_output_option_bank_invalid:{index}"
        ));
    };
    for field in ["optionBankId", "scope"] {
        if non_empty_str(bank.get(field)).is_none() {
            return Err(format!(
                "cloud_authoring_output_option_bank_field_missing:{index}:{field}"
            ));
        }
    }
    if !bank
        .get("allowReuse")
        .map(Value::is_boolean)
        .unwrap_or(false)
    {
        return Err(format!(
            "cloud_authoring_output_option_bank_field_missing:{index}:allowReuse"
        ));
    }
    let Some(options) = bank.get("options").and_then(Value::as_array) else {
        return Err(format!(
            "cloud_authoring_output_option_bank_field_missing:{index}:options"
        ));
    };
    for (position, option) in options.iter().enumerate() {
        for field in ["optionId", "label"] {
            if non_empty_str(option.get(field)).is_none() {
                return Err(format!(
                    "cloud_authoring_output_option_field_missing:{index}:{position}:{field}"
                ));
            }
        }
        let Some(content) = option.get("content").and_then(Value::as_array) else {
            return Err(format!(
                "cloud_authoring_output_option_field_missing:{index}:{position}:content"
            ));
        };
        validate_candidate_nodes(
            content,
            &format!("/taskGroups/{index}/optionBank/options/{position}/content"),
        )?;
    }
    Ok(())
}

fn validate_candidate_answer_value(value: &Value) -> Result<(), String> {
    validate_answer_value_shape(value)?;
    if value.get("kind").and_then(Value::as_str) == Some("option")
        && non_empty_str(value.get("assignment")).is_none()
    {
        return Err("option_assignment_missing".to_string());
    }
    Ok(())
}

/// 占位身份下跑一遍真实的标准化 + 反序列化（不写盘、不读库）。
fn dry_run_candidate_finalize(output: &Value, modality: &'static str) -> CommandResult<()> {
    let identity = crate::reconcile::candidate::CloudAuthoringIdentity {
        job_id: "gateway-dry-run",
        item_id: "gateway-dry-run",
        batch_id: "gateway-dry-run",
        source_file_id: "gateway-dry-run-source",
        source_sha256: "gateway-dry-run",
        base_edit_version: 0,
        generated_at: "1970-01-01T00:00:00Z",
        exam: json!({
            "examId": "gateway-dry-run",
            "title": "gateway-dry-run",
            "language": "en",
            "tags": [],
            "sourceFiles": [{"sourceFileId": "gateway-dry-run-source", "role": "question_paper"}]
        }),
        modality,
        source_document_id: "gateway-dry-run-document",
        extraction_mode: "pdf_native",
    };
    let normalized =
        crate::reconcile::candidate::normalize_cloud_authoring(&identity, None, output)?;
    crate::reconcile::candidate::cloud_authoring_candidate_from_normalized(&identity, normalized)
        .map(|_| ())
}

/// A fresh request carries a bounded packet and persisted conversation memory, not
/// the entire chat transcript. Local version guards and provenance never need to
/// be generated by the model.
fn compact_batch_review_prompt(input: &Value) -> String {
    let mut data = input.clone();
    if let Some(object) = data.as_object_mut() {
        for key in [
            "profile",
            "pdfPath",
            "sourceText",
            "apiKey",
            "apiKeySource",
            "pages",
            "tools",
            "allowedOps",
            "rules",
            "repairNote",
            "inputFootprint",
        ] {
            object.remove(key);
        }
    }
    strip_packet_image_paths(&mut data);
    let mut tools = input.get("tools").cloned().unwrap_or(Value::Null);
    replace_tool_source_file_ids(&mut tools);
    if let Some(object) = tools.as_object_mut() {
        object.retain(|name, _| name == "submit_batch_decisions");
    }
    let allowed_ops = input.get("allowedOps").cloned().unwrap_or(Value::Null);
    if let Some(issue) = input
        .get("repairNote")
        .and_then(Value::as_str)
        .filter(|issue| !issue.trim().is_empty())
    {
        data["validationIssue"] = json!(issue);
    }
    let paper = ielts_paper_label(
        input
            .get("modality")
            .and_then(Value::as_str)
            .unwrap_or("reading"),
    );
    format!(
        "You are repairing an {paper} authoring draft so it matches the ORIGINAL FILE.\nCompare this packet's Cloud and Local alternatives against ORIGINAL source evidence. Return exactly one JSON object: {{\"callId\":\"batch-1\",\"tool\":\"submit_batch_decisions\",\"arguments\":{{\"decisions\":[{{\"decisionId\":\"d1\",\"choice\":\"Cloud\",\"evidenceLineIds\":[\"p1:l2\"]}}]}}}}.\n\
- One decision per listed difference; copy decisionId (d1, d2, …). Legacy differences without decisionId require targetType/targetId/field. In adopted_cloud_vs_local_snapshot, Cloud=draftSlice and Local=localSnapshotSlice; otherwise Cloud=candidateSlice and Local=draftSlice. Do not retransmit either alternative. Backend applies dependency-closed selections and all version/human-edit guards.\n\
- Wrong means BOTH alternatives are wrong: provide commands using the permitted domain operations and evidence supporting the corrected source content. Do not send a whole candidate.\n\
- Unknown means evidence cannot decide: provide a short reason and optional exact needs for missing source evidence. Never guess answers; missing or ambiguous answer evidence is Unknown.\n\
- Prefer evidenceLineIds:[\"p1:l2\"] copied from this request’s sourceEvidence.pages[].lines[].id; backend expands only supplied lines to source/page/quote. Cloud/Local need only decisionId, choice and these line ids. Wrong also uses line ids. If no usable line supports the decision, provide evidence:[{{sourceFileId,pageIndex,quote}}], copying the actual sourceFileId with 1-based pages and a short verbatim quote. Local/Cloud/Wrong choices require evidence. Image-only evidence remains unverified if the text layer cannot confirm it. PDF layout line breaks are not necessarily paragraph boundaries; preserve actual paragraph structure.\n\
- canonicalRef/candidateRef/resultRef/pagesRef/imageRef are JSON pointers rooted at context, replacing duplicated alternatives or fetched evidence. Resolve them against current context; errors and unsatisfied needs remain explicit. scopeManifest describes omitted evidence; do not claim anything beyond this packet.\n\
- historySummary and observations retain bounded feedback from the local history. Current context is authoritative: never automatically reapply an old choice or overwrite a later edit. Respect remaining needs and judge current differences only. New PDF comparisons are independent; do not inherit answers from another document.\n\
Permitted tool contracts: {}\nWrong commands allowed operations: {}\n\
Input JSON: {}",
        serde_json::to_string(&tools).unwrap_or_default(),
        serde_json::to_string(&allowed_ops).unwrap_or_default(),
        serde_json::to_string(&data).unwrap_or_default()
    )
}

/// 修复回合的 prompt。
///
/// 工具清单来自 [`crate::schema::cloud_repair_v1::CLOUD_REPAIR_TOOLS`]——**唯一真源**。
/// 提示词里写一个、分发器不认，是这类循环最典型的漂移；这里刻意引用同一份常量。
fn repair_step_prompt_content(input: &Value) -> String {
    if input.get("reviewMode").and_then(Value::as_str) == Some("compact_batch") {
        return compact_batch_review_prompt(input);
    }
    let paper = ielts_paper_label(
        input
            .get("modality")
            .and_then(Value::as_str)
            .unwrap_or("reading"),
    );
    // 只给模型它需要的：profile（baseUrl / model / timeout）、本机绝对路径、以及已经作为
    // 独立文本块附上的 DOCX 原文都不进 prompt。前两者对修复毫无用处还泄露本机信息，
    // 后者会让同一份原文在请求里出现两次。
    let mut prompt_input = input.clone();
    if let Some(object) = prompt_input.as_object_mut() {
        for key in [
            "profile",
            "inputFootprint",
            "pdfPath",
            "sourceText",
            "apiKey",
            "apiKeySource",
            "pages",
            "repairNote",
            "tools",
            "allowedOps",
            "rules",
        ] {
            object.remove(key);
        }
    }
    // 区域图的 `image.path` 是本机绝对路径。图片**作为图片**附在请求里，路径本身进
    // prompt 只会泄露本机目录结构，且模型没有任何办法用它。换成「有没有附图」这一位
    // 模型真正需要的信息。
    strip_packet_image_paths(&mut prompt_input);
    let mut stable_tools = input.get("tools").cloned().unwrap_or(Value::Null);
    replace_tool_source_file_ids(&mut stable_tools);
    if let Some(tools) = stable_tools.as_object_mut() {
        if input
            .pointer("/context/comparisonMode")
            .and_then(Value::as_str)
            == Some("adopted_cloud_vs_local_snapshot")
        {
            tools.remove("read_candidate");
        }
        if input.get("modality").and_then(Value::as_str) == Some("listening") {
            tools.remove("read_passage");
        }
        if input
            .pointer("/context/contextMode")
            .and_then(Value::as_str)
            != Some("packets")
        {
            tools.remove("finish_packet");
        }
    }
    let tools = stable_tools
        .as_object()
        .map(|tools| tools.keys().cloned().collect::<Vec<_>>().join(", "))
        .unwrap_or_else(|| crate::schema::cloud_repair_v1::CLOUD_REPAIR_TOOLS.join(", "));
    let allowed_ops = input
        .get("allowedOps")
        .cloned()
        .unwrap_or_else(|| json!(crate::cloud_repair::tools::MODEL_ALLOWED_OPS));
    let mut repair_rules = input
        .get("rules")
        .cloned()
        .unwrap_or_else(|| crate::llm_suggestions::repair_tool_rules(&Value::Null));
    if input.get("rules")
        == Some(&crate::llm_suggestions::repair_tool_rules(
            input.get("context").unwrap_or(&Value::Null),
        ))
    {
        repair_rules = json!([
            "callId must be a non-empty string; tool must be listed in this request; arguments must match its schema.",
            "Use only allowedOps; resolveIssue and quality/audit/provenance flags are unavailable.",
            "Successful edits need no confirmation call. Batch related rulings. Request extra evidence at most once."
        ]);
    }
    let packet_mode = input
        .pointer("/context/contextMode")
        .and_then(Value::as_str)
        == Some("packets");
    let adopted_cloud_mode = input
        .pointer("/context/comparisonMode")
        .and_then(Value::as_str)
        == Some("adopted_cloud_vs_local_snapshot");
    let draft_example = if packet_mode {
        json!({
            "callId": "call-1",
            "tool": "read_draft",
            "arguments": {"taskGroupIds": ["copy a task id from this packet"]}
        })
    } else {
        json!({"callId": "call-1", "tool": "read_draft", "arguments": {}})
    };
    let draft_example = serde_json::to_string(&draft_example).unwrap_or_default();
    let base_version_rule = if packet_mode {
        "- apply_edits requires numeric baseVersion: use `draftSlice.editVersion` shown in this packet, or the current editVersion returned by a scoped `read_draft`.\n"
    } else {
        "- apply_edits requires numeric baseVersion: call `read_draft` first and pass the editVersion you actually saw.\n"
    };
    let document_scope_rule = if packet_mode {
        "- This request contains only one packet, not the whole paper. Handling its differences does not verify anything outside this packet.\n"
    } else {
        "- The context lists the whole document. Do not claim the paper is verified because you handled the listed differences.\n"
    };
    let difference_guidance = if adopted_cloud_mode {
        r#"DIFFERENCES ARE THE FROZEN LOCAL SNAPSHOT CHALLENGING THE ADOPTED CLOUD DRAFT.
The current `draftSlice` is the official cloud-recognized draft; `localSnapshotSlice` is only the frozen local challenger. The ORIGINAL FILE remains the final authority.
- If the original proves the local challenger is right and the cloud draft is wrong: use apply_edits to change the official draft to exactly what the source supports, with a verbatim source quote.
- If the original proves the cloud draft is right: call record_ruling with ruling "current_is_correct" and the evidence. Do NOT edit.
- Targets flagged content_not_aligned compare the cloud text with the source text layer, which itself often has extraction errors (merged columns, letter spacing, hyphenation). First decide which side is wrong. If the source extraction is wrong and the cloud text is right, record "kept_cloud_default" and do NOT edit.
- If the original cannot settle a NON-ANSWER difference (including task type or presentation): record_ruling with ruling "kept_cloud_default" (or decision "user_choice"; the backend treats both the same) and explain why. The official cloud value stays; do NOT put this difference in finish.unresolved or create a user task.
- If a conflicting ANSWER cannot be settled from the original: call record_ruling with ruling "cannot_resolve" and explain why; that answer conflict remains a user task. Never guess or copy the local answer without source evidence.
- If neither side is right, apply_edits to the exact content supported by the source, then record_ruling "current_is_correct" for the now-correct official draft.
- A ruling cannot remove structural problems found by the backend validator. Fix them with apply_edits or leave them for the backend's remaining-task calculation.
- Only rule on differences you actually checked against the original file.
"#
    } else {
        r#"DIFFERENCES ARE NOT AUTOMATICALLY THE USER'S PROBLEM.
The first-pass cloud candidate is only an input and it can be wrong. For every difference listed in the context, the user should NOT have to decide it unless you genuinely cannot:
- If the ORIGINAL FILE shows the current draft is right and the candidate is wrong: call record_ruling with ruling "current_is_correct" and the evidence you used. Do NOT edit anything.
- If the original file does not settle it (unreadable, ambiguous, missing): call record_ruling with ruling "cannot_resolve" and say why.
- If neither side is right: apply_edits to the correct content, then record_ruling "current_is_correct" for that difference (the candidate stays wrong).
- A recorded ruling removes that difference from the user's list. Only rule on differences you actually checked against the file.
- record_ruling cannot remove structural problems found by the backend validator. Fix those with apply_edits or leave them.
"#
    };
    let finish_unresolved_rule = if adopted_cloud_mode {
        "Batch related rulings using decision use_cloud, keep_current, need_context or user_choice. use_cloud applies the backend dependency-closed cloud unit with version and human-edit guards. Request extra evidence at most once. Successful edits need no confirmation call. An undecidable NON-ANSWER difference keeps the cloud default silently (ruling \"kept_cloud_default\"); only an undecidable ANSWER conflict stays user-visible via user_choice. Backend structural problems are recomputed independently."
    } else {
        "When you are done, call finish. Put every question you could NOT settle in \"unresolved\": those become user-visible items, so leaving them out hides real uncertainty."
    };
    let repair = input
        .get("repairNote")
        .and_then(Value::as_str)
        .filter(|note| !note.trim().is_empty())
        .map(|note| {
            format!(
                "\nYour previous reply was REJECTED by our validator. Fix exactly this and return one JSON object. Rejection reason: {note}"
            )
        })
        .unwrap_or_default();
    // 包模式下同一句话的含义变了：上下文**不是**整卷，而是一个本地预切出来的校核包。
    // 必须说清楚，否则模型会照着「你看到的是整份文档」行事，凭印象对范围外的内容下结论。
    let packet = if packet_mode {
        let (slice_description, slice_names_rule) = if adopted_cloud_mode {
            (
                "the official cloud draft slice, the frozen local-snapshot challenger slice",
                "- `draftSlice` / `localSnapshotSlice` are only this packet's targets. `candidateSlice` is null in adopted-cloud mode; `paperMap` is a one-screen index of the whole paper.",
            )
        } else {
            (
                "the draft slice, the cloud-candidate slice",
                "- `draftSlice` / `candidateSlice` are only this packet's targets. `paperMap` is a one-screen index of the whole paper.",
            )
        };
        format!(
        "\nWHAT YOU ARE LOOKING AT\n\
This request carries ONE REPAIR PACKET, not the whole paper. A packet is a self-contained slice built locally for the differences it contains: {slice_description}, the source lines of the pages in scope, and a picture of the anchored regions.\n\
- canonicalRef/candidateRef/resultRef/pagesRef/imageRef are JSON pointers rooted at context; resolve them there. Errors and unsatisfied needs remain explicit.\n\
- `scopeManifest` says what was INCLUDED, what was OMITTED, and which tool fetches an omitted part.\n\
- `scope.pages` / `scope.answerPages` are 1-based. `sourceEvidence.pages[].lines[].id` looks like `p4:l12` (page 4, line 12).\n\
- `sourceEvidence.regions[]` carry `imageAttached`; when it is true the region picture is attached to this request as an image.\n\
{slice_names_rule}\n\
- If you call `read_draft`, include `taskGroupIds` and/or `questionNumbers` copied from this packet; the backend rejects empty or out-of-packet selectors.\n\
If the packet does not contain what you need to judge a listed difference, do NOT guess and do NOT conclude from an impression:\n\
- call `report_insufficient_context` with the exact pages / quotes / paragraphs you need, or\n\
- fetch it yourself with `read_source` (a page range or a quote is REQUIRED; at most 3 pages per call), `search_source`, `read_page_region`, or `read_draft`; use other read tools only when listed in this request.\n\
Every quote you cite must be copied VERBATIM from a line you were actually returned, and you must give its line id and page. A quote you did not receive is not evidence.\n\
Call `finish_packet` when this packet is done.\n"
        )
    } else {
        String::new()
    };
    let prompt = format!(
        "You are repairing an {paper} authoring draft so it matches the ORIGINAL FILE.\n\
Return JSON only: exactly one object shaped like {draft_example} (replace sample values with values from this request; arguments must follow the selected tool entry in the tools table).\n\
Do not return Markdown, prose, or several objects.\n\
Allowed tools (and nothing else): {tools}.\n\
Use the authoritative taskPresentationRules in the system message whenever changing a task type or rebuilding its response structure.\n\
Stable tool definitions (use the actual sourceFileId from request data): {}\n\
Allowed operations:\n{}\n\
Repair rules:\n{}\n\
{packet}\n\
Work like an editor: read what you need, then submit ONE batch of domain commands per turn, then read the result.\n\
{base_version_rule}\
- Use only the stable ids you were given. Never invent ids.\n\
- Attach evidence copied from the original file to content changes (sourceFileId, 1-based pageIndex, exact quote). A malformed evidence entry rejects the whole batch.\n\
- Quotes for apply_edits and record_ruling are checked against the FULL source text layer, normalizing whitespace, quotes, hyphens and case; page may differ by at most 1. Unmatched quotes reject the batch with CLOUD_EDIT_EVIDENCE_QUOTE_NOT_IN_SOURCE:<index>. Exceptions remain unverifiable, never verified: sourceFileId other than the main paper, or an unmatched quote on a scanned or image-embedded page with no usable text layer on it or a neighbor.\n\
- Never invent an answer the file does not give.\n\
- If a batch is rejected because a target is protected by a human edit, narrow the batch — do not retry the same commands.\n\
{document_scope_rule}\
\n\
DIFFERENCES ARE NOT AUTOMATICALLY THE USER'S PROBLEM.\n\
The first-pass cloud candidate is only an input and it can be wrong. For every difference listed in the context, the user should NOT have to decide it unless you genuinely cannot:\n\
- If the ORIGINAL FILE shows the current draft is right and the candidate is wrong: call record_ruling with ruling \"current_is_correct\" and the evidence you used. Do NOT edit anything.\n\
- If the original file does not settle it (unreadable, ambiguous, missing): call record_ruling with ruling \"cannot_resolve\" and say why.\n\
- If neither side is right: apply_edits to the correct content, then record_ruling \"current_is_correct\" for that difference (the candidate stays wrong).\n\
- A recorded ruling removes that difference from the user's list. Only rule on differences you actually checked against the file.\n\
- record_ruling cannot remove structural problems found by the backend validator. Fix those with apply_edits or leave them.\n\
\n\
When you are done, call finish. Put every question you could NOT settle in \"unresolved\": \
those become user-visible items, so leaving them out hides real uncertainty.\n\
Input JSON: {}\n{repair}",
        serde_json::to_string(&stable_tools).unwrap_or_default(),
        serde_json::to_string(&allowed_ops).unwrap_or_default(),
        serde_json::to_string(&repair_rules).unwrap_or_default(),
        serde_json::to_string(&prompt_input).unwrap_or_default()
    );
    let prompt = if adopted_cloud_mode {
        let guidance_start = prompt
            .find("DIFFERENCES ARE NOT AUTOMATICALLY THE USER'S PROBLEM.")
            .expect("legacy difference guidance marker");
        let input_start = prompt[guidance_start..]
            .find("Input JSON:")
            .map(|offset| guidance_start + offset)
            .expect("prompt input marker");
        format!(
            "{}{}\n{}\n{}",
            &prompt[..guidance_start],
            difference_guidance,
            finish_unresolved_rule,
            &prompt[input_start..]
        )
    } else {
        prompt
    };
    prompt
}

fn repair_step_prompt_parts(input: &Value) -> (String, String) {
    let prompt = repair_step_prompt_content(input);
    split_prompt_at_marker(&prompt, "Input JSON:")
}

fn repair_step_prompt(input: &Value) -> String {
    let (prefix, tail) = repair_step_prompt_parts(input);
    format!("{}\n{prefix}\n{tail}", repair_system_prompt(input))
}

fn replace_tool_source_file_ids(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, child) in object.iter_mut() {
                if key == "sourceFileId" {
                    *child = json!("SOURCE_FILE_ID_FROM_REQUEST_DATA");
                } else {
                    replace_tool_source_file_ids(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                replace_tool_source_file_ids(item);
            }
        }
        _ => {}
    }
}

/// 把包证据里区域图的**本机绝对路径**换成「有没有附图」。
///
/// 图片由 [`run_openai_compatible_repair_step_llm`] 作为 `image_url` 部分附上；路径进
/// prompt 既无用又泄露目录结构。只动 `sourceEvidence.regions[].image`，其余字段（页号、
/// bbox、note）原样保留——模型要靠它们知道自己拿到的是哪一块。
fn strip_packet_image_paths(input: &mut Value) {
    let Some(regions) = input
        .pointer_mut("/context/sourceEvidence/regions")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for region in regions {
        let Some(object) = region.as_object_mut() else {
            continue;
        };
        let image = object.remove("image").unwrap_or(Value::Null);
        let attached = image
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| !path.trim().is_empty());
        object.insert("imageAttached".to_string(), json!(attached));
    }
}

/// 修复回合的执行体。证据面规则与完整候选识别一致（模型看到的必须是原文件）。
fn run_openai_compatible_repair_step_llm(
    root: &Path,
    job_id: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    let mut warnings = Vec::<String>::new();
    let (prefix, request_tail) = repair_step_prompt_parts(input);
    let mut evidence = Vec::new();
    // 包模式下**不附整份原文件**：那正是这一轮要消掉的东西（每轮几十 MB base64，
    // 而模型只用得上范围内那几页）。证据改为随请求附上包里的区域页图。
    // 只有升级到 L3（`attachFullSource`，每次运行最多一次）才退回整份附件。
    let packet_mode = input
        .pointer("/context/contextMode")
        .and_then(Value::as_str)
        == Some("packets");
    let attach_full_source = !packet_mode
        || input
            .pointer("/context/attachFullSource")
            .and_then(Value::as_bool)
            == Some(true);
    if packet_mode {
        trace_packet_metrics(input);
    }
    let mut had_pdf = false;
    if attach_full_source {
        let pdf_part = data_url_for_pdf(root, job_id, input, profile)?;
        had_pdf = pdf_part.is_some();
        if let Some(pdf_part) = pdf_part {
            evidence.push(pdf_part);
        } else if let Some(source_text) = input
            .get("sourceText")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            evidence.push(json!({
                "type": "text",
                "text": format!(
                    "The original file is not a PDF, so no page image is attached. \
The extracted source text below is the ONLY evidence you may use; do not invent content.\n\
--- SOURCE TEXT BEGIN ---\n{source_text}\n--- SOURCE TEXT END ---"
                )
            }));
        } else {
            warnings.push("cloud_repair_source_unavailable".to_string());
        }
    } else {
        let attached =
            append_packet_region_images(root, job_id, &mut evidence, input, &mut warnings)?;
        with_trace(|trace| trace.image_count = Some(attached));
    }
    let mut body = json!({
        "model": model,
        "temperature": llm_temperature(profile),
        "messages": repair_llm_messages(input, &prefix, evidence, request_tail)
    });
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }

    let payload = post_with_pdf_image_fallback(
        root,
        job_id,
        profile,
        api_key,
        body,
        had_pdf,
        input,
        format!("{prefix}\nThe direct PDF file request failed, so use the supplied rendered page images as the only evidence."),
        "cloud_repair_step_direct_pdf_failed_and_no_images",
        &mut warnings,
    )?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    validate_repair_step_output(&mut parsed)?;
    if !warnings.is_empty() {
        if let Some(object) = parsed.as_object_mut() {
            object.insert("warnings".to_string(), json!(warnings));
        }
    }
    Ok(parsed)
}

/// 把「这一轮问的是哪个包」记进调用记录。
///
/// 读的是**请求里真实出现的那一份**包（`input.context`），不是后端内存里的副本：记录
/// 要能回答「模型看到的到底是什么」，而不是「我们以为它看到了什么」。
fn trace_packet_metrics(input: &Value) {
    let Some(context) = input.get("context") else {
        return;
    };
    let packet_id = context
        .get("packetId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let escalation_level = context
        .get("escalationLevel")
        .and_then(Value::as_u64)
        .map(|level| level as u32);
    let pages_included: Vec<u64> = context
        .pointer("/sourceEvidence/pages")
        .and_then(Value::as_array)
        .map(|pages| {
            pages
                .iter()
                .filter_map(|page| page.get("pageIndex").and_then(Value::as_u64))
                .collect()
        })
        .unwrap_or_default();
    let estimated_input_tokens = input
        .pointer("/inputFootprint/estimatedInputTokens")
        .or_else(|| context.get("estimatedInputTokens"))
        .and_then(Value::as_u64)
        .map(|tokens| tokens as usize);
    with_trace(|trace| {
        trace.packet_id = packet_id;
        trace.escalation_level = escalation_level;
        trace.pages_included = Some(pages_included);
        trace.estimated_input_tokens = estimated_input_tokens;
    });
}

/// 把校核包里的区域页图附到请求上（`image_url` 部分）。
///
/// 单张图读不出来**不**让整轮失败：页文本仍然在包里，模型还能据它工作；但必须在
/// warnings 里如实记下来，否则模型会以为自己看过那张图。
fn append_packet_region_images(
    root: &Path,
    job_id: &str,
    content: &mut Vec<Value>,
    input: &Value,
    warnings: &mut Vec<String>,
) -> CommandResult<usize> {
    let mut count = 0usize;
    let mut inline_bytes = 0u64;
    for region in input
        .pointer("/context/sourceEvidence/regions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(image) = region.get("image").filter(|image| !image.is_null()) else {
            continue;
        };
        let page = region.get("pageIndex").and_then(Value::as_u64).unwrap_or(0);
        let label = region
            .get("taskIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let data_url = match packet_image_data_url(root, job_id, image) {
            Ok(data_url) => data_url,
            Err(error) => {
                warnings.push(format!(
                    "cloud_repair_packet_region_image_unavailable:{error}"
                ));
                continue;
            }
        };
        inline_bytes = inline_bytes.saturating_add(data_url.len() as u64);
        if inline_bytes > MAX_LLM_INLINE_BYTES {
            return Err("vision_inline_payload_too_large".to_string());
        }
        content.push(json!({
            "type": "text",
            "text": format!("Packet source region: page {page}, taskIds [{label}]"),
        }));
        content.push(json!({"type": "image_url", "image_url": {"url": data_url}}));
        count += 1;
    }
    Ok(count)
}

/// 修复回合输出的**结构**校验：形状不对就给出具体原因，让模型定向改好。
///
/// 注意：这里**不**执行工具。执行发生在 `cloud_repair` 的分发器里，只有那里才知道
/// 运行归属、取消状态与真实稿件。
///
/// 校验强度刻意分两档：
/// - **新增的抓取类工具与 `report_insufficient_context`**：信封必填项在这里就查（省一个
///   白跑的往返），错误码前缀 `cloud_repair_step_`，循环据此做**一次**带原因的受约束重试；
/// - **原有工具**（`read_draft` / `read_source` / `apply_edits` / `record_ruling` /
///   `finish`）：只查「arguments 是对象」，语义仍由分发器判。它们的拒绝语义（例如
///   `apply_edits` 缺 `baseVersion`）是**模型的学习信号**，在这里提前拦掉会改变既有
///   回归行为，而既有行为本身是对的。
fn validate_repair_step_output(output: &mut Value) -> CommandResult<()> {
    let Some(object) = output.as_object() else {
        return Err("cloud_repair_step_not_object".to_string());
    };
    if object
        .get("callId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        return Err("cloud_repair_step_call_id_missing".to_string());
    }
    let Some(tool) = object.get("tool").and_then(Value::as_str).map(str::trim) else {
        return Err("cloud_repair_step_tool_missing".to_string());
    };
    if !crate::schema::cloud_repair_v1::CLOUD_REPAIR_TOOLS.contains(&tool) {
        return Err(format!("cloud_repair_step_tool_unknown:{tool}"));
    }
    let Some(arguments) = object.get("arguments") else {
        return Err("cloud_repair_step_arguments_missing".to_string());
    };
    if !arguments.is_object() {
        return Err("cloud_repair_step_arguments_not_object".to_string());
    }
    validate_repair_tool_arguments(tool, arguments)
}

/// 新增工具的信封校验（**与分发器同源**，见 `cloud_repair::grab` 与
/// `schema::cloud_repair_v1::CloudRepairContextNeedV1`）。
fn validate_repair_tool_arguments(tool: &str, arguments: &Value) -> CommandResult<()> {
    let missing = |detail: &str| {
        Err(format!(
            "cloud_repair_step_tool_arguments_invalid:{tool}:{detail}"
        ))
    };
    let non_empty_list = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    };
    match tool {
        "submit_batch_decisions" => {
            let Some(decisions) = arguments.get("decisions").and_then(Value::as_array) else {
                return missing("needs a decisions array");
            };
            if decisions.is_empty() {
                return missing("decisions must not be empty");
            }
            for decision in decisions {
                if non_empty_str(decision.get("decisionId")).is_none() {
                    for key in ["targetType", "targetId", "field"] {
                        if non_empty_str(decision.get(key)).is_none() {
                            return missing(&format!("decision needs decisionId or {key}"));
                        }
                    }
                }
                if !matches!(
                    decision.get("choice").and_then(Value::as_str),
                    Some("Cloud" | "Local" | "Wrong" | "Unknown")
                ) {
                    return missing("choice must be Cloud, Local, Wrong or Unknown");
                }
                if decision.get("choice").and_then(Value::as_str) == Some("Wrong")
                    && !decision
                        .get("commands")
                        .and_then(Value::as_array)
                        .is_some_and(|commands| !commands.is_empty())
                {
                    return missing("Wrong needs non-empty correction commands");
                }
            }
            Ok(())
        }
        "search_source" => match arguments
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
        {
            Some(query) if !query.is_empty() => Ok(()),
            _ => missing("needs a non-empty \"query\""),
        },
        "read_page_region" => match arguments.get("pageIndex").and_then(Value::as_u64) {
            Some(page) if page >= 1 => Ok(()),
            _ => missing("needs {\"pageIndex\": N} (1-based)"),
        },
        "read_passage" => {
            if non_empty_list("paragraphLabels") || non_empty_list("questionNumbers") {
                Ok(())
            } else {
                missing("needs \"paragraphLabels\" or \"questionNumbers\"")
            }
        }
        "read_candidate" => {
            if non_empty_list("taskIds") || non_empty_list("questionNumbers") {
                Ok(())
            } else {
                missing("needs \"taskIds\" or \"questionNumbers\"")
            }
        }
        "report_insufficient_context" => {
            let packet_id = arguments
                .get("packetId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|packet_id| !packet_id.is_empty());
            if packet_id.is_none() {
                return missing("needs a non-empty \"packetId\" matching the active packet");
            }
            let reason = arguments
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|reason| !reason.is_empty());
            if reason.is_none() {
                return missing("needs a non-empty \"reason\"");
            }
            let Some(needs) = arguments.get("needs").and_then(Value::as_array) else {
                return missing("needs a \"needs\" array saying exactly what you are missing");
            };
            if needs.is_empty() {
                return missing("\"needs\" must not be empty");
            }
            for need in needs {
                let parsed = serde_json::from_value::<
                    crate::schema::cloud_repair_v1::CloudRepairContextNeedV1,
                >(need.clone())
                .map_err(|error| {
                    format!("cloud_repair_step_tool_arguments_invalid:{tool}:{error}")
                })?;
                parsed.validate().map_err(|error| {
                    format!("cloud_repair_step_tool_arguments_invalid:{tool}:{error}")
                })?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// A4：分歧裁决的 prompt。
///
/// 契约文字与 `make_adjudication_input` 的 `outputContract` 是**同一套规则**：
/// 「模型该返回什么」与「我们会校验什么」若各写一份，两者迟早漂移，
/// 而漂移的代价是模型产出被静默拒绝、用户看到「裁决失败」却无从解释。
/// A4 裁决的 prompt。
///
/// 与 A3 同一处缺陷、同一天由真实网关暴露：`validate_adjudication_output` 要求顶层
/// `rulings` 数组，而这条 prompt 原本从不声明它，真实模型返回被整份拒绝
/// （`adjudication_rulings_missing_or_invalid`）。同样只补信封声明，不动校验规则。
fn adjudication_prompt(input: &Value) -> String {
    let divergences = serde_json::to_string(input.get("divergences").unwrap_or(&Value::Null))
        .unwrap_or_else(|_| "[]".to_string());
    // 受约束修复：上一次回复被校验器拒了，把**被拒的原因原样**回给模型。
    // 不带原因地重试同一句话，只会再拿到同一种错误——那不是修复，只是多花一次配额。
    let repair = input
        .get("repairNote")
        .and_then(Value::as_str)
        .filter(|note| !note.trim().is_empty())
        .map(|note| {
            format!(
                "\n7. Your previous reply was REJECTED by our validator: {note}\n\
Fix exactly that and return JSON only."
            )
        })
        .unwrap_or_default();
    format!(
        "You are reconciling answers for one reading exam. The SAME question was answered by \
three independent sources: `local` (on-device recognition of the authoring draft), `cloud` \
(automated full-paper recognition) and `source` (an answer extracted from the original file).\n\
For EACH item in DIVERGENCES below, decide which of the given answers the ORIGINAL FILE supports.\n\
Return exactly one JSON object with this shape: {{\"rulings\":[{{\"decisionId\":\"a decisionId from \
DIVERGENCES\",\"chosen\":\"cloud\",\"value\":{{\"kind\":\"text\",\"values\":[\"TRUE\"]}},\
\"rationale\":\"what in the original file decided it\",\"confidence\":0.9}}]}}\n\
One ruling per decisionId, never two rulings for the same decisionId. `value` is required unless \
`chosen` is \"unresolved\", and uses one of exactly three shapes: \
{{\"kind\":\"text\",\"values\":[\"...\"]}}, {{\"kind\":\"option\",\"labels\":[\"A\"]}}, or \
{{\"kind\":\"unresolved\"}}. `confidence` is optional and must be a number in [0,1] when present.\n\
Hard rules:\n\
1. Answer only for the decisionId values listed; never invent an id.\n\
2. `chosen` must be exactly one of: local, cloud, source, unresolved.\n\
3. You may only SELECT one of the values already given. `value` must repeat that value exactly, \
byte for byte. Never invent a fourth value.\n\
4. If the original file does not settle the question, return chosen = \"unresolved\" and say why.\n\
5. `rationale` must not be empty; cite what in the original file decided it.\n\
6. Return JSON only.\n\
--- DIVERGENCES BEGIN ---\n{divergences}\n--- DIVERGENCES END ---{repair}"
    )
}

/// A4：分歧裁决的网关实现。
///
/// 证据面与云端识别一致：PDF 走 base64 原文件附件，非 PDF 走 `sourceText`。
/// 差别是**拿不到证据面时直接失败**，不像云端识别那样降级成一条警告后继续——
/// 裁决的全部意义就是读原文，在空证据上「裁定」只会产生一段看似可信的编造。
fn run_openai_compatible_adjudication_llm(
    root: &Path,
    job_id: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    if input
        .get("divergences")
        .and_then(Value::as_array)
        .map(|items| items.is_empty())
        .unwrap_or(true)
    {
        return Err("adjudication_no_divergences".to_string());
    }
    let prompt = adjudication_prompt(input);
    let (prefix, request_tail) = split_prompt_at_marker(&prompt, "--- DIVERGENCES BEGIN ---");
    let mut evidence = Vec::new();
    if let Some(pdf_part) = data_url_for_pdf(root, job_id, input, profile)? {
        evidence.push(pdf_part);
    } else if let Some(source_text) = input
        .get("sourceText")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        evidence.push(json!({
            "type": "text",
            "text": format!(
                "The original file is not a PDF, so no page image is attached. \
        The extracted source text below is the ONLY evidence you may use; do not invent content.\n\
        --- SOURCE TEXT BEGIN ---\n{source_text}\n--- SOURCE TEXT END ---"
            )
        }));
    } else {
        return Err("adjudication_no_evidence_surface".to_string());
    }
    let mut body = json!({
        "model": model,
        "temperature": llm_temperature(profile),
        "messages": ordered_llm_messages(&prefix, evidence, request_tail)
    });
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }
    let payload = openai_post(profile, api_key, body)?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    validate_adjudication_output(&mut parsed, input)?;
    Ok(parsed)
}

/// 裁决值的形状校验。
///
/// 刻意**不做**宽松转换（与 `to_answer_value` 的「裸字符串当成 text」相反）：
/// 一个形状不对的裁决值如果被静默改写成别的答案，模型的意思就被我们改掉了，
/// 而这种改动在结果里看不出来——正是最该 fail-closed 的地方。
///
/// A3 与 A4 共用：两个通道都要「模型返回的是一个合法 `AnswerValueV2`」这一条闸。
fn validate_answer_value_shape(value: &Value) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err("not_object".to_string());
    };
    match object.get("kind").and_then(Value::as_str) {
        Some("text") => {
            let Some(values) = object.get("values").and_then(Value::as_array) else {
                return Err("text_values_missing".to_string());
            };
            if values.is_empty() || !values.iter().all(Value::is_string) {
                return Err("text_values_invalid".to_string());
            }
            Ok(())
        }
        Some("option") => {
            let Some(labels) = object.get("labels").and_then(Value::as_array) else {
                return Err("option_labels_missing".to_string());
            };
            if labels.is_empty() || !labels.iter().all(Value::is_string) {
                return Err("option_labels_invalid".to_string());
            }
            Ok(())
        }
        Some("unresolved") => Ok(()),
        _ => Err("kind_invalid".to_string()),
    }
}

/// A3：原文件核验的 prompt。
///
/// **信封声明不是可选的装饰**：`validate_source_verification_output` 对缺少顶层
/// `findings` 数组的回复整份拒绝。2026-09-20 用真实网关（grok-4.5）实测时，这条
/// prompt 因为只讲字段规则、从不声明外层结构，返回被校验器整份拒绝
/// （`source_verification_findings_missing_or_invalid`）。受控假模型是照着校验器写的，
/// 所以它永远"记得"这个键，这处 prompt 与校验器的不一致在假模型下不可观测。
/// 修的是 prompt，不是校验器——下面每条 hard rule 一条都没放宽。
///
/// 与裁决的关键差别写在正文里：**裁决是「三选一」，核验是「回原文查」**。
/// 把这两个任务说混，模型就会去挑一条链交差，而不是真的读原文——
/// 那样得到的「确认」没有任何证据含量。
fn source_verification_prompt(input: &Value) -> String {
    let items = serde_json::to_string(input.get("slots").unwrap_or(&Value::Null))
        .unwrap_or_else(|_| "[]".to_string());
    let repair = input
        .get("repairNote")
        .and_then(Value::as_str)
        .filter(|note| !note.trim().is_empty())
        .map(|note| {
            format!(
                "\n7. Your previous reply was REJECTED by our validator: {note}\n\
Fix exactly that and return JSON only."
            )
        })
        .unwrap_or_default();
    format!(
        "You are verifying answers for one reading exam against the ORIGINAL FILE attached below \
(this is the file the exam was imported from; read it yourself, including any answer key printed \
in it).\n\
For EACH item in SLOTS below, the on-device draft already holds `localValue`. Decide whether the \
ORIGINAL FILE supports that value.\n\
Return exactly one JSON object with this shape: {{\"findings\":[{{\"slotId\":\"a slotId from SLOTS\",\
\"questionNumber\":1,\"verdict\":\"confirmed\",\"quote\":\"short excerpt copied from the file\",\
\"pageIndex\":1,\"observedValue\":{{\"kind\":\"text\",\"values\":[\"FALSE\"]}},\"confidence\":0.9}}]}}\n\
One finding per slotId, never two findings for the same slotId. `quote` and `pageIndex` are required \
unless `verdict` is \"not_verifiable\"; `observedValue` is required only when `verdict` is \
\"contradicted\". Every answer value uses one of exactly three shapes: \
{{\"kind\":\"text\",\"values\":[\"...\"]}}, {{\"kind\":\"option\",\"labels\":[\"A\"]}}, or \
{{\"kind\":\"unresolved\"}}. `confidence` is optional and must be a number in [0,1] when present.\n\
Hard rules:\n\
1. Answer only for the slotId values listed; never invent an id.\n\
2. `verdict` must be exactly one of: confirmed, contradicted, not_verifiable.\n\
3. Use \"confirmed\" only when the file explicitly supports `localValue`; use \"contradicted\" \
only when the file explicitly gives a DIFFERENT value (then `observedValue` is required); \
otherwise use \"not_verifiable\".\n\
4. Both \"confirmed\" and \"contradicted\" are claims about the file and MUST carry a non-empty \
`quote` copied from the file plus the 1-based `pageIndex` it appears on. Never guess.\n\
5. Never invent a value that is not in the file. If you cannot read the file, say \
\"not_verifiable\" — an honest gap is far better than a plausible guess.\n\
6. Return JSON only.\n\
--- SLOTS BEGIN ---\n{items}\n--- SLOTS END ---{repair}"
    )
}

/// A3：原文件核验的网关实现。
///
/// 证据面与云端识别/裁决**完全一致**（PDF 附原文件；非 PDF 附独立抽取的原文文本），
/// 同样**不把「没有证据面」降级成警告**：核验的意义就是读原文，空证据上「核验」出来
/// 的结论是编造。
fn run_openai_compatible_source_verification_llm(
    root: &Path,
    job_id: &str,
    input: &Value,
    api_key: Option<&str>,
) -> CommandResult<Value> {
    let profile = llm_profile(input);
    let model = llm_model(profile).ok_or_else(|| "llm_profile_model_missing".to_string())?;
    if input
        .get("slots")
        .and_then(Value::as_array)
        .map(|items| items.is_empty())
        .unwrap_or(true)
    {
        return Err("source_verification_no_slots".to_string());
    }
    let prompt = source_verification_prompt(input);
    let (prefix, request_tail) = split_prompt_at_marker(&prompt, "--- SLOTS BEGIN ---");
    let mut evidence = Vec::new();
    if let Some(pdf_part) = data_url_for_pdf(root, job_id, input, profile)? {
        evidence.push(pdf_part);
    } else if let Some(source_text) = input
        .get("sourceText")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        evidence.push(json!({
            "type": "text",
            "text": format!(
                "The original file is not a PDF, so no page image is attached. \
        The extracted source text below is the ONLY evidence you may use; do not invent content.\n\
        --- SOURCE TEXT BEGIN ---\n{source_text}\n--- SOURCE TEXT END ---"
            )
        }));
    } else {
        return Err("source_verification_no_evidence_surface".to_string());
    }
    let mut body = json!({
        "model": model,
        "temperature": llm_temperature(profile),
        "messages": ordered_llm_messages(&prefix, evidence, request_tail)
    });
    if llm_force_json(profile) {
        body["response_format"] = json!({"type": "json_object"});
    }
    let payload = openai_post(profile, api_key, body)?;
    let content = openai_chat_content(&payload)?;
    let mut parsed = parse_llm_json_content(&content)?;
    validate_source_verification_output(&mut parsed, input)?;
    Ok(parsed)
}

/// A3 核验输出的契约校验。
///
/// 四条规则，每条都封死一类「把没核验写成已核验」：
/// 1. `slotId` 必须属于本次提交的集合，且不得重复——模型幻觉出的 id 会被下游按 id 匹配的
///    循环静默跳过，「模型编了一条」在结果里完全看不出来，因此整份拒绝；
/// 2. `questionNumber` 必须是整数（它是与本地槽位对齐的第二个键）；
/// 3. `verdict` 必须落在三值枚举内（与 prompt 的规则 2 同一份枚举）；
/// 4. `confirmed` / `contradicted` 必须同时具备**非空 `quote` 与 1-based `pageIndex`**，
///    且 `contradicted` 必须带形状合法的 `observedValue`。
///    没有出处的「确认」无法复核，等价于编造。
fn validate_source_verification_output(output: &mut Value, input: &Value) -> CommandResult<()> {
    let allowed: std::collections::BTreeSet<String> = input
        .get("slots")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("slotId").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if allowed.is_empty() {
        return Err("source_verification_request_missing_slot_ids".to_string());
    }
    let Some(object) = output.as_object_mut() else {
        return Err("source_verification_not_object".to_string());
    };
    let Some(findings) = object.get("findings").and_then(Value::as_array).cloned() else {
        return Err("source_verification_findings_missing_or_invalid".to_string());
    };
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (index, finding) in findings.iter().enumerate() {
        let Some(finding_object) = finding.as_object() else {
            return Err(format!("source_verification_finding_not_object:{index}"));
        };
        let Some(slot_id) = finding_object.get("slotId").and_then(Value::as_str) else {
            return Err(format!("source_verification_finding_slot_missing:{index}"));
        };
        if !allowed.contains(slot_id) {
            return Err(format!(
                "source_verification_finding_unknown_slot:{index}:{slot_id}"
            ));
        }
        if !seen.insert(slot_id.to_string()) {
            return Err(format!(
                "source_verification_finding_duplicate_slot:{index}:{slot_id}"
            ));
        }
        if !finding_object
            .get("questionNumber")
            .map(Value::is_u64)
            .unwrap_or(false)
        {
            return Err(format!(
                "source_verification_finding_question_number_invalid:{index}"
            ));
        }
        let Some(verdict) = finding_object.get("verdict").and_then(Value::as_str) else {
            return Err(format!(
                "source_verification_finding_verdict_missing:{index}"
            ));
        };
        if !matches!(verdict, "confirmed" | "contradicted" | "not_verifiable") {
            return Err(format!(
                "source_verification_finding_verdict_invalid:{index}:{verdict}"
            ));
        }
        if let Some(confidence) = finding_object.get("confidence") {
            let valid = confidence.is_null()
                || (confidence.is_number()
                    && confidence
                        .as_f64()
                        .map(|value| (0.0..=1.0).contains(&value))
                        .unwrap_or(false));
            if !valid {
                return Err(format!(
                    "source_verification_finding_confidence_invalid:{index}"
                ));
            }
        }
        if verdict == "not_verifiable" {
            continue;
        }
        // 「确认」与「有分歧」都是对原文件的断言：没有出处一律拒绝。
        let quote_present = finding_object
            .get("quote")
            .and_then(Value::as_str)
            .map(|quote| !quote.trim().is_empty())
            .unwrap_or(false);
        if !quote_present {
            return Err(format!("source_verification_finding_quote_missing:{index}"));
        }
        // 页码必须 ≥ 1：本仓库的约定里 0 表示「没有页码」。
        let page_ok = finding_object
            .get("pageIndex")
            .and_then(Value::as_u64)
            .map(|page| page >= 1)
            .unwrap_or(false);
        if !page_ok {
            return Err(format!(
                "source_verification_finding_page_index_invalid:{index}"
            ));
        }
        if verdict == "contradicted" {
            let Some(observed) = finding_object.get("observedValue") else {
                return Err(format!(
                    "source_verification_finding_observed_value_missing:{index}"
                ));
            };
            validate_answer_value_shape(observed).map_err(|error| {
                format!("source_verification_finding_observed_value_invalid:{index}:{error}")
            })?;
        }
    }
    Ok(())
}

/// A4 裁决输出的契约校验。三条规则都对应「不把模型说的话当成事实」：
///
/// 1. **`decisionId` 必须属于本次提交的 id 集合**——模型幻觉出的 id 会去改一个
///    根本不存在的决策项，而按 id 匹配的落实循环恰好会静默跳过它，于是「模型编了一条」
///    在结果里完全看不出来。这里必须整份拒绝。
/// 2. `chosen` 必须落在四值枚举内（与 prompt 的规则 2 同一份枚举）。
/// 3. `chosen != unresolved` 时 `value` 必填且形状合法、`rationale` 非空——
///    没有理由的「裁定」无法复核，等于没裁。
fn validate_adjudication_output(output: &mut Value, input: &Value) -> CommandResult<()> {
    let allowed: std::collections::BTreeSet<String> = input
        .get("divergences")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("decisionId").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if allowed.is_empty() {
        return Err("adjudication_request_missing_decision_ids".to_string());
    }
    let Some(object) = output.as_object_mut() else {
        return Err("adjudication_not_object".to_string());
    };
    let Some(rulings) = object.get("rulings").and_then(Value::as_array).cloned() else {
        return Err("adjudication_rulings_missing_or_invalid".to_string());
    };
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (index, ruling) in rulings.iter().enumerate() {
        let Some(ruling_object) = ruling.as_object() else {
            return Err(format!("adjudication_ruling_not_object:{index}"));
        };
        let Some(decision_id) = ruling_object.get("decisionId").and_then(Value::as_str) else {
            return Err(format!("adjudication_ruling_id_missing:{index}"));
        };
        if !allowed.contains(decision_id) {
            return Err(format!(
                "adjudication_ruling_unknown_decision_id:{index}:{decision_id}"
            ));
        }
        if !seen.insert(decision_id.to_string()) {
            return Err(format!(
                "adjudication_ruling_duplicate_decision_id:{index}:{decision_id}"
            ));
        }
        let Some(chosen) = ruling_object.get("chosen").and_then(Value::as_str) else {
            return Err(format!("adjudication_ruling_chosen_missing:{index}"));
        };
        if !matches!(chosen, "local" | "cloud" | "source" | "unresolved") {
            return Err(format!(
                "adjudication_ruling_chosen_invalid:{index}:{chosen}"
            ));
        }
        let rationale_present = ruling_object
            .get("rationale")
            .and_then(Value::as_str)
            .map(|text| !text.trim().is_empty())
            .unwrap_or(false);
        if !rationale_present {
            return Err(format!("adjudication_ruling_rationale_missing:{index}"));
        }
        if let Some(confidence) = ruling_object.get("confidence") {
            let valid = confidence.is_null()
                || (confidence.is_number()
                    && confidence
                        .as_f64()
                        .map(|value| (0.0..=1.0).contains(&value))
                        .unwrap_or(false));
            if !valid {
                return Err(format!("adjudication_ruling_confidence_invalid:{index}"));
            }
        }
        if chosen == "unresolved" {
            continue;
        }
        let Some(value) = ruling_object.get("value") else {
            return Err(format!("adjudication_ruling_value_missing:{index}"));
        };
        validate_answer_value_shape(value)
            .map_err(|error| format!("adjudication_ruling_value_invalid:{index}:{error}"))?;
    }
    Ok(())
}

pub(crate) fn validate_llm_suggestion_output(
    output: &mut Value,
    mode: &str,
    profile: &Value,
    payload: &Value,
) -> CommandResult<()> {
    if !output.is_object() {
        return Err("suggestion_not_object".to_string());
    }
    let kind = output
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "suggestion_kind_missing".to_string())?;
    if !allowed_question_kind(kind) {
        return Err(format!("invalid_kind:{}", kind));
    }
    let Some(obj) = output.as_object_mut() else {
        return Err("suggestion_not_object".to_string());
    };
    if !obj.get("confidence").map(Value::is_number).unwrap_or(false) {
        return Err("suggestion_confidence_missing_or_invalid".to_string());
    }
    if !obj.get("patch").map(Value::is_array).unwrap_or(false) {
        return Err("suggestion_patch_missing_or_invalid".to_string());
    }
    if !obj.get("questions").map(Value::is_array).unwrap_or(false) {
        return Err("suggestion_questions_missing_or_invalid".to_string());
    }
    if let Some(warnings) = obj.get("warnings") {
        if !warnings.is_array() {
            return Err("suggestion_warnings_invalid".to_string());
        }
    } else {
        obj.insert("warnings".to_string(), json!([]));
    }

    let evidence = obj
        .get("evidence")
        .ok_or_else(|| "suggestion_evidence_missing".to_string())?;
    let evidence_obj = evidence
        .as_object()
        .ok_or_else(|| "suggestion_evidence_invalid".to_string())?;
    let source_block_ids = evidence_obj
        .get("sourceBlockIds")
        .and_then(Value::as_array)
        .ok_or_else(|| "suggestion_evidence_source_block_ids_missing".to_string())?;
    for block_id in source_block_ids {
        if block_id
            .as_str()
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err("suggestion_evidence_source_block_id_invalid".to_string());
        }
    }
    let quotes = evidence_obj
        .get("quotes")
        .and_then(Value::as_array)
        .ok_or_else(|| "suggestion_evidence_quotes_missing".to_string())?;
    for quote in quotes {
        let quote_obj = quote
            .as_object()
            .ok_or_else(|| "suggestion_evidence_quote_invalid".to_string())?;
        if quote_obj
            .get("blockId")
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
            || quote_obj
                .get("text")
                .and_then(Value::as_str)
                .is_none_or(|value| value.trim().is_empty())
        {
            return Err("suggestion_evidence_quote_invalid".to_string());
        }
    }

    for patch in obj
        .get("patch")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let patch_obj = patch
            .as_object()
            .ok_or_else(|| "suggestion_patch_item_invalid".to_string())?;
        if patch_obj.get("op").and_then(Value::as_str) != Some("replace") {
            return Err("suggestion_patch_op_invalid".to_string());
        }
        let path = patch_obj
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "suggestion_patch_path_missing".to_string())?;
        let value = patch_obj
            .get("value")
            .ok_or_else(|| "suggestion_patch_value_missing".to_string())?;
        match path {
            "/kind" => {
                let value = value
                    .as_str()
                    .ok_or_else(|| "suggestion_patch_kind_invalid".to_string())?;
                if !allowed_question_kind(value) {
                    return Err(format!("invalid_patch_kind:{}", value));
                }
            }
            "/layout/template" => {
                if value.as_str().is_none_or(|value| value.trim().is_empty()) {
                    return Err("suggestion_patch_layout_template_invalid".to_string());
                }
            }
            other => return Err(format!("suggestion_patch_path_invalid:{}", other)),
        }
    }

    for question in obj
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let question_obj = question
            .as_object()
            .ok_or_else(|| "suggestion_question_invalid".to_string())?;
        if question_obj
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err("suggestion_question_id_invalid".to_string());
        }
        if let Some(prompt) = question_obj.get("prompt") {
            if !prompt.is_string() {
                return Err("suggestion_question_prompt_invalid".to_string());
            }
        }
        if let Some(interaction) = question_obj.get("interaction") {
            let interaction_obj = interaction
                .as_object()
                .ok_or_else(|| "suggestion_question_interaction_invalid".to_string())?;
            if interaction_obj
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(|value| value.trim().is_empty())
            {
                return Err("suggestion_question_interaction_type_invalid".to_string());
            }
        }
    }

    // Warnings are optional metadata, but every field that can influence
    // adoption is required and structurally checked. A malformed model
    // response therefore becomes a gateway error and is handled by the
    // caller's explicit low-confidence fallback path.
    normalize_confidence_fail_closed(obj);
    if let Some(evidence_obj) = obj.get_mut("evidence").and_then(Value::as_object_mut) {
        evidence_obj.insert("mode".to_string(), json!(mode));
        evidence_obj.insert("source".to_string(), json!("openai-compatible-rust"));
        evidence_obj.insert(
            "model".to_string(),
            profile.get("model").cloned().unwrap_or(Value::Null),
        );
        evidence_obj.insert(
            "usage".to_string(),
            payload.get("usage").cloned().unwrap_or(Value::Null),
        );
    }
    Ok(())
}

fn validate_vision_transcription_output(
    output: &mut Value,
    profile: &Value,
    payload: &Value,
) -> CommandResult<()> {
    if !output.is_object() {
        return Err("transcription_not_object".to_string());
    }
    let Some(obj) = output.as_object_mut() else {
        return Err("transcription_not_object".to_string());
    };
    if !obj.get("text").map(Value::is_string).unwrap_or(false) {
        return Err("transcription_text_missing_or_invalid".to_string());
    }
    let has_text = obj
        .get("text")
        .and_then(Value::as_str)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    if !obj.get("confidence").map(Value::is_number).unwrap_or(false) {
        return Err("transcription_confidence_missing_or_invalid".to_string());
    }
    if let Some(warnings) = obj.get("warnings") {
        if !warnings.is_array() {
            return Err("transcription_warnings_invalid".to_string());
        }
    } else {
        obj.insert("warnings".to_string(), json!([]));
    }
    if !has_text {
        if let Some(warnings) = obj.get_mut("warnings").and_then(Value::as_array_mut) {
            warnings.push(json!("empty-vision-transcription"));
        }
    }
    if let Some(evidence) = obj.get("evidence") {
        if !evidence.is_object() {
            return Err("transcription_evidence_invalid".to_string());
        }
    }
    normalize_confidence_fail_closed(obj);
    let evidence = obj
        .entry("evidence".to_string())
        .or_insert_with(|| json!({}));
    if let Some(evidence_obj) = evidence.as_object_mut() {
        evidence_obj.insert("mode".to_string(), json!("transcribe_pdf_images"));
        evidence_obj.insert("source".to_string(), json!("openai-compatible-vision-rust"));
        evidence_obj.insert(
            "model".to_string(),
            profile.get("model").cloned().unwrap_or(Value::Null),
        );
        evidence_obj.insert(
            "usage".to_string(),
            payload.get("usage").cloned().unwrap_or(Value::Null),
        );
    }
    Ok(())
}

fn normalize_question_number_key(key: &str) -> Option<String> {
    let trimmed = key.trim().trim_start_matches('q').trim_start_matches('Q');
    trimmed
        .parse::<u32>()
        .ok()
        .filter(|number| *number > 0 && *number <= 200)
        .map(|number| number.to_string())
}

fn normalize_answer_text(value: &str) -> String {
    let trimmed = value
        .trim()
        .trim_matches(|ch: char| {
            matches!(
                ch,
                '"' | '\'' | '`' | '.' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '{' | '}'
            )
        })
        .trim();
    let upper = trimmed.to_ascii_uppercase();
    let compact = upper.replace([' ', '-', '_'], "");
    if compact == "NOTGIVEN" {
        "NOT GIVEN".to_string()
    } else if matches!(upper.as_str(), "TRUE" | "FALSE" | "YES" | "NO") {
        upper
    } else if trimmed.len() == 1 && trimmed.chars().all(|ch| ch.is_ascii_alphabetic()) {
        upper
    } else {
        trimmed.to_string()
    }
}

fn normalize_answer_value(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => {
            let normalized = normalize_answer_text(text);
            (!normalized.is_empty()).then_some(json!(normalized))
        }
        Value::Array(items) => {
            let normalized = items
                .iter()
                .filter_map(normalize_answer_value)
                .filter(|item| match item {
                    Value::String(text) => !text.trim().is_empty(),
                    _ => true,
                })
                .collect::<Vec<_>>();
            (!normalized.is_empty()).then_some(Value::Array(normalized))
        }
        Value::Number(_) | Value::Bool(_) => normalize_answer_value(&json!(value.to_string())),
        _ => None,
    }
}

fn normalize_answer_map_value_checked(
    raw: Option<&Value>,
    field: &str,
) -> CommandResult<serde_json::Map<String, Value>> {
    let value = raw.ok_or_else(|| format!("{field}_missing"))?;
    let map = value
        .as_object()
        .ok_or_else(|| format!("{field}_not_object"))?;
    let mut normalized = serde_json::Map::new();
    for (key, value) in map {
        let number = normalize_question_number_key(key)
            .ok_or_else(|| format!("{field}_question_number_invalid:{key}"))?;
        if normalized.contains_key(&number) {
            return Err(format!("{field}_duplicate_question_number:{number}"));
        }
        let answer =
            normalize_answer_value(value).ok_or_else(|| format!("{field}_answer_invalid:{key}"))?;
        normalized.insert(number, answer);
    }
    Ok(normalized)
}

fn normalize_cloud_outline_kind(kind: &str) -> Option<String> {
    let normalized = kind.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    match normalized.as_str() {
        "note_completion" | "notes_completion" | "note_completion_questions" => {
            Some("summary_completion".to_string())
        }
        value if allowed_question_kind(value) => Some(value.to_string()),
        _ => None,
    }
}

fn validate_vision_answer_output(
    output: &mut Value,
    profile: &Value,
    payload: &Value,
) -> CommandResult<()> {
    if !output.is_object() {
        return Err("vision_answer_not_object".to_string());
    }
    let Some(obj) = output.as_object_mut() else {
        return Err("vision_answer_not_object".to_string());
    };
    let answers = normalize_answer_map_value_checked(obj.get("answers"), "vision_answer_answers")?;
    obj.insert("answers".to_string(), Value::Object(answers.clone()));
    if answers.is_empty() {
        return Err("vision_answer_answers_empty".to_string());
    }
    if !obj.get("confidence").map(Value::is_number).unwrap_or(false) {
        return Err("vision_answer_confidence_missing_or_invalid".to_string());
    }
    if let Some(warnings) = obj.get("warnings") {
        if !warnings.is_array() {
            return Err("vision_answer_warnings_invalid".to_string());
        }
    } else {
        obj.insert("warnings".to_string(), json!([]));
    }
    if let Some(evidence) = obj.get("evidence") {
        if !evidence.is_array() {
            return Err("vision_answer_evidence_invalid".to_string());
        }
    } else {
        return Err("vision_answer_evidence_missing".to_string());
    }
    let evidence_items = obj
        .get("evidence")
        .and_then(Value::as_array)
        .ok_or_else(|| "vision_answer_evidence_invalid".to_string())?;
    if evidence_items.is_empty() {
        return Err("vision_answer_evidence_empty".to_string());
    }
    for evidence in evidence_items {
        let evidence_obj = evidence
            .as_object()
            .ok_or_else(|| "vision_answer_evidence_item_invalid".to_string())?;
        let question_number = evidence_obj.get("questionNumber").and_then(|value| {
            value
                .as_str()
                .and_then(normalize_question_number_key)
                .or_else(|| {
                    value
                        .as_u64()
                        .and_then(|number| normalize_question_number_key(&number.to_string()))
                })
        });
        if question_number.is_none()
            || evidence_obj
                .get("pageIndex")
                .and_then(Value::as_u64)
                .is_none_or(|value| value == 0)
            || evidence_obj
                .get("quote")
                .and_then(Value::as_str)
                .is_none_or(|value| value.trim().is_empty())
        {
            return Err("vision_answer_evidence_item_invalid".to_string());
        }
    }
    normalize_confidence_fail_closed(obj);
    let evidence = obj
        .entry("metadata".to_string())
        .or_insert_with(|| json!({}));
    if !evidence.is_object() {
        *evidence = json!({});
    }
    if let Some(evidence_obj) = evidence.as_object_mut() {
        evidence_obj.insert("mode".to_string(), json!("extract_pdf_image_answers"));
        evidence_obj.insert("source".to_string(), json!("openai-compatible-vision-rust"));
        evidence_obj.insert(
            "model".to_string(),
            profile.get("model").cloned().unwrap_or(Value::Null),
        );
        evidence_obj.insert(
            "usage".to_string(),
            payload.get("usage").cloned().unwrap_or(Value::Null),
        );
    }
    Ok(())
}

fn validate_cloud_outline_output(
    output: &mut Value,
    profile: &Value,
    payload: &Value,
) -> CommandResult<()> {
    if !output.is_object() {
        return Err("cloud_outline_not_object".to_string());
    }
    let Some(obj) = output.as_object_mut() else {
        return Err("cloud_outline_not_object".to_string());
    };
    if !obj.get("title").map(Value::is_string).unwrap_or(false) {
        return Err("cloud_outline_title_missing_or_invalid".to_string());
    }
    if !obj.get("groups").map(Value::is_array).unwrap_or(false) {
        return Err("cloud_outline_groups_missing_or_invalid".to_string());
    }
    if !obj.get("confidence").map(Value::is_number).unwrap_or(false) {
        return Err("cloud_outline_confidence_missing_or_invalid".to_string());
    }
    if let Some(warnings) = obj.get("warnings") {
        if !warnings.is_array() {
            return Err("cloud_outline_warnings_invalid".to_string());
        }
    } else {
        obj.insert("warnings".to_string(), json!([]));
    }

    let answer_key =
        normalize_answer_map_value_checked(obj.get("answerKey"), "cloud_outline_answer_key")?;
    obj.insert("answerKey".to_string(), Value::Object(answer_key));

    let groups = obj
        .get("groups")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| "cloud_outline_groups_missing_or_invalid".to_string())?;
    for (index, group) in groups.iter().enumerate() {
        let group_obj = group
            .as_object()
            .ok_or_else(|| format!("cloud_outline_group_invalid:{index}"))?;
        let kind = group_obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("cloud_outline_group_kind_missing:{index}"))?;
        let _normalized_kind = normalize_cloud_outline_kind(kind)
            .ok_or_else(|| format!("cloud_outline_group_kind_invalid:{index}:{kind}"))?;
        let _layout_hint = group_obj
            .get("layoutHint")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("cloud_outline_group_layout_missing:{index}"))?;
        if !group_obj
            .get("notesText")
            .map(Value::is_string)
            .unwrap_or(false)
        {
            return Err(format!("cloud_outline_group_notes_missing:{index}"));
        }
        let range = group_obj
            .get("range")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("cloud_outline_group_range_missing:{index}"))?;
        if range.len() != 2 {
            return Err(format!("cloud_outline_group_range_invalid:{index}"));
        }
        let start = range[0]
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or_else(|| format!("cloud_outline_group_range_invalid:{index}"))?;
        let end = range[1]
            .as_u64()
            .filter(|value| *value >= start)
            .ok_or_else(|| format!("cloud_outline_group_range_invalid:{index}"))?;
        let question_ids = group_obj
            .get("questionIds")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("cloud_outline_group_question_ids_missing:{index}"))?;
        let expected_count = end.saturating_sub(start).saturating_add(1) as usize;
        if question_ids.len() != expected_count {
            return Err(format!(
                "cloud_outline_group_question_ids_count_invalid:{index}"
            ));
        }
        let mut seen_question_ids = std::collections::BTreeSet::new();
        for question_id in question_ids {
            let question_id = question_id
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| format!("cloud_outline_group_question_id_invalid:{index}"))?;
            if !seen_question_ids.insert(question_id) {
                return Err(format!(
                    "cloud_outline_group_question_id_duplicate:{index}:{question_id}"
                ));
            }
        }
        if !group_obj
            .get("confidence")
            .map(Value::is_number)
            .unwrap_or(false)
        {
            return Err(format!(
                "cloud_outline_group_confidence_missing_or_invalid:{index}"
            ));
        }
        if let Some(warnings) = group_obj.get("warnings") {
            if !warnings.is_array() {
                return Err(format!("cloud_outline_group_warnings_invalid:{index}"));
            }
        }
        let evidence = group_obj
            .get("evidence")
            .and_then(Value::as_object)
            .ok_or_else(|| format!("cloud_outline_group_evidence_missing:{index}"))?;
        let quotes = evidence
            .get("quotes")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("cloud_outline_group_quotes_missing:{index}"))?;
        if quotes.is_empty() {
            return Err(format!("cloud_outline_group_quotes_empty:{index}"));
        }
        for quote in quotes {
            let quote_obj = quote
                .as_object()
                .ok_or_else(|| format!("cloud_outline_group_quote_invalid:{index}"))?;
            if quote_obj
                .get("pageIndex")
                .and_then(Value::as_u64)
                .is_none_or(|value| value == 0)
                || quote_obj
                    .get("text")
                    .and_then(Value::as_str)
                    .is_none_or(|value| value.trim().is_empty())
            {
                return Err(format!("cloud_outline_group_quote_invalid:{index}"));
            }
        }
    }

    normalize_confidence_fail_closed(obj);
    if let Some(groups) = obj.get_mut("groups").and_then(Value::as_array_mut) {
        for (index, group) in groups.iter_mut().enumerate() {
            let Some(group_obj) = group.as_object_mut() else {
                return Err(format!("cloud_outline_group_invalid:{index}"));
            };
            let kind = group_obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let normalized_kind = normalize_cloud_outline_kind(&kind)
                .ok_or_else(|| format!("cloud_outline_group_kind_invalid:{index}:{kind}"))?;
            if normalized_kind != kind {
                group_obj.insert("kind".to_string(), json!(normalized_kind));
                group_obj.insert("rawKind".to_string(), json!(kind));
                let warnings = group_obj
                    .entry("warnings".to_string())
                    .or_insert_with(|| json!([]));
                if let Some(items) = warnings.as_array_mut() {
                    items.push(json!(format!("kind normalized from {}", kind)));
                }
            }
            group_obj
                .entry("warnings".to_string())
                .or_insert_with(|| json!([]));
            normalize_confidence_fail_closed(group_obj);
        }
    }
    let evidence = obj
        .entry("metadata".to_string())
        .or_insert_with(|| json!({}));
    if !evidence.is_object() {
        *evidence = json!({});
    }
    if let Some(evidence_obj) = evidence.as_object_mut() {
        evidence_obj.insert("mode".to_string(), json!("generate_pdf_reading_outline"));
        evidence_obj.insert(
            "source".to_string(),
            json!("openai-compatible-cloud-outline-rust"),
        );
        evidence_obj.insert(
            "model".to_string(),
            profile.get("model").cloned().unwrap_or(Value::Null),
        );
        evidence_obj.insert(
            "usage".to_string(),
            payload.get("usage").cloned().unwrap_or(Value::Null),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_http_adapter_preserves_usage_and_rejects_incomplete_results() {
        let completed = json!({"status":"completed","usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13,"input_tokens_details":{"cached_tokens":4}},"output":[{"type":"message","content":[{"type":"output_text","text":"{}"}]}]});
        let (base, requests) = fake_llm_server(vec![FakeReply::Respond(200,completed.to_string()),FakeReply::Respond(200,json!({"status":"incomplete","usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}}).to_string())]);
        let profile = json!({"provider":"OpenAiCompatible","protocol":"responses","baseUrl":base,"model":"test","timeoutMs":2000});
        let body = json!({"model":"test","messages":[{"role":"user","content":"Return JSON"}],"response_format":{"type":"json_object"}});
        let result = openai_post(&profile,Some("synthetic-key"),body.clone()).unwrap();
        assert_eq!(result["usage"]["prompt_tokens"],10);
        let request = requests.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(request.starts_with("POST /v1/responses "));
        let wire:Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(wire["text"]["format"]["type"],"json_object");
        assert!(wire.get("messages").is_none());
        assert!(openai_post(&profile,Some("synthetic-key"),body).unwrap_err().contains("truncated"));
    }

    fn raw_http(status: u16, extra_headers: &str, body: &str) -> FakeReply {
        FakeReply::Raw(format!(
            "HTTP/1.1 {status} X\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ))
    }

    fn responses_sse_ok() -> String {
        format!(
            "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":"m1","type":"message","content":[{"type":"output_text","text":"{}"}]}}),
            json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":10,"output_tokens":3,"total_tokens":13}}})
        )
    }

    fn post_against(replies: Vec<FakeReply>) -> (CommandResult<Value>, usize) {
        let (base, requests) = fake_llm_server(replies);
        let profile = json!({"provider":"OpenAiCompatible","protocol":"responses","baseUrl":base,"model":"test","timeoutMs":8000});
        let body = json!({"model":"test","messages":[{"role":"user","content":"Return JSON"}]});
        let result = openai_post(&profile, Some("synthetic-key"), body);
        (result, requests.try_iter().count())
    }

    #[test]
    fn sse_body_without_event_stream_content_type_is_decoded() {
        let (result, count) = post_against(vec![raw_http(200, "content-type: text/plain\r\n", &responses_sse_ok())]);
        assert_eq!(result.unwrap()["choices"][0]["message"]["content"], "{}");
        assert_eq!(count, 1);
    }

    #[test]
    fn transient_transport_and_stream_failures_are_retried() {
        let ok = || raw_http(200, "content-type: text/event-stream\r\n", &responses_sse_ok());
        let sse = |body: String| raw_http(200, "content-type: text/event-stream\r\n", &body);
        for first in [
            FakeReply::Raw(String::new()),
            sse("data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\"}\n\n".to_string()),
            sse(format!("data: {}\n\n", json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_is_overloaded","message":"busy"}}}))),
            sse(format!("data: {}\n\n", json!({"type":"error","code":"rate_limit_exceeded","message":"Please try again in 20ms."}))),
        ] {
            let (result, count) = post_against(vec![first, ok()]);
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(count, 2);
        }
    }

    #[test]
    fn permanent_stream_failures_and_quota_are_not_retried() {
        let ok = || raw_http(200, "content-type: text/event-stream\r\n", &responses_sse_ok());
        for first in [
            raw_http(200, "content-type: text/event-stream\r\n", &format!("data: {}\n\n", json!({"type":"response.failed","response":{"status":"failed","error":{"code":"context_length_exceeded","message":"server_error rate limit"}}}))),
            raw_http(429, "", "{\"error\":{\"code\":\"insufficient_quota\"}}"),
            raw_http(401, "", "{}"),
        ] {
            let (result, count) = post_against(vec![first, ok()]);
            assert!(result.is_err());
            assert_eq!(count, 1);
        }
    }

    #[test]
    fn session_identity_is_scoped_to_one_job_and_cleared_after_the_call() {
        let root = std::env::temp_dir().join(format!("llm-session-{}", uuid::Uuid::new_v4()));
        let requests_dir = root.join("dry-run").join("requests");
        DRY_RUN_REQUEST_CAPTURE.with(|capture| {
            *capture.borrow_mut() = Some(DryRunRequestCapture {
                requests_dir: requests_dir.clone(),
                call_index: 1,
                command_name: "test_profile".to_string(),
                request_index: 0,
            });
        });
        // Capture aborts before any socket is opened, so the official host is safe here.
        let input = |base: &str| json!({"profile":{"profileId":"p","provider":"OpenAiCompatible","baseUrl":base,"model":"m"},"text":"x"});
        let mut index = 0;
        let mut send = |job: &str, base: &str| {
            assert!(run_llm_gateway(&root, job, "extract_group", &input(base), Some("synthetic")).is_err());
            assert!(CALL_SESSION.with(|slot| slot.borrow().is_none()));
            index += 1;
            let bytes = fs::read(requests_dir.join(format!("request-000001-{index:02}.bin"))).unwrap();
            serde_json::from_slice::<Value>(&bytes).unwrap()["prompt_cache_key"].clone()
        };
        let official = "https://api.openai.com/v1";
        let a = send("job-a", official);
        assert_eq!(a.as_str().map(str::len), Some(36), "{a}");
        assert!(!a.as_str().unwrap().contains("job"));
        assert_eq!(a, send("job-a", official));
        assert_ne!(a, send("job-b", official));
        assert!(send("job-a", "https://api.openai.com.example.com/v1").is_null());
        DRY_RUN_REQUEST_CAPTURE.with(|capture| *capture.borrow_mut() = None);
        assert!(session_key(&json!({}), "").is_none());
        let profile = json!({"profileId":"p","model":"m"});
        let _job = CallSessionGuard::enter(&root, "job-a", "repair_authoring_step");
        let repair = session_key(&profile, "account-1");
        assert_eq!(repair, session_key(&profile, "account-1"));
        assert_ne!(repair, session_key(&profile, "account-2"));
        {
            let _inner = CallSessionGuard::enter(&root, "job-b", "repair_authoring_step");
            assert_ne!(repair, session_key(&profile, "account-1"));
        }
        assert_eq!(repair, session_key(&profile, "account-1"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn usage_of_a_retried_attempt_still_counts_towards_the_job() {
        let failed = json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_error"},"usage":{"input_tokens":100,"output_tokens":0,"total_tokens":100}}});
        let (base, _requests) = fake_llm_server(vec![
            raw_http(200, "content-type: text/event-stream\r\n", &format!("data: {failed}\n\n")),
            raw_http(200, "content-type: text/event-stream\r\n", &responses_sse_ok()),
        ]);
        let root = std::env::temp_dir().join(format!("llm-retried-usage-{}", uuid::Uuid::new_v4()));
        let input = json!({"profile":{"profileId":"p","provider":"OpenAiCompatible","protocol":"responses","baseUrl":base,"model":"m","timeoutMs":8000},"text":"x"});
        let _ = run_llm_gateway(&root, "job-r", "extract_group", &input, Some("synthetic"));
        assert_eq!(read_llm_token_usage_total(&root, "job-r").unwrap().total_tokens(), 113);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_cancelled_job_is_not_retried() {
        let root = std::env::temp_dir().join(format!("llm-cancel-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        rusqlite::Connection::open(crate::db::db_path(&root))
            .unwrap()
            .execute_batch("CREATE TABLE processing_jobs_v2(id TEXT, cancel_requested_at TEXT); INSERT INTO processing_jobs_v2 VALUES('stopped','2026-01-01'),('running',NULL);")
            .unwrap();
        for (job, retried) in [("stopped", false), ("running", true)] {
            let _session = CallSessionGuard::enter(&root, job, "generate_exam_direct");
            assert_eq!(wait_before_retry(Duration::from_millis(1)), retried);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn retry_after_is_honoured_up_to_a_minute() {
        assert_eq!(retry_after_ms_from_header("30"), 30_000);
        assert_eq!(retry_after_ms_from_header("600"), 60_000);
        assert_eq!(retry_after_ms_from_error("llm_http_429:{};retry_after_ms=30000"), 30_000);
        // 等不起就别提前重试：8s 预算等不到 30s，不应再消耗尝试次数。
        let (result, count) = post_against(vec![raw_http(429, "retry-after: 30\r\n", "{}")]);
        assert!(result.unwrap_err().contains("llm_http_429"));
        assert_eq!(count, 1);
    }

    #[test]
    fn responses_configuration_roundtrip_and_oauth_endpoint_guard() {
        let root=std::env::temp_dir().join(format!("dual-protocol-{}",uuid::Uuid::new_v4()));
        let input:crate::SaveLlmProfileInput=serde_json::from_value(json!({"profileId":"dual-protocol","name":"Responses","provider":"OpenAiCompatible","protocol":"responses","authMode":"api_key","baseUrl":"https://example.com/v1","model":"test","temperature":0,"timeoutMs":1000,"forceJson":true,"enabled":false})).unwrap();
        crate::llm_commands::save_llm_profile_core(&root,input).unwrap();
        let profile=crate::llm_profiles::find_profile(&root,"dual-protocol").unwrap();
        assert_eq!(crate::llm_suggestions::profile_payload(&profile,"dual-protocol")["protocol"],"responses");
        assert_eq!(openai_chat_completions_endpoint(&profile).unwrap(),"https://example.com/v1/responses");
        let invalid=json!({"provider":"OpenAiCompatible","protocol":"responses","authMode":"chatgpt_oauth","baseUrl":"https://example.com/v1"});
        assert!(openai_chat_completions_endpoint(&invalid).unwrap_err().contains("official"));
        let mut codex=invalid.clone();
        codex["baseUrl"]=json!("https://api.openai.com/v1");
        assert!(openai_chat_completions_endpoint(&codex).is_err());
        codex["baseUrl"]=json!(crate::chatgpt_auth::API);
        assert_eq!(openai_chat_completions_endpoint(&codex).unwrap(),"https://chatgpt.com/backend-api/codex/responses");
        let legacy=json!({"provider":"OpenAiCompatible","baseUrl":"https://example.com/v1"});
        assert_eq!(openai_chat_completions_endpoint(&legacy).unwrap(),"https://example.com/v1/chat/completions");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn encode_test_rgb_png(width: u32, height: u32, pixels: &[u8]) -> Vec<u8> {
        let mut encoded = Vec::new();
        {
            let cursor = std::io::Cursor::new(&mut encoded);
            let mut encoder = png::Encoder::new(cursor, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(pixels).unwrap();
            writer.finish().unwrap();
        }
        encoded
    }

    #[test]
    fn direct_page_images_are_small_grayscale_jpeg_with_readable_dimensions() {
        let (width, height) = (1979u32, 2800u32);
        let mut pixels = vec![255; width as usize * height as usize * 3];
        for y in (150..2600).step_by(45) {
            for x in 150..1700 {
                if x % 70 < 45 {
                    let at = (y as usize * width as usize + x as usize) * 3;
                    pixels[at..at + 3].fill(0);
                }
            }
        }
        let png = encode_test_rgb_png(width, height, &pixels);
        let jpeg = compact_direct_jpeg(&png).unwrap();
        assert!(jpeg.len() < 100_000, "JPEG bytes={}", jpeg.len());
        let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(&jpeg));
        decoder.decode().unwrap();
        let info = decoder.info().unwrap();
        assert_eq!(info.height, 1400);
        assert_eq!(info.pixel_format, jpeg_decoder::PixelFormat::L8);
        assert!(info.width > 900 && info.width < 1100);
        assert!(
            compact_direct_jpeg(&jpeg).is_ok(),
            "JPEG answer attachments use the same encoder"
        );
    }

    #[test]
    fn direct_examples_are_compact_and_repair_data_does_not_change_prefix() {
        let mut input = json!({"example":{"a":[1,2,3]},"examples":[{"name":"first","document":{}},{"name":"second","document":{"b":[4,5]}}]});
        let prefix = exam_direct_prompt(&input);
        assert!(prefix.contains(r#"{"a":[1,2,3]}"#));
        input["repair"] =
            json!({"compilerIssues":[{"code":"broken"}],"currentOutput":{"key":"fixed"}});
        assert_eq!(exam_direct_prompt(&input), prefix);
        assert!(exam_direct_tail(&input).contains("COMPILER ISSUES"));
        assert!(!prefix.contains("fixed"));
        assert!(
            !exam_direct_tail(&input).contains("fixed"),
            "the output to fix is the assistant turn, not tail text"
        );
    }

    #[test]
    fn packet_images_compact_grayscale_pages_but_keep_color_pages_unchanged() {
        let (width, height) = (595u32, 842u32);
        let mut gray_pixels = Vec::with_capacity(width as usize * height as usize * 3);
        let mut state = 17u32;
        for _ in 0..(width * height) {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let gray = (state >> 24) as u8;
            gray_pixels.extend_from_slice(&[gray, gray, gray]);
        }
        let gray_png = encode_test_rgb_png(width, height, &gray_pixels);
        let compacted =
            compact_packet_grayscale_png(&gray_png).expect("黑白整页应转成更小的灰度图");
        assert!(
            compacted.len() < gray_png.len(),
            "页图应压缩：{} -> {}",
            gray_png.len(),
            compacted.len()
        );
        let mut reader = png::Decoder::new(std::io::Cursor::new(&compacted))
            .read_info()
            .expect("压缩后的 PNG 有效");
        let mut decoded = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut decoded).expect("页图应可解码");
        assert_eq!(info.color_type, png::ColorType::Grayscale);
        assert!(info.width <= 600 && info.height <= 600);

        let color_png = encode_test_rgb_png(2, 2, &[255, 0, 0, 0, 255, 0, 0, 0, 255, 1, 2, 3]);
        assert!(
            compact_packet_grayscale_png(&color_png).is_none(),
            "彩色图不能被转成灰度或缩放"
        );
    }

    fn request(ids: &[&str]) -> Value {
        json!({
            "divergences": ids
                .iter()
                .map(|id| json!({"decisionId": id}))
                .collect::<Vec<_>>()
        })
    }

    /// 幻觉 `decisionId` 必须**整份**拒绝。
    ///
    /// 若只按 id 匹配地落实裁定，模型编出来的 id 会被静默跳过——「模型编了一条」
    /// 在结果里完全看不出来。校验层必须提前把这个可能性掐掉。
    #[test]
    fn adjudication_output_rejects_a_hallucinated_decision_id() {
        let input = request(&["d:slot:slot-14:answer"]);
        let mut output = json!({"rulings":[{
            "decisionId": "d:slot:slot-99:answer",
            "chosen": "cloud",
            "value": {"kind":"text","values":["painting"]},
            "rationale": "made up"
        }]});
        let error = validate_adjudication_output(&mut output, &input).expect_err("必须拒绝幻觉 id");
        assert!(error.contains("unknown_decision_id"), "实际错误：{error}");
    }

    /// `chosen != unresolved` 时 `value` 必填，且形状必须是合法答案值。
    #[test]
    fn adjudication_output_requires_a_well_formed_value() {
        let input = request(&["d:slot:slot-14:answer"]);
        let mut missing = json!({"rulings":[{
            "decisionId": "d:slot:slot-14:answer",
            "chosen": "cloud",
            "rationale": "reason"
        }]});
        assert!(validate_adjudication_output(&mut missing, &input).is_err());

        let mut empty_values = json!({"rulings":[{
            "decisionId": "d:slot:slot-14:answer",
            "chosen": "cloud",
            "value": {"kind":"text","values":[]},
            "rationale": "reason"
        }]});
        let error = validate_adjudication_output(&mut empty_values, &input)
            .expect_err("空 values 不是合法答案值");
        assert!(error.contains("text_values_invalid"), "实际错误：{error}");
    }

    /// 没有理由的「裁定」无法复核，等于没裁。
    #[test]
    fn adjudication_output_requires_a_rationale() {
        let input = request(&["d:slot:slot-14:answer"]);
        let mut output = json!({"rulings":[{
            "decisionId": "d:slot:slot-14:answer",
            "chosen": "cloud",
            "value": {"kind":"text","values":["painting"]},
            "rationale": "   "
        }]});
        let error =
            validate_adjudication_output(&mut output, &input).expect_err("空 rationale 必须被拒绝");
        assert!(error.contains("rationale_missing"), "实际错误：{error}");
    }

    /// 合法裁定（含 `unresolved`）必须通过；`unresolved` 不要求 `value`。
    #[test]
    fn adjudication_output_accepts_well_formed_rulings() {
        let input = request(&["d:slot:slot-14:answer", "d:slot:slot-15:answer"]);
        let mut output = json!({"rulings":[
            {
                "decisionId": "d:slot:slot-14:answer",
                "chosen": "cloud",
                "value": {"kind":"text","values":["painting"]},
                "confidence": 0.8,
                "rationale": "page 2 lists painting"
            },
            {
                "decisionId": "d:slot:slot-15:answer",
                "chosen": "unresolved",
                "rationale": "the page does not settle question 15"
            }
        ]});
        assert!(validate_adjudication_output(&mut output, &input).is_ok());

        // 重复的 decisionId 会让落实循环写两次同一项，必须拒绝。
        let mut duplicated = json!({"rulings":[
            {"decisionId":"d:slot:slot-14:answer","chosen":"unresolved","rationale":"a"},
            {"decisionId":"d:slot:slot-14:answer","chosen":"unresolved","rationale":"b"}
        ]});
        let error =
            validate_adjudication_output(&mut duplicated, &input).expect_err("重复 id 必须被拒绝");
        assert!(error.contains("duplicate_decision_id"), "实际错误：{error}");
    }

    // ── A3：原文件核验输出校验 ──────────────────────────────────────────

    fn source_request(slot_ids: &[&str]) -> Value {
        json!({
            "slots": slot_ids
                .iter()
                .map(|slot_id| json!({"slotId": slot_id}))
                .collect::<Vec<_>>()
        })
    }

    /// 幻觉 `slotId` 必须**整份**拒绝：按 id 匹配的合并循环会静默跳过未知 id，
    /// 于是「模型编了一条」在结果里完全看不出来。
    #[test]
    fn source_verification_output_rejects_a_hallucinated_slot_id() {
        let input = source_request(&["slot-14"]);
        let mut output = json!({"findings":[{
            "slotId": "slot-99",
            "questionNumber": 99,
            "verdict": "confirmed",
            "quote": "somewhere",
            "pageIndex": 1
        }]});
        let error = validate_source_verification_output(&mut output, &input)
            .expect_err("必须拒绝幻觉 slotId");
        assert!(error.contains("unknown_slot"), "实际错误：{error}");
    }

    /// 「确认」与「有分歧」都是对原文件的断言：没有 `quote` 或没有 1-based `pageIndex`
    /// 一律拒绝——没有出处的断言无法复核，等价于编造。
    #[test]
    fn source_verification_output_requires_a_locator_for_every_claim() {
        let input = source_request(&["slot-14"]);
        let cases = [
            json!({"slotId":"slot-14","questionNumber":14,"verdict":"confirmed","pageIndex":2}),
            json!({"slotId":"slot-14","questionNumber":14,"verdict":"confirmed","quote":"   ","pageIndex":2}),
            json!({"slotId":"slot-14","questionNumber":14,"verdict":"confirmed","quote":"text"}),
            // 0 表示「没有页码」，不是「第 0 页」。
            json!({"slotId":"slot-14","questionNumber":14,"verdict":"confirmed","quote":"text","pageIndex":0}),
        ];
        for case in cases {
            let mut output = json!({"findings": [case.clone()]});
            let error = validate_source_verification_output(&mut output, &input)
                .expect_err(&format!("必须拒绝无出处的断言：{case}"));
            assert!(
                error.contains("quote_missing") || error.contains("page_index_invalid"),
                "实际错误：{error}（case {case}）"
            );
        }
    }

    /// `contradicted` 必须带形状合法的 `observedValue`：模型说「原文是别的值」，
    /// 却给不出那个值，或给的形状无法当答案用，都不能采纳。
    #[test]
    fn source_verification_output_requires_an_observed_value_when_contradicted() {
        let input = source_request(&["slot-14"]);
        let mut missing = json!({"findings":[{
            "slotId": "slot-14",
            "questionNumber": 14,
            "verdict": "contradicted",
            "quote": "stencilling",
            "pageIndex": 1
        }]});
        let error = validate_source_verification_output(&mut missing, &input)
            .expect_err("contradicted 必须有 observedValue");
        assert!(
            error.contains("observed_value_missing"),
            "实际错误：{error}"
        );

        let mut malformed = json!({"findings":[{
            "slotId": "slot-14",
            "questionNumber": 14,
            "verdict": "contradicted",
            "quote": "stencilling",
            "pageIndex": 1,
            "observedValue": {"kind": "text", "values": []}
        }]});
        let error = validate_source_verification_output(&mut malformed, &input)
            .expect_err("空 values 不是合法答案值");
        assert!(
            error.contains("observed_value_invalid"),
            "实际错误：{error}"
        );
    }

    /// 合法输出必须通过；`not_verifiable` 不要求出处（诚实说明读不出来是被允许的）。
    #[test]
    fn source_verification_output_accepts_well_formed_findings() {
        let input = source_request(&["slot-14", "slot-15"]);
        let mut output = json!({"findings":[
            {
                "slotId": "slot-14",
                "questionNumber": 14,
                "verdict": "confirmed",
                "quote": "the artist was stencilling",
                "pageIndex": 2,
                "confidence": 0.9
            },
            {
                "slotId": "slot-15",
                "questionNumber": 15,
                "verdict": "not_verifiable"
            }
        ]});
        assert!(validate_source_verification_output(&mut output, &input).is_ok());

        // questionNumber 必须是整数：它是与本地槽位对齐的第二个键。
        let mut bad_number = json!({"findings":[{
            "slotId": "slot-14",
            "questionNumber": "14",
            "verdict": "not_verifiable"
        }]});
        let error = validate_source_verification_output(&mut bad_number, &input)
            .expect_err("questionNumber 必须是整数");
        assert!(
            error.contains("question_number_invalid"),
            "实际错误：{error}"
        );

        // 重复 slotId 会让合并写两次同一项，必须拒绝。
        let mut duplicated = json!({"findings":[
            {"slotId":"slot-14","questionNumber":14,"verdict":"not_verifiable"},
            {"slotId":"slot-14","questionNumber":14,"verdict":"not_verifiable"}
        ]});
        let error = validate_source_verification_output(&mut duplicated, &input)
            .expect_err("重复 slotId 必须被拒绝");
        assert!(error.contains("duplicate_slot"), "实际错误：{error}");
    }

    /// 校验器要求的**顶层信封键**必须写在 prompt 里。
    ///
    /// 2026-09-20 真实网关实测暴露的缺陷：A3/A4 的 prompt 逐条写了字段规则，却从未
    /// 声明 `{"findings":[…]}` / `{"rulings":[…]}` 这个外层结构，而校验器对缺少该键的
    /// 回复整份拒绝。受控假模型是照着校验器写的，所以它永远"记得"这个键，这个
    /// prompt 与校验器的不一致在假模型下完全不可见。真实模型两条请求均被拒。
    #[test]
    fn every_prompt_declares_the_envelope_key_its_validator_requires() {
        let verification_input = json!({
            "slots": [{"slotId": "slot-1", "questionNumber": 1,
                "localValue": {"kind": "text", "values": ["TRUE"]}}]
        });
        let verification = source_verification_prompt(&verification_input);
        assert!(
            verification.contains("\"findings\""),
            "A3 prompt 必须声明顶层 findings 信封，否则模型无从得知校验器要什么：{verification}"
        );

        let adjudication_input = json!({
            "divergences": [{"decisionId": "decision-1", "questionNumber": 1}]
        });
        let adjudication = adjudication_prompt(&adjudication_input);
        assert!(
            adjudication.contains("\"rulings\""),
            "A4 prompt 必须声明顶层 rulings 信封：{adjudication}"
        );

        // 另外三类请求在真实网关上通过，正是因为它们已经声明了信封；
        // 一并钉住，避免以后有人把这几行删掉。
        let outline = cloud_outline_prompt(&json!({}));
        assert!(
            outline.contains("\"groups\""),
            "outline prompt 丢了信封声明"
        );
        let repair = repair_step_prompt(&json!({"draft": {}, "observations": []}));
        assert!(
            repair.contains("\"callId\"") && repair.contains("\"tool\""),
            "repair prompt 丢了信封声明"
        );
    }

    #[test]
    fn packet_repair_prompt_does_not_show_an_unscoped_read_draft_call() {
        let prompt = repair_step_prompt(&json!({
            "context": {
                "contextMode": "packets",
                "packetId": "packet-1",
                "taskIds": ["task-group-1"],
                "questionNumbers": [14]
            }
        }));
        assert!(
            !prompt.contains("\"tool\":\"read_draft\",\"arguments\":{}"),
            "包模式的 read_draft 空参数示例会被执行器拒绝：{prompt}"
        );
        assert!(
            prompt.contains("taskGroupIds") && prompt.contains("questionNumbers"),
            "包模式必须指导 read_draft 使用本包范围选择器：{prompt}"
        );
        assert!(
            prompt.contains("draftSlice.editVersion")
                && prompt.contains("read_draft")
                && !prompt.contains("pass the editVersion you actually saw from read_draft"),
            "包模式的 baseVersion 来源应覆盖包内 draftSlice.editVersion：{prompt}"
        );
        assert!(
            !prompt.contains("The context lists the whole document"),
            "包模式 prompt 不得同时宣称上下文包含整份文档：{prompt}"
        );
    }

    #[test]
    fn adopted_cloud_repair_prompt_defaults_undecidable_non_answers_to_cloud() {
        let prompt = repair_step_prompt(&json!({
            "context": {
                "comparisonMode": "adopted_cloud_vs_local_snapshot",
                "contextMode": "packets",
                "packetId": "packet-adopted",
                "taskIds": ["task-1"],
                "questionNumbers": [14]
            }
        }));
        assert!(prompt.contains("`draftSlice` is the official cloud-recognized draft"));
        assert!(prompt.contains("`localSnapshotSlice` is only the frozen local challenger"));
        assert!(prompt.contains("kept_cloud_default"));
        assert!(prompt.contains("user_choice"));
        assert!(prompt.contains("conflicting ANSWER cannot be settled"));
        assert!(!prompt.contains("The first-pass cloud candidate is only an input"));
        assert!(prompt.contains("the frozen local-snapshot challenger slice"));
        assert!(!prompt.contains("the cloud-candidate slice"));
    }

    #[test]
    fn local_base_fallback_prompt_keeps_existing_uncertainty_behavior() {
        let prompt = repair_step_prompt(&json!({
            "context": {
                "comparisonMode": "local_draft_vs_cloud_candidate",
                "contextMode": "packets",
                "packetId": "packet-fallback",
                "taskIds": ["task-1"],
                "questionNumbers": [14]
            }
        }));
        assert!(
            prompt.contains("The first-pass cloud candidate is only an input and it can be wrong.")
        );
        assert!(prompt.contains("ruling \"cannot_resolve\""));
        assert!(!prompt.contains("kept_cloud_default"));
        assert!(prompt.contains("the draft slice, the cloud-candidate slice"));
        assert!(prompt.contains("`draftSlice` / `candidateSlice` are only this packet's targets"));
    }

    /// P9 的 prompt 契约：两种模式都必须告诉模型「引文会对照完整原文核验」、
    /// 拒绝码是什么、没有文本层时会被标 unverifiable（而不是被当成已核验）。
    /// 只对照校验器与错误码逐字核对——prompt 漏写信封/拒绝码是这个分支吃过的亏。
    #[test]
    fn repair_prompt_says_quotes_are_verified_against_the_full_source_in_both_modes() {
        let packet_prompt = repair_step_prompt(&json!({
            "context": {"contextMode": "packets", "packetId": "packet-1"}
        }));
        let legacy_prompt = repair_step_prompt(&json!({"context": {}}));
        for (mode, prompt) in [("packets", packet_prompt), ("legacy", legacy_prompt)] {
            assert!(
                prompt.contains("CLOUD_EDIT_EVIDENCE_QUOTE_NOT_IN_SOURCE"),
                "{mode} 模式的 prompt 必须写明编造引文的拒绝码：{prompt}"
            );
            assert!(
                prompt.contains("FULL source text layer"),
                "{mode} 模式的 prompt 必须写明对照的是完整原文（不是包内切片）：{prompt}"
            );
            assert!(
                prompt.contains("unverifiable"),
                "{mode} 模式的 prompt 必须写明没有文本层时如实标 unverifiable：{prompt}"
            );
            // P12-Q：prompt 必须说明两类「不拒绝、标 unverifiable」的情形——
            // 非主试卷的 sourceFileId，以及无文本层（扫描/图片）页上的引文。
            assert!(
                prompt.contains("sourceFileId other than the main paper"),
                "{mode} 模式的 prompt 必须写明非主试卷的 sourceFileId 标 unverifiable：{prompt}"
            );
            assert!(
                prompt.contains("scanned or image-embedded page"),
                "{mode} 模式的 prompt 必须写明扫描/图片页上的引文标 unverifiable：{prompt}"
            );
        }
    }

    #[test]
    fn insufficient_context_validator_requires_the_declared_packet_and_reason_fields() {
        let mut missing_packet_id = json!({
            "callId": "call-1",
            "tool": "report_insufficient_context",
            "arguments": {
                "reason": "the answer page is missing",
                "needs": [{"kind": "pages", "from": 3, "to": 3}]
            }
        });
        assert!(
            validate_repair_step_output(&mut missing_packet_id).is_err(),
            "prompt/tools table declare packetId, so validator must require it"
        );

        let mut missing_reason = json!({
            "callId": "call-2",
            "tool": "report_insufficient_context",
            "arguments": {
                "packetId": "packet-1",
                "needs": [{"kind": "pages", "from": 3, "to": 3}]
            }
        });
        assert!(
            validate_repair_step_output(&mut missing_reason).is_err(),
            "prompt/tools table declare reason, so validator must require it"
        );
    }

    #[test]
    fn repair_tool_envelope_requires_arguments_to_be_an_object() {
        let mut missing_arguments = json!({
            "callId": "call-1",
            "tool": "finish_packet"
        });
        assert!(
            validate_repair_step_output(&mut missing_arguments).is_err(),
            "prompt declares arguments as a required top-level object"
        );

        let mut null_arguments = json!({
            "callId": "call-2",
            "tool": "finish_packet",
            "arguments": null
        });
        assert!(
            validate_repair_step_output(&mut null_arguments).is_err(),
            "null is not the object envelope declared by the prompt"
        );

        let mut empty_arguments = json!({
            "callId": "call-3",
            "tool": "finish_packet",
            "arguments": {}
        });
        validate_repair_step_output(&mut empty_arguments)
            .expect("empty object remains valid for finish_packet");
    }

    // ── S1：传输与可观测性（本地假服务，无真实模型）──────────────────────────

    use std::io::Write as _;
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn fake_read_request(stream: &mut std::net::TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8192];
        let mut expected: Option<usize> = None;
        loop {
            let read = match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            bytes.extend_from_slice(&buffer[..read]);
            if expected.is_none() {
                if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    expected = Some(end + 4 + length);
                }
            }
            if let Some(expected) = expected {
                if bytes.len() >= expected {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&bytes).to_string()
    }

    pub(crate) enum FakeReply {
        /// 读完请求后一直不回，模拟服务端生成超时。
        Stall(Duration),
        /// 按状态码回一段原样 body。
        Respond(u16, String),
        /// 原样写回整段 HTTP 报文；空串即不回任何字节直接断开。
        Raw(String),
    }

    /// 每个连接按顺序消费一个 `FakeReply`；收到的请求逐个送进 channel，用来数 POST 次数。
    /// 线程不 join：停住的连接要比网关超时活得久。
    pub(crate) fn fake_llm_server(replies: Vec<FakeReply>) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake llm server");
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let request = fake_read_request(&mut stream);
                let _ = sender.send(request);
                match reply {
                    FakeReply::Stall(duration) => thread::sleep(duration),
                    FakeReply::Raw(response) => {
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    FakeReply::Respond(status, body) => {
                        let response = format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                }
            }
        });
        (format!("http://{address}/v1"), receiver)
    }

    pub(crate) fn chat_body(content: &str, finish_reason: &str) -> String {
        json!({
            "choices": [{"message": {"content": content}, "finish_reason": finish_reason}],
            "usage": {"prompt_tokens": 1200, "completion_tokens": 34, "total_tokens": 1234}
        })
        .to_string()
    }

    struct FakeJob {
        root: PathBuf,
        job_id: &'static str,
        input: Value,
    }

    impl Drop for FakeJob {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// 一个 PDF 候选请求：原文件 + 一张页图（页图存在，因此「回退到页图」在物理上可行——
    /// 断言的是它**不该**因为超时而发生）。
    fn fake_candidate_job(base_url: &str, job_id: &'static str) -> FakeJob {
        let root = std::env::temp_dir().join(format!(
            "llm-gateway-s1-{}-{}",
            job_id,
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let source_dir = job_dir(&root, job_id).join("source");
        fs::create_dir_all(&source_dir).unwrap();
        let pdf_path = source_dir.join("paper.pdf");
        fs::write(&pdf_path, b"%PDF-1.4 fake paper bytes").unwrap();
        let image_path = source_dir.join("page-1.png");
        fs::write(&image_path, [137u8, 80, 78, 71, 13, 10, 26, 10]).unwrap();
        let input = json!({
            "profile": {
                "profileId": "fake",
                "provider": "OpenAiCompatible",
                "baseUrl": base_url,
                "model": "fake-model",
                "temperature": 0,
                "timeoutMs": 1000,
                "forceJson": true
            },
            "sourceFile": {"fileId": "src-1", "originalName": "paper.pdf", "fileType": "pdf"},
            "pdfPath": pdf_path.to_string_lossy(),
            "pages": [{"pageIndex": 1, "images": [{"path": image_path.to_string_lossy(), "mimeType": "image/png", "assetId": "page-1"}]}],
            "outputContract": {}
        });
        FakeJob {
            root,
            job_id,
            input,
        }
    }

    #[test]
    fn pdf_input_format_follows_provider_capability() {
        let job = fake_candidate_job("https://new.xkool.cfd/v1", "job-xkool-pdf-format");
        let part = data_url_for_pdf(&job.root, job.job_id, &job.input, &job.input["profile"])
            .unwrap()
            .unwrap();
        let raw_file_data = part
            .pointer("/file/file_data")
            .and_then(Value::as_str)
            .unwrap();
        assert!(!raw_file_data.starts_with("data:"));
        assert_eq!(
            general_purpose::STANDARD.decode(raw_file_data).unwrap(),
            fs::read(job.input["pdfPath"].as_str().unwrap()).unwrap()
        );

        let openai = json!({"baseUrl": "https://api.openai.com/v1", "model": "gpt-4o"});
        assert_eq!(
            pdf_input_mode(&openai),
            PdfInputMode::FileDataUrl,
            "the documented file part keeps the PDF data URL"
        );
        let deepseek = json!({"baseUrl": "https://api.deepseek.com/v1", "model": "deepseek-chat"});
        assert_eq!(pdf_input_mode(&deepseek), PdfInputMode::PageImages);
    }

    #[test]
    fn deepseek_pdf_capture_uses_page_images_instead_of_a_pdf_part() {
        let mut job = fake_candidate_job("https://api.deepseek.com/v1", "job-deepseek-dry-run");
        job.input["profile"]["model"] = json!("deepseek-chat");
        let requests_dir = job.root.join("dry-run").join("requests");
        DRY_RUN_REQUEST_CAPTURE.with(|capture| {
            *capture.borrow_mut() = Some(DryRunRequestCapture {
                requests_dir: requests_dir.clone(),
                call_index: 1,
                command_name: "generate_authoring_candidate".to_string(),
                request_index: 0,
            });
        });

        let result =
            run_openai_compatible_authoring_candidate_llm(&job.root, job.job_id, &job.input, None);
        DRY_RUN_REQUEST_CAPTURE.with(|capture| *capture.borrow_mut() = None);
        assert_eq!(result.unwrap_err(), "llm_dry_run_request_captured");

        let body_bytes = fs::read(requests_dir.join("request-000001-01.bin")).unwrap();
        let body: Value = serde_json::from_slice(&body_bytes).unwrap();
        let serialized = String::from_utf8(body_bytes).unwrap();
        assert!(serialized.contains("image_url"));
        assert!(!serialized.contains("file_data"));
        assert_eq!(body["messages"][1]["content"][0]["type"], "text");
    }

    #[test]
    fn candidate_retry_only_targets_missing_required_fields() {
        assert_eq!(
            candidate_missing_field_pointer("cloud_authoring_output_group_task_id_missing:2"),
            Some("/taskGroups/2/taskId".to_string())
        );
        assert_eq!(
            candidate_missing_field_pointer(
                "cloud_authoring_output_slot_field_missing:q-4:hostType"
            ),
            Some("/answerSlots/q-4/hostType".to_string())
        );
        assert!(candidate_missing_field_pointer("llm_json_parse_failed:bad").is_none());
        assert!(candidate_missing_field_pointer(
            "cloud_authoring_output_slot_reference_dangling:q1"
        )
        .is_none());
        // /taskGroups 与 /answerSlots 整体缺失或为空不是叶子字段缺失，不进补丁流程（返回 None
        // ⇒ 判定候选失败并整份重试），否则会让模型用「补丁」补一整组题目。
        assert!(
            candidate_missing_field_pointer("cloud_authoring_output_task_groups_missing").is_none()
        );
        assert!(
            candidate_missing_field_pointer("cloud_authoring_output_task_groups_empty").is_none()
        );
        assert!(
            candidate_missing_field_pointer("cloud_authoring_output_answer_slots_empty").is_none()
        );
    }

    #[test]
    fn candidate_supplements_fill_only_missing_paths() {
        let mut candidate = json!({"taskGroups": [{"taskId": "existing"}]});
        set_missing_candidate_pointer(
            &mut candidate,
            "/taskGroups/0/taskType",
            json!("completion"),
        )
        .expect("missing field can be filled");
        assert_eq!(candidate["taskGroups"][0]["taskType"], "completion");
        assert_eq!(
            set_missing_candidate_pointer(
                &mut candidate,
                "/taskGroups/0/taskId",
                json!("replacement")
            )
            .unwrap_err(),
            "cloud_authoring_patch_would_overwrite_value"
        );
    }

    #[test]
    fn candidate_repair_retains_partial_content_without_full_diagnostics() {
        let mut candidate =
            crate::llm_suggestions::authoring_candidate_output_contract("reading")["shape"].clone();
        candidate["taskGroups"][0]
            .as_object_mut()
            .unwrap()
            .remove("taskId");
        let (base_url, requests) = fake_llm_server(vec![
            FakeReply::Respond(200, chat_body(&candidate.to_string(), "stop")),
            FakeReply::Respond(
                200,
                chat_body(
                    &json!({"missingFields":{"/taskGroups/0/taskId":"repaired-task"}}).to_string(),
                    "stop",
                ),
            ),
        ]);
        let job = fake_candidate_job(&base_url, "job-operational-candidate-repair");
        let error = run_llm_gateway_with_diagnostics(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(
            candidate_missing_field_pointer(&error).as_deref(),
            Some("/taskGroups/0/taskId")
        );
        let partial = read_rejected_authoring_candidate(&job.root, job.job_id, &error)
            .unwrap()
            .expect("repair input must survive without diagnostics");
        assert_eq!(partial, candidate);
        let mut retry = job.input.clone();
        retry["repairMissingFields"] = json!(["/taskGroups/0/taskId"]);
        let supplement = run_llm_gateway_with_diagnostics(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &retry,
            None,
            false,
        )
        .unwrap();
        let repaired = merge_authoring_candidate_supplement(partial, supplement, &retry).unwrap();
        assert_eq!(repaired["taskGroups"][0]["taskId"], "repaired-task");
        assert_eq!(
            repaired["taskGroups"][0]["responseGroups"][0]["prompt"],
            candidate["taskGroups"][0]["responseGroups"][0]["prompt"]
        );
        assert_eq!(requests.try_iter().count(), 2);
        let cache = job_dir(&job.root, job.job_id).join("cache").join("llm");
        assert!(!cache.exists() || fs::read_dir(cache).unwrap().next().is_none());
    }

    #[test]
    fn candidate_retry_serialized_prefix_survives_dynamic_patch_tail() {
        let input = json!({
            "modality": "reading",
            "job": {"jobId": "job-a"},
            "sourceFile": {"fileId": "source-a"},
            "sourceParagraphs": {"paragraphMap": {}, "paragraphs": []},
            "localNodeTargets": {"taskGroups": []},
            "outputContract": {"shape": {"taskGroups": []}}
        });
        let (prefix, tail) = authoring_candidate_prompt_parts(&input);
        let mut patch_input = input.clone();
        patch_input["repairMissingFields"] = json!(["/taskGroups/0/taskId"]);
        let (patch_prefix, patch_tail) = authoring_candidate_prompt_parts(&patch_input);
        assert_eq!(prefix, patch_prefix);
        assert_ne!(tail, patch_tail);

        let evidence = vec![json!({
            "type": "image_url",
            "image_url": {"url": format!("data:image/png;base64,{}", "A".repeat(250_000))}
        })];
        let left = serde_json::to_vec(&json!({
            "model": "deepseek-chat",
            "temperature": 0,
            "max_tokens": 16384,
            "messages": ordered_llm_messages(&prefix, evidence.clone(), tail)
        }))
        .unwrap();
        let right = serde_json::to_vec(&json!({
            "model": "deepseek-chat",
            "temperature": 0,
            "max_tokens": 16384,
            "messages": ordered_llm_messages(&patch_prefix, evidence, patch_tail)
        }))
        .unwrap();
        let common = left
            .iter()
            .zip(&right)
            .take_while(|(left, right)| left == right)
            .count();
        assert!(common as f64 / right.len() as f64 >= 0.90);
    }

    fn cached_input_order(path: &Path) -> (u64, u64, String) {
        let filename = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        let (command, suffix) = filename
            .strip_suffix(".json")
            .unwrap_or(filename)
            .split_once("-input-")
            .unwrap_or(("", ""));
        let mut values = suffix
            .split('-')
            .filter_map(|value| value.parse::<u64>().ok());
        (
            values.next().unwrap_or(0),
            values.next().unwrap_or(0),
            command.to_string(),
        )
    }

    #[test]
    #[ignore = "invoke through scripts/llm-cost-dry-run.ps1 with a retained job directory"]
    fn dry_run_cached_job_requests() {
        let job_dir_path = PathBuf::from(
            std::env::var_os("PDF2TEST_LLM_DRY_RUN_JOB_DIR")
                .expect("PDF2TEST_LLM_DRY_RUN_JOB_DIR must point to a retained job"),
        );
        let requests_dir = PathBuf::from(
            std::env::var_os("PDF2TEST_LLM_DRY_RUN_OUTPUT_DIR")
                .expect("PDF2TEST_LLM_DRY_RUN_OUTPUT_DIR must be set"),
        );
        let job_id = job_dir_path
            .file_name()
            .and_then(|value| value.to_str())
            .expect("job directory name")
            .to_string();
        let jobs_dir = job_dir_path.parent().expect("job directory parent");
        let root = jobs_dir
            .parent()
            .expect("job directory must be under data/jobs");
        let cache_dir = job_dir_path.join("cache").join("llm");
        let mut inputs = fs::read_dir(&cache_dir)
            .expect("retained LLM input cache must exist")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains("-input-") && name.ends_with(".json"))
            })
            .collect::<Vec<_>>();
        inputs.sort_by_key(|path| cached_input_order(path));
        assert!(!inputs.is_empty(), "retained job has no LLM request inputs");
        fs::create_dir_all(&requests_dir).expect("create dry-run output directory");

        let mut call_index = 0u64;
        for path in &inputs {
            let (_, _, command_name) = cached_input_order(path);
            assert!(
                !command_name.is_empty(),
                "cached input filename has no command name"
            );
            let mut input: Value =
                serde_json::from_slice(&fs::read(path).expect("read redacted input cache"))
                    .expect("cached input must be JSON");
            assert!(
                input.get("apiKey").is_none(),
                "refusing an unredacted API key field"
            );
            if let Some(profile) = input.get_mut("profile").and_then(Value::as_object_mut) {
                if let Some(model) = std::env::var_os("PDF2TEST_LLM_DRY_RUN_MODEL") {
                    profile.insert(
                        "model".to_string(),
                        Value::String(model.to_string_lossy().into_owned()),
                    );
                }
                if let Some(base_url) = std::env::var_os("PDF2TEST_LLM_DRY_RUN_BASE_URL") {
                    profile.insert(
                        "baseUrl".to_string(),
                        Value::String(base_url.to_string_lossy().into_owned()),
                    );
                }
            }
            if command_name == "generate_authoring_candidate" {
                if let Some(previous_error) = input.get("repairNote").and_then(Value::as_str) {
                    let Some(pointer) = candidate_missing_field_pointer(previous_error) else {
                        continue;
                    };
                    input
                        .as_object_mut()
                        .expect("cached command input must be an object")
                        .remove("repairNote");
                    input["repairMissingFields"] = json!([pointer]);
                }
            }
            call_index = call_index.saturating_add(1);
            DRY_RUN_REQUEST_CAPTURE.with(|capture| {
                *capture.borrow_mut() = Some(DryRunRequestCapture {
                    requests_dir: requests_dir.clone(),
                    call_index,
                    command_name: command_name.clone(),
                    request_index: 0,
                });
            });
            let _ = dispatch_llm_command(root, &job_id, &command_name, &input, None);
            let captured = DRY_RUN_REQUEST_CAPTURE.with(|capture| {
                let mut slot = capture.borrow_mut();
                slot.take().map(|state| state.request_index).unwrap_or(0)
            });
            assert!(
                captured > 0,
                "cached gateway input did not produce a request body"
            );
        }
    }

    fn call_records(job: &FakeJob) -> Vec<Value> {
        fs::read_to_string(job_dir(&job.root, job.job_id).join("llm-calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    #[test]
    fn retained_usage_log_enforces_record_and_byte_limits() {
        let root = std::env::temp_dir().join(format!(
            "llm-usage-cap-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let job_id = "job-usage-cap";
        fs::create_dir_all(job_dir(&root, job_id)).unwrap();
        for index in 0..(RETAINED_LLM_CALL_RECORDS + 3) {
            append_retained_llm_usage_record(
                &root,
                job_id,
                &json!({"recordType": "llm_usage", "sequence": index}),
            )
            .unwrap();
        }
        let path = job_dir(&root, job_id).join("llm-usage.jsonl");
        let content = fs::read_to_string(&path).unwrap();
        let records = content
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(records.len(), RETAINED_LLM_CALL_RECORDS);
        assert_eq!(records.first().unwrap()["sequence"], json!(3));
        assert_eq!(
            records.last().unwrap()["sequence"],
            json!(RETAINED_LLM_CALL_RECORDS + 2)
        );
        assert!(fs::metadata(&path).unwrap().len() as usize <= RETAINED_LLM_CALL_LOG_BYTES);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn call_usage_is_saved_to_compact_retained_metrics() {
        let response = json!({
            "choices": [{"message": {"content": "not json"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 1200,
                "completion_tokens": 34,
                "total_tokens": 1234,
                "prompt_cache_hit_tokens": 1000,
                "prompt_cache_miss_tokens": 200
            }
        })
        .to_string();
        let (base_url, _) = fake_llm_server(vec![FakeReply::Respond(200, response)]);
        let job = fake_candidate_job(&base_url, "job-usage-metrics");
        let _ = run_llm_gateway(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
        );

        let path = job_dir(&job.root, job.job_id).join("llm-usage.jsonl");
        let content = fs::read_to_string(path).expect("durable usage log should exist");
        let record: Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
        assert_eq!(record["commandName"], json!("generate_authoring_candidate"));
        assert_eq!(record["stepIndex"], json!(1));
        assert_eq!(record["prompt_tokens"], json!(1200));
        assert_eq!(record["completion_tokens"], json!(34));
        assert_eq!(record["prompt_cache_hit_tokens"], json!(1000));
        assert_eq!(record["prompt_cache_miss_tokens"], json!(200));
        for segment in [
            "system",
            "rules",
            "tools",
            "source",
            "draft",
            "observations",
            "images",
        ] {
            assert!(
                record["segments"][segment].as_u64().is_some(),
                "missing {segment}: {record}"
            );
        }
        assert!(
            record["segments"]["promptText"].as_u64().unwrap_or(0)
                > record["segments"]["system"].as_u64().unwrap_or(0)
        );
        assert!(record["inputBytes"].as_u64().unwrap_or(0) > 0, "{record}");
        assert!(record["inputSummary"].is_object(), "{record}");
        assert!(record["outputSummary"].is_object(), "{record}");
    }

    #[test]
    fn nested_openai_cache_usage_is_normalized_for_budget_and_logs() {
        let normalized = normalized_usage_fields(&json!({
            "prompt_tokens": 2617,
            "completion_tokens": 1,
            "prompt_tokens_details": {"cached_tokens": 1200}
        }));
        assert_eq!(normalized["prompt_cache_hit_tokens"], json!(1200));
        assert_eq!(normalized["prompt_cache_miss_tokens"], json!(1417));
        assert_eq!(normalized["prompt_cache_miss_is_derived"], json!(true));

        let mut total = LlmTokenUsageTotal::default();
        total.record(&normalized);
        assert_eq!(total.cache_hit_tokens, 1200);
        assert_eq!(total.cache_miss_tokens, 1417);
        assert_eq!(total.unknown_cache_usage_calls, 0);
    }

    #[test]
    fn total_only_usage_allows_next_request_and_is_not_fabricated_as_prompt_usage() {
        let response = json!({
            "choices": [{"message": {"content": "not json"}, "finish_reason": "stop"}],
            "usage": {"total_tokens": 1200}
        })
        .to_string();
        let (base_url, requests) = fake_llm_server(vec![
            FakeReply::Respond(200, response.clone()),
            FakeReply::Respond(200, response),
        ]);
        let job = fake_candidate_job(&base_url, "job-total-only");
        for _ in 0..2 {
            let error = run_llm_gateway(
                &job.root,
                job.job_id,
                "generate_authoring_candidate",
                &job.input,
                None,
            )
            .unwrap_err();
            assert!(!error.starts_with("cloud_token_budget"), "{error}");
            requests
                .recv_timeout(Duration::from_secs(2))
                .expect("request must reach provider");
        }
        let summary = llm_usage_summary(&job.root, job.job_id).unwrap();
        assert_eq!(summary["totalTokens"], 2400);
        assert_eq!(summary["promptTokens"], 0);
        assert_eq!(summary["completionTokens"], 0);
        assert_eq!(summary["unattributedTokens"], 2400);
        assert_eq!(summary["usageAvailable"], true);
    }

    #[test]
    fn rejected_request_does_not_poison_the_following_request_budget() {
        let (base_url, requests) = fake_llm_server(vec![
            FakeReply::Respond(401, "invalid credentials".to_string()),
            FakeReply::Respond(
                200,
                json!({
                    "choices": [{"message": {"content": "not json"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 30, "completion_tokens": 5}
                })
                .to_string(),
            ),
        ]);
        let job = fake_candidate_job(&base_url, "job-rejected-usage");
        for prefix in ["llm_http_401", "llm_json_parse_failed"] {
            let error = run_llm_gateway(
                &job.root,
                job.job_id,
                "generate_authoring_candidate",
                &job.input,
                None,
            )
            .unwrap_err();
            assert!(error.starts_with(prefix), "{error}");
            requests.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let summary = llm_usage_summary(&job.root, job.job_id).unwrap();
        assert_eq!(summary["totalTokens"], 35);
        assert_eq!(summary["unknownUsageCalls"], 0);
        assert_eq!(summary["callCount"], 1);
    }

    #[test]
    fn uncertain_usage_no_longer_locks_the_budget_and_estimation_keeps_totals_visible() {
        let mut total = LlmTokenUsageTotal::default();
        total.record(&normalized_usage_fields(
            &json!({"prompt_tokens": 100, "total_tokens": 140}),
        ));
        total.record(&normalized_usage_fields(
            &json!({"prompt_tokens": 30, "completion_tokens": 10, "total_tokens": 20}),
        ));
        assert_eq!(total.total_tokens(), 180);
        assert_eq!(total.unknown_usage_calls, 0);
        // 软上限（cloud-direct §2.3）：用量未知不再锁死任务。
        total.record(&Value::Null);
        assert_eq!(total.unknown_usage_calls, 1);
        assert!(budget_block_reason(&total, 300_000).is_none());
        // 只有达到设置上限才停止后续请求。
        assert!(budget_block_reason(&total, 100)
            .unwrap()
            .starts_with("cloud_token_budget_exceeded"));
        // 按请求体估算记账：2xx 但无 usage 的调用得到可观测的估算值（约 4 字符/token）。
        let estimated = estimated_usage_fields(&LlmCallTrace {
            request_bytes: 40_000,
            raw_content: Some("x".repeat(400)),
            ..Default::default()
        });
        assert_eq!(estimated["prompt_tokens"], json!(10_000));
        assert_eq!(estimated["completion_tokens"], json!(100));
        assert_eq!(estimated["usageEstimated"], json!(true));
        total.record(&estimated);
        assert_eq!(total.total_tokens(), 180 + 10_100);
        // 记账语义不变：拒绝/连接失败不计，超时与坏响应仍计。
        let timed_out = LlmCallTrace {
            attempts: vec![json!({"httpStatus":200,"error":"llm_http_body_failed:timeout"})],
            ..Default::default()
        };
        assert!(should_account_usage(&timed_out));
        assert!(!should_account_usage(&LlmCallTrace::default()));
    }

    #[test]
    fn output_cap_uses_remaining_import_budget() {
        let response = json!({
            "choices": [{"message": {"content": "not json"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 100}
        })
        .to_string();
        let (base_url, requests) = fake_llm_server(vec![FakeReply::Respond(200, response)]);
        let job = fake_candidate_job(&base_url, "job-remaining-budget");
        fs::write(
            job_dir(&job.root, job.job_id).join(LLM_TOKEN_BUDGET_FILE),
            json!({"tokenBudget": 10_000}).to_string(),
        )
        .unwrap();
        write_llm_token_usage_total(
            &job.root,
            job.job_id,
            &LlmTokenUsageTotal {
                prompt_tokens: 8_000,
                completion_tokens: 1_500,
                ..Default::default()
            },
        )
        .unwrap();
        let _ = run_llm_gateway(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
        );
        let request = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(request.contains("\"max_tokens\":500"), "{request}");
    }

    #[test]
    fn import_budget_stops_after_the_call_that_reaches_it_and_exposes_totals() {
        let response = json!({
            "choices": [{"message": {"content": "not json"}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": 9_000,
                "completion_tokens": 2_000,
                "prompt_cache_hit_tokens": 8_000,
                "prompt_cache_miss_tokens": 1_000
            }
        })
        .to_string();
        let (base_url, requests) = fake_llm_server(vec![FakeReply::Respond(200, response)]);
        let mut job = fake_candidate_job(&base_url, "job-token-budget");
        job.input["profile"]["maxOutputTokens"] = json!(16_384);
        fs::write(
            job_dir(&job.root, job.job_id).join(LLM_TOKEN_BUDGET_FILE),
            json!({"tokenBudget": 10_000}).to_string(),
        )
        .unwrap();

        let _ = run_llm_gateway(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
        );
        let request = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("first request should reach the fake provider");
        assert!(request.contains("\"max_tokens\":10000"), "{request}");

        let error = run_llm_gateway(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
        )
        .expect_err("the next request must be stopped once usage reaches the budget");
        assert!(
            error.starts_with("cloud_token_budget_exceeded:11000:10000"),
            "{error}"
        );
        assert!(
            requests.try_recv().is_err(),
            "no second provider request is allowed"
        );

        let summary = llm_usage_summary(&job.root, job.job_id).unwrap();
        assert_eq!(summary["promptTokens"], json!(9_000));
        assert_eq!(summary["completionTokens"], json!(2_000));
        assert_eq!(summary["cacheHitTokens"], json!(8_000));
        assert_eq!(summary["totalTokens"], json!(11_000));
        assert_eq!(summary["budgetReached"], json!(true));
    }

    #[test]
    fn default_call_records_error_without_saving_full_request_or_reply() {
        let (base_url, _requests) = fake_llm_server(vec![FakeReply::Respond(
            200,
            chat_body("PRIVATE malformed reply {", "stop"),
        )]);
        let job = fake_candidate_job(&base_url, "job-compact-logs");
        assert!(run_llm_gateway_with_diagnostics(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
            false
        )
        .is_err());
        let cache = job_dir(&job.root, job.job_id).join("cache").join("llm");
        assert!(!cache.exists() || fs::read_dir(cache).unwrap().next().is_none());
        let record = call_records(&job).pop().unwrap();
        assert_eq!(record["ok"], false);
        assert_eq!(record["rejectedPath"], Value::Null);
        assert!(record["requestBytes"].as_u64().unwrap() > 0);
        assert!(!record.to_string().contains("PRIVATE malformed reply"));
        assert_eq!(
            error_for_call_record(
                "llm_http_json_failed:syntax:PRIVATE BODY",
                Some("PRIVATE BODY"),
                false
            ),
            "llm_http_json_failed:syntax:[reply omitted]"
        );
    }

    /// 真实事故：212 KB PDF 的整卷候选在 134 s / 144 s 以 `llm_timeout_budget_exhausted`
    /// 失败，而 profile 超时是 120 s。唯一能超出一个预算的路径是「直传 PDF 失败 →
    /// 页图回退拿一个全新预算」。超时说明服务端在算，换成页图只会再算一遍、再超一次。
    #[test]
    fn a_timeout_on_the_direct_pdf_request_never_triggers_the_image_fallback() {
        let (base_url, requests) = fake_llm_server(vec![
            FakeReply::Stall(Duration::from_secs(4)),
            FakeReply::Stall(Duration::from_secs(4)),
        ]);
        let job = fake_candidate_job(&base_url, "job-s1-stall");
        let started = Instant::now();
        let error = run_llm_gateway(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
        )
        .expect_err("停住的服务必须让调用失败");
        let elapsed = started.elapsed();
        thread::sleep(Duration::from_millis(600));
        let posts = requests.try_iter().count();
        assert_eq!(
            posts, 1,
            "超时后不得再发页图回退请求（实际 {posts} 次 POST）；错误：{error}"
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "一次调用不得超过一个超时预算太多：{elapsed:?}"
        );
        assert!(error.contains("timeout"), "错误必须如实说明是超时：{error}");

        let records = call_records(&job);
        let record = records.last().expect("必须留下调用记录");
        assert_eq!(record["ok"], json!(false));
        assert_eq!(
            record["error"].as_str(),
            Some(error.as_str()),
            "记录必须保留完整错误串：{record}"
        );
        assert!(
            record["requestBytes"].as_u64().unwrap_or(0) > 0,
            "记录必须有请求体字节数：{record}"
        );
        assert!(
            record["pdfBytes"].as_u64().unwrap_or(0) > 0,
            "记录必须有 PDF 字节数：{record}"
        );
        let attempts = record["attempts"]
            .as_array()
            .expect("记录必须列出每次 HTTP 尝试");
        assert_eq!(attempts.len(), 1, "{record}");
        assert!(
            attempts[0]["error"]
                .as_str()
                .unwrap_or("")
                .contains("llm_http_timeout"),
            "每次尝试必须带自己的错误：{record}"
        );
        assert_eq!(record["imageFallback"], json!(false), "{record}");
    }

    /// 回复解析不了时，原始回复必须落盘——否则「模型到底回了什么」事后永远无从得知。
    #[test]
    fn an_unparseable_reply_is_persisted_with_its_raw_content_and_usage() {
        let (base_url, _requests) = fake_llm_server(vec![FakeReply::Respond(
            200,
            chat_body("Sure! Here is the draft: {not json", "stop"),
        )]);
        let job = fake_candidate_job(&base_url, "job-s1-garbage");
        let error = run_llm_gateway_with_diagnostics(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
            true,
        )
        .expect_err("无法解析的回复必须失败");
        assert!(error.starts_with("llm_json_parse_failed"), "{error}");

        let cache = job_dir(&job.root, job.job_id).join("cache").join("llm");
        let rejected = fs::read_dir(&cache)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name.starts_with("generate_authoring_candidate-rejected-"))
                    .unwrap_or(false)
            })
            .expect("被拒回复必须落盘为 <command>-rejected-<stamp>.json");
        let saved: Value = serde_json::from_str(&fs::read_to_string(rejected).unwrap()).unwrap();
        assert_eq!(
            saved["rawContent"].as_str(),
            Some("Sure! Here is the draft: {not json")
        );
        assert_eq!(saved["error"].as_str(), Some(error.as_str()));
        assert_eq!(saved["usage"]["total_tokens"], json!(1234));

        let record = call_records(&job).pop().unwrap();
        assert_eq!(record["usage"]["total_tokens"], json!(1234), "{record}");
        assert_eq!(record["finishReason"].as_str(), Some("stop"), "{record}");
        assert_eq!(record["httpStatus"], json!(200), "{record}");
        assert!(record["rejectedPath"].as_str().is_some(), "{record}");
    }

    /// `finish_reason = length` 是截断，不是「模型写了坏 JSON」。两者的处理完全不同。
    #[test]
    fn a_length_finish_reason_is_reported_as_truncation_not_a_parse_failure() {
        let (base_url, _requests) = fake_llm_server(vec![FakeReply::Respond(
            200,
            chat_body("{\"taskGroups\":[{\"taskId\":\"cloud-tg-1\"", "length"),
        )]);
        let job = fake_candidate_job(&base_url, "job-s1-truncated");
        let error = run_llm_gateway(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
        )
        .expect_err("被截断的回复必须失败");
        assert!(error.starts_with("llm_output_truncated"), "{error}");
        let record = call_records(&job).pop().unwrap();
        assert_eq!(record["errorClass"].as_str(), Some("llm_output_truncated"));
    }

    /// 请求体必须带输出上限：否则截断时既不知道上限是多少，也无法与 finish_reason 对账。
    #[test]
    fn every_request_carries_an_output_token_budget() {
        let (base_url, requests) =
            fake_llm_server(vec![FakeReply::Respond(200, chat_body("{}", "stop"))]);
        let job = fake_candidate_job(&base_url, "job-s1-max-tokens");
        let _ = run_llm_gateway(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
        );
        let request = requests.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(request.contains("\"max_tokens\":"), "请求体缺少 max_tokens");
    }

    #[test]
    fn deepseek_transcription_reserves_output_for_json_and_review_retains_low_thinking() {
        let profile = json!({"baseUrl":"https://api.deepseek.com/v1","model":"deepseek-flash"});
        let mut transcription = json!({"max_tokens":16384});
        apply_provider_task_defaults(&profile, &mut transcription, "generate_authoring_candidate");
        assert_eq!(transcription["thinking"], json!({"type":"disabled"}));
        assert_eq!(transcription["max_tokens"], 16384);
        let mut review = json!({});
        apply_provider_task_defaults(&profile, &mut review, "repair_authoring_step");
        assert_eq!(review["reasoning_effort"], "low");
        assert!(review.get("thinking").is_none());
        let mut explicit = json!({"thinking":{"type":"enabled"},"reasoning_effort":"high"});
        apply_provider_task_defaults(&profile, &mut explicit, "generate_authoring_candidate");
        assert_eq!(explicit["thinking"]["type"], "enabled");
        let mut proxy = json!({});
        apply_provider_task_defaults(
            &json!({"baseUrl":"https://api.deepseek.com.example/v1","model":"deepseek-flash"}),
            &mut proxy,
            "generate_authoring_candidate",
        );
        assert_eq!(proxy, json!({}));
    }

    #[test]
    fn answer_evidence_uses_original_pages_not_attachment_ordinals() {
        let input = json!({"pages":[{"pageIndex":5},{"pageIndex":6}],"repairNote":"page 1 was not supplied"});
        let prompt = vision_answer_prompt(&input);
        assert!(prompt.contains("[5, 6]"));
        assert!(prompt.contains("NOT the attachment order"));
        assert!(prompt.contains("page 1 was not supplied"));
        assert!(validate_vision_answer_source_pages(
            &json!({"evidence":[{"pageIndex":1}]}),
            &input
        )
        .unwrap_err()
        .starts_with("vision_answer_evidence_page_not_supplied"));
        validate_vision_answer_source_pages(
            &json!({"evidence":[{"pageIndex":5},{"pageIndex":6}]}),
            &input,
        )
        .unwrap();
    }

    /// 非超时的直传失败（供应商不收 PDF 附件）仍然回退到页图；回退也失败时，
    /// 直传的错误不得被吞掉。
    #[test]
    fn a_failed_image_fallback_keeps_the_direct_pdf_error() {
        let (base_url, requests) = fake_llm_server(vec![
            FakeReply::Respond(400, "{\"error\":\"file parts unsupported\"}".to_string()),
            FakeReply::Respond(400, "{\"error\":\"image too small\"}".to_string()),
        ]);
        let job = fake_candidate_job(&base_url, "job-s1-fallback");
        let error = run_llm_gateway(
            &job.root,
            job.job_id,
            "generate_authoring_candidate",
            &job.input,
            None,
        )
        .expect_err("两条都失败");
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            requests.try_iter().count(),
            2,
            "400 应当触发且只触发一次页图回退"
        );
        assert!(error.contains("image too small"), "{error}");
        assert!(
            error.contains("file parts unsupported"),
            "直传 PDF 的错误被吞掉了：{error}"
        );
        let record = call_records(&job).pop().unwrap();
        assert_eq!(record["imageFallback"], json!(true), "{record}");
        assert_eq!(record["imageCount"], json!(1), "{record}");
        assert_eq!(
            record["attempts"].as_array().map(Vec::len),
            Some(2),
            "{record}"
        );
    }

    /// Settings 允许 600000 ms，网关却静默夹到 300 s：用户设的值必须真的生效。
    #[test]
    fn the_timeout_clamp_matches_the_settings_maximum() {
        assert_eq!(
            llm_timeout(&json!({"timeoutMs": 600_000}), 60_000),
            Duration::from_millis(600_000)
        );
        assert_eq!(
            llm_timeout(&json!({"timeoutMs": 900_000}), 60_000),
            Duration::from_millis(600_000)
        );
    }

    // ── S2：prompt 与校验器对齐 + 模态钩子 ────────────────────────────────

    /// 取出 prompt 正文里声明的形状示例（`marker` 之后的第一个 JSON 对象）。
    /// 测的是**真正发给模型的文字**，不是另一份手抄。
    fn declared_shape(prompt: &str, marker: &str) -> Value {
        let start = prompt
            .find(marker)
            .unwrap_or_else(|| panic!("prompt 缺少形状声明 `{marker}`：{prompt}"))
            + marker.len();
        let offset = start
            + prompt[start..]
                .find('{')
                .expect("形状声明后必须跟一个 JSON 对象");
        let end = balanced_json_end(prompt, offset).expect("形状示例必须是闭合的 JSON");
        serde_json::from_str(&prompt[offset..end]).unwrap_or_else(|error| {
            panic!("形状示例必须是合法 JSON：{error}：{}", &prompt[offset..end])
        })
    }

    fn candidate_identity(
        modality: &'static str,
    ) -> crate::reconcile::candidate::CloudAuthoringIdentity<'static> {
        crate::reconcile::candidate::CloudAuthoringIdentity {
            job_id: "job-shape",
            item_id: "job-shape",
            batch_id: "batch-shape",
            source_file_id: "the source fileId you were given",
            source_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            base_edit_version: 1,
            generated_at: "2026-09-21T00:00:00Z",
            exam: json!({
                "examId": "job-shape",
                "title": "Shape",
                "language": "en",
                "tags": [],
                "sourceFiles": [{"sourceFileId": "src-1", "role": "question_paper"}]
            }),
            modality,
            source_document_id: "job-shape-document",
            extraction_mode: "pdf_native",
        }
    }

    fn finalize_candidate(output: &Value, modality: &'static str) -> CommandResult<()> {
        let identity = candidate_identity(modality);
        let normalized =
            crate::reconcile::candidate::normalize_cloud_authoring(&identity, None, output)?;
        crate::reconcile::candidate::cloud_authoring_candidate_from_normalized(
            &identity, normalized,
        )
        .map(|_| ())
    }

    /// 每一个写给模型看的形状示例，都必须能通过**它自己的**校验器。
    ///
    /// 形状示例就是模型的范本：范本本身过不了校验，照做的模型必然被拒。候选还要再过
    /// 一道 finalize（标准化 + serde），因为那才是它真正落地的地方。
    #[test]
    fn every_declared_output_shape_passes_its_own_validator() {
        let profile = json!({"model": "fake"});
        let payload = json!({});

        let mut group =
            declared_shape(&llm_prompt(&json!({}), "extract_group"), "with this shape:");
        validate_llm_suggestion_output(&mut group, "extract_group", &profile, &payload)
            .expect("group prompt 的形状示例必须通过校验");

        let mut vision = declared_shape(&vision_prompt(&json!({})), "with shape");
        validate_vision_transcription_output(&mut vision, &profile, &payload)
            .expect("vision prompt 的形状示例必须通过校验");

        let mut vision_answer =
            declared_shape(&vision_answer_prompt(&json!({})), "with this shape:");
        validate_vision_answer_output(&mut vision_answer, &profile, &payload)
            .expect("vision answer prompt 的形状示例必须通过校验");
        let mut vision_answer_contract =
            crate::llm_suggestions::vision_answer_output_contract()["shape"].clone();
        validate_vision_answer_output(&mut vision_answer_contract, &profile, &payload)
            .expect("vision answer outputContract.shape 必须通过校验");

        let mut outline = declared_shape(&cloud_outline_prompt(&json!({})), "with this shape:");
        validate_cloud_outline_output(&mut outline, &profile, &payload)
            .expect("outline prompt 的形状示例必须通过校验");
        let mut outline_contract =
            crate::llm_suggestions::cloud_outline_output_contract()["shape"].clone();
        validate_cloud_outline_output(&mut outline_contract, &profile, &payload)
            .expect("outline outputContract.shape 必须通过校验");

        let mut repair = declared_shape(&repair_step_prompt(&json!({})), "exactly one object");
        validate_repair_step_output(&mut repair).expect("repair prompt 的形状示例必须通过校验");

        for modality in ["reading", "listening"] {
            let shape = crate::llm_suggestions::authoring_candidate_output_contract(modality)
                ["shape"]
                .clone();
            let mut validated = shape.clone();
            validate_authoring_candidate_output(&mut validated, modality)
                .unwrap_or_else(|error| panic!("{modality} 候选形状示例必须通过校验：{error}"));
            finalize_candidate(
                &shape,
                if modality == "reading" {
                    "reading"
                } else {
                    "listening"
                },
            )
            .unwrap_or_else(|error| panic!("{modality} 候选形状示例必须能 finalize：{error}"));
        }
    }

    /// 正文（passage）是候选里最大的一块输出，却从来没有人比较或读取它：
    /// 输出契约不再要求它，finalize 也不依赖它。
    #[test]
    fn the_candidate_contract_no_longer_asks_for_the_passage() {
        for modality in ["reading", "listening"] {
            let contract = crate::llm_suggestions::authoring_candidate_output_contract(modality);
            assert!(
                contract["shape"].get("passage").is_none(),
                "{modality}: {contract}"
            );
            let text = contract.to_string();
            assert!(
                !text.contains("passage.content"),
                "{modality} 契约规则仍在要求转写正文：{text}"
            );
        }
    }

    /// 候选校验器必须覆盖 serde 在 finalize 时要求的每一个字段：
    /// 否则缺字段的回复通过网关、在 finalize 才失败，而那里没有受约束重试。
    #[test]
    fn candidate_validator_rejects_everything_finalize_would_reject() {
        let base =
            crate::llm_suggestions::authoring_candidate_output_contract("reading")["shape"].clone();
        let slot_key = base["answerSlots"]
            .as_object()
            .and_then(|slots| slots.keys().next().cloned())
            .expect("形状示例必须有答案槽");
        let slot = format!("/answerSlots/{slot_key}");
        let key = format!("/answerKey/{slot_key}");
        let removals = [
            "/taskGroups/0/responseGroups/0/kind".to_string(),
            "/taskGroups/0/responseGroups/0/cardinality".to_string(),
            "/taskGroups/0/responseGroups/0/assignment".to_string(),
            "/taskGroups/0/responseGroups/0/scoringPolicy".to_string(),
            "/taskGroups/0/responseGroups/0/duplicatePolicy".to_string(),
            "/taskGroups/0/responseGroups/0/allowOptionReuse".to_string(),
            "/taskGroups/0/displayRange/end".to_string(),
            "/taskGroups/0/optionBank/allowReuse".to_string(),
            "/taskGroups/0/optionBank/options/0/label".to_string(),
            "/taskGroups/0/instructions/0/type".to_string(),
            "/taskGroups/0/instructions/0/id".to_string(),
            format!("{slot}/displayLabel"),
            format!("{slot}/hostType"),
            format!("{slot}/interaction"),
            format!("{slot}/participation"),
            format!("{slot}/confidence"),
            format!("{key}/assignment"),
            "/unresolvedRegions/0/reason".to_string(),
            "/unresolvedRegions/0/detail".to_string(),
        ];
        for pointer in removals {
            let mut output = base.clone();
            // Bank-specific negative cases use a bank task; the single-choice
            // model example correctly keeps its options on the response group.
            if pointer.contains("/optionBank/") {
                output["taskGroups"][0]["taskType"] = json!("matching_features");
                output["taskGroups"][0]["optionBank"] = json!({
                    "optionBankId":"bank", "scope":"task_group", "allowReuse":false,
                    "options":base["taskGroups"][0]["responseGroups"][0]["options"].clone()
                });
                output["taskGroups"][0]["responseGroups"][0]["optionBankRef"] = json!("bank");
            }
            let (parent, field) = pointer.rsplit_once('/').unwrap();
            let removed = output
                .pointer_mut(parent)
                .and_then(Value::as_object_mut)
                .and_then(|object| object.remove(field));
            assert!(removed.is_some(), "测试前提：形状示例里应有 {pointer}");
            assert!(
                finalize_candidate(&output, "reading").is_err(),
                "测试前提：缺 {pointer} 时 finalize 应当失败"
            );
            let error = validate_authoring_candidate_output(&mut output, "reading")
                .expect_err(&format!("缺 {pointer} 必须在网关校验时就被拒"));
            assert!(
                error.starts_with("cloud_authoring_output_"),
                "{pointer}: {error}"
            );
        }

        let replacements = [
            ("/taskGroups/0/taskType", json!("note_completion_questions")),
            ("/taskGroups/0/displayRange", json!({"kind": "set"})),
            ("/taskGroups/0/responseGroups/0/kind", json!("radio")),
            (
                "/taskGroups/0/responseGroups/0/cardinality",
                json!({"min": 1}),
            ),
        ];
        for (pointer, value) in replacements {
            let mut output = base.clone();
            *output.pointer_mut(pointer).unwrap() = value.clone();
            let error = validate_authoring_candidate_output(&mut output, "reading")
                .expect_err(&format!("{pointer}={value} 必须被拒"));
            assert!(
                error.starts_with("cloud_authoring_output_"),
                "{pointer}: {error}"
            );
        }
        let mut output = base.clone();
        output["answerSlots"][&slot_key]["interaction"] = json!("button");
        assert!(validate_authoring_candidate_output(&mut output, "reading").is_err());
        let mut output = base.clone();
        output["answerKey"][&slot_key] = json!({"kind": "text", "values": []});
        assert!(validate_authoring_candidate_output(&mut output, "reading").is_err());
    }

    /// prompt 里写「可选」「已知时」「引用不到就降低置信度」，校验器却把它们当必填——
    /// 照 prompt 做的模型会被拒。prompt 必须说出校验器真正的要求。
    #[test]
    fn prompts_state_what_their_validators_require() {
        let outline = cloud_outline_prompt(&json!({}));
        assert!(
            !outline.contains("when known"),
            "layoutHint 是必填，不是「已知时」：{outline}"
        );
        assert!(
            !outline.contains("lower that group confidence"),
            "引用是必填，不能用降低置信度代替：{outline}"
        );
        assert!(outline.contains("notesText"), "{outline}");
        let contract = crate::llm_suggestions::cloud_outline_output_contract().to_string();
        assert!(
            !contract.contains("Optional notes"),
            "notesText 是必填：{contract}"
        );
        assert!(!contract.contains("lower group confidence"), "{contract}");

        let vision_answer = vision_answer_prompt(&json!({}));
        assert!(
            !vision_answer.contains("return no answers and explain it in warnings"),
            "空答案会被校验器拒绝，prompt 不能把它当成合法输出：{vision_answer}"
        );

        let group = llm_prompt(&json!({}), "extract_group");
        let item = declared_shape(&group, "Each questions[] item has this shape:");
        assert!(item.get("id").is_some(), "{group}");
    }

    /// 校验器要求的**顶层信封键**必须写在 prompt 正文里（不只在 outputContract 里）。
    #[test]
    fn candidate_vision_and_group_prompts_declare_their_envelope_keys() {
        for modality in ["reading", "listening"] {
            let prompt = authoring_candidate_prompt(&json!({"modality": modality}));
            for key in ["\"taskGroups\"", "\"answerSlots\"", "\"answerKey\""] {
                assert!(
                    prompt.contains(key),
                    "{modality} 候选 prompt 缺少 {key}：{prompt}"
                );
            }
        }
        assert!(vision_prompt(&json!({})).contains("\"text\""));
        let vision_answer = vision_answer_prompt(&json!({}));
        assert!(vision_answer.contains("\"answers\"") && vision_answer.contains("\"evidence\""));
        let group = llm_prompt(&json!({}), "extract_group");
        for key in ["\"kind\"", "\"questions\"", "\"evidence\""] {
            assert!(group.contains(key), "group prompt 缺少 {key}");
        }
    }

    #[test]
    fn candidate_contract_covers_presentation_rules_and_source_paragraph_targets() {
        let contract = crate::llm_suggestions::authoring_candidate_output_contract("reading");
        assert_eq!(
            contract["enums"]["optionBank.scope"],
            json!(["task_group", "document"])
        );
        let rules = crate::schema::task_presentation::rules_prompt_table();
        assert!(contract["taskPresentationRules"]
            .as_str()
            .unwrap()
            .contains(&rules));

        let examples = &contract["presentationExamples"];
        assert!(examples["tfng"]["taskGroup"].get("optionBank").is_none());
        assert_eq!(
            examples["tfng"]["answerSlot"]["constraints"]["acceptedOptionLabels"],
            json!(["TRUE", "FALSE", "NOT GIVEN"])
        );
        assert_eq!(
            examples["headings"]["answerSlot"]["hostType"],
            "passage_paragraph"
        );
        assert_eq!(
            examples["headings"]["answerSlot"]["interaction"],
            "dragdrop"
        );
        assert_eq!(
            examples["headings"]["taskGroup"]["optionBank"]["options"][0]["label"],
            "i"
        );
        assert_eq!(
            examples["summaryWordBank"]["answerSlot"]["hostType"],
            "paragraph"
        );
        assert_eq!(
            examples["summaryWordBank"]["answerSlot"]["interaction"],
            "dragdrop"
        );
        assert_eq!(
            examples["chooseTwo"]["responseGroup"]["assignment"],
            "unordered_set"
        );

        let prompt = authoring_candidate_prompt(&json!({
            "modality": "reading",
            "sourceParagraphs": {
                "paragraphMap": {"A": "local-passage-a"},
                "paragraphs": [{"label": "A", "nodeId": "local-passage-a"}]
            },
            "localNodeTargets": {"taskGroups": [{
                "taskId": "local-task-id",
                "questionPrompts": [{
                    "responseGroupId": "local-question-group-id",
                    "questionNumbers": [1],
                    "promptNodes": [{"type": "text", "nodeId": "local-question-text-id"}]
                }]
            }]}
        }));
        assert!(prompt.contains("local-passage-a"), "{prompt}");
        assert!(prompt.contains("local-task-id"), "{prompt}");
        assert!(prompt.contains("local-question-group-id"), "{prompt}");
        assert!(prompt.contains("local-question-text-id"), "{prompt}");
        assert!(prompt.contains("Paragraph A"), "{prompt}");
        assert!(prompt.contains("hostNodeId"), "{prompt}");
        assert!(prompt.contains("TRUE / FALSE / NOT GIVEN"), "{prompt}");
        assert!(prompt.contains("unordered_set"), "{prompt}");

        let repair = repair_step_prompt(&json!({"draft": {}, "observations": []}));
        assert!(
            repair.contains(&rules),
            "repair prompt must use the same generated table"
        );

        let vision = vision_answer_prompt(&json!({}));
        assert!(vision.contains("preserve lowercase Roman labels such as i, iv, and viii"));
        let legacy_gateway = include_str!("../../sidecars/llm-gateway/gateway.mjs");
        assert!(
            legacy_gateway.contains("preserve lowercase Roman numeral labels exactly as printed"),
            "the V1 sidecar answer prompt must keep Roman labels case-preserving"
        );
    }

    #[test]
    fn candidate_host_node_references_must_resolve() {
        let mut output =
            crate::llm_suggestions::authoring_candidate_output_contract("reading")["shape"].clone();
        output["answerSlots"]["cloud-q1"]["hostNodeId"] = json!("missing-from-output");
        let error = validate_authoring_candidate_output(&mut output, "reading")
            .expect_err("hostNodeId not defined by the candidate must be rejected");
        assert!(error.contains("host_node"), "{error}");
    }

    #[test]
    fn heading_candidate_host_must_match_a_supplied_paragraph_map_entry() {
        let mut output =
            crate::llm_suggestions::authoring_candidate_output_contract("reading")["shape"].clone();
        output["answerSlots"]["cloud-q1"]["hostNodeId"] = json!("local-passage-A");
        output["answerSlots"]["cloud-q1"]["hostType"] = json!("passage_paragraph");
        output["answerSlots"]["cloud-q1"]["interaction"] = json!("dragdrop");
        let source_paragraphs = json!({
            "paragraphMap": {"A": "local-passage-A"},
            "paragraphs": [{"label": "A", "nodeId": "local-passage-A"}]
        });
        validate_authoring_candidate_output_with_source_paragraphs(
            &mut output,
            "reading",
            Some(&source_paragraphs),
        )
        .expect("existing local paragraph IDs are allowed for passage hosts");

        output["answerSlots"]["cloud-q1"]["hostNodeId"] = json!("fabricated-passage");
        let error = validate_authoring_candidate_output_with_source_paragraphs(
            &mut output,
            "reading",
            Some(&source_paragraphs),
        )
        .expect_err("an invented or unmapped passage host must be rejected");
        assert!(error.contains("passage_host_node_unknown"), "{error}");
    }

    /// 模态钩子：listening 候选 / 修复用 Listening 的措辞与部分结构，reading 保持原样。
    #[test]
    fn candidate_and_repair_prompts_follow_the_modality() {
        let reading = authoring_candidate_prompt(&json!({"modality": "reading"}));
        assert!(reading.contains("IELTS Reading"), "{reading}");
        let default = authoring_candidate_prompt(&json!({}));
        assert!(default.contains("IELTS Reading"), "缺省模态必须是 reading");
        let listening = authoring_candidate_prompt(&json!({"modality": "listening"}));
        assert!(listening.contains("IELTS Listening"), "{listening}");
        assert!(!listening.contains("IELTS Reading"), "{listening}");
        assert!(
            listening.contains("Part"),
            "listening 候选必须按 Part 组织：{listening}"
        );

        let repair = repair_step_prompt(&json!({"modality": "listening"}));
        assert!(repair.contains("IELTS Listening") && !repair.contains("IELTS Reading"));
        assert!(repair_step_prompt(&json!({})).contains("IELTS Reading"));

        let contract = crate::llm_suggestions::authoring_candidate_output_contract("listening");
        assert!(
            contract["shape"].get("listeningParts").is_some(),
            "{contract}"
        );
        let mut dangling = contract["shape"].clone();
        dangling["listeningParts"][0]["taskIds"] = json!(["cloud-tg-404"]);
        let error = validate_authoring_candidate_output(&mut dangling, "listening")
            .expect_err("listeningParts 引用不存在的题组必须被拒");
        assert!(error.contains("listening_part"), "{error}");
    }

    /// 修复 prompt 只给模型它需要的东西：不带 profile（baseUrl/model/timeout）、
    /// 不带本机绝对路径、不把 DOCX 原文在 JSON 里再塞一遍。
    #[test]
    fn the_repair_prompt_carries_no_profile_path_or_duplicated_source_text() {
        let input = json!({
            "mode": "repair_authoring_step",
            "profile": {"baseUrl": "https://gateway.example/v1", "model": "secret-model-name", "timeoutMs": 120000},
            "apiKey": "sk-should-never-appear",
            "pdfPath": "C:\\Users\\someone\\AppData\\paper.pdf",
            "sourceText": "UNIQUE-SOURCE-TEXT-MARKER",
            "context": {"differences": [{"targetId": "q1"}]},
            "observations": []
        });
        let prompt = repair_step_prompt(&input);
        for forbidden in [
            "gateway.example",
            "secret-model-name",
            "sk-should-never-appear",
            "AppData",
            "UNIQUE-SOURCE-TEXT-MARKER",
            "timeoutMs",
        ] {
            assert!(
                !prompt.contains(forbidden),
                "修复 prompt 泄露了 {forbidden}：{prompt}"
            );
        }
        assert!(
            prompt.contains("\"differences\""),
            "上下文必须保留：{prompt}"
        );
        assert!(
            !prompt.contains("Content changes need evidence"),
            "校验器不强制证据，prompt 不能谎称必填"
        );
    }

    // ── S3：分块请求 ──────────────────────────────────────────────────────

    /// 分块请求的 prompt 必须把范围说清楚，校验器必须拒绝范围外的题号——
    /// 否则两块各自「顺手」识别了对方的题，合并时同一道题出现两次。
    #[test]
    fn a_chunk_request_is_scoped_to_its_questions_and_validated_against_them() {
        let input = json!({"modality": "reading", "chunk": {"label": "Questions 14-26", "questionNumbers": (14..=26).collect::<Vec<u32>>()}});
        let prompt = authoring_candidate_prompt(&input);
        assert!(
            prompt.contains("ONLY") && prompt.contains("Questions 14-26"),
            "{prompt}"
        );

        let shape =
            crate::llm_suggestions::authoring_candidate_output_contract("reading")["shape"].clone();
        // 形状示例是第 1 题：对 14-26 这一块来说在范围外。
        let mut outside = shape.clone();
        let error = validate_authoring_candidate_output_for_chunk(
            &mut outside,
            "reading",
            Some(&input["chunk"]),
        )
        .expect_err("范围外的题号必须被拒");
        assert!(
            error.starts_with("cloud_authoring_output_slot_outside_chunk"),
            "{error}"
        );
        let mut unscoped = shape;
        validate_authoring_candidate_output_for_chunk(&mut unscoped, "reading", None)
            .expect("不分块时不做范围限制");
    }

    #[test]
    fn candidate_static_contract_precedes_chunk_and_job_data() {
        let prompt = authoring_candidate_prompt(&json!({
            "job": {"jobId": "job-changing-per-import"},
            "sourceFile": {"fileId": "source-changing-per-import"},
            "chunk": {"label": "Questions 14-26", "questionNumbers": [14, 26]},
            "outputContract": {"schema": "stable-contract"}
        }));
        let contract = prompt
            .find("Output contract JSON:")
            .expect("contract marker");
        let job = prompt.find("Job JSON:").expect("job marker");
        assert!(
            contract < job,
            "fixed contract must precede per-import ids: {prompt}"
        );
    }

    #[test]
    fn repair_rejection_feedback_is_at_the_variable_tail() {
        let prompt = repair_step_prompt(&json!({
            "repairNote": "DYNAMIC-REJECTION-MARKER",
            "context": {"taskIds": ["task-changing-per-packet"]},
            "observations": []
        }));
        let request_data = prompt.find("Input JSON:").expect("request data marker");
        let rejection = prompt
            .find("DYNAMIC-REJECTION-MARKER")
            .expect("rejection marker");
        assert!(
            request_data < rejection,
            "variable feedback must follow shared rules: {prompt}"
        );
    }

    #[test]
    fn candidate_and_repair_keep_source_before_per_call_data_in_stable_messages() {
        let candidate_a = json!({
            "modality": "reading",
            "job": {"jobId": "job-a"},
            "sourceFile": {"fileId": "source-a"},
            "sourceParagraphs": {"paragraphMap": {"A": "paragraph-a"}},
            "localNodeTargets": {"taskGroups": [{"taskId": "task-a"}]},
            "chunk": {"label": "Questions 1-5"},
            "repairNote": "candidate-rejection-a",
            "outputContract": {"shape": {"taskGroups": []}}
        });
        let candidate_b = json!({
            "modality": "reading",
            "job": {"jobId": "job-b"},
            "sourceFile": {"fileId": "source-b"},
            "sourceParagraphs": {"paragraphMap": {"B": "paragraph-b"}},
            "localNodeTargets": {"taskGroups": [{"taskId": "task-b"}]},
            "chunk": {"label": "Questions 6-10"},
            "repairNote": "candidate-rejection-b",
            "outputContract": {"shape": {"taskGroups": []}}
        });
        let (candidate_prefix_a, candidate_tail_a) = authoring_candidate_prompt_parts(&candidate_a);
        let (candidate_prefix_b, candidate_tail_b) = authoring_candidate_prompt_parts(&candidate_b);
        assert_eq!(candidate_prefix_a, candidate_prefix_b);
        assert_ne!(candidate_tail_a, candidate_tail_b);
        let candidate_messages_a = ordered_llm_messages(
            &candidate_prefix_a,
            vec![json!({"type": "text", "text": "ORIGINAL-SOURCE"})],
            candidate_tail_a,
        );
        let candidate_messages_b = ordered_llm_messages(
            &candidate_prefix_b,
            vec![json!({"type": "text", "text": "ORIGINAL-SOURCE"})],
            candidate_tail_b,
        );
        assert_eq!(candidate_messages_a[1], candidate_messages_b[1]);
        assert_ne!(candidate_messages_a[2], candidate_messages_b[2]);

        let repair_a = json!({
            "mode": "repair_authoring_step",
            "modality": "reading",
            "job": {"jobId": "job-a"},
            "sourceFile": {"fileId": "source-a"},
            "tools": crate::llm_suggestions::repair_tools_table("source-a"),
            "allowedOps": crate::cloud_repair::tools::MODEL_ALLOWED_OPS,
            "rules": ["same stable rule"],
            "context": {"contextMode": "packets", "taskIds": ["task-a"], "packetId": "packet-a"},
            "observations": [{"status": "ok"}],
            "repairNote": "repair-rejection-a"
        });
        let repair_b = json!({
            "mode": "repair_authoring_step",
            "modality": "reading",
            "job": {"jobId": "job-b"},
            "sourceFile": {"fileId": "source-b"},
            "tools": crate::llm_suggestions::repair_tools_table("source-b"),
            "allowedOps": crate::cloud_repair::tools::MODEL_ALLOWED_OPS,
            "rules": ["same stable rule"],
            "context": {"contextMode": "packets", "taskIds": ["task-b"], "packetId": "packet-b"},
            "observations": [{"status": "rejected"}],
            "repairNote": "repair-rejection-b"
        });
        let (repair_prefix_a, repair_tail_a) = repair_step_prompt_parts(&repair_a);
        let (repair_prefix_b, repair_tail_b) = repair_step_prompt_parts(&repair_b);
        assert_eq!(repair_prefix_a, repair_prefix_b);
        assert_ne!(repair_tail_a, repair_tail_b);
        assert!(repair_prefix_a.contains("SOURCE_FILE_ID_FROM_REQUEST_DATA"));
        let repair_messages_a = ordered_llm_messages(
            &repair_prefix_a,
            vec![json!({"type": "text", "text": "ORIGINAL-SOURCE"})],
            repair_tail_a,
        );
        let repair_messages_b = ordered_llm_messages(
            &repair_prefix_b,
            vec![json!({"type": "text", "text": "ORIGINAL-SOURCE"})],
            repair_tail_b,
        );
        assert_eq!(repair_messages_a[1], repair_messages_b[1]);
        assert_ne!(repair_messages_a[2], repair_messages_b[2]);
        assert_eq!(candidate_messages_a[0], repair_messages_a[0]);
    }
    #[test]
    fn compact_candidate_defaults_reach_the_real_finalizer() {
        for modality in ["reading", "listening"] {
            let mut candidate =
                crate::llm_suggestions::authoring_candidate_output_contract(modality)["shape"]
                    .clone();
            let response = candidate
                .pointer_mut("/taskGroups/0/responseGroups/0")
                .unwrap()
                .as_object_mut()
                .unwrap();
            for field in ["kind", "assignment", "cardinality", "allowOptionReuse"] {
                response.remove(field);
            }
            let slot = candidate
                .pointer_mut("/answerSlots/cloud-q1")
                .unwrap()
                .as_object_mut()
                .unwrap();
            for field in ["slotId", "displayLabel", "interaction"] {
                slot.remove(field);
            }
            validate_authoring_candidate_output_for_chunk(&mut candidate, modality, None).unwrap();
            assert_eq!(candidate["answerSlots"]["cloud-q1"]["interaction"], "radio");
            finalize_candidate(&candidate, modality).unwrap();
            let normalized = crate::reconcile::candidate::normalize_cloud_authoring(
                &candidate_identity(modality),
                None,
                &candidate,
            )
            .unwrap();
            let quality =
                crate::ielts_grammar::quality::evaluate_quality(&normalized.document, None);
            assert!(
                !quality["issues"].as_array().unwrap().iter().any(|issue| {
                    issue["code"].as_str() == Some("TASK_PRESENTATION_CONTRACT_MISMATCH")
                }),
                "the model example must pass the product presentation gate: {quality}"
            );
        }
    }

    #[test]
    fn candidate_defaults_do_not_guess_multi_select_reuse_or_source_content() {
        let mut candidate = json!({"taskGroups":[
            {"taskType":"multiple_choice","responseGroups":[{"slotIds":["q1"]}]},
            {"taskType":"matching_features","responseGroups":[{"slotIds":["q2"]}]},
            {"taskType":"summary_completion","optionBank":{"options":[]},"responseGroups":[{"slotIds":["q3"]}]}
        ], "answerSlots":{"q1":{"questionNumber":1,"displayLabel":"Example","interaction":"custom"},"q2":{"questionNumber":2},"q3":{"questionNumber":3}}});
        fill_candidate_structural_defaults(&mut candidate);
        assert!(candidate
            .pointer("/taskGroups/0/responseGroups/0/cardinality")
            .is_none());
        assert!(candidate
            .pointer("/taskGroups/1/responseGroups/0/allowOptionReuse")
            .is_none());
        assert_eq!(candidate["answerSlots"]["q1"]["displayLabel"], "Example");
        assert_eq!(candidate["answerSlots"]["q1"]["interaction"], "custom");
        assert_eq!(candidate["answerSlots"]["q3"]["interaction"], "dragdrop");
        assert!(candidate.get("answerKey").is_none());
        assert!(candidate["answerSlots"]["q2"].get("hostNodeId").is_none());
        assert!(candidate["answerSlots"]["q2"].get("confidence").is_none());
        // An explicit null is still rejected instead of silently repaired.
        let mut invalid =
            crate::llm_suggestions::authoring_candidate_output_contract("reading")["shape"].clone();
        invalid["taskGroups"][0]["responseGroups"][0]["kind"] = Value::Null;
        assert!(
            validate_authoring_candidate_output_for_chunk(&mut invalid, "reading", None).is_err()
        );
    }

    #[test]
    fn per_slot_matching_defaults_cardinality_for_a_shared_multi_question_response() {
        let mut candidate = json!({"taskGroups":[{"taskType":"matching_headings","responseGroups":[
            {"slotIds":["q14","q15"],"assignment":"per_slot"}
        ]}],"answerSlots":{}});
        fill_candidate_structural_defaults(&mut candidate);
        assert_eq!(
            candidate.pointer("/taskGroups/0/responseGroups/0/cardinality"),
            Some(&json!({"min":1,"max":1,"exact":1}))
        );
    }

    #[test]
    fn missing_flow_steps_are_a_targeted_content_patch_and_nested_steps_are_validated() {
        let mut nodes = json!([{"type":"flowchart","id":"flow"}]);
        let error = validate_candidate_nodes(nodes.as_array().unwrap(), "/taskGroups/0/stimulus")
            .unwrap_err();
        assert_eq!(
            candidate_missing_field_pointer(&error).as_deref(),
            Some("/taskGroups/0/stimulus/0/steps")
        );
        nodes[0]["steps"] = json!([{"type":"flow_step","id":"step","children":[{"type":"text"}]}]);
        let error = validate_candidate_nodes(nodes.as_array().unwrap(), "/taskGroups/0/stimulus")
            .unwrap_err();
        assert_eq!(
            candidate_missing_field_pointer(&error).as_deref(),
            Some("/taskGroups/0/stimulus/0/steps/0/children/0/id")
        );
    }

    #[test]
    fn repair_request_scopes_rules_and_tools_but_retains_safe_fallbacks() {
        let context = json!({"contextMode":"packets","comparisonMode":"adopted_cloud_vs_local_snapshot",
            "draftSlice":{"taskGroups":[{"taskType":"summary_completion"}]},
            "localSnapshotSlice":{"taskGroups":[{"taskType":"single_choice"}]}});
        let mut input = json!({"modality":"listening","context":context,
            "tools":crate::llm_suggestions::repair_tools_table("source-1"),
            "rules":crate::llm_suggestions::repair_tool_rules(&context)});
        let (prefix, tail) = repair_step_prompt_parts(&input);
        let messages = repair_llm_messages(&input, &prefix, vec![], tail);
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.contains("summary_completion | word_bank"));
        assert!(system.contains("single_choice"));
        assert!(!system.contains("matching_headings"));
        assert!(!prefix.contains("\"read_candidate\":"));
        assert!(!prefix.contains("\"read_passage\":"));
        for tool in [
            "read_source",
            "read_page_region",
            "read_draft",
            "apply_edits",
            "record_ruling",
            "report_insufficient_context",
            "finish_packet",
            "finish",
        ] {
            assert!(prefix.contains(&format!("\"{tool}\":")));
        }
        let mut other_type = input.clone();
        other_type["context"]["draftSlice"]["taskGroups"][0]["taskType"] = json!("short_answer");
        other_type["context"]["localSnapshotSlice"]["taskGroups"][0]["taskType"] =
            json!("short_answer");
        let (other_prefix, other_tail) = repair_step_prompt_parts(&other_type);
        assert_eq!(prefix, other_prefix);
        let other_messages = repair_llm_messages(&other_type, &other_prefix, vec![], other_tail);
        let marker = "Authoritative taskPresentationRules (shared by recognition and repair):";
        assert_eq!(
            system.split_once(marker).unwrap().0,
            other_messages[0]["content"]
                .as_str()
                .unwrap()
                .split_once(marker)
                .unwrap()
                .0
        );
        input["context"]["differences"] = json!([{"field":"taskType"}]);
        assert_eq!(
            repair_system_prompt(&input),
            shared_authoring_system_prompt()
        );
        input["context"]["differences"] = json!([]);
        input["context"]["blockingIssues"] = json!([{"code":"broken_structure"}]);
        assert_eq!(
            repair_system_prompt(&input),
            shared_authoring_system_prompt()
        );
        input["context"]["blockingIssues"] = json!([]);
        input["context"]["draftSlice"]["taskGroups"][0]["taskType"] = json!("unknown_type");
        assert_eq!(
            repair_system_prompt(&input),
            shared_authoring_system_prompt()
        );
    }

    #[test]
    fn candidate_chunk_omits_unrelated_local_hints_but_keeps_unknown_ranges() {
        let input = json!({"chunk":{"label":"Q1-2","questionNumbers":[1,2]},"localNodeTargets":{"taskGroups":[
            {"taskId":"in-scope","questionNumbers":[1,2],"questionPrompts":[{"questionNumbers":[1],"text":"inside"},{"questionNumbers":[9],"text":"outside-prompt"}]},
            {"taskId":"outside-group","questionNumbers":[9]},
            {"taskId":"unknown-range"}
        ]}});
        let (_, tail) = authoring_candidate_prompt_parts(&input);
        assert!(tail.contains("in-scope"));
        assert!(tail.contains("unknown-range"));
        assert!(!tail.contains("outside-group"));
        assert!(!tail.contains("outside-prompt"));
        assert_eq!(
            input["localNodeTargets"]["taskGroups"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn compact_batch_crosses_real_gateway_without_legacy_tool_contracts() {
        let reply = json!({"callId":"batch-1","tool":"submit_batch_decisions",
            "arguments":{"decisions":[{"targetType":"slot","targetId":"q1",
                "field":"prompt","choice":"Cloud","evidence":[
                    {"sourceFileId":"source-1","pageIndex":1,"quote":"Question 1"}]}]}});
        let (url, requests) = fake_llm_server(vec![FakeReply::Respond(
            200,
            chat_body(&reply.to_string(), "stop"),
        )]);
        let mut job = fake_candidate_job(&url, "job-compact-batch-gateway");
        job.input["reviewMode"] = json!("compact_batch");
        job.input["context"] = json!({"contextMode":"packets",
            "draftSlice":{"editVersion":1,"taskGroups":[{"taskType":"single_choice"}]},
            "sourceEvidence":{"regions":[]},"differences":[
                {"targetType":"slot","targetId":"q1","field":"prompt"}]});
        job.input["tools"] = crate::llm_suggestions::repair_tools_table("source-1");
        job.input["allowedOps"] = json!(crate::cloud_repair::tools::MODEL_ALLOWED_OPS);
        let parsed =
            run_openai_compatible_repair_step_llm(&job.root, job.job_id, &job.input, None).unwrap();
        assert_eq!(parsed["tool"], "submit_batch_decisions");
        let raw = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        let request: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        let text = request["messages"].to_string();
        assert!(text.contains("submit_batch_decisions"));
        assert!(!text.contains("\\\"read_draft\\\":"));
        assert!(!text.contains("matching_headings"));
        let chars: usize = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| match &message["content"] {
                Value::String(text) => text.chars().count(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .map(|text| text.chars().count())
                    .sum(),
                _ => 0,
            })
            .sum();
        println!("COMPACT_BATCH_GATEWAY_PROMPT chars={chars}");
        assert!(chars < 5000, "scoped compact prompt: {chars}");
    }

    #[test]
    fn compact_requests_accept_known_legacy_tools_for_controlled_fallback() {
        // The compact prompt is the default; existing tools keep their established
        // parser/argument validators for fallback and retained product workflows.
        for (tool, arguments) in [
            ("read_source", json!({"pageIndex":1})),
            ("apply_edits", json!({"baseVersion":1,"commands":[]})),
            ("finish_packet", json!({})),
        ] {
            let mut reply = json!({"callId":"fallback-1", "tool":tool, "arguments":arguments});
            validate_repair_step_output(&mut reply).unwrap();
        }
        let mut unknown = json!({"callId":"fallback-1", "tool":"invented_tool", "arguments":{}});
        assert!(validate_repair_step_output(&mut unknown).is_err());
    }

    #[test]
    fn compact_batch_prompt_does_not_repeat_legacy_tools_or_candidates() {
        let input = json!({"reviewMode":"compact_batch", "context":{"contextMode":"packets"},
            "tools":{"submit_batch_decisions":{"arguments":{"decisions":[]}},
                "read_draft":{"large":"LEGACY_READ_SCHEMA"}},
            "profile":{"apiKey":"SECRET"}, "pdfPath":"/private/paper.pdf",
            "allowedOps":["updateQuestionPrompt"]});
        let prompt = repair_step_prompt_content(&input);
        assert!(prompt.contains("Cloud") && prompt.contains("Unknown"));
        assert!(prompt.contains("historySummary") && prompt.contains("canonicalRef"));
        assert!(!prompt.contains("LEGACY_READ_SCHEMA") && !prompt.contains("SECRET"));
        assert!(!prompt.contains("/private/paper.pdf"));
        assert!(
            prompt.chars().count() < 3000,
            "compact prompt: {}",
            prompt.chars().count()
        );
        for choice in ["Cloud", "Local", "Unknown"] {
            validate_repair_tool_arguments("submit_batch_decisions", &json!({"decisions":[
                {"targetType":"task_group", "targetId":"tg1", "field":"taskType", "choice":choice}
            ]})).unwrap();
        }
        validate_repair_tool_arguments(
            "submit_batch_decisions",
            &json!({"decisions":[
                {"decisionId":"d1", "choice":"Cloud"}
            ]}),
        )
        .unwrap();
        assert!(validate_repair_tool_arguments(
            "submit_batch_decisions",
            &json!({"decisions":[
                {"targetType":"task_group", "targetId":"tg1", "field":"taskType", "choice":"Wrong"}
            ]})
        )
        .is_err());
        let mut a = input.clone();
        a["tools"]["submit_batch_decisions"]["arguments"]["evidence"] =
            json!([{"sourceFileId":"document-a", "pageIndex":1,"quote":"sample"}]);
        a["sourceFile"] = json!({"fileId":"document-a"});
        let mut b = a.clone();
        b["tools"]["submit_batch_decisions"]["arguments"]["evidence"][0]["sourceFileId"] =
            json!("document-b");
        b["sourceFile"]["fileId"] = json!("document-b");
        let (prefix_a, tail_a) = repair_step_prompt_parts(&a);
        let (prefix_b, tail_b) = repair_step_prompt_parts(&b);
        assert_eq!(
            prefix_a, prefix_b,
            "document identity must not fragment cached rules"
        );
        assert_ne!(tail_a, tail_b);
        let tail_json = tail_a.strip_prefix("Input JSON: ").unwrap();
        serde_json::from_str::<Value>(tail_json)
            .expect("full request tail must be one JSON object");
        a["repairNote"] = json!("previous reply rejected");
        a["inputFootprint"] = json!({"estimatedInputTokens":345});
        let (_, retry_tail) = repair_step_prompt_parts(&a);
        let retry_json: Value =
            serde_json::from_str(retry_tail.strip_prefix("Input JSON: ").unwrap()).unwrap();
        assert_eq!(retry_json["validationIssue"], "previous reply rejected");
        assert!(retry_json.get("inputFootprint").is_none());
        println!("COMPACT_REVIEW_PROMPT chars={}", prompt.chars().count());
    }

    #[test]
    fn optimized_prompt_footprint_has_no_duplicate_contract_examples() {
        let input = json!({"modality":"reading","outputContract":crate::llm_suggestions::authoring_candidate_output_contract("reading")});
        let (prefix, tail) = authoring_candidate_prompt_parts(&input);
        let candidate_chars = shared_authoring_system_prompt().chars().count()
            + prefix.chars().count()
            + tail.chars().count();
        assert!(!prefix.contains("presentationExamples"));
        assert!(
            candidate_chars < 15000,
            "candidate fixed prompt: {candidate_chars}"
        );
        let context = json!({"contextMode":"packets","comparisonMode":"adopted_cloud_vs_local_snapshot","draftSlice":{"editVersion":1,"taskGroups":[{"taskType":"single_choice"}]},"questionNumbers":[10]});
        let repair = json!({"modality":"reading","context":context,"tools":crate::llm_suggestions::repair_tools_table("source-1"),"rules":crate::llm_suggestions::repair_tool_rules(&context),"allowedOps":crate::cloud_repair::tools::MODEL_ALLOWED_OPS});
        let (prefix, tail) = repair_step_prompt_parts(&repair);
        let messages = repair_llm_messages(&repair, &prefix, vec![], tail);
        let repair_chars: usize = messages
            .iter()
            .map(|message| match &message["content"] {
                Value::String(text) => text.chars().count(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .map(|text| text.chars().count())
                    .sum(),
                _ => 0,
            })
            .sum();
        assert!(repair_chars < 15000, "repair fixed prompt: {repair_chars}");
        println!("OPTIMIZED_PROMPT_FOOTPRINT candidate_chars={candidate_chars} repair_chars={repair_chars}");
    }

    #[test]
    fn compact_candidate_crosses_the_gateway_and_repair_sends_the_scoped_request() {
        let mut candidate =
            crate::llm_suggestions::authoring_candidate_output_contract("reading")["shape"].clone();
        for field in ["kind", "assignment", "cardinality", "allowOptionReuse"] {
            candidate["taskGroups"][0]["responseGroups"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
        }
        for field in ["slotId", "displayLabel", "interaction"] {
            candidate["answerSlots"]["cloud-q1"]
                .as_object_mut()
                .unwrap()
                .remove(field);
        }
        let (url, requests) = fake_llm_server(vec![FakeReply::Respond(
            200,
            chat_body(&candidate.to_string(), "stop"),
        )]);
        let mut job = fake_candidate_job(&url, "job-compact-contract");
        job.input["outputContract"] =
            crate::llm_suggestions::authoring_candidate_output_contract("reading");
        let output =
            run_openai_compatible_authoring_candidate_llm(&job.root, job.job_id, &job.input, None)
                .unwrap();
        finalize_candidate(&output, "reading").unwrap();
        let raw = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        let request: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert!(!request["messages"]
            .to_string()
            .contains("presentationExamples"));

        let (url, requests) = fake_llm_server(vec![FakeReply::Respond(
            200,
            chat_body(
                r#"{"callId":"done","tool":"finish_packet","arguments":{"note":"checked","unresolved":[]}}"#,
                "stop",
            ),
        )]);
        job.input["profile"]["baseUrl"] = json!(url);
        let context = json!({"contextMode":"packets","comparisonMode":"adopted_cloud_vs_local_snapshot",
            "draftSlice":{"editVersion":1,"taskGroups":[{"taskType":"single_choice"}]}, "sourceEvidence":{"regions":[]}});
        job.input.as_object_mut().unwrap().remove("outputContract");
        job.input["context"] = context.clone();
        job.input["tools"] = crate::llm_suggestions::repair_tools_table("src-1");
        job.input["rules"] = crate::llm_suggestions::repair_tool_rules(&context);
        let result =
            run_openai_compatible_repair_step_llm(&job.root, job.job_id, &job.input, None).unwrap();
        assert_eq!(result["tool"], "finish_packet");
        let raw = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        let request: Value = serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        let system = request["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("single_choice"));
        assert!(!system.contains("matching_headings"));
        assert!(!request["messages"].to_string().contains("read_candidate"));
    }
    #[test]
    fn scoped_pdf_crosses_real_gateway_and_image_fallback_with_original_citations() {
        let source = include_bytes!("../../fixtures/parser/chunked-reading-evidence.pdf");
        let pages = pdf_extract::extract_text_from_mem_by_pages(source).unwrap();
        let plan = crate::reconcile::candidate::plan_candidate_chunks(&pages.join("\n"));
        let scopes = crate::candidate_evidence::plan_pages(&pages, &plan)
            .unwrap_or_else(|| panic!("Source page boundaries: {pages:?}; plan: {plan:?}"));
        assert_eq!(
            scopes,
            vec![
                vec![1, 2, 3, 4, 10],
                vec![3, 4, 5, 6, 7, 10],
                vec![6, 7, 8, 9, 10],
            ]
        );
        assert_eq!(
            scopes.iter().map(Vec::len).sum::<usize>(),
            16,
            "Numbered instructions previously inflated these three attachments to 20 pages"
        );
        let mut replies = Vec::new();
        for (index, chunk) in plan.iter().enumerate() {
            let mut output = crate::llm_suggestions::authoring_candidate_output_contract("reading")
                ["shape"]
                .clone();
            let number = chunk.question_numbers[0];
            output["answerSlots"]["cloud-q1"]["questionNumber"] = json!(number);
            output["answerSlots"]["cloud-q1"]["displayLabel"] = json!(number.to_string());
            output["taskGroups"][0]["displayRange"] =
                json!({"kind":"range","start":number,"end":number});
            output["answerPageEvidence"] = json!([{"questionNumber":number,"pageIndex":scopes[index].len(),"quote":format!("{number} B")}]);
            if index == 0 {
                replies.push(FakeReply::Respond(400, "file parts unsupported".into()));
            }
            replies.push(FakeReply::Respond(
                200,
                chat_body(&output.to_string(), "stop"),
            ));
        }
        let (url, requests) = fake_llm_server(replies);
        let mut job = fake_candidate_job(&url, "job-scoped-evidence");
        fs::write(job.input["pdfPath"].as_str().unwrap(), source).unwrap();
        job.input["outputContract"] =
            crate::llm_suggestions::authoring_candidate_output_contract("reading");
        let extraction = crate::pdf_geometry::render_pdf_pages_with_pdfium(
            job.job_id,
            Path::new(job.input["pdfPath"].as_str().unwrap()),
            &job.root.join("pages.json"),
            &job.root.join("images"),
            vec![],
        )
        .unwrap();
        job.input["pages"] = extraction["pages"].clone();
        let mut index = 0;
        let merged =
            crate::auto_pipeline::generate_candidate_by_chunks(&job.input, &plan, |request| {
                let scoped = crate::candidate_evidence::scope_input(
                    &job.root,
                    job.job_id,
                    request,
                    &scopes[index],
                    pages.len(),
                )
                .unwrap();
                index += 1;
                run_llm_gateway(
                    &job.root,
                    job.job_id,
                    "generate_authoring_candidate",
                    &scoped,
                    None,
                )
            })
            .unwrap();
        assert_eq!(merged["answerPageEvidence"].as_array().unwrap().len(), 3);
        assert!(merged["answerPageEvidence"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["pageIndex"] == 10));
        for (index, selected) in scopes.iter().enumerate() {
            let raw = requests.recv_timeout(Duration::from_secs(5)).unwrap();
            let request: Value =
                serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
            let encoded = request
                .pointer("/messages/1/content/1/file/file_data")
                .unwrap()
                .as_str()
                .unwrap()
                .strip_prefix("data:application/pdf;base64,")
                .unwrap();
            let bytes = general_purpose::STANDARD.decode(encoded).unwrap();
            let copied = pdf_extract::extract_text_from_mem_by_pages(&bytes).unwrap();
            assert_eq!(copied.len(), selected.len());
            for (text, page) in copied.iter().zip(selected) {
                assert_eq!(text.trim(), pages[*page as usize - 1].trim());
            }
            if index == 0 {
                let raw = requests.recv_timeout(Duration::from_secs(5)).unwrap();
                let fallback: Value =
                    serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
                let parts = fallback["messages"][1]["content"].as_array().unwrap();
                assert_eq!(
                    parts
                        .iter()
                        .filter(|part| part["type"] == "image_url")
                        .count(),
                    selected.len()
                );
                assert!(!parts.iter().any(|part| part["type"] == "file"));
            }
        }
        let records =
            fs::read_to_string(job_dir(&job.root, job.job_id).join("llm-usage.jsonl")).unwrap();
        for (record, selected) in records.lines().zip(&scopes) {
            let record: Value = serde_json::from_str(record).unwrap();
            assert_eq!(record["sourcePagesIncluded"], json!(selected));
            assert_eq!(record["sourcePageCount"], 10);
        }
        // Retain copied pages for independent rendering / visual inspection.
        let output =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tmp/pdfs/candidate-evidence");
        fs::create_dir_all(&output).unwrap();
        let copied =
            crate::pdf_geometry::subset_pdf_pages(source, &scopes[1], pages.len()).unwrap();
        fs::write(output.join("scoped.pdf"), copied).unwrap();
        println!(
            "SCOPED_EVIDENCE_PAGES full={} selected={}",
            pages.len() * plan.len(),
            scopes.iter().map(Vec::len).sum::<usize>()
        );
    }

    #[test]
    fn scoped_missing_field_patch_restores_citations_once_after_merge() {
        let mut raw =
            crate::llm_suggestions::authoring_candidate_output_contract("reading")["shape"].clone();
        raw["answerSlots"]["cloud-q1"]
            .as_object_mut()
            .unwrap()
            .remove("confidence");
        raw["answerPageEvidence"][0]["pageIndex"] = json!(3);
        let input = json!({"modality":"reading","chunk":{"sourcePageMap":[3,4,10]},"repairMissingFields":["/answerSlots/cloud-q1/confidence"]});
        let output = merge_authoring_candidate_supplement(
            raw,
            json!({"missingFields":{"/answerSlots/cloud-q1/confidence":0.9}}),
            &input,
        )
        .unwrap();
        assert_eq!(output["answerPageEvidence"][0]["pageIndex"], 10);
        assert_eq!(output["unresolvedRegions"][0]["pageIndex"], 10);
    }
}
