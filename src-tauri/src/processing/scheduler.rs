//! M2（原 P6-T01/T02）：持久化调度器。
//!
//! - 单调度循环：认领 queued 任务（local semaphore 限并发），`spawn_blocking` 跑
//!   本地识别（CPU/文件 I/O 不占 async runtime，计划 §5.5）。
//! - 单题 local→cloud 两段：云端失败不取消本地；本地失败时云端照跑只作对照稿。
//! - lease 续租 + 阶段边界取消标记；过期 worker 的迟到结果不得提交。
//! - 每次阶段推进 emit `processing://item-updated`（携带 event_seq 状态版本）。
//!
//! 事件不承担唯一状态存储：前端收到事件后以 DB 为准刷新（见 processingClient）。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use super::queue::{
    self, advance_stage, claim_next, finalize_cancelled_without_lease,
    finalize_ready_without_lease, get_job, renew_lease, request_cancel, set_cloud_status,
    STAGE_CLOUD_RECOGNITION, STAGE_FAILED, STAGE_LOCAL_RECOGNITION, STAGE_READY_FOR_REVIEW,
    STAGE_RECONCILING,
};
use crate::auto_pipeline::{run_auto_pipeline_core, run_auto_pipeline_core_for_retry};
use crate::library::repository::open_library_connection;
use crate::reconcile::{candidate, commands, store};
use crate::{app_root, AutoPipelineInput};
use std::path::Path;

pub(crate) const EVENT_ITEM_UPDATED: &str = "processing://item-updated";
/// 连续自动中断恢复上限（M2 契约：超过后等待用户重试）。
const MAX_AUTO_RECOVERY: i64 = 3;
/// 云端只在 PDF 上跑（与旧 ImportDrawer 行为一致）。
const SCHEDULER_TICK_MS: u64 = 800;
/// 「核验 + 裁决」周期**跑完但返回 Err** 时的机器码。
const CYCLE_FAILED: &str = "RECONCILE_FAILED";
/// 「核验 + 裁决」周期**没能跑完**（阻塞任务 panic / 被取消）时的机器码。
///
/// 与 `CYCLE_FAILED` 分开是有意的：前者要回答「周期自己返回了 Err」，
/// 后者要回答「进程里刚刚发生过一次 panic」。混成同一个码之后，
/// 事故复盘时无法区分「模型调用失败」与「代码炸了」——那是两条完全不同的修法。
const CYCLE_JOIN_FAILED: &str = "RECOGNITION_CYCLE_JOIN_FAILED";

#[derive(Debug, Clone)]
pub(crate) struct ProcessingSettings {
    pub local_concurrency: usize,
    pub cloud_concurrency: usize,
    pub cloud_enabled_default: bool,
}

impl ProcessingSettings {
    /// 计划 §3：本地 = max(1, min(cpu-1, 3))；云端默认 2（1–3 可配置，M2 从设置读）。
    pub(crate) fn defaults() -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(4);
        Self {
            local_concurrency: (cpus.saturating_sub(1)).clamp(1, 3),
            cloud_concurrency: 2,
            cloud_enabled_default: false,
        }
    }
}

pub(crate) struct ProcessingState {
    pub worker_id: String,
    pub settings: ProcessingSettings,
    pub local_permits: Arc<tokio::sync::Semaphore>,
    pub cloud_permits: Arc<tokio::sync::Semaphore>,
    /// 用户请求取消的任务（阶段边界检查；queued 的取消直接走 queue::request_cancel）。
    pub cancelled: Arc<tokio::sync::RwLock<HashSet<String>>>,
    /// 提示缓存预热闸门：键 = 模型配置 + 题型。冷状态下第一份直出独占发出，
    /// 让服务商先建好固定前缀（系统说明 + 范例）的缓存，之后的并发请求才能命中。
    pub direct_cache_warmth: Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<String, Arc<tokio::sync::Mutex<Option<std::time::Instant>>>>,
        >,
    >,
}

/// 预热有效期：超过后视为冷，下一份重新独占预热（服务商缓存为尽力而为）。
const DIRECT_CACHE_WARM_TTL: Duration = Duration::from_secs(30 * 60);

impl ProcessingState {
    async fn direct_cache_gate(
        &self,
        key: String,
    ) -> Arc<tokio::sync::Mutex<Option<std::time::Instant>>> {
        self.direct_cache_warmth
            .lock()
            .await
            .entry(key)
            .or_default()
            .clone()
    }
}

impl ProcessingState {
    pub(crate) fn new(settings: ProcessingSettings) -> Self {
        Self {
            worker_id: uuid::Uuid::new_v4().simple().to_string(),
            local_permits: Arc::new(tokio::sync::Semaphore::new(settings.local_concurrency)),
            cloud_permits: Arc::new(tokio::sync::Semaphore::new(settings.cloud_concurrency)),
            cancelled: Arc::new(tokio::sync::RwLock::new(HashSet::new())),
            direct_cache_warmth: Arc::default(),
            settings,
        }
    }
}

fn stage_percent(stage: &str) -> u32 {
    // 阶段权重（计划 §12.3 的诚实进度：只报告真实完成的阶段，不造虚假百分比）。
    match stage {
        "queued" => 0,
        "preparing_source" => 5,
        "local_recognition" => 45,
        "cloud_recognition" => 70,
        "reconciling" => 85,
        "ready_for_review" | "ready_to_publish" => 100,
        _ => 0,
    }
}

fn display_message(stage: &str, error: Option<&str>) -> String {
    if let Some(code) = error {
        return match code {
            "interrupted" => "上次运行被中断，已自动排队重试。".to_string(),
            // G1/A4-F03：恢复上限路径不得谎称"已自动排队重试"。
            "retry_exhausted" => "已达到自动恢复上限，请手动重试。".to_string(),
            // G1 对抗审计 P2：恢复兑现的取消不得显示成"识别失败"。
            "cancelled" => "已取消。".to_string(),
            code if cloud_failure_category(code).is_some() => format!(
                "云端识别失败（{}），可以重试；已有题稿不会被覆盖。",
                cloud_failure_category(code).unwrap_or_default()
            ),
            code if code.starts_with("cloud_direct_batch_") => {
                "云端多篇题稿未能完整接收或保存，请重试；已保存的篇章会保留。".to_string()
            }
            _ => "识别失败，可以重试。".to_string(),
        };
    }
    match stage {
        "queued" => "排队中".to_string(),
        "local_recognition" => "正在读取原文件并识别题目".to_string(),
        "cloud_recognition" => "本地识别完成 · 云端识别中".to_string(),
        "reconciling" => "正在合并本地与云端结果".to_string(),
        "ready_for_review" => "可以打开检查了".to_string(),
        "ready_to_publish" => "可以发布".to_string(),
        "failed" => "识别失败，可以重试".to_string(),
        "cancelled" => "已取消".to_string(),
        _ => stage.to_string(),
    }
}

fn display_message_for(job: &queue::ProcessingJobRow) -> String {
    if let Some(code) = job.last_error_code.as_deref() {
        return display_message(&job.stage, Some(code));
    }
    // 直出失败已回退本地链：如实说明原因与现状。终态也要保留：用户打开的是本地
    // 规则草稿，不能让它看起来像 AI 识别成功。
    if job.stage == STAGE_READY_FOR_REVIEW {
        if let Some(reason) = job
            .progress
            .get("cloudDirectFallback")
            .and_then(Value::as_str)
        {
            return format!("云端识别失败（{reason}），已用本地规则生成草稿，请逐项核对");
        }
    }
    if matches!(
        job.stage.as_str(),
        STAGE_LOCAL_RECOGNITION | STAGE_CLOUD_RECOGNITION
    ) {
        if let Some(reason) = job
            .progress
            .get("cloudDirectFallback")
            .and_then(Value::as_str)
        {
            return format!("云端直出失败（{reason}），已改用本地识别");
        }
    }
    // 直出链（pipelineMode=direct）没有本地首稿阶段：如实说「云端直出中」，
    // 不得借用本地识别的文案。
    if job.stage == STAGE_CLOUD_RECOGNITION && job.local_status == "not_run" {
        return "云端正在直出整份题稿，暂不进行修改".to_string();
    }
    // 本地稿尚未形成（本地识别仍在跑、cloud_status 已并行推进到 queued/running）
    // 时，如实说明本地进度，不得谎称「本地识别完成」。
    if job.stage == STAGE_CLOUD_RECOGNITION && job.local_status != "succeeded" {
        return display_message(STAGE_LOCAL_RECOGNITION, None);
    }
    // 「本地先出稿」是产品的核心承诺：本地稿一旦形成就必须如实说明本地进度与云端
    // 排队状态，而不是笼统写"识别中"。云端校核（候选排队/运行、采纳、修复、答案页）
    // 期间人工编辑被后端锁定（CLOUD_REVIEW_IN_PROGRESS），进度说明必须与之一致，
    // 不能再写"可以打开编辑/可以继续编辑"误导用户去改稿。
    if job.stage == STAGE_CLOUD_RECOGNITION && job.cloud_status == "queued" {
        return "本地识别完成 · 云端识别排队中，暂不进行修改".to_string();
    }
    if job.stage == STAGE_CLOUD_RECOGNITION && job.cloud_status == "running" {
        return "本地识别完成 · 云端识别中，暂不进行修改".to_string();
    }
    // 修复循环最长十分钟。这一行是用户在它跑完之前**唯一**能看到的进度说明，必须
    // 说清楚「云端正在自己改稿、此刻不能编辑」，而不是笼统的「正在合并」。
    if job.stage == STAGE_RECONCILING && job.cloud_status == "running" {
        return "云端正在自动修复题稿，暂不进行修改".to_string();
    }
    display_message(&job.stage, None)
}

/// `processing://item-updated` 的载荷。
///
/// 抽成纯函数是为了让「事件里到底带了什么」可以被直接断言：`editVersion` 与
/// `stateVersion` 这两个字段各有一条**不可观察**的失效方式——`editVersion` 写错成
/// 提交前的值，前端会把它当成自己的回声而忽略（云端自主修复永远传不到编辑器）；
/// `stateVersion` 没推高，前端会按序号去重把整条通知丢掉。两者都只在界面上表现为
/// 「好像有点慢」，所以必须在载荷这一层锁住。
fn item_updated_payload(job: &queue::ProcessingJobRow, edit_version: Option<i64>) -> Value {
    json!({
        "libraryItemId": job.library_item_id,
        "jobId": job.id,
        "stage": job.stage,
        "localStatus": job.local_status,
        "cloudStatus": job.cloud_status,
        "reconcileStatus": job.reconcile_status,
        "progressPercent": stage_percent(&job.stage),
        "actionableCount": job.actionable_count,
        "displayMessage": display_message_for(job),
        "stateVersion": job.event_seq,
        "editVersion": edit_version
    })
}

/// 发一次 `processing://item-updated`。
///
/// `edit_version` 是**权威稿当前版本号**，不是本次事件改了它。带上它的唯一目的是让
/// 前端能区分「这条事件是我自己刚保存引起的回声」与「权威稿真的被别人/云端改了」：
/// 只按 `stateVersion` 判断的话，前端只能选择「每次都重拉」（把自己正在编辑的内容
/// 反复覆盖掉）或「干脆不重拉」（云端自主修复了内容，编辑器永远不知道）。
/// 读不到（条目被删等）时如实发 `null`，让前端走「版本未知」的保守分支。
fn emit_item_updated(app: &AppHandle, job: &queue::ProcessingJobRow, edit_version: Option<i64>) {
    if let Err(error) = app.emit(EVENT_ITEM_UPDATED, item_updated_payload(job, edit_version)) {
        eprintln!("[processing] emit failed: {error}");
    }
}

/// setup 时调用：启动恢复（M2-T03）+ 调度循环。
pub(crate) fn start(app: AppHandle, state: Arc<ProcessingState>) {
    tauri::async_runtime::spawn(async move {
        let Ok(root) = app_root(&app) else { return };
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let Ok(conn) = open_library_connection(&root) else {
                eprintln!("[processing] recovery: cannot open library db");
                return;
            };
            match queue::recover_on_startup(&conn, MAX_AUTO_RECOVERY) {
                Ok(count) if count > 0 => {
                    eprintln!("[processing] recovery requeued {count} interrupted jobs")
                }
                Ok(_) => {}
                Err(error) => eprintln!("[processing] recovery failed: {error}"),
            }
        })
        .await;
        loop {
            tokio::time::sleep(Duration::from_millis(SCHEDULER_TICK_MS)).await;
            if state.local_permits.available_permits() == 0 {
                continue;
            }
            let Ok(root) = app_root(&app) else { continue };
            let claimed = tauri::async_runtime::spawn_blocking({
                let worker_id = uuid::Uuid::new_v4().simple().to_string();
                move || {
                    let conn = open_library_connection(&root)?;
                    claim_next(&conn, &worker_id)
                }
            })
            .await;
            let job = match claimed {
                Ok(Ok(Some(job))) => job,
                Ok(Ok(None)) | Ok(Err(_)) => continue,
                Err(_) => continue,
            };
            let state = state.clone();
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                run_job(app, state, job).await;
            });
        }
    });
}

/// 用户取消入口（queued 立即取消；running 在阶段边界退出）。
pub(crate) async fn cancel(
    state: Arc<ProcessingState>,
    app: AppHandle,
    job_id: &str,
) -> Result<(), String> {
    state.cancelled.write().await.insert(job_id.to_string());
    let root = app_root(&app)?;
    let job_id_owned = job_id.to_string();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library_connection(&root)?;
        request_cancel(&conn, &job_id_owned)?;
        if let Some(job) = get_job(&conn, &job_id_owned)? {
            emit_row(&conn, &app, &job);
        }
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|inner| inner);
    if result.is_err() {
        // G1 对抗审计 P2：durable 标记落库失败时不得残留内存取消标记，
        // 否则下次同 id 重试会被幽灵取消吞掉。
        state.cancelled.write().await.remove(job_id);
    }
    result
}

/// 用户重试 / 重新识别。返回是否**真的**加入了队列（正在跑的任务不会重复入队）。
///
/// 云端设置按**此刻**的模型连接重新解析（`current_cloud_profile`），不沿用导入时冻结的值。
pub(crate) async fn retry_job(
    state: Arc<ProcessingState>,
    app: AppHandle,
    job_id: &str,
) -> Result<bool, String> {
    let root = app_root(&app)?;
    let queued = requeue_and_clear_cancel(&state.cancelled, &root, job_id).await?;
    let job_id_owned = job_id.to_string();
    tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library_connection(&root)?;
        if let Some(job) = get_job(&conn, &job_id_owned)? {
            emit_row(&conn, &app, &job);
        }
        Ok(queued)
    })
    .await
    .map_err(|error| error.to_string())?
}

/// 重新入队；**只有真的入了队**才清掉内存取消标记。任务还在跑时（`queued=false`）
/// 清掉它等于把用户刚点的「停止」撤销掉。写锁横跨整个入队：认领到新任务的 worker
/// 读不到上一轮的旧标记。
async fn requeue_and_clear_cancel(
    cancelled: &tokio::sync::RwLock<HashSet<String>>,
    root: &std::path::Path,
    job_id: &str,
) -> Result<bool, String> {
    let mut guard = cancelled.write().await;
    let (root, job_id_owned) = (root.to_path_buf(), job_id.to_string());
    let queued = tauri::async_runtime::spawn_blocking(move || {
        retry_job_at_root(&root, &job_id_owned)
    })
    .await
    .map_err(|error| error.to_string())??;
    if queued {
        guard.remove(job_id);
    }
    Ok(queued)
}

/// durable 取消标记（`cancel_requested_at`）。内存标记丢了（重启、别处清掉）时它仍在。
fn durable_cancel_requested(root: &std::path::Path, job_id: &str) -> bool {
    open_library_connection(root)
        .ok()
        .and_then(|conn| get_job(&conn, job_id).ok().flatten())
        .is_some_and(|job| job.cancel_requested_at.is_some())
}

/// 此刻可用的云端模型连接：第一个启用的、不是本地占位的 profile。
pub(crate) fn current_cloud_profile(profiles: &[Value]) -> Option<String> {
    profiles
        .iter()
        .filter(|profile| profile.get("enabled").and_then(Value::as_bool) == Some(true))
        .filter_map(|profile| profile.get("profileId").and_then(Value::as_str))
        .find(|id| *id != "profile-local-placeholder")
        .map(str::to_string)
}

pub(crate) fn retry_job_at_root(root: &std::path::Path, job_id: &str) -> Result<bool, String> {
    let profiles = crate::llm_profiles::load_profiles(root).unwrap_or_default();
    let profile = current_cloud_profile(&profiles);
    let conn = open_library_connection(root)?;
    queue::retry_with_cloud(&conn, job_id, profile.as_deref())
}

use crate::CommandResult;

fn emit_row(conn: &rusqlite::Connection, app: &AppHandle, job: &queue::ProcessingJobRow) {
    // 版本号读不到不是发事件的理由：事件本身（阶段/状态）仍然有效，只是前端会走
    // 「版本未知」的保守分支。这里**不**把读失败升级成错误，否则一次状态通知会因为
    // 一个附加字段而整条丢掉。
    let edit_version = crate::library::repository::current_edit_version(conn, &job.library_item_id)
        .ok()
        .flatten();
    emit_item_updated(app, job, edit_version);
}

/// 内容提交后要发的通知行（**已推高序号**）；没有可通知的任务行时返回 `None`。
///
/// 与 [`notify_item_content_changed`] 分开是为了能被单独断言：这里不碰 `AppHandle`，
/// 而「序号有没有真的推高」正是这条链路唯一的失效点——推不上去，前端会把通知
/// 当成重复事件丢掉，且丢得毫无痕迹。
pub(crate) fn prepare_content_change_notification(
    conn: &rusqlite::Connection,
    library_item_id: &str,
) -> Result<Option<queue::ProcessingJobRow>, String> {
    let Some(job) = queue::get_job_by_library_item(conn, library_item_id)? else {
        return Ok(None);
    };
    if queue::bump_event_seq(conn, &job.id)?.is_none() {
        return Ok(None);
    }
    // 重新读一行：`bump_event_seq` 只改了序号，但事件载荷里其它字段也必须是**落库后**
    // 的值，否则会出现「序号是新的、状态是旧的」这种自相矛盾的载荷。
    queue::get_job(conn, &job.id)
}

/// 内容提交后通知前端「权威稿变了」（复用 `processing://item-updated`）。
///
/// 为什么复用同一个事件而不是新开一个：前端只需要**一套**订阅、一套去重、一套刷新
/// 逻辑。多开一个事件名意味着每个消费方都要记得订阅两个，漏一个就出现「保存了但面板
/// 不更新」这类只在部分界面暴露的缺陷。
///
/// 为什么必须**先推高 `event_seq` 再发**：前端按 `stateVersion` 单调去重
/// （`processingClient.ts` 的 `versions` 表）。若沿用上一次的序号，这次通知会被直接
/// 丢弃——而且丢得毫无痕迹。推高是让这次通知「有资格」被消费。
///
/// 无处理任务行时使用独立的 content 版本时钟；前端仍经同一订阅与远端刷新机制，
/// 但与处理队列序号分开去重，避免旧任务已清理的条目在其它窗口永远不刷新。
pub(crate) fn notify_item_content_changed(
    conn: &rusqlite::Connection,
    app: &AppHandle,
    library_item_id: &str,
) -> Result<bool, String> {
    match prepare_content_change_notification(conn, library_item_id)? {
        Some(job) => {
            emit_row(conn, app, &job);
            Ok(true)
        }
        None => {
            let Some(version) =
                crate::library::repository::current_edit_version(conn, library_item_id)?
            else {
                return Ok(false);
            };
            let _ = app.emit(
                "processing://item-updated",
                serde_json::json!({
                    "libraryItemId": library_item_id, "stateVersion": version,
                    "editVersion": version, "versionKind": "content"
                }),
            );
            Ok(true)
        }
    }
}

struct HeartbeatGuard(tauri::async_runtime::JoinHandle<()>);
impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run_job(app: AppHandle, state: Arc<ProcessingState>, job: queue::ProcessingJobRow) {
    let Some(worker_id) = job.lease_owner.clone() else {
        return;
    };
    let state = Arc::new(ProcessingState {
        worker_id,
        settings: state.settings.clone(),
        local_permits: state.local_permits.clone(),
        cloud_permits: state.cloud_permits.clone(),
        cancelled: state.cancelled.clone(),
        direct_cache_warmth: state.direct_cache_warmth.clone(),
    });
    let heartbeat = tauri::async_runtime::spawn({
        let app = app.clone();
        let state = state.clone();
        let job_id = job.id.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let root = match app_root(&app) {
                    Ok(root) => root,
                    Err(error) => {
                        eprintln!("[processing] heartbeat root unavailable for {job_id}: {error}; retrying");
                        continue;
                    }
                };
                let log_job_id = job_id.clone();
                let job_id = job_id.clone();
                let worker_id = state.worker_id.clone();
                let result = tauri::async_runtime::spawn_blocking(move || {
                    let conn = open_library_connection(&root)?;
                    renew_lease(&conn, &job_id, &worker_id)
                })
                .await;
                match result {
                    Ok(Ok(true)) => {},
                    Ok(Ok(false)) => {
                        eprintln!("[processing] heartbeat stopped for {}: lease lost or job terminal", log_job_id);
                        break;
                    }
                    error => eprintln!("[processing] heartbeat renewal failed for {log_job_id}: {error:?}; retrying"),
                }
            }
        }
    });
    let _heartbeat_guard = HeartbeatGuard(heartbeat);
    run_job_inner(app, state, job).await;
}

async fn run_job_inner(app: AppHandle, state: Arc<ProcessingState>, job: queue::ProcessingJobRow) {
    let job_id = job.id.clone();
    let recognition_attempt = job.retry_count;
    let Ok(root) = app_root(&app) else { return };
    // Capture the version before either recognition branch starts. The initial local authoring
    // document is visible as soon as it is seeded, so a user can save while the local snapshot is
    // still being persisted; reading the version later would move the baseline past that edit.
    let baseline_root = root.clone();
    let baseline_job_id = job_id.clone();
    let baseline_result = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library_connection(&baseline_root)?;
        crate::library::repository::current_edit_version(&conn, &baseline_job_id)?
            .ok_or_else(|| format!("recognition_baseline_item_missing:{baseline_job_id}"))
    })
    .await
    .unwrap_or_else(|error| Err(format!("processing_join:{error}")));
    let (attempt_base_edit_version, mut freeze_error) = match baseline_result {
        Ok(version) => (Some(version), None),
        Err(error) => {
            eprintln!("[processing] read recognition baseline failed for {job_id}: {error}");
            (None, Some(error))
        }
    };
    // 上一轮的降级原因不属于这一轮。
    if job.progress.get("cloudDirectFallback").is_some() {
        if let Ok(conn) = open_library_connection(&root) {
            let _ = queue::clear_cloud_direct_fallback(&conn, &job_id);
        }
    }
    // 认领即发一次事件（queued → running）。
    {
        let app = app.clone();
        let root = root.clone();
        let job_id = job_id.clone();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let conn = open_library_connection(&root)?;
            let Some(job) = get_job(&conn, &job_id)? else {
                return Ok::<(), String>(());
            };
            emit_row(&conn, &app, &job);
            Ok(())
        })
        .await;
    }

    // ── 云端决策输入（只依赖 job.progress 与 settings，提前到本地识别之前）──
    // 这样云端链可以与本地识别「并行」起飞，而不是等本地稿落库后才开始。
    let cloud_enabled = job
        .progress
        .get("cloudEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(state.settings.cloud_enabled_default);
    // PDF 与 DOCX 都要走完整云端链路（任务书第二/九项）：DOCX 用本地抽取
    // 的原文文本作为证据面，见 `auto_pipeline::generate_cloud_reading_outline`。
    let cloud_source_supported = job
        .progress
        .get("fileName")
        .and_then(Value::as_str)
        .map(|name| {
            let lower = name.to_ascii_lowercase();
            lower.ends_with(".pdf") || lower.ends_with(".docx")
        })
        .unwrap_or(false);
    let cloud_profile_id = job
        .progress
        .get("cloudProfileId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let cloud_will_run = cloud_enabled && cloud_source_supported;
    // 直出链的证据面是「PDF 每页文字层 + 扫描页页图」（见 cloud_direct）：
    // 只有 PDF 主源能走直出。DOCX 等来源**不尝试直出**——直接走既有云端
    // 候选链（DOCX 用本地抽取原文作证据面，见 generate_cloud_reading_outline），
    // 而不是让直出失败一次再回退（那会白跑一次判定并让回退日志误导用户）。
    let direct_source_supported = job
        .progress
        .get("fileName")
        .and_then(Value::as_str)
        .map(|name| name.to_ascii_lowercase().ends_with(".pdf"))
        .unwrap_or(false);

    // 解析云端 profile 一次（与 `generate_cloud_reading_outline` 的回退逻辑一致）：
    // 显式 `cloudProfileId` 优先，否则回退到 job 的 `active_llm_profile_id`；
    // 同一解析值同时传给「拉取」与「reconcile」，避免拉取了却被 reconcile 当
    // NO_PROFILE 丢弃（一致性约束 #4）。
    let resolved_profile: Option<String> = cloud_profile_id.clone().or_else(|| {
        crate::job_store::load_job(&root, &job_id)
            .ok()
            .and_then(|import_job| import_job.active_llm_profile_id)
    });
    // 是否真正拉取云端：需 cloud_will_run 且已解析出 profile（约束 #8：
    // 无 profile 时不拉取，避免拉取后被 reconcile 当 NO_PROFILE 丢弃）。
    let mut launch_cloud = cloud_will_run && resolved_profile.is_some();

    // ── 云端直出主链（pipelineMode=direct）─────────────────────────────
    // 与本地链**二选一**：不等本地首稿，一次调用整份题稿，成功直接写正式稿。
    // 听力链不在本轮范围；无云端配置 / 网络失败 / 产物完全不可用 → 回退本地链
    // （下面的 `launch_cloud = false` 让它与「无云端导入」走同一条现有路径）。
    let pipeline_mode = crate::pipeline_settings::pipeline_mode_for_job(&root, &job.progress);
    let direct_first = launch_cloud
        && pipeline_mode == crate::pipeline_settings::PipelineMode::Direct
        && direct_source_supported;

    // ── 本地识别（阻塞线程池；持 local permit）───────────────────────
    // 直出链一次都不跑本地解析，**不需要** local permit：先放行，避免 120–240s
    // 的云端直出把其它导入的本地识别串行化（B12）。回退本地链时在原地取回。
    let mut local_permit = if direct_first {
        None
    } else {
        Some(state.local_permits.clone().acquire_owned().await)
    };
    let advanced = advance(
        &app,
        &state,
        &job_id,
        STAGE_LOCAL_RECOGNITION,
        Some("running"),
        None,
        None,
        None,
        None,
    )
    .await;
    // G1 边界：带 durable 取消标记的行会被 advance 强制落 cancelled；
    // 以有效阶段为准，取消后不再继续识别流程。
    if let Ok((_, effective)) = &advanced {
        if effective == queue::STAGE_CANCELLED {
            state.cancelled.write().await.remove(&job_id);
            return;
        }
    }
    if advanced.is_err() {
        return; // lease 丢失 / 已取消
    }
    let cancelled = state.cancelled.read().await.contains(&job_id);
    if cancelled {
        finish_cancelled(&app, &state, &job_id).await;
        return;
    }

    let mut fell_back = false;
    if direct_first {
        match try_cloud_direct(&app, &state, &root, &job_id, resolved_profile.as_deref()).await {
            DirectAttempt::Completed => return,
            DirectAttempt::Aborted => return,
            DirectAttempt::Fallback(_reason) => {
                // 原因已由 direct_fallback 翻译成用户可读文案并写进作业 progress
                // （UI 可见），这里只做链切换：回退本地链，并取回本地识别名额
                // （直出期间按 B12 放行了）。
                launch_cloud = false;
                fell_back = true;
                local_permit = Some(state.local_permits.clone().acquire_owned().await);
            }
        }
    }

    // 本地识别仍在跑时，先如实声明「云端排队」——但**不**提前把 stage 推进到
    // `cloud_recognition`（否则 progressPercent 会虚高到 70%）。改用 set_cloud_status
    // 只写 cloud_status，stage 保持 local_recognition（percent=45），让「本地仍在读」
    // 的进度诚实可见，同时云端排队状态也对外可见（并行承诺的可观测信号）。
    if launch_cloud {
        let queued = set_cloud_status_only(&app, &state, &job_id, "queued").await;
        if queued.is_none() {
            // lease 丢失或已取消：中止云端链（本地识别仍会照常完成）。
            return;
        }
    }

    // ── 本地识别与云端候选衔接 ─────────────────────────────────────
    // 云端候选需要本地首稿的 passage paragraphMap，因此先等这份 V2 草稿落盘。
    // oneshot 只串起数据依赖；云端任务仍独立运行，不阻塞本地稿发布和编辑。
    let (local_draft_ready_tx, local_draft_ready_rx) = tokio::sync::oneshot::channel::<bool>();
    // 本地闭包：真实本地管道。
    let root_local = root.clone();
    let job_id_local = job_id.clone();
    let local_closure = move || {
        let input = Some(AutoPipelineInput {
            confidence_threshold: Some(0.85),
            execution_mode: Some("localOnly".to_string()),
            target: Some("editableDraft".to_string()),
            ..Default::default()
        });
        let result = if recognition_attempt > 0 {
            run_auto_pipeline_core_for_retry(&root_local, &job_id_local, input)
        } else {
            run_auto_pipeline_core(&root_local, &job_id_local, input)
        };
        let _ = local_draft_ready_tx.send(result.is_ok());
        result
    };

    // 云端任务（async）：**不在主路径上**抢 permit——permit 获取与 cloud_status 推进
    // 都放进任务内部，因此本地识别可以立即起飞，不被云端 permit 阻塞（Defect 1 修复）。
    // 任务只更新 cloud_status（"running"），不把 stage 推到 cloud_recognition，
    // 所以本地识别期间前端仍看到 local_recognition（percent=45）。返回
    // `Option<Result<Value,String>>`：`None` 表示云端在取消/lease 丢失时中止，
    // 调用方据此跳过 reconcile。
    let cloud_future: Option<
        std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Option<Result<serde_json::Value, String>>>
                    + Send
                    + 'static,
            >,
        >,
    > = if launch_cloud {
        let state_cloud = state.clone();
        let app_cloud = app.clone();
        let root_cloud = root.clone();
        let job_id_cloud = job_id.clone();
        let resolved = resolved_profile.clone();
        Some(Box::pin(async move {
            if !local_draft_ready_rx.await.unwrap_or(false) {
                return None;
            }
            // 受控并发：取得 cloud permit（等待期间落下的取消由 set_cloud_status_only 拒绝）。
            let _cloud_permit = state_cloud.cloud_permits.clone().acquire_owned().await;
            if set_cloud_status_only(&app_cloud, &state_cloud, &job_id_cloud, "running")
                .await
                .is_none()
            {
                return None; // 取消 / lease 丢失：中止云端链。
            }
            // 模型调用移入阻塞线程池，不占 async runtime；permit 随闭包结束释放，
            // 仅覆盖模型调用（reconcile 不再持有，约束：云端 permit 只在模型调用期间持有）。
            //
            // 这里拉的是**完整候选的原始输出**（而不是比对用大纲）：新主链需要可直接渲染的
            // 完整内容。接身份与落盘放在冻结之后（那时 batch_id 才成立），见下方。
            let result = tauri::async_runtime::spawn_blocking(move || {
                let result = crate::auto_pipeline::generate_cloud_authoring_candidate_raw(
                    &root_cloud,
                    &job_id_cloud,
                    resolved.as_deref(),
                );
                drop(_cloud_permit);
                result
            })
            .await
            .unwrap_or_else(|error| Err(format!("processing_join:{error}")));
            Some(result)
        }))
    } else {
        None
    };

    // ── 拉起本地识别与等待首稿的云端任务 ────────────────────────────
    // 云端 permit 只在本地 V2 首稿写完后获取，不会占住本地识别的并发额度。
    let local_handle = tauri::async_runtime::spawn_blocking(local_closure);
    let cloud_handle: Option<
        tauri::async_runtime::JoinHandle<Option<Result<serde_json::Value, String>>>,
    > = cloud_future.map(|fut| tauri::async_runtime::spawn(fut));

    // 只 await 本地结果——云端在本地首稿就绪后独立运行。本地失败/取消在此即时兑现。
    let local_result = local_handle
        .await
        .unwrap_or_else(|error| Err(format!("processing_join:{error}")));
    drop(local_permit);

    if local_result.is_ok() && fell_back {
        record_fallback_multi_passage(&root, &job_id).await;
    }
    match local_result {
        Ok(_) => {}
        Err(error) => {
            fail_job(&app, &state, &job_id, &error).await;
            return;
        }
    };
    // G1/A4-F02：本地识别期间发生的取消必须在此兑现；否则无云端路径会
    // 直接推进 ready_for_review，取消被静默吞掉。
    if state.cancelled.read().await.contains(&job_id) {
        finish_cancelled(&app, &state, &job_id).await;
        return;
    }

    // ── 首稿初始化（幂等，必须在冻结之前）──────────────────────────────
    // 本地 artifact 已成，但**权威稿还没建**。播种此前只发生在 `set_item_status_ready`
    // 里，也就是**冻结之后**——而冻结要读权威稿来投影本地候选，于是它必然以
    // `canonical_not_seeded` 失败：无云导入整条比较链被跳过，有云导入也失去了可信基线。
    // 顺序因此固定为：初始化 → 取基线 → 冻结 → 发布可编辑。
    //
    // 「不打开工作区也能继续」正是靠这里：初始化由后台无条件完成，不依赖前端
    // 打开工作区触发按需迁移。
    let init_result = tauri::async_runtime::spawn_blocking({
        let root = root.clone();
        let job_id = job_id.clone();
        move || crate::library::migration::ensure_initial_canonical(&root, &job_id)
    })
    .await
    .unwrap_or_else(|error| Err(format!("processing_join:{error}")));
    match init_result {
        Ok(true) => {}
        Ok(false) => {
            // artifact 里没有可辨认的题稿候选：不冻结、不裁决。这不是把失败掩码掉，
            // 而是一次如实降级——原因写进 `last_error_code` 供 UI / 诊断区分。
            eprintln!("[processing] no authoring candidate to seed initial canonical for {job_id}");
            freeze_error = Some("CANONICAL_INIT_NO_CANDIDATE".to_string());
        }
        Err(error) => {
            eprintln!("[processing] initial canonical seeding failed for {job_id}: {error}");
            freeze_error = Some(format!("CANONICAL_INIT_FAILED:{error}"));
        }
    }

    // 音频镜像补一次（幂等）。`ensure_initial_canonical` 是「先读绑定、后写稿」，而前端
    // 在入队后立刻绑定音频：若绑定恰好落在这两步之间，种子稿会漏掉它，且绑定侧那次同步
    // 读到的还是「尚无权威稿」因而 no-op——两边都漏，绑定只留在受管表里，预览/导出/学生端
    // 全看不到。这里在稿落库之后重读一次绑定表，把漏掉的 part 补上；已同步时零副作用。
    //
    // 失败不裁决任务：种子已如实镜像它看到的部分，质量报告会照实指出哪个 part 没有音频，
    // 这比在这里把整次处理判失败更诚实。
    let audio_sync = tauri::async_runtime::spawn_blocking({
        let root = root.clone();
        let job_id = job_id.clone();
        move || crate::listening_audio::canonical_media::sync_item_audio_media(&root, &job_id)
    })
    .await
    .unwrap_or_else(|error| Err(format!("processing_join:{error}")));
    if let Err(error) = audio_sync {
        eprintln!("[processing] listening audio mirror skipped for {job_id}: {error}");
    }

    // 批次基线取自本次识别起飞之前，避免首稿播种后可编辑窗口里的保存被抬进基线。
    //
    // **读不到版本时不得退化成 0**：0 是一个合法的真实版本，用 0 顶替「读取失败」会
    // 让批次 id（由 job_id + 源文件哈希 + 版本三者派生）指向一个并不存在的批次，冻结出的
    // 快照与真实稿并不对应——这比「没有快照」更危险，因为它**看起来是可信的**。
    // 读取失败与冻结失败同等对待：不冻结、不裁决、不自动写入。
    //
    // 本地候选内容来自本次识别的 shadow；基线版本则在识别起飞前捕获。若用户期间保存，
    // 冻结函数仍以 shadow 作本地挑战者，并用较早基线把那次保存纳入保护 journal。
    let base_edit_version = if freeze_error.is_none() {
        match freeze_local_candidate_snapshot_for_attempt_with_baseline(
            &root,
            &job_id,
            recognition_attempt,
            Some(attempt_base_edit_version.expect("无基线错误时必须有任务起始版本")),
        ) {
            Ok(version) => version,
            Err(error) => {
                eprintln!(
                    "[processing] freeze local candidate snapshot failed for {job_id}: {error}"
                );
                freeze_error = Some(error);
                // 占位值：下面的 `freeze_error.is_some()` 分支保证它既不参与冻结也不参与裁决。
                0
            }
        }
    } else {
        0
    };

    let source_sha256 = commands::source_sha256_for_job(&root, &job_id);
    let recognition_batch_id = commands::recognition_batch_id_for_attempt(
        &job_id,
        &source_sha256,
        base_edit_version,
        recognition_attempt,
    );

    if launch_cloud {
        // 本地稿已成：标记 local_status=succeeded（此前为 running，云端可能仍在跑）。
        let _ = advance(
            &app,
            &state,
            &job_id,
            STAGE_CLOUD_RECOGNITION,
            Some("succeeded"),
            None,
            None,
            None,
            None,
        )
        .await;
    }
    // 本地稿已成：立刻发布「可打开编辑」（云端仍在并行跑，不阻塞）。
    set_item_status_ready(&app, &job_id).await;

    if !launch_cloud {
        // 无可信基线 ⇒ **不得进入裁决**（冻结失败与版本读取失败都算）。
        //
        // 早先这里以「本路径没有迟到的云端结果」为由放行，理由不成立：本地裁决自己也会
        // 自动写入（`adjudicate::auto_apply_eligible` 允许「补空答案」），而它的前提守卫
        // 「权威稿当前值 == 本地识别结果」**只在本地基线是冻结快照时才成立**。快照缺失时
        // 基线退化为「按当前稿现场重投影」，两边恒等、守卫等价于不存在，自动写入就会覆盖
        // 用户编辑。冻结失败是可诊断的异常（读稿/磁盘失败），不是「无云所以无所谓」。
        //
        // 这里是第一层保护（直接不跑）；`reconcile_batch` 内部的 `baseline_frozen` 判定是
        // 第二层——即便有人把这段前置判断改坏，核心也不会自动写入（有意做成双保险）。
        if freeze_error.is_some() {
            let settled = advance(
                &app,
                &state,
                &job_id,
                STAGE_READY_FOR_REVIEW,
                Some("succeeded"),
                Some("not_run"),
                Some("failed"),
                Some(0),
                freeze_error.as_deref(),
            )
            .await;
            if matches!(settled, Ok((_, ref stage)) if stage == STAGE_READY_FOR_REVIEW) {
                set_item_status_ready(&app, &job_id).await;
            }
            return;
        }
        // 无云路径：**照常走完 reconcile**，让本地候选、原文核验、批次汇总全部落盘。
        // 计划 §12.3 只要求「本地即可检查、不被云端拖慢」，从未要求跳过裁决与留痕；
        // 跳过会让这三样全部缺失，前端拿不到任何可解释的证据链。云端由核心如实标为
        // `not_run`——而不是拿一个失败 profile 去顶替，把「没启用云端」谎报成云端故障。
        //
        // 周期整段放进阻塞边界（`run_cycle_in_blocking_boundary`）：这条路径当前不构造
        // blocking HTTP 客户端，但它是同一个同步周期，边界一致才能保证「将来接入的
        // 模型通道」不会再把 panic 带进 async 上下文。
        let cycle = run_cycle_in_blocking_boundary({
            let root = root.clone();
            let job_id = job_id.clone();
            move || {
                run_local_only_recognition_cycle_for_batch(
                    &root,
                    &job_id,
                    base_edit_version,
                    &recognition_batch_id,
                )
            }
        })
        .await;
        let (cloud_status, reconcile_status, actionable) = match cycle {
            Ok(report) => (
                report.cloud_status,
                report.reconcile_status,
                report.actionable_count,
            ),
            Err(failure) => {
                settle_cycle_failure(&app, &state, &job_id, &failure).await;
                return;
            }
        };
        if advance(
            &app,
            &state,
            &job_id,
            STAGE_READY_FOR_REVIEW,
            Some("succeeded"),
            Some(&cloud_status),
            Some(&reconcile_status),
            Some(actionable),
            None,
        )
        .await
        .is_ok()
        {
            set_item_status_ready(&app, &job_id).await;
        }
        return;
    }

    // 取消检查（join 之后、reconcile 之前）：迟到结果不得穿透取消。
    if state.cancelled.read().await.contains(&job_id) {
        finish_cancelled(&app, &state, &job_id).await;
        return;
    }

    // 直到此刻才 await 云端句柄：本地稿早已发布、base_edit_version 已冻结
    // （Defect 2 修复——「可打开编辑」的承诺不被云端模型调用拖慢）。云端在本地
    // 识别期间就已经并发起飞，这里只是收口它的结果。
    let cloud_fetched: Option<Result<serde_json::Value, String>> = if freeze_error.is_some() {
        // 冻结失败：护栏前提不成立（见上文）。宁可没有云端结果，也不允许迟到结果
        // 覆盖用户修改——直接丢弃云端结果、走「跳过修复」分支。
        None
    } else {
        match cloud_handle {
            Some(handle) => handle.await.unwrap_or(None), // join 失败（任务异常）按「云端中止」处理：跳过修复。
            None => None,
        }
    };

    // ── 新主链：本地周期 → 完整候选接身份 → 云端修复循环（**唯一的云端写入者**）──
    //
    // 顺序固定为「本地周期先跑、修复循环最后写」，两条理由都不是风格问题：
    //
    // 1. **修复进度必须有地方可写**。批次行由本地周期创建，而「云端正在自动修复 / 已修
    //    几处 / 现在是哪个版本」只有写进批次行才能被前端读到（`repair_json` 是读取权威）。
    //    批次行还不存在时那条进度无处安放，用户就只能在十分钟的修复里对着「云端识别中」
    //    干等。先跑本地周期，修复循环才有地方如实汇报。
    // 2. **这一轮稿子只能有一个最终作者**。修复循环是这条链上唯一的云端写入者，让它成为
    //    `advance` 之前最后一个改稿的步骤，「最终稿是什么」就不再有歧义——此前本地周期
    //    会在云端修复之后又动一次稿，两边的写入顺序只能靠守卫去猜。
    //
    // 旧 A3/A4 的模型通道（`verify_source_answers` / `adjudicate_divergence`）**不再**在
    // 这条路径上叠加：本地周期以 `cloud_enabled = false` 运行，既不调模型，也不按云端
    // 结果自动写入。
    let batch_id = recognition_batch_id.clone();
    let mut repair_status: Option<String> = None;
    let mut repair_applied: i64 = 0;
    let mut repair_remaining: i64 = 0;
    let mut repair_error: Option<String> = None;
    // 修复摘要（`repair` 契约）。最终一份写进批次行；修复过程中的进度在循环里直接写库。
    let mut repair_summary: Option<serde_json::Value> = None;
    let mut adopted_cloud_candidate_for_answers: Option<serde_json::Value> = None;
    let mut answer_page_ran = false;

    // 本地周期：把本地候选 / 原文核验 / 批次汇总落盘，并**建出批次行**。云端如实标
    // `not_run`（本地周期看不见云端），下面的 advance 会用真实修复状态覆盖它。
    let cycle = run_cycle_in_blocking_boundary({
        let root = root.clone();
        let job_id = job_id.clone();
        move || {
            run_local_only_recognition_cycle_for_batch(
                &root,
                &job_id,
                base_edit_version,
                &recognition_batch_id,
            )
        }
    })
    .await;

    let (mut cloud_status, reconcile_status, actionable) = match cycle {
        Ok(report) => (
            report.cloud_status,
            report.reconcile_status,
            report.actionable_count,
        ),
        Err(failure) => {
            settle_cycle_failure(&app, &state, &job_id, &failure).await;
            return;
        }
    };

    if let Some(Ok(raw)) = cloud_fetched.as_ref() {
        // 第一步：接身份 + 重算质量 + 独立落盘（候选**不写**权威稿）。
        let raw = raw.clone();
        let finalized = run_blocking({
            let root = root.clone();
            let job_id = job_id.clone();
            let batch_id = batch_id.clone();
            move || {
                let candidate = crate::auto_pipeline::finalize_cloud_authoring_candidate(
                    &root,
                    &job_id,
                    &batch_id,
                    base_edit_version,
                    &raw,
                )?;
                Ok(candidate)
            }
        })
        .await;
        match finalized {
            Ok(candidate) => {
                // 开工：阶段推到 `reconciling`、状态落 `running`。这一条**先发出去**，
                // 用户在修复循环跑完之前就能看到「云端正在自动修复」，而不是等到最后
                // 才知道云端到底参与没有。返回 `None`（lease 丢失 / 已被取消）时不继续：
                // 后续每一条进度都会写进批次行，没有 lease 的写入是孤儿。
                let announced = advance(
                    &app,
                    &state,
                    &job_id,
                    STAGE_RECONCILING,
                    None,
                    Some("running"),
                    None,
                    None,
                    None,
                )
                .await;
                let local_snapshot = crate::reconcile::store::read_candidate(
                    &root,
                    &job_id,
                    &batch_id,
                    crate::reconcile::store::LOCAL_CANDIDATE_FILE,
                );
                let candidate_value = serde_json::to_value(&candidate).unwrap_or_else(
                    |error| serde_json::json!({"serializationError":error.to_string()}),
                );
                // 云端候选一律先进入编辑器：对齐只产出复核清单与来源锚点，不决定采用与否。
                // 仅灾难性失败（候选不可用 / 明显不是同一份卷子 / 无文本层且无法交叉核对）保留本地稿。
                let authoring_value =
                    serde_json::to_value(&candidate.authoring).unwrap_or(serde_json::Value::Null);
                let physical_shadow = crate::util::read_json_opt(
                    &crate::util::job_dir(&root, &job_id)
                        .join(crate::pdf_facts_shadow::SHADOW_ARTIFACT_FILE),
                )
                .ok()
                .flatten();
                // 原文抽样按原文件哈希取固定种子，同一份卷子每次抽到同样的句子。
                let alignment_config = crate::reconcile::alignment::AlignmentConfig {
                    sample_seed: candidate
                        .source_sha256
                        .get(..16)
                        .and_then(|prefix| u64::from_str_radix(prefix, 16).ok())
                        .unwrap_or(0),
                    ..Default::default()
                };
                let alignment_outcome = match physical_shadow.as_ref() {
                    Some(shadow) => crate::reconcile::alignment::assess_alignment(
                        shadow,
                        &authoring_value,
                        &alignment_config,
                    ),
                    None => crate::reconcile::alignment::AlignmentOutcome::NoTextLayer,
                };
                let local_authoring_snapshot =
                    crate::reconcile::store::read_local_authoring_snapshot(
                        &root, &job_id, &batch_id,
                    )
                    .ok()
                    .flatten();
                let plan = local_snapshot.as_ref().map(|local| {
                    crate::cloud_adoption::plan_adoption(
                        &candidate_value,
                        &serde_json::to_value(local).unwrap_or(serde_json::Value::Null),
                        &alignment_outcome,
                        local_authoring_snapshot.as_ref(),
                    )
                });
                let mut document_reasons: Vec<String> = Vec::new();
                let mut flagged_groups: Vec<(String, Vec<String>)> = Vec::new();
                let mut passage_flags: Vec<String> = Vec::new();
                let mut adoption_result = None;
                let mut review_records: Vec<serde_json::Value> = Vec::new();
                let mut needs_cloud_review: Vec<serde_json::Value> = Vec::new();
                match plan {
                    None => {
                        document_reasons.push("缺少冻结的本地候选，无法核对覆盖范围".to_string());
                    }
                    Some(plan) => {
                        document_reasons = plan.document_reasons.clone();
                        flagged_groups = plan.flagged_groups.clone();
                        passage_flags = plan.passage_flags.clone();
                        review_records = plan.review_records.clone();
                        needs_cloud_review = plan.needs_cloud_review.clone();
                        if document_reasons.is_empty() && announced.is_ok() {
                            let alignment = match &alignment_outcome {
                                crate::reconcile::alignment::AlignmentOutcome::Assessed(report) => {
                                    Some(report.as_ref())
                                }
                                crate::reconcile::alignment::AlignmentOutcome::NoTextLayer => None,
                            };
                            match crate::cloud_adoption::adopt_cloud_primary(
                                &root,
                                &job_id,
                                &batch_id,
                                candidate.base_edit_version,
                                &authoring_value,
                                alignment,
                            ) {
                                Ok(result) => adoption_result = Some(result),
                                Err(error) => document_reasons.push(format!(
                                    "云端候选未能通过并发版本与正式稿校验，已回退到本地稿校核：{error}"
                                )),
                            }
                        } else if document_reasons.is_empty() {
                            document_reasons.push("云端校核租约已失效，未写入云端候选".to_string());
                        }
                    }
                }
                if let Some(result) = adoption_result.as_ref() {
                    // 依赖单元里无法在编辑器渲染、或本地独有的单元保留本地稿，必须进复核清单。
                    for task_id in result
                        .deferred_task_ids
                        .iter()
                        .chain(result.local_only_task_ids.iter())
                    {
                        needs_cloud_review.push(
                            serde_json::json!({"taskId": task_id, "reason": "unit_deferred"}),
                        );
                    }
                }
                let adopted = adoption_result
                    .as_ref()
                    .is_some_and(|r| !r.adopted_task_ids.is_empty());
                let saved_authoring = open_library_connection(&root)
                    .ok()
                    .and_then(|conn| {
                        crate::library::repository::get_canonical_ds(&conn, &job_id)
                            .ok()
                            .flatten()
                    })
                    .map(|(doc, _)| doc);
                if adopted {
                    let mut accepted = candidate_value.clone();
                    if let Some(doc) = saved_authoring.as_ref() {
                        accepted["authoring"] = doc.clone();
                    }
                    adopted_cloud_candidate_for_answers = Some(accepted);
                }
                let passage_adopted = adoption_result
                    .as_ref()
                    .is_some_and(|result| result.passage_adopted);
                let flagged_json = flagged_groups
                    .iter()
                    .map(|(task_id, reasons)| {
                        serde_json::json!({ "taskId": task_id, "reasons": reasons })
                    })
                    .collect::<Vec<_>>();
                let adoption_info = if let Some(result) = adoption_result.as_ref() {
                    let covered_question_numbers = crate::cloud_adoption::adopted_question_numbers(
                        &authoring_value,
                        &result.adopted_task_ids,
                    );
                    if adopted {
                        // 云端内容已进入编辑器：把被覆盖的识别决策置为作废，用户不再本地/云端二选一。
                        if let Err(error) =
                            crate::reconcile::commands::supersede_cloud_adopted_decisions(
                                &root,
                                &batch_id,
                                &covered_question_numbers,
                                &result.adopted_task_ids,
                            )
                        {
                            eprintln!(
                                "[processing] supersede cloud-adopted decisions failed for {job_id}: {error}"
                            );
                        }
                    }
                    serde_json::json!({
                        "status": if result.deferred_task_ids.is_empty() { "adopted" } else { "partial" },
                        "adopted": !result.adopted_task_ids.is_empty(),
                        "adoptedTaskIds": result.adopted_task_ids,
                        "passageAdopted": passage_adopted,
                        "deferredTaskIds": result.deferred_task_ids,
                        "localOnlyTaskIds": result.local_only_task_ids,
                        "editVersion": result.edit_version,
                        "coveredQuestionNumbers": covered_question_numbers,
                        "flaggedGroups": flagged_json,
                        "passageFlags": passage_flags,
                        "preservedGroupIds": result.preserved_group_ids,
                        "reviewRecords": review_records,
                        "needsCloudReview": needs_cloud_review,
                        "reason": "云端候选已进入编辑器，对不上原卷或需补证的内容交云端校核；用户修改已保留。"
                    })
                } else {
                    let reason = if !document_reasons.is_empty() {
                        format!(
                            "未采纳云端候选，继续按本地稿校核：{}",
                            document_reasons.join("；")
                        )
                    } else {
                        "云端候选没有可进入编辑器的题组，保留本地稿。".to_string()
                    };
                    serde_json::json!({
                        "status": "not_adopted",
                        "adopted": false,
                        "passageAdopted": false,
                        "documentReasons": document_reasons,
                        "flaggedGroups": flagged_json,
                        "reviewRecords": review_records,
                        "needsCloudReview": needs_cloud_review,
                        "reason": reason,
                        "fallback": "local_draft"
                    })
                };
                let candidate_adoption = Some(adoption_info.clone());
                // 先把采纳判定写进批次行，再发内容变更通知：工作区同一次刷新即可拿到
                // 新稿与非打断式提示。撤销入口仍等本轮修复终态后开放。
                if announced.is_ok() {
                    let edit_version = adoption_result
                        .as_ref()
                        .map(|result| result.edit_version)
                        .or_else(|| {
                            open_library_connection(&root).ok().and_then(|conn| {
                                crate::library::repository::current_edit_version(&conn, &job_id)
                                    .ok()
                                    .flatten()
                            })
                        })
                        .unwrap_or(base_edit_version);
                    let running = serde_json::json!({
                        "status": crate::cloud_repair::REPAIR_STATUS_RUNNING,
                        "editVersion": edit_version,
                        "appliedCount": 0,
                        "rounds": 0,
                        "remainingTasks": [],
                        "adjudicatedCount": 0,
                        "finishNote": null,
                        "lastError": null,
                        "undoAvailable": false,
                        "repairRunId": null,
                        "candidateAdoption": adoption_info
                    });
                    if let Ok(conn) = open_library_connection(&root) {
                        if crate::reconcile::store::write_batch_repair(&conn, &batch_id, &running)
                            .is_ok()
                        {
                            if adopted {
                                let _ = notify_item_content_changed(&conn, &app, &job_id);
                            }
                        }
                    }
                }
                if announced.is_ok() && !state.cancelled.read().await.contains(&job_id) {
                    if let Some(profile) = resolved_profile.as_deref() {
                        run_cloud_answer_page(
                            &root,
                            &job_id,
                            &batch_id,
                            profile,
                            &state,
                            adopted_cloud_candidate_for_answers.clone(),
                        )
                        .await;
                        answer_page_ran = true;
                    }
                }
                // 云端 permit 覆盖整段修复循环的模型调用（每个回合一次请求）。
                let cloud_permit = state.cloud_permits.clone().acquire_owned().await;
                let repair = if announced.is_err() {
                    Err("cloud_repair_lease_lost_before_start".to_string())
                } else {
                    let adoption_for_repair_progress = candidate_adoption.clone();
                    let adoption_for_repair_summary = candidate_adoption.clone();
                    let adopted_for_repair = adopted;
                    run_blocking({
                        let root = root.clone();
                        let job_id = job_id.clone();
                        let batch_id = batch_id.clone();
                        let profile = resolved_profile.clone();
                        let state = state.clone();
                        let app = app.clone();
                        let review_targets_for_repair = needs_cloud_review.clone();
                        move || {
                            let probe_job_id = job_id.clone();
                            let probe_root = root.clone();
                            let cancelled_probe = move || -> bool {
                                state
                                    .cancelled
                                    .try_read()
                                    .map(|guard| guard.contains(&probe_job_id))
                                    .unwrap_or(false)
                                    || durable_cancel_requested(&probe_root, &probe_job_id)
                            };
                            let repair_run_id = crate::cloud_repair::repair_run_id_for(&batch_id);
                            // 进度出口：写进**批次行**（前端读取权威）并推一次事件。
                            //
                            // 为什么连事件一起发：内容变了而界面不知道，是这条链上最容易
                            // 出现、又最难察觉的缺陷——稿子已经改好，画布还是旧的。云端
                            // 工具写入必须和人工编辑走同一条通知路径，否则「保存后画布会
                            // 刷新」这件事只在用户自己动手时成立。
                            //
                            // 写库 / 发事件失败都不打断修复：进度是**报告**，不是修复本身。
                            // 把它变成致命错误，等于让一次通知失败毁掉已经落地的修改。
                            let progress_job_id = job_id.clone();
                            let progress_root = root.clone();
                            let progress_batch_id = batch_id.clone();
                            let progress_app = app.clone();
                            let progress_adoption = adoption_for_repair_progress;
                            let progress = move |update: crate::cloud_repair::RepairProgress| {
                                let mut summary = update.to_json();
                                if let Some(adoption) = progress_adoption.as_ref() {
                                    summary["candidateAdoption"] = adoption.clone();
                                }
                                let Ok(conn) = open_library_connection(&progress_root) else {
                                    return;
                                };
                                if crate::reconcile::store::write_batch_repair(
                                    &conn,
                                    &progress_batch_id,
                                    &summary,
                                )
                                .is_err()
                                {
                                    return;
                                }
                                let _ = notify_item_content_changed(
                                    &conn,
                                    &progress_app,
                                    &progress_job_id,
                                );
                            };
                            let request = crate::cloud_repair::RepairRunRequest {
                                root: &root,
                                item_id: &job_id,
                                job_id: &job_id,
                                batch_id: &batch_id,
                                repair_run_id: &repair_run_id,
                                max_rounds: crate::cloud_repair::DEFAULT_MAX_REPAIR_ROUNDS,
                                deadline: std::time::Instant::now()
                                    + std::time::Duration::from_millis(
                                        crate::cloud_repair::DEFAULT_REPAIR_TIMEOUT_MS,
                                    ),
                                cancelled: &cancelled_probe,
                                progress: Some(&progress),
                                review_targets: &review_targets_for_repair,
                            };
                            let report = crate::cloud_repair::run_repair_loop(
                                &request,
                                |context, observations| {
                                    crate::auto_pipeline::repair_authoring_step_through_gateway(
                                        &root,
                                        &job_id,
                                        profile.as_deref(),
                                        context,
                                        observations,
                                    )
                                },
                            )?;
                            // 修复摘要：**同一份 payload** 既落盘（诊断副本）也随后写进
                            // 批次行（前端读取权威）。只构造一次，避免两处形状漂移。
                            // **完成判据始终是当前 canonical**，这份摘要不参与判定。
                            let mut summary =
                                report.to_json(report.applied_count > 0 || adopted_for_repair);
                            if let Some(adoption) = adoption_for_repair_summary.as_ref() {
                                summary["candidateAdoption"] = adoption.clone();
                            }
                            crate::reconcile::store::write_repair_summary(
                                &root, &job_id, &batch_id, &summary,
                            )?;
                            Ok((report, summary))
                        }
                    })
                    .await
                };
                match repair {
                    Ok((report, summary)) => {
                        repair_status = Some(report.status.to_string());
                        repair_applied = report.applied_count as i64;
                        repair_remaining = report.remaining_tasks.len() as i64;
                        repair_error = report.last_error.clone();
                        repair_summary = Some(summary);
                    }
                    Err(error) => {
                        // 修复循环本身失败：已提交的有效修改保留，状态如实记录。
                        repair_status =
                            Some(crate::cloud_repair::REPAIR_STATUS_UNAVAILABLE.to_string());
                        repair_error = Some(error.clone());
                        // **终态必须落盘**。循环一开工就把批次行写成了 `running`，而这里
                        // 拿到 Err 的两种情形（`run_blocking` 的 join 失败 = 任务 panic，
                        // 或 `announced.is_err()` = 开工前就丢了 lease）都发生在循环之外，
                        // 循环自己没机会写终态。以前这里只设 `repair_status`，
                        // `repair_summary` 保持 None，下面那次 `write_batch_repair` 整块被
                        // 跳过 —— 批次行于是**永久停在 running**，而同一时刻 job 行已经是
                        // failed。前端读的是批次行（`repair_json` 是读取权威），用户永远
                        // 看到「云端正在自动修复」，与任务行互相矛盾。
                        let mut unavailable = crate::cloud_repair::unavailable_summary(
                            &root, &job_id, &batch_id, &error,
                        );
                        if let Some(adoption) = candidate_adoption.as_ref() {
                            unavailable["candidateAdoption"] = adoption.clone();
                        }
                        repair_summary = Some(unavailable);
                    }
                }
                drop(cloud_permit);
            }
            Err(error) => {
                repair_status = Some(crate::cloud_repair::REPAIR_STATUS_UNAVAILABLE.to_string());
                repair_error = Some(error);
            }
        }
    }

    // 云端**拉取本身失败**（网关报错 / 候选生产失败）：上面那个 `if let Some(Ok(..))`
    // 不会进来，于是 `repair_status` 会保持 `None`，任务行最后就会沿用本地周期的
    // `not_run`——把一次真实的云端失败说成「本次没有云端参与」。这里显式把它记成
    // `unavailable`（→ 映射为 `failed`），并保留真实错误码。
    if let Some((status, error)) = repair_status_for_failed_cloud_fetch(cloud_fetched.as_ref()) {
        repair_status = Some(status);
        repair_error = Some(error);
    }

    // 修复摘要写库（批次行由上面的本地周期建出）。
    //
    // 修复过程中的进度（`running` / 已修数量 / 当前版本）在循环内部就已经按批写进同一
    // 列了；这里补的是**最终**那一份：剩余任务、裁定条数、能不能撤销。
    //
    // 为什么要写库而不是只留 artifact：artifact 是诊断副本，会被清理策略回收、job 目录
    // 重建后也不在；「这次修复到什么状态、还剩哪些用户任务、能不能撤销」是前端每次打开
    // 都要读的产品状态，必须和批次一起可查。写库失败**不**推翻已经落地的有效修改，也
    // 不谎报云端失败：只把错误如实记进 `repair_error`，让诊断看得到，状态维持修复循环
    // 自己给出的那份。
    if let Some(summary) = repair_summary.as_ref() {
        let written = run_blocking({
            let root = root.clone();
            let batch_id = batch_id.clone();
            let summary = summary.clone();
            move || {
                let conn = crate::library::repository::open_library_connection(&root)?;
                crate::reconcile::store::write_batch_repair(&conn, &batch_id, &summary)
            }
        })
        .await;
        if let Err(error) = written {
            // 只在还没有更具体的错误时记录，别覆盖修复循环自己报的失败原因。
            repair_error.get_or_insert(error);
        }
    }

    if launch_cloud
        && !answer_page_ran
        && freeze_error.is_none()
        && !state.cancelled.read().await.contains(&job_id)
    {
        if let Some(profile) = resolved_profile.as_deref() {
            run_cloud_answer_page(
                &root,
                &job_id,
                &batch_id,
                profile,
                &state,
                adopted_cloud_candidate_for_answers.clone(),
            )
            .await;
        }
    }
    // Retention runs only after all machine writes are terminal; empty runs keep previous undo.
    if let Ok(conn) = open_library_connection(&root) {
        let run_id = crate::cloud_repair::repair_run_id_for(&batch_id);
        if let Err(error) =
            crate::library::repository::finalize_cloud_run_retention(&conn, &job_id, &run_id)
        {
            eprintln!("[processing] cloud retention failed: {error}");
        }
    }
    if let Err(error) = crate::reconcile::store::prune_completed_artifacts_for_item(&root, &job_id)
    {
        eprintln!("[processing] cloud artifact retention failed: {error}");
    }
    // 云端**真的跑过**就以修复状态为准：本地周期看不见云端，会把 cloud_status 标成
    // `not_run`（= 本次没有云端参与），拿它描述一次真实的云端修复（成功或失败）都是谎报。
    if let Some(mapped) =
        cloud_status_for_job(launch_cloud, repair_status.as_deref(), repair_applied)
    {
        cloud_status = mapped;
    }
    // 同一个判定也要写进批次行：前端状态行读批次行，不改这一格的话，一次真实的云端
    // 失败在界面上与「未启用云端」无法区分（实测见 `write_batch_cloud_failure` 的注释）。
    //
    // 成功 / 部分成功 / 取消也一样要写：批次行那一格是本地周期写下的 `not_run`，
    // 留着它，前端会在一次已经改好稿的云端修复之后说「题稿已生成，可以开始编辑」。
    if let Some(stage) = batch_cloud_stage_for_job(
        launch_cloud,
        &cloud_status,
        repair_status.as_deref(),
        repair_error.as_deref(),
    ) {
        let written = run_blocking({
            let root = root.clone();
            let batch_id = batch_id.clone();
            let job_id = job_id.clone();
            move || {
                let conn = open_library_connection(&root)?;
                crate::reconcile::store::write_batch_cloud_stage(
                    &conn,
                    &batch_id,
                    &stage.chain_status,
                    &stage.stage_state,
                    stage.reason_code.as_deref(),
                    &stage.message,
                )?;
                // decision.json 是诊断产物、由本地周期以 cloud_enabled=false 写下
                // not_run/CLOUD_DISABLED；云端真的跑过就必须同源纠正，别让产物谎称未启用云端。
                crate::reconcile::store::update_decision_cloud_stage(
                    &root,
                    &job_id,
                    &batch_id,
                    &stage.chain_status,
                    stage.reason_code.as_deref(),
                )
            }
        })
        .await;
        if let Err(error) = written {
            // 写库失败不改判云端结论，只让诊断看得到。
            eprintln!("[processing] batch cloud failure write failed for {job_id}: {error}");
        }
    }
    let actionable_final = actionable.max(repair_remaining);

    let advance_result = advance(
        &app,
        &state,
        &job_id,
        STAGE_READY_FOR_REVIEW,
        Some("succeeded"),
        Some(&cloud_status),
        Some(&reconcile_status),
        Some(actionable_final),
        // 冻结失败是一次真实降级：留机器码供 UI / 诊断区分「云端自己失败」与
        // 「本地快照没能冻结、因此主动放弃裁决」，避免这种失败只活在 stderr 里。
        if freeze_error.is_some() {
            Some("FREEZE_SNAPSHOT_FAILED")
        } else {
            repair_error.as_deref()
        },
    )
    .await;
    if advance_result.is_err() {
        // G1 对抗审计 P1-3：lease 丢失（如睡眠唤醒、心跳瞬断）时允许
        // 免 lease 终态收尾——local 已成功 + reclaim 守卫保证无人接手。
        let finalized = tauri::async_runtime::spawn_blocking({
            let root = root.clone();
            let job_id = job_id.clone();
            let cloud_status = cloud_status.clone();
            let reconcile_status = reconcile_status.clone();
            move || {
                let conn = open_library_connection(&root)?;
                finalize_ready_without_lease(&conn, &job_id, &cloud_status, &reconcile_status)
            }
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|inner| inner)
        .unwrap_or(false);
        if !finalized {
            return;
        }
    }
    set_item_status_ready(&app, &job_id).await;
}

/// 任务行里的 `cloud_status`：**云端真实跑过就以修复状态为准**。
///
/// 为什么不能直接用本地周期报的值：本地周期这次以 `cloud_enabled = false` 运行，
/// 它看不见云端，会把状态标成 `not_run`（= 本次没有云端参与）。拿它描述一次真实的
/// 云端修复（成功或失败）都是谎报。
///
/// 返回 `None` 表示「保留本地周期给出的值」——只在云端**从未启动**时发生（无云导入，
/// 本地周期如实报 `not_run`）。云端启动了却拿不到结果（取消 / lease 丢失 / 冻结失败
/// 主动放弃）时返回 `failed`：那是「跑了但没拿到结果」，不是「没参与」。
/// 批次行的 cloud 阶段**必须与任务行来自同一个判定**。
///
/// `cloud_status_for_job` 已经把「云端起了却没拿到可用结果」判成 `failed` 并写进任务行，
/// 但批次行那一格仍是本地周期写下的 `not_run` / `CLOUD_DISABLED`（本地周期按设计看不见
/// 云端）。前端状态行读的是批次行，于是一次真实的云端超时在界面上被显示成
/// 「题稿已生成，可以开始编辑」——与「用户压根没启用云端」同一句话。
///
/// 返回 `None` 表示不改写：只在云端从未启动时发生（无云导入，`not_run` 是实话）。
/// 成功 / 部分成功 / 取消同样要改写——否则前端在一次已经改好稿的修复之后仍会说
/// 「题稿已生成，可以开始编辑」。失败原因码复用 `classify_cloud_error`。
#[derive(Debug, Clone, PartialEq)]
struct BatchCloudStage {
    /// `cloud_status` 列（`ChainStatusV1`：succeeded / partial / unusable / not_run）。
    chain_status: String,
    /// `stages_json.cloud.state`（`StageStateV1`，可表达 canceled）。
    stage_state: String,
    reason_code: Option<String>,
    message: String,
}

fn batch_cloud_stage_for_job(
    launch_cloud: bool,
    job_cloud_status: &str,
    repair_status: Option<&str>,
    repair_error: Option<&str>,
) -> Option<BatchCloudStage> {
    if !launch_cloud {
        return None;
    }
    let cancelled = repair_status == Some(crate::cloud_repair::REPAIR_STATUS_CANCELLED);
    match job_cloud_status {
        "failed" => {
            // 没有错误串也不能沉默：状态已经是 failed，必须给用户一句能行动的话。
            let error = repair_error
                .map(str::trim)
                .filter(|error| !error.is_empty())
                .unwrap_or("云端识别没有返回可用结果。");
            let failure = crate::reconcile::engine::classify_cloud_error(error);
            Some(BatchCloudStage {
                chain_status: failure.status.as_str().to_string(),
                stage_state: failure.status.as_str().to_string(),
                reason_code: Some(failure.reason_code),
                message: failure.message,
            })
        }
        "succeeded" => Some(BatchCloudStage {
            chain_status: "succeeded".to_string(),
            stage_state: "succeeded".to_string(),
            reason_code: None,
            message: "云端自动检查已完成。".to_string(),
        }),
        "partial" => Some(BatchCloudStage {
            chain_status: "partial".to_string(),
            stage_state: "partial".to_string(),
            reason_code: cancelled
                .then(|| crate::schema::recognition_v1::reason::CLOUD_REPAIR_CANCELLED.to_string()),
            message: if cancelled {
                "云端自动检查已取消，已完成的修改保留在题稿里。".to_string()
            } else {
                "云端自动检查已完成一部分。".to_string()
            },
        }),
        "not_run" if cancelled => Some(BatchCloudStage {
            chain_status: "not_run".to_string(),
            stage_state: "canceled".to_string(),
            reason_code: Some(
                crate::schema::recognition_v1::reason::CLOUD_REPAIR_CANCELLED.to_string(),
            ),
            message: "云端自动检查已取消，题稿没有被云端修改。".to_string(),
        }),
        _ => None,
    }
}

fn cloud_status_for_job(
    launch_cloud: bool,
    repair_status: Option<&str>,
    repair_applied: i64,
) -> Option<String> {
    if let Some(status) = repair_status {
        return Some(
            match status {
                crate::cloud_repair::REPAIR_STATUS_COMPLETED => "succeeded",
                crate::cloud_repair::REPAIR_STATUS_NEEDS_ATTENTION
                | crate::cloud_repair::REPAIR_STATUS_BUDGET_EXHAUSTED => "partial",
                // 取消。**只有一处修改都没落地**时才能说「本次没有云端参与」：
                // 取消发生在循环的第 N 轮，前面几轮可能已经改过权威稿（`appliedCount > 0`），
                // 稿子已经不是用户取消前看到的样子了。把这种情况报成 `not_run`，等于
                // 对用户说「这次云端没动手，稿子没变」——而它变了。
                crate::cloud_repair::REPAIR_STATUS_CANCELLED => {
                    if repair_applied > 0 {
                        "partial"
                    } else {
                        "not_run"
                    }
                }
                _ => "failed",
            }
            .to_string(),
        );
    }
    // 云端**启动过**却拿不到任何修复状态（中止 / lease 丢失 / 冻结失败主动放弃，或
    // 将来有人漏设 `repair_status`）：一律按失败处理。这里刻意**不**参考「有没有拿到
    // 云端结果」——成功分支必然留下修复状态，因此"起了云端但没状态"本身就是异常，
    // 宁可报失败让用户去查，也不能退回本地那个 `not_run` 谎称「没参与」。
    if launch_cloud {
        return Some("failed".to_string());
    }
    None
}

/// 云端拉取结果 → 「拉取失败」这一格的修复状态初值。
///
/// 为什么单独拎出来：主链里 `if let Some(Ok(raw)) = cloud_fetched` 只覆盖成功分支，
/// `Some(Err(..))` 会**静默穿过**——`repair_status` 保持 `None`，任务行最后就沿用本地
/// 周期的 `not_run`，把一次真实的云端失败说成「本次没有云端参与」。这一格必须有显式
/// 出口，且必须可测。
fn repair_status_for_failed_cloud_fetch(
    cloud_fetched: Option<&Result<serde_json::Value, String>>,
) -> Option<(String, String)> {
    match cloud_fetched {
        Some(Err(error)) => Some((
            crate::cloud_repair::REPAIR_STATUS_UNAVAILABLE.to_string(),
            error.clone(),
        )),
        _ => None,
    }
}

/// 把一段同步工作放到阻塞边界上执行（HTTP / 数据库 / 文件 IO 都不该占 async worker）。
///
/// 与 [`run_cycle_in_blocking_boundary`] 的区别：那个是识别周期的专用包装（带
/// `RecognitionCycleReport` 语义），这里是通用的、带真实错误上抛的版本。
/// 本地规则链只会产出一篇题稿：源文件看起来含多篇文章时记下提醒。
fn looks_multi_passage(page_texts: &[String]) -> bool {
    let mut passages = std::collections::BTreeSet::new();
    let mut numbers = std::collections::BTreeSet::new();
    for text in page_texts {
        for line in text.lines() {
            let line = line.trim().to_ascii_uppercase();
            if let Some(rest) = line.strip_prefix("READING PASSAGE") {
                let rest = rest.trim();
                if rest.len() == 1 && rest.chars().all(|c| c.is_ascii_digit()) {
                    passages.insert(rest.to_string());
                }
            }
        }
        for block in crate::ielts_grammar::source_coverage::declared_question_blocks(text) {
            numbers.extend(block);
        }
    }
    // 单篇最多十几道题；题号跨度超过 20 说明不止一篇。
    passages.len() > 1 || numbers.len() > 20
}

async fn record_fallback_multi_passage(root: &std::path::Path, job_id: &str) {
    let (root, job_id) = (root.to_path_buf(), job_id.to_string());
    let _ = tauri::async_runtime::spawn_blocking(move || {
        // 听力卷本来就是一卷 40 题，不是多篇文章。
        if crate::cloud_direct::is_listening(&root, &job_id) {
            return Ok(());
        }
        let job = crate::job_store::load_job(&root, &job_id)?;
        let (_, path) = crate::auto_pipeline::main_source_for_cloud(&root, &job)?;
        let texts: Vec<String> = crate::cloud_direct::pdf_page_text_layers(&path)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        if looks_multi_passage(&texts) {
            let conn = open_library_connection(&root)?;
            queue::record_cloud_direct_fallback_multi_passage(&conn, &job_id)?;
        }
        Ok::<(), String>(())
    })
    .await;
}

/// 直出链一次尝试的结局。
enum DirectAttempt {
    /// 成功并已收口（正式稿已写、阶段已推进 ready_for_review）。
    Completed,
    /// 取消 / lease 丢失：调用方直接返回，不再做任何事。
    Aborted,
    /// 失败：调用方回退到现有本地链。原因已由 [`fallback_reason`] 翻译成用户
    /// 可读文案并写进作业 progress（UI 可见），不只是日志。
    Fallback(String),
}

/// 机器错误码 → 用户可读的回退原因（设置页/作业记录同源）。
fn fallback_reason(error: &str) -> String {
    let code = root_error_code(error);
    if let Some(category) = cloud_failure_category(code) {
        return category.to_string();
    }
    match code {
        "NO_PROFILE" => "没有可用的云端配置".to_string(),
        "cloud_direct_source_not_pdf" => "该文件类型暂不走直出链".to_string(),
        "cloud_direct_no_evidence" => "原文件读不出文字层，也无法渲染页图".to_string(),
        "cloud_direct_write_failed" | "cloud_direct_canonical_not_seeded" => {
            "题稿写入失败".to_string()
        }
        _ => "云端直出未完成".to_string(),
    }
}
/// 直出失败 → 回退本地链前的状态复位：
/// - stage 推回 `local_recognition`（调用方随后的本地链会继续推进它）；
/// - `cloud_status=failed`：如实状态，同时释放「云端校核锁」（否则本地识别期间
///   用户被锁在编辑器外）；
/// - 原因写进 `progress.cloudDirectFallback`：UI 显示「云端直出失败（原因），
///   已改用本地识别」，作业记录里也能查到，不再只存在于日志。
async fn direct_fallback(
    app: &AppHandle,
    state: &Arc<ProcessingState>,
    job_id: &str,
    error: &str,
) -> DirectAttempt {
    eprintln!("[processing] cloud direct fallback to local chain for {job_id}: {error}");
    let reason = fallback_reason(error);
    let advanced = advance(
        app,
        state,
        job_id,
        STAGE_LOCAL_RECOGNITION,
        Some("running"),
        Some("failed"),
        None,
        None,
        None,
    )
    .await;
    // lease 丢失 / 已取消：不得再起本地链。
    if !matches!(&advanced, Ok((_, stage)) if stage != queue::STAGE_CANCELLED) {
        state.cancelled.write().await.remove(job_id);
        return DirectAttempt::Aborted;
    }
    let root = match app_root(app) {
        Ok(root) => root,
        Err(_) => return DirectAttempt::Fallback(reason),
    };
    let job_id_owned = job_id.to_string();
    let reason_owned = reason.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library_connection(&root)?;
        queue::record_cloud_direct_fallback(&conn, &job_id_owned, &reason_owned)
    })
    .await;
    DirectAttempt::Fallback(reason)
}

type DirectWarmGuard = Option<tokio::sync::OwnedMutexGuard<Option<std::time::Instant>>>;

/// 等缓存预热闸门与云端名额。两段等待都可能很久，期间用户可能已经点了「停止」：
/// 拿到之后**再查一次**取消，取消了就返回 `None`（守卫随之释放），付费请求不发出。
async fn wait_for_direct_slot(
    state: &ProcessingState,
    root: &std::path::Path,
    job_id: &str,
    profile_id: Option<&str>,
) -> Option<(DirectWarmGuard, Result<tokio::sync::OwnedSemaphorePermit, tokio::sync::AcquireError>)> {
    // 缓存预热：请求内容不变，只调整发出时机——冷状态下第一份独占发出，
    // 其余等它完成后再并发，从而命中同一固定前缀的缓存。闸门先于 permit 获取，
    // 顺序固定，不会互相等待成死锁。
    let warm_key = format!(
        "{}:{}",
        profile_id.unwrap_or("default"),
        if crate::cloud_direct::is_listening(root, job_id) {
            "listening"
        } else {
            "reading"
        }
    );
    let gate = state.direct_cache_gate(warm_key).await;
    let warm_guard = gate.clone().lock_owned().await;
    let warming = warm_guard.is_none_or(|at| at.elapsed() >= DIRECT_CACHE_WARM_TTL);
    let warm_guard = if warming {
        Some(warm_guard)
    } else {
        drop(warm_guard);
        None
    };
    // 受控并发：cloud permit 只覆盖模型调用本身。
    let permit = state.cloud_permits.clone().acquire_owned().await;
    if state.cancelled.read().await.contains(job_id) || durable_cancel_requested(root, job_id) {
        return None;
    }
    Some((warm_guard, permit))
}

/// 直出链报错后要不要降级到本地规则链（只用于**落盘之前**的错误）。
/// 没有配置 / 非 PDF 照旧走本地链；其它云端错误只在还没有任何题稿时降级——已有题稿时
/// 保留原稿并如实报错（本地链不会覆盖它，降级只会假装重做过）。听力卷同样适用。
fn direct_error_falls_back(error: &str, has_draft: bool) -> bool {
    if error.starts_with("cloud_direct_source_not_pdf:") || error == "NO_PROFILE" {
        return true;
    }
    !has_draft && error != "processing_lease_lost"
}

fn has_existing_draft(root: &std::path::Path, job_id: &str) -> bool {
    // 读不到时按「有稿」处理：宁可报错，也不在不清楚现状时另起一份。
    open_library_connection(root)
        .and_then(|conn| crate::library::repository::get_canonical_ds(&conn, job_id))
        .map(|draft| draft.is_some())
        .unwrap_or(true)
}

/// 错误链里最能说明原因的那个稳定码（外层常是 `cloud_direct_batch_truncated:` 之类的
/// 包装）。只看开头几段，不扫描响应正文。
fn root_error_code(error: &str) -> &str {
    let mut segments = error.split(':');
    let first = segments.next().unwrap_or(error);
    if cloud_failure_category(first).is_some() {
        return first;
    }
    segments
        .take(3)
        .find(|segment| cloud_failure_category(segment).is_some())
        .unwrap_or(first)
}

/// 稳定错误码 → 用户看得懂的失败类别。
fn cloud_failure_category(code: &str) -> Option<&'static str> {
    Some(match code {
        "llm_http_connect_failed"
        | "llm_http_timeout"
        | "llm_http_transport_failed"
        | "llm_http_body_failed"
        | "llm_timeout_budget_exhausted"
        | "chatgpt_retry_network_failed"
        | "chatgpt_token_network_failed" => "网络不通或请求超时",
        "llm_http_401" | "llm_http_403" => "账号或密钥验证失败，请到设置里检查模型连接",
        "llm_http_402" | "llm_http_429" | "cloud_token_budget_exceeded" => {
            "额度不足或请求过于频繁"
        }
        "llm_json_parse_failed"
        | "llm_empty_content"
        | "llm_output_truncated"
        | "cloud_direct_batch_documents_empty"
        | "cloud_direct_batch_document"
        | "cloud_direct_batch_articles_all_failed"
        | "cloud_direct_batch_outcome_unusable"
        | "cloud_direct_output_unusable" => "返回的内容无法使用",
        code if code.starts_with("llm_http_5") => "云端服务暂时不可用",
        code if code.starts_with("llm_http_4") && code.len() == "llm_http_400".len() => {
            "请求被云端拒绝，请检查模型配置"
        }
        code if code.starts_with("chatgpt_") => "账号或密钥验证失败，请到设置里检查模型连接",
        _ => return None,
    })
}

/// 云端直出的调度器侧编排：推进阶段 → 持 cloud permit 调直出链 →
/// 落盘 + 播种权威稿 + 收口；失败回退本地链。
///
/// 跳过（旁路）的旧链环节：reconcile / 冻结基线 / plan_adoption /
/// adopt_cloud_primary / 修复循环 / 裁决 / 来源核验 / 独立答案页请求 /
/// 云端校核锁——直出成功即终稿，不再与任何本地结果合并。
async fn try_cloud_direct(
    app: &AppHandle,
    state: &Arc<ProcessingState>,
    root: &std::path::Path,
    job_id: &str,
    profile_id: Option<&str>,
) -> DirectAttempt {
    // 阶段推进与本地链共用同一台状态机：queued → cloud_recognition(running)。
    // local_status=not_run 如实说明「这条链没有本地首稿」。
    let advanced = advance(
        app,
        state,
        job_id,
        STAGE_CLOUD_RECOGNITION,
        Some("not_run"),
        Some("running"),
        None,
        None,
        None,
    )
    .await;
    let Ok((_, effective)) = advanced else {
        return DirectAttempt::Aborted; // lease 丢失 / 已取消
    };
    if effective == queue::STAGE_CANCELLED {
        state.cancelled.write().await.remove(job_id);
        return DirectAttempt::Aborted;
    }
    if state.cancelled.read().await.contains(job_id) {
        finish_cancelled(app, state, job_id).await;
        return DirectAttempt::Aborted;
    }
    let Some((warm_guard, _cloud_permit)) =
        wait_for_direct_slot(state, root, job_id, profile_id).await
    else {
        finish_cancelled(app, state, job_id).await;
        return DirectAttempt::Aborted;
    };
    let root_owned = root.to_path_buf();
    let job_id_owned = job_id.to_string();
    let profile_owned = profile_id.map(str::to_string);
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        crate::cloud_direct::run_exam_direct(&root_owned, &job_id_owned, profile_owned.as_deref())
    })
    .await
    .unwrap_or_else(|error| Err(format!("processing_join:{error}")));
    drop(_cloud_permit);
    // 一次真实发出的尝试（成功或失败）都结束预热，失败也不让后续任务串行排队。
    if let Some(mut guard) = warm_guard {
        *guard = Some(std::time::Instant::now());
    }
    if state.cancelled.read().await.contains(job_id) {
        finish_cancelled(app, state, job_id).await;
        return DirectAttempt::Aborted;
    }
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) if direct_error_falls_back(&error, has_existing_draft(root, job_id)) => {
            return direct_fallback(app, state, job_id, &error).await
        }
        Err(error) => {
            fail_direct_job(app, state, job_id, &error).await;
            return DirectAttempt::Aborted;
        }
    };
    // 结构完全不可用的产物不会到这里（归一化阶段已判 Err）；编译有问题也保留并标注。
    // Loose ingest gate: a draft with an article but no questions (or questions
    // but no article) is still worth editing; the publish gate stays strict.
    if outcome
        .document
        .get("taskGroups")
        .and_then(Value::as_array)
        .is_none_or(|groups| groups.is_empty())
        && (outcome.document["modality"] == "listening"
            || outcome
                .document
                .pointer("/passage/content")
                .and_then(Value::as_array)
                .is_none_or(|content| content.is_empty()))
    {
        let error = "cloud_direct_batch_outcome_unusable";
        if direct_error_falls_back(error, has_existing_draft(root, job_id)) {
            return direct_fallback(app, state, job_id, error).await;
        }
        fail_direct_job(app, state, job_id, error).await;
        return DirectAttempt::Aborted;
    }
    // 落盘：诊断记录 + 保真度 + 可播种的题稿影子。
    let batch_committed_atomically = !outcome.source_pages.is_empty();
    let write_result = tauri::async_runtime::spawn_blocking({
        let worker_id = state.worker_id.clone();
        let root = root.to_path_buf();
        let job_id = job_id.to_string();
        move || {
            let ids = crate::cloud_direct::persist_direct_documents(
                &root, &job_id, &outcome, &worker_id,
            )?;
            crate::listening_audio::canonical_media::sync_item_audio_media(&root, &job_id)?;
            Ok(ids)
        }
    })
    .await
    .unwrap_or_else(|error| Err(format!("processing_join:{error}")));
    let document_ids = match write_result {
        Ok(ids) => ids,
        Err(error) => {
            if error == "processing_lease_lost" {
                return DirectAttempt::Aborted;
            }
            // A fan-out may already have durable rows. Do not overwrite its
            // first document with a local whole-PDF fallback after a write error.
            let error = format!("cloud_direct_batch_write_failed:{error}");
            fail_direct_job(app, state, job_id, &error).await;
            return DirectAttempt::Aborted;
        }
    };
    // 清掉上一轮回退留下的原因，并通知前端「权威稿变了」（重新识别场景下
    // 编辑器可能正开着旧稿）。
    let (root, job_id_owned, app_owned) = (root.to_path_buf(), job_id.to_string(), app.clone());
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library_connection(&root)?;
        queue::clear_cloud_direct_fallback(&conn, &job_id_owned)?;
        for id in document_ids {
            crate::processing::scheduler::notify_item_content_changed(&conn, &app_owned, &id)?;
        }
        Ok::<(), String>(())
    })
    .await;
    if batch_committed_atomically {
        state.cancelled.write().await.remove(job_id);
        return DirectAttempt::Completed;
    }
    // 收口：可打开编辑 + ready_for_review。云端成功；reconcile 未跑（not_run）。
    let settled = advance(
        app,
        state,
        job_id,
        STAGE_READY_FOR_REVIEW,
        Some("not_run"),
        Some("succeeded"),
        Some("not_run"),
        Some(0),
        None,
    )
    .await;
    match settled {
        Ok((_, stage)) if stage == STAGE_READY_FOR_REVIEW => {
            set_item_status_ready(app, job_id).await
        }
        Ok(_) => return DirectAttempt::Aborted,
        Err(error) => {
            eprintln!("[processing] cloud direct finalization failed for {job_id}: {error}");
            return DirectAttempt::Aborted;
        }
    }
    if state.cancelled.read().await.contains(job_id) {
        finish_cancelled(app, state, job_id).await;
        return DirectAttempt::Aborted;
    }
    DirectAttempt::Completed
}

async fn run_blocking<T, F>(work: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    match tauri::async_runtime::spawn_blocking(work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error),
        // join 失败 = panic 或阻塞任务被取消。绝不折叠成成功，也绝不吞掉。
        Err(error) => Err(format!("processing_join:{error}")),
    }
}

/// 识别周期的精简结果（调度器只关心阶段状态与待确认数量）。
#[derive(Debug, Clone)]
/// 一次识别周期的结果摘要。
///
/// `pub(crate)`：真实主链的回归用例要按生产顺序调用本地周期并断言「它自己成功了」，
/// 而这个判定只在调度器这一层产生（`summarize_cycle_report`）。结构体可见、字段保持
/// `pub(crate)`，是为了不把内部字段暴露成模块外可改的东西。
pub(crate) struct RecognitionCycleReport {
    pub(crate) cloud_status: String,
    pub(crate) reconcile_status: String,
    pub(crate) actionable_count: i64,
}

/// 链状态 → 任务行里的 `cloud_status`。
///
/// **`not_run` 必须原样透传**：它表示「本次没有云端参与」（未启用 / 未配置），
/// 与「云端跑了但失败」是两件不同的事。此前一律折叠成 `failed`，于是无云导入会在
/// 任务行里谎报云端失败，用户会去排查一个根本不存在的云端故障。

/// Answer extraction belongs to the same cloud run and precedes its final review.
async fn run_cloud_answer_page(
    root: &Path,
    job_id: &str,
    batch_id: &str,
    profile_id: &str,
    state: &ProcessingState,
    adopted_candidate: Option<serde_json::Value>,
) {
    let answer_profile = profile_id.to_string();
    let repair_run_id = crate::cloud_repair::repair_run_id_for(batch_id);
    let adopted_cloud_candidate = adopted_candidate;
    let answer_permit = state.cloud_permits.clone().acquire_owned().await;
    let answer_result = run_blocking({
        let root = root.to_path_buf();
        let job_id = job_id.to_string();
        let adopted_cloud_candidate = adopted_cloud_candidate.clone();
        let answer_cancelled = state.cancelled.clone();
        move || {
            let cancelled = || {
                answer_cancelled
                    .try_read()
                    .map(|guard| guard.contains(&job_id))
                    .unwrap_or(true)
            };
            // 同一个答案页步骤：服务暂时不可用时自动再试一次，结果写回工作区读的
            // `parser.visionAnswerExtraction`（此前这里只打日志，界面看不到这次识别）。
            let result = super::answer_page::run_answer_page_step(
                &root,
                &job_id,
                &answer_profile,
                &mut |root, job_id, profile| {
                    crate::auto_pipeline::recognize_and_apply_pdf_answers_for_run(
                        root,
                        job_id,
                        profile,
                        adopted_cloud_candidate.as_ref(),
                        Some(&repair_run_id),
                        Some(&cancelled),
                    )
                },
            );
            drop(answer_permit);
            result
        }
    })
    .await;
    match answer_result {
        Ok(report) => {
            if report.get("failure").is_some() {
                eprintln!("[processing] answer-page recognition kept unresolved answers for {job_id}: {report}");
            }
        }
        Err(error) => {
            // This is a conservative enrichment failure, not a reason to
            // discard the valid draft or pretend that answers were found.
            eprintln!("[processing] answer-page recognition failed for {job_id}: {error}");
        }
    }
}

fn chain_status_to_job_status(raw: &str) -> String {
    match raw {
        "succeeded" => "succeeded",
        "partial" => "partial",
        "not_run" => "not_run",
        _ => "failed",
    }
    .to_string()
}

/// 「核验 + 裁决」周期的失败来源。
///
/// 两者必须分开：
/// - `Joined` = 阻塞任务 **panic 或被取消**，周期内到底做到哪一步无法断言；
/// - `Failed` = 周期跑完并如实返回了 `Err`（读稿失败 / 落盘失败等）。
///
/// 两者都**不允许**被当成「周期成功」，也不允许被静默丢弃。修复前这个周期是
/// **在 async 上下文里直接同步调用**的，于是它内部的一次 panic 会直接带走整个
/// `run_job` 任务：任务行停在 `local_recognition` / `cloud_recognition`，
/// 既没有终态也没有错误码，只能等下次启动 `recover_on_startup` 才脱困——
/// 这就是「任务停留在处理中」的成因。
#[derive(Debug, Clone, PartialEq, Eq)]
enum CycleFailure {
    Joined(String),
    Failed(String),
}

impl CycleFailure {
    fn code(&self) -> &'static str {
        match self {
            CycleFailure::Joined(_) => CYCLE_JOIN_FAILED,
            CycleFailure::Failed(_) => CYCLE_FAILED,
        }
    }

    fn detail(&self) -> &str {
        match self {
            CycleFailure::Joined(error) | CycleFailure::Failed(error) => error,
        }
    }
}

/// 把同步的「核验 + 裁决」周期放到**正确的阻塞执行边界**上执行。
///
/// 为什么必须是阻塞边界（A3/A4 在真实调度器路径里 panic 的根因）：
/// 这条周期会经 `auto_pipeline::verify_source_answers_through_gateway` /
/// `adjudicate_divergence_through_gateway` 落到 `llm_gateway::openai_post_once`，
/// 那里构造 `reqwest::blocking::Client`。该客户端在 `reqwest::blocking::wait::timeout`
/// 里做三件**都不能发生在 async 运行时上下文里**的事：
///
/// 1. `wait::timeout` 开头调用 `enter()`（debug 构建），它会新建一个 shell runtime 并
///    调用 `Runtime::enter()`；在已经进入了 runtime 的线程上 `enter` 直接 panic：
///    「Cannot start a runtime from within a runtime.」
///    （`tokio::runtime::context::runtime::enter`）；
/// 2. 同一个 shell runtime 若在 async 上下文里析构，会 panic：
///    「Cannot drop a runtime in a context where blocking is not allowed.」
///    （`tokio::runtime::blocking::shutdown`）——所以**释放**也必须落在边界内；
/// 3. 请求与响应体读取用 `thread::park()` 等待，会把 async worker 线程整个挂住。
///
/// 第 1、2 条只在 `debug_assertions` 打开时触发（`wait::timeout::enter` 是
/// `#[cfg(debug_assertions)]` 的），产品侧实测到的正是第 2 条：
/// `thread 'tokio-rt-worker' panicked at tokio-1.52.3/src/runtime/blocking/shutdown.rs:51`
/// ——「A3 输入缓存已写、调用记录与输出都没有、受控服务零 POST」。**但 release 构建
/// 同样有病**：前两条退化成静默的 worker 阻塞（第 3 条不变），所以这条边界不是
/// 「只在 debug 下才需要」的补丁。
///
/// 因此**创建、请求、释放**必须在同一条阻塞线程上完成：一次 `spawn_blocking` 包住
/// **整段**同步周期，而不是把客户端单独挪出去。把这段抽成独立函数（而不是在每个调用点
/// 各写一遍 `spawn_blocking`）是为了让回归测试能对着**生产用的同一个边界**跑：
/// 测试里复刻一份等价代码，就永远测不到这个边界本身。
async fn run_cycle_in_blocking_boundary<F>(cycle: F) -> Result<RecognitionCycleReport, CycleFailure>
where
    F: FnOnce() -> Result<RecognitionCycleReport, String> + Send + 'static,
{
    match tauri::async_runtime::spawn_blocking(cycle).await {
        Ok(Ok(report)) => Ok(report),
        Ok(Err(error)) => Err(CycleFailure::Failed(error)),
        // join 失败 = 周期 panic 或阻塞任务被取消。绝不折叠成成功，也绝不吞掉。
        Err(error) => Err(CycleFailure::Joined(error.to_string())),
    }
}

/// 云端全量识别 → 原文件核验 → 统一裁决 → 安全自动应用。
///
/// 本地链**不在这里重跑**：草稿在调度器上一阶段就已落库并发布可编辑。
/// 云端全量识别结果 `cloud_fetched` 由调度器在本地识别期间**并发拉取**后传入，
/// 这里直接复用，不再发起第二次网络调用。
///
/// `cloud_enabled = false` 用于**无云路径**（未启用云端 / 未解析到 profile）：此时仍要
/// 走完「本地候选 → 原文核验 → 裁决 → 落盘」，只把云端如实标成 `not_run`。**绝不能跳过**
/// ——跳过会让本地候选、原文核验、批次汇总全都不落盘，前端拿不到任何可解释的证据链；
/// 也**不能**用失败 profile 制造假失败来绕过这个缺口。
fn run_recognition_cycle(
    root: &Path,
    job_id: &str,
    profile_id: Option<&str>,
    cloud_enabled: bool,
    cloud_fetched: Result<serde_json::Value, String>,
    base_edit_version: i64,
) -> Result<RecognitionCycleReport, String> {
    // 注入点直接返回调度器已拉取的云端 JSON；不再调用真实网关。
    //
    // A3/A4 的预算与调用都留在这一层：判定层（`reconcile_batch` / `adjudicate` /
    // `verify_against_source`）不持状态、不发 HTTP，注入点只是两个 `Fn`。
    let adjudication_calls = std::cell::Cell::new(0u32);
    let adjudicator = |payload: &[serde_json::Value]| {
        model_channel_call(&adjudication_calls, |repair_note| {
            crate::auto_pipeline::adjudicate_divergence_through_gateway(
                root,
                job_id,
                profile_id,
                payload,
                repair_note,
            )
        })
    };
    // 核验通道单独持一份预算：它在裁决之前跑，共用额度会让它吃光裁决的份额。
    let source_verification_calls = std::cell::Cell::new(0u32);
    let source_verifier = |payload: &[serde_json::Value]| {
        model_channel_call(&source_verification_calls, |repair_note| {
            crate::auto_pipeline::verify_source_answers_through_gateway(
                root,
                job_id,
                profile_id,
                payload,
                repair_note,
            )
        })
    };
    let adjudicator_ref: crate::reconcile::engine::AdjudicationRunner<'_> = &adjudicator;
    let source_verifier_ref: crate::reconcile::engine::SourceVerifyRunner<'_> = &source_verifier;
    let report = crate::reconcile::commands::run_recognition_cycle_core_with_channels(
        root,
        job_id,
        profile_id,
        cloud_enabled,
        base_edit_version,
        &|_root, _job_id, _profile_id| cloud_fetched.clone(),
        Some(source_verifier_ref),
        Some(adjudicator_ref),
    )?;
    Ok(summarize_cycle_report(report))
}

/// 模型通道的调用预算与「一次受约束修复」。
///
/// A3（原文件核验）与 A4（分歧裁决）共用这段策略，但**各持一份预算**：
/// 核验在裁决之前跑，两者共用一份额度会让核验吃光裁决的份额——那不是「有界」，
/// 那是裁决通道在真实生产路径上静默失效，而测试因为直接注入桩函数根本发现不了。
/// 单次导入的真实上限因此是 `2 × MAX_ADJUDICATION_MODEL_CALLS`。
///
/// 第一次被拒时把**校验器的原话**回给模型再问一次，而不是空转重试：
/// 不带被拒原因的重试只会拿到同一种错误——那不是修复，只是多烧一次配额。
fn model_channel_call<F>(
    calls: &std::cell::Cell<u32>,
    invoke: F,
) -> Result<serde_json::Value, crate::reconcile::engine::ModelCallFailure>
where
    F: Fn(Option<&str>) -> Result<serde_json::Value, String>,
{
    use crate::reconcile::engine::ModelCallFailure;
    let budget = crate::schema::recognition_v1::MAX_ADJUDICATION_MODEL_CALLS;
    if calls.get() >= budget {
        return Err(ModelCallFailure::BudgetExhausted);
    }
    calls.set(calls.get() + 1);
    match invoke(None) {
        Ok(value) => Ok(value),
        Err(error) => {
            let repairs = crate::schema::recognition_v1::MAX_CONSTRAINED_REPAIRS;
            if repairs == 0 || calls.get() >= budget {
                return Err(ModelCallFailure::Model(error));
            }
            calls.set(calls.get() + 1);
            invoke(Some(&error)).map_err(ModelCallFailure::Model)
        }
    }
}

/// **无云路径**：云端链由核心如实标成 `not_run`（`CLOUD_DISABLED`），而本地候选、
/// 原文核验、批次汇总**照常完整落盘**——这正是「无云分支不再跳过 reconcile」的落点。
///
/// 注入点在此路径上**不可达**（`cloud_enabled = false` 是云端选择的第一分支）。若将来
/// 有人改坏了这个前置判断，这里会返回一个显式错误，被外层记成 `RECONCILE_FAILED`，
/// 而不是静默地假装云端跑过、更不是拿一个假失败 profile 去顶替。
///
/// `pub(crate)` 是为了让「真实主链」的回归用例能按**生产顺序**调用它（本地周期 → 接身份
/// → 修复循环），而不是在测试里另写一份等价的调用序列——那样测的就不是产品那条链了。
pub(crate) fn run_local_only_recognition_cycle(
    root: &Path,
    job_id: &str,
    base_edit_version: i64,
) -> Result<RecognitionCycleReport, String> {
    let report = crate::reconcile::commands::run_recognition_cycle_core(
        root,
        job_id,
        None,
        false,
        base_edit_version,
        &|_root, _job_id, _profile_id| Err("cloud_runner_invoked_on_no_cloud_path".to_string()),
    )?;
    Ok(summarize_cycle_report(report))
}

pub(crate) fn run_local_only_recognition_cycle_for_batch(
    root: &Path,
    job_id: &str,
    base_edit_version: i64,
    batch_id: &str,
) -> Result<RecognitionCycleReport, String> {
    let report = crate::reconcile::commands::run_recognition_cycle_core_for_batch(
        root,
        job_id,
        None,
        false,
        base_edit_version,
        batch_id,
        &|_root, _job_id, _profile_id| Err("cloud_runner_invoked_on_no_cloud_path".to_string()),
    )?;
    Ok(summarize_cycle_report(report))
}

fn summarize_cycle_report(report: Value) -> RecognitionCycleReport {
    let cloud_status = chain_status_to_job_status(
        report
            .get("cloudCandidateStatus")
            .and_then(Value::as_str)
            .unwrap_or("failed"),
    );
    // 待办数与视图同源（`DecisionItemV1::is_actionable`），由核心直接给出，不再由
    // `summary.needsReview + summary.unverifiable` 拼出来。
    let actionable_count = report
        .get("actionableCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    RecognitionCycleReport {
        cloud_status,
        // 裁决跑完即算完成；云端不可用会体现在 cloud_status 与 chain_status 里。
        reconcile_status: "succeeded".to_string(),
        actionable_count,
    }
}

// 任务调度器在识别起飞前冻结编辑版本；之后本地候选来自本次识别生成的 shadow 文件。
// 下列直接调用入口仍可在未提供任务基线时，使用读取到的正式稿版本（供既有测试与本地周期复用）。

/// 冻结本地候选快照；生产调度器传入本次识别起飞前捕获的正式稿版本。
///
/// 本地识别稿按 `batch_id = (job_id, source_sha256, base_edit_version)` 落盘。
/// `run_recognition_cycle_core`
/// 在裁决前会通过 `store::read_candidate` 读到这份快照，并因 `resolve_local_snapshot` 的
/// 「同一批次复用已冻结候选」分支而采用它——于是稍后比对的是本次识别的本地结果，而不是
/// 用户编辑后的正式稿；迟到的云端结果也能把基线之后的保存识别为受保护目标。
///
/// 初次处理的 `attempt = 0` 保持历史批次语义；用户重试传入新的 attempt，因而写入新的
/// candidate/journal 身份，避免把旧的幂等记录误当成新识别结果。
///
/// 传入的基线只描述识别开始前的编辑版本；正式稿可能在此之后推进版本，这是要保护的
/// 并发用户行为。若本地 shadow 缺失且正式稿已推进，不能把较新的正式稿伪装成本地快照，
/// 必须失败并跳过自动裁决。
///
/// **每一步失败都必须上抛，不得静默吞掉。** 调用方拿「冻结成功」当作「迟到结果不覆盖
/// 用户修改」护栏的前提：一旦快照缺失，`resolve_local_snapshot`（`reconcile/engine.rs`）
/// 会退回「按当前稿现场重投影」分支，裁决就会把用户编辑后的稿当成本地识别结果，
/// 于是「云端运行期间用户改了稿」永远检测不到、迟到结果照样覆盖用户修改——正是本
/// 修复要消灭的缺陷。因此这里把连接 / 取稿 / 落盘三处失败逐一如实上抛。
fn freeze_local_candidate_snapshot(root: &Path, job_id: &str) -> Result<i64, String> {
    freeze_local_candidate_snapshot_for_attempt(root, job_id, 0)
}

pub(crate) fn freeze_local_candidate_snapshot_for_attempt(
    root: &Path,
    job_id: &str,
    attempt: i64,
) -> Result<i64, String> {
    freeze_local_candidate_snapshot_for_attempt_with_baseline(root, job_id, attempt, None)
}

fn freeze_local_candidate_snapshot_for_attempt_with_baseline(
    root: &Path,
    job_id: &str,
    attempt: i64,
    attempt_base_edit_version: Option<i64>,
) -> Result<i64, String> {
    let conn = open_library_connection(root)
        .map_err(|error| format!("open_library_connection_failed:{error}"))?;
    let (canonical, current_edit_version) =
        crate::library::repository::get_canonical_ds(&conn, job_id)
            .map_err(|error| format!("read_canonical_failed:{error}"))?
            .ok_or_else(|| format!("canonical_not_seeded:{job_id}"))?;
    let base_edit_version = attempt_base_edit_version.unwrap_or(current_edit_version);
    if base_edit_version > current_edit_version {
        return Err(format!(
            "recognition_baseline_ahead:baseline={base_edit_version}:current={current_edit_version}"
        ));
    }
    let source_sha256 = commands::source_sha256_for_job(root, job_id);
    let batch_id = commands::recognition_batch_id_for_attempt(
        job_id,
        &source_sha256,
        base_edit_version,
        attempt,
    );
    // The auto pipeline has just produced the fresh recognition artifact for
    // this attempt.  It is a candidate input only; the canonical document
    // above remains the user-authored baseline and is never replaced here.
    let local_authoring = crate::util::read_json_opt(
        &crate::util::job_dir(root, job_id)
            .join(crate::authoring_v2_commands::AUTHORING_V2_SHADOW_FILE),
    )?
    .or_else(|| (base_edit_version == current_edit_version).then_some(canonical))
    .ok_or_else(|| {
        format!(
            "local_authoring_shadow_missing_after_edit:baseline={base_edit_version}:current={current_edit_version}"
        )
    })?;
    store::write_local_authoring_snapshot(
        root,
        &batch_id,
        job_id,
        base_edit_version,
        &source_sha256,
        &local_authoring,
    )
    .map_err(|error| format!("write_local_authoring_snapshot_failed:{error}"))?;
    let snapshot = candidate::local_candidate_from_authoring(
        &local_authoring,
        &batch_id,
        job_id,
        job_id,
        job_id,
        &source_sha256,
        base_edit_version,
    );
    store::write_candidate(root, &batch_id, &snapshot, store::LOCAL_CANDIDATE_FILE)
        .map_err(|error| format!("write_local_snapshot_failed:{error}"))?;
    Ok(base_edit_version)
}

fn retry_stage_write<T>(mut write: impl FnMut() -> Result<T, String>) -> Result<T, String> {
    for attempt in 0..5 {
        match write() {
            Ok(value) => return Ok(value),
            Err(error) if error == "processing_lease_lost" || attempt == 4 => return Err(error),
            Err(error) => {
                eprintln!(
                    "[processing] stage write attempt {} failed: {error}; retrying",
                    attempt + 1
                );
                std::thread::sleep(Duration::from_millis(100 * (attempt + 1)));
            }
        }
    }
    unreachable!()
}

fn persist_stage_with_retry(
    conn: &rusqlite::Connection,
    job_id: &str,
    worker_id: &str,
    stage: &str,
    local: Option<&str>,
    cloud: Option<&str>,
    reconcile: Option<&str>,
    actionable: Option<i64>,
    error: Option<&str>,
) -> Result<(i64, String), String> {
    retry_stage_write(|| {
        if !renew_lease(conn, job_id, worker_id)? {
            return Err("processing_lease_lost".into());
        }
        advance_stage(
            conn, job_id, worker_id, stage, local, cloud, reconcile, actionable, error,
        )?
        .ok_or_else(|| "processing_lease_lost".to_string())
    })
    .or_else(|error| {
        if error == "processing_lease_lost" {
            return Err(error);
        }
        eprintln!("[processing] advance failed for {job_id}: {error}");
        retry_stage_write(|| {
            advance_stage(
                conn,
                job_id,
                worker_id,
                STAGE_FAILED,
                None,
                None,
                None,
                None,
                Some("PROCESSING_ADVANCE_FAILED"),
            )?
            .ok_or_else(|| "processing_lease_lost".to_string())
        })?;
        Err(error)
    })
}

async fn advance(
    app: &AppHandle,
    state: &Arc<ProcessingState>,
    job_id: &str,
    stage: &str,
    local_status: Option<&str>,
    cloud_status: Option<&str>,
    reconcile_status: Option<&str>,
    actionable_count: Option<i64>,
    last_error_code: Option<&str>,
) -> Result<(i64, String), String> {
    let root = app_root(app)?;
    let worker_id = state.worker_id.clone();
    let job_id_owned = job_id.to_string();
    let stage_owned = stage.to_string();
    let local_owned = local_status.map(str::to_string);
    let cloud_owned = cloud_status.map(str::to_string);
    let reconcile_owned = reconcile_status.map(str::to_string);
    let error_owned = last_error_code.map(str::to_string);
    let result = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library_connection(&root)?;
        persist_stage_with_retry(
            &conn,
            &job_id_owned,
            &worker_id,
            &stage_owned,
            local_owned.as_deref(),
            cloud_owned.as_deref(),
            reconcile_owned.as_deref(),
            actionable_count,
            error_owned.as_deref(),
        )
    })
    .await;
    match result {
        Ok(Ok((seq, effective_stage))) => {
            // 发事件用最新行（advance 已带 event_seq+1）。
            if let Ok(root) = app_root(app) {
                let app = app.clone();
                let job_id = job_id.to_string();
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    let conn = open_library_connection(&root)?;
                    if let Some(job) = get_job(&conn, &job_id)? {
                        emit_row(&conn, &app, &job);
                    }
                    Ok::<(), String>(())
                })
                .await;
            }
            Ok((seq, effective_stage))
        }
        Ok(Err(error)) => Err(error),
        Err(error) => Err(format!("processing_join:{error}")),
    }
}

/// 只更新 `cloud_status`、不切换 `stage` 的异步包装（详见 `queue::set_cloud_status`）。
/// 用于本地识别仍在跑时如实声明云端「排队/起飞」，而不把 stage 提前推到
/// `cloud_recognition` 让进度条虚高。返回 `None` 表示 lease 丢失或已取消。
async fn set_cloud_status_only(
    app: &AppHandle,
    state: &Arc<ProcessingState>,
    job_id: &str,
    cloud_status: &str,
) -> Option<(i64, String)> {
    let Ok(root) = app_root(app) else { return None };
    let worker_id = state.worker_id.clone();
    let job_id_owned = job_id.to_string();
    let cloud_owned = cloud_status.to_string();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library_connection(&root)?;
        if !renew_lease(&conn, &job_id_owned, &worker_id)? {
            return Ok(None);
        }
        set_cloud_status(&conn, &job_id_owned, &worker_id, &cloud_owned)
    })
    .await;
    match result {
        Ok(Ok(Some((seq, stage)))) => {
            if let Ok(root) = app_root(app) {
                let app = app.clone();
                let job_id = job_id.to_string();
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    let conn = open_library_connection(&root)?;
                    if let Some(job) = get_job(&conn, &job_id)? {
                        emit_row(&conn, &app, &job);
                    }
                    Ok::<(), String>(())
                })
                .await;
            }
            Some((seq, stage))
        }
        _ => None,
    }
}

async fn fail_direct_job(app: &AppHandle, state: &Arc<ProcessingState>, job_id: &str, error: &str) {
    let code: String = root_error_code(error)
        .chars()
        .take(80)
        .collect();
    let advanced = advance(
        app,
        state,
        job_id,
        STAGE_FAILED,
        Some("not_run"),
        Some("failed"),
        Some("not_run"),
        None,
        Some(&code),
    )
    .await;
    if advanced.is_ok_and(|(_, stage)| stage == STAGE_FAILED) {
        if let Ok(root) = app_root(app) {
            let id = job_id.to_string();
            let app = app.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || {
                let conn = open_library_connection(&root)?;
                crate::library::repository::set_item_status(&conn, &id, "failed")?;
                notify_item_content_changed(&conn, &app, &id)?;
                Ok::<(), String>(())
            })
            .await;
        }
    }
}

async fn fail_job(app: &AppHandle, state: &Arc<ProcessingState>, job_id: &str, error: &str) {
    // 只保留稳定错误码；完整错误在应用日志里。
    let code = error
        .split(':')
        .next()
        .unwrap_or("processing_failed")
        .to_string();
    let code = code.chars().take(80).collect::<String>();
    let advanced = advance(
        app,
        state,
        job_id,
        STAGE_FAILED,
        Some("failed"),
        Some("skipped"),
        Some("skipped"),
        None,
        Some(&code),
    )
    .await;
    // 复核 B/E：advance 可能因 durable 取消标记把行强制落 cancelled；
    // 此时 library item 不得标成 failed（持久化列不一致，且取消不是失败）。
    let effective_cancelled = advanced
        .as_ref()
        .map(|(_, stage)| stage == queue::STAGE_CANCELLED)
        .unwrap_or(false);
    if advanced.is_ok() && !effective_cancelled {
        if let Ok(root) = app_root(app) {
            let job_id = job_id.to_string();
            let _ = tauri::async_runtime::spawn_blocking(move || {
                let conn = open_library_connection(&root)?;
                crate::library::repository::set_item_status(&conn, &job_id, "failed")
            })
            .await;
        }
    }
}

/// 周期失败后的收口：取消优先，其余一律落持久化失败终态。
///
/// **取消必须被判成取消**：用户在周期跑动期间取消时，落到 `failed` 会让界面显示
/// 「识别失败，可以重试」——那是 G1 明确禁止的谎报（用户自己取消的，不是识别失败）。
/// 内存取消标记与 durable 标记是同一条语义的两个视图，内存视图够用是因为
/// `advance` 内部还会用 durable 标记做最后一次原子判定。
async fn settle_cycle_failure(
    app: &AppHandle,
    state: &Arc<ProcessingState>,
    job_id: &str,
    failure: &CycleFailure,
) {
    if state.cancelled.read().await.contains(job_id) {
        finish_cancelled(app, state, job_id).await;
        return;
    }
    fail_recognition_cycle(app, state, job_id, failure).await;
}

/// 「本地稿已成、但核验 / 裁决周期没有完成」的终态收尾。
///
/// 刻意**不复用** `fail_job`：那条路径描述的是**本地识别本身**失败
/// （`local_status` 写 `failed`，意味着一张可用的草稿都没有）。这里本地识别已经成功、
/// 草稿也已发布可编辑，失败的只是它之后的核验 / 裁决 / 批次落盘，
/// 所以 `local_status` 必须如实保持 `succeeded`。
///
/// 也刻意**不**改 library item 状态：草稿确实存在且可打开（「本地先出稿」是产品的核心
/// 承诺），失败由任务行承载——`stage = failed` 让前端把它渲染成「识别失败，可以重试」
/// 并给出重试入口。修复前这条路径停在 `ready_for_review` + `reconcile_status = failed`
/// **且不写错误码**，界面于是按 `ready_for_review` 渲染成「可以打开检查了」，
/// 又把「这批结果到底落盘了没有」这个问题整个抹掉——那正是「伪装成核验成功」。
async fn fail_recognition_cycle(
    app: &AppHandle,
    state: &Arc<ProcessingState>,
    job_id: &str,
    failure: &CycleFailure,
) {
    eprintln!(
        "[processing] recognition cycle failed for {job_id} ({}): {}",
        failure.code(),
        failure.detail()
    );
    let advanced = advance(
        app,
        state,
        job_id,
        STAGE_FAILED,
        Some("succeeded"),
        Some("failed"),
        Some("failed"),
        Some(0),
        Some(failure.code()),
    )
    .await;
    if advanced.is_err() {
        // lease 丢失（休眠唤醒 / 心跳瞬断）：`advance` 拒绝提交。这里**不能**用
        // `finalize_ready_without_lease` 兜底——它的前提恰好就是 `local_status = succeeded`，
        // 在这条路径上必然成立，于是会把一次失败写成 `ready_for_review`，又是一次伪装成功。
        // 如实留给 `recover_on_startup` 在下次启动把任务标成 interrupted 并重新入队。
        eprintln!(
            "[processing] recognition cycle failure could not be persisted for {job_id}: \
             lease lost; startup recovery will requeue it"
        );
    }
}

async fn finish_cancelled(app: &AppHandle, state: &Arc<ProcessingState>, job_id: &str) {
    let advanced = advance(
        app,
        state,
        job_id,
        queue::STAGE_CANCELLED,
        None,
        None,
        None,
        None,
        None,
    )
    .await;
    if advanced.is_err() {
        // G1 边界（复核 B）：lease 已丢（心跳瞬断/休眠唤醒）时 advance 无法
        // 提交。durable 取消标记仍在且 reclaim 守卫保证没有 worker 会接手，
        // 免 lease 收尾为 cancelled——取消不得只能靠重启兑现。
        let Ok(root) = app_root(app) else { return };
        let job_id_owned = job_id.to_string();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let conn = open_library_connection(&root)?;
            finalize_cancelled_without_lease(&conn, &job_id_owned)
        })
        .await;
    }
    state.cancelled.write().await.remove(job_id);
    if let Ok(root) = app_root(app) {
        let app = app.clone();
        let job_id = job_id.to_string();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            let conn = open_library_connection(&root)?;
            if let Some(job) = get_job(&conn, &job_id)? {
                emit_row(&conn, &app, &job);
            }
            Ok::<(), String>(())
        })
        .await;
    }
}

async fn set_item_status_ready(app: &AppHandle, job_id: &str) {
    let Ok(root) = app_root(app) else { return };
    let job_id = job_id.to_string();
    let _ = tauri::async_runtime::spawn_blocking({
        let root = root.clone();
        let job_id = job_id.clone();
        move || {
            // G1 对抗审计：advance 可能因 durable 取消标记被强制落 cancelled；
            // 已取消/失败的任务不得再把 library item 推成 ready/action_required。
            let conn0 = open_library_connection(&root)?;
            if let Some(job) = queue::get_job(&conn0, &job_id)? {
                if matches!(job.stage.as_str(), "cancelled" | "failed") {
                    return Ok::<(), String>(());
                }
            }
            // 首稿初始化**刻意不在这里**：它已由 `run_job_inner` 在冻结之前显式完成
            // （`ensure_initial_canonical`）。放在这里会让「发布可编辑」早于本地基线冻结
            // 发生，冻结就会因为读不到权威稿而失败。存量数据的按需迁移入口仍在
            // `library::commands::get_workspace_item_core`（打开工作区）
            // 与 `authoring_v2_commands::get_publish_preflight_core`（发布预检）。
            let conn = open_library_connection(&root)?;
            let status = crate::library::repository::get_canonical_ds(&conn, &job_id)?
                .filter(|(ds, _)| {
                    ds.pointer("/quality/state").and_then(Value::as_str) == Some("ready")
                })
                .map(|_| "ready")
                .unwrap_or("action_required");
            crate::library::repository::set_item_status(&conn, &job_id, status)?;
            // library 状态是前端行渲染的输入之一：推进 stateVersion，
            // 否则补发事件会因 event_seq 相同被前端去重丢弃。
            conn.execute(
                "UPDATE processing_jobs_v2 SET event_seq = event_seq + 1 WHERE id = ?1",
                [&job_id],
            )
            .map_err(|error| format!("processing_status_seq:{error}"))?;
            Ok(())
        }
    })
    .await;
    // G0/E2E 发现的竞态：advance 的事件先于本函数的 library 状态提交到达，
    // 前端据其刷新会看到 status 仍是 processing（行永远显示"排队中"）。
    // 状态落库后补发一次事件，让 UI 以最终状态收尾。
    let app = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || {
        let conn = open_library_connection(&root)?;
        if let Some(job) = queue::get_job(&conn, &job_id)? {
            emit_row(&conn, &app, &job);
        }
        Ok::<(), String>(())
    })
    .await;
}

/// 供 import_files 使用的入队 helper（M2-T02）：文件复制在调用方完成，这里只落数据库。
pub(crate) fn enqueue_processing_job(
    root: &std::path::Path,
    job_id: &str,
    library_item_id: &str,
    source_asset_id: &str,
    progress: &Value,
) -> CommandResult<()> {
    let conn = open_library_connection(root)?;
    queue::enqueue(&conn, job_id, library_item_id, source_asset_id, progress)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn direct_test_root(name: &str) -> (std::path::PathBuf, rusqlite::Connection) {
        let root = std::env::temp_dir().join(format!("sched-{name}-{}", uuid::Uuid::new_v4()));
        crate::util::ensure_app_dirs(&root).unwrap();
        let conn = open_library_connection(&root).unwrap();
        conn.execute("INSERT INTO library_items_v2 (id,modality,title,status,created_at,updated_at) VALUES ('j','reading','t','processing','now','now')", []).unwrap();
        queue::enqueue(&conn, "j", "j", "a", &json!({})).unwrap();
        queue::claim_next(&conn, "w").unwrap().unwrap();
        (root, conn)
    }

    #[test]
    fn retry_of_a_running_job_keeps_the_pending_cancel() {
        let (root, _conn) = direct_test_root("retry-cancel");
        tauri::async_runtime::block_on(async {
            let cancelled = tokio::sync::RwLock::new(HashSet::from(["j".to_string()]));
            assert!(!requeue_and_clear_cancel(&cancelled, &root, "j").await.unwrap());
            assert!(cancelled.read().await.contains("j"), "没入队就不能撤销停止请求");
        });
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn cancel_during_the_cloud_slot_wait_stops_before_the_paid_call() {
        let (root, conn) = direct_test_root("slot-cancel");
        let state = ProcessingState::new(ProcessingSettings::defaults());
        tauri::async_runtime::block_on(async {
            let total = state.cloud_permits.available_permits();
            assert!(wait_for_direct_slot(&state, &root, "j", None).await.is_some());
            // 只有 durable 标记（内存标记丢失）也必须停下。
            queue::request_cancel(&conn, "j").unwrap();
            assert!(wait_for_direct_slot(&state, &root, "j", None).await.is_none());
            assert_eq!(state.cloud_permits.available_permits(), total, "守卫必须释放");
        });
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn cloud_errors_fall_back_only_when_there_is_no_draft_to_protect() {
        for error in ["llm_http_timeout:x", "llm_http_401:{}", "cloud_token_budget_exceeded:1:1;x", "llm_json_parse_failed:x", "cloud_direct_batch_outcome_unusable"] {
            assert!(direct_error_falls_back(error, false), "{error}");
            assert!(!direct_error_falls_back(error, true), "{error}");
        }
        assert!(direct_error_falls_back("NO_PROFILE", true));
        assert!(!direct_error_falls_back("processing_lease_lost", false));
    }

    #[test]
    fn a_listening_import_without_a_draft_falls_back_like_reading() {
        let (root, conn) = direct_test_root("listening-fallback");
        conn.execute("UPDATE library_items_v2 SET modality='listening' WHERE id='j'", []).unwrap();
        assert!(crate::cloud_direct::is_listening(&root, "j"));
        assert!(direct_error_falls_back("llm_http_timeout:x", has_existing_draft(&root, "j")));
        conn.execute("UPDATE library_items_v2 SET canonical_ds_json='{}' WHERE id='j'", []).unwrap();
        assert!(!direct_error_falls_back("llm_http_timeout:x", has_existing_draft(&root, "j")));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn cloud_failures_are_named_in_plain_chinese_without_leaking_bodies() {
        for (error, expected) in [
            ("llm_http_timeout:deadline", "网络"),
            ("llm_http_401:{\"key\":\"sk-secret\"}", "密钥"),
            ("cloud_direct_batch_truncated:llm_http_429:slow", "额度"),
            ("llm_json_parse_failed:expected", "无法使用"),
        ] {
            let reason = fallback_reason(error);
            assert!(reason.contains(expected) && !reason.contains("sk-secret"), "{error} -> {reason}");
            let shown = display_message(STAGE_FAILED, Some(root_error_code(error)));
            assert!(shown.contains(expected), "{error} -> {shown}");
        }
    }

    #[test]
    fn a_local_draft_after_cloud_failure_still_says_so_when_ready() {
        let (root, conn) = direct_test_root("ready-message");
        queue::record_cloud_direct_fallback(&conn, "j", "网络不通或请求超时").unwrap();
        let mut job = get_job(&conn, "j").unwrap().unwrap();
        job.stage = STAGE_READY_FOR_REVIEW.to_string();
        let shown = display_message_for(&job);
        assert!(shown.contains("云端识别失败") && shown.contains("本地规则"), "{shown}");
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn several_passages_in_one_pdf_are_detected() {
        let one = vec!["READING PASSAGE 3\nQuestions 27-40".to_string()];
        assert!(!looks_multi_passage(&one));
        assert!(looks_multi_passage(&["READING PASSAGE 1".into(), "READING PASSAGE 2".into()]));
        assert!(looks_multi_passage(&["Questions 1-13".into(), "Questions 14-26".into()]));
    }

    #[test]
    fn final_advance_failure_settles_failed_instead_of_cloud_recognition() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::library::schema::ensure_v2_schema(&conn).unwrap();
        conn.execute("INSERT INTO library_items_v2 (id,modality,title,status,created_at,updated_at) VALUES ('j','reading','t','processing','now','now')", []).unwrap();
        queue::enqueue(&conn, "j", "j", "a", &Value::Null).unwrap();
        queue::claim_next(&conn, "w").unwrap().unwrap();
        advance_stage(
            &conn,
            "j",
            "w",
            STAGE_CLOUD_RECOGNITION,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute_batch("CREATE TRIGGER fail_ready BEFORE UPDATE OF stage ON processing_jobs_v2 WHEN NEW.stage='ready_for_review' BEGIN SELECT RAISE(FAIL, 'injected final advance failure'); END;").unwrap();
        assert!(persist_stage_with_retry(
            &conn,
            "j",
            "w",
            STAGE_READY_FOR_REVIEW,
            None,
            None,
            None,
            None,
            None
        )
        .is_err());
        let row = get_job(&conn, "j").unwrap().unwrap();
        assert_eq!(row.stage, STAGE_FAILED);
        assert_eq!(
            row.last_error_code.as_deref(),
            Some("PROCESSING_ADVANCE_FAILED")
        );
        assert!(row.lease_owner.is_none());
    }

    #[test]
    fn stage_write_recovers_after_transient_busy() {
        let mut attempts = 0;
        let value = retry_stage_write(|| {
            attempts += 1;
            if attempts < 3 {
                Err("processing_lease_renew:database is locked".into())
            } else {
                Ok(STAGE_READY_FOR_REVIEW)
            }
        })
        .unwrap();
        assert_eq!(value, STAGE_READY_FOR_REVIEW);
        assert_eq!(attempts, 3);
    }

    /// 生产并发编排契约的精简副本（仅供单测，生产代码在 `run_job_inner` 内联同一套
    /// 顺序）：1) 立刻并发 spawn 本地阻塞任务与云端 future（二者互不阻塞——云端 permit
    /// 获取不挡本地起飞）；2) 只 await 本地结果；3) 本地完成后调用 `on_local_done`
    /// （生产里即「发布可编辑草稿 + 冻结 base_edit_version」），**之后**才 await 云端句柄。
    /// 返回 `(本地结果, 云端结果)`；云端结果 `None` 表示云端任务中止。
    async fn run_parallel_local_cloud<Fut>(
        local: impl FnOnce() -> Result<serde_json::Value, String> + Send + 'static,
        cloud: Option<Fut>,
        on_local_done: impl FnOnce(),
    ) -> (
        Result<serde_json::Value, String>,
        Option<Result<serde_json::Value, String>>,
    )
    where
        Fut: std::future::Future<Output = Option<Result<serde_json::Value, String>>>
            + Send
            + 'static,
    {
        let local_handle = tauri::async_runtime::spawn_blocking(local);
        let cloud_handle: Option<
            tauri::async_runtime::JoinHandle<Option<Result<serde_json::Value, String>>>,
        > = cloud.map(|fut| tauri::async_runtime::spawn(fut));

        // 只 await 本地——云端仍在并行跑。
        let local_result = local_handle
            .await
            .unwrap_or_else(|error| Err(format!("processing_join:{error}")));

        // 本地完成即发布草稿（生产：advance local_status=succeeded + set_item_status_ready）。
        on_local_done();

        // 此刻才收口云端：草稿发布不依赖云端调用完成（「本地先出稿」承诺）。
        let cloud_result = match cloud_handle {
            Some(handle) => handle.await.unwrap_or(None),
            None => None,
        };
        (local_result, cloud_result)
    }

    /// 证明「本地识别与云端识别并行」的两条核心产品保证，且二者用确定性时序
    /// （本地 50ms < 云端 300ms）驱动，不依赖任何 sleep 竞态，因此不会偶发 flaky：
    ///
    /// 1) **云端在本地仍在跑时就已经起飞**——云端 future 一开始即记录「本地尚未完成」。
    ///    若并行被破坏（云端等到本地结束后才 spawn），`cloud_started_before_local_done`
    ///    将为 false，断言失败。这同时覆盖了 Defect 1（本地不再被云端 permit 卡住）。
    ///
    /// 2) **可编辑草稿在云端调用完成之前就已发布**——`on_local_done`（对应生产里的
    ///    `set_item_status_ready` + 冻结 `base_edit_version`）在 local 解析后、云端句柄
    ///    被 await 之前调用；该回调记录「云端是否仍在跑」。这覆盖了 Defect 2（草稿发布
    ///    不再等云端）。
    ///
    /// `run_parallel_local_cloud` 是 `run_job_inner` 内联并发顺序的精简副本：先并发 spawn
    /// 本地 + 云端，只 await 本地，本地完成即调 `on_local_done`，之后才 await 云端。
    #[test]
    fn cloud_fetch_starts_before_local_recognition_finishes_and_draft_published_first() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let local_finished = Arc::new(AtomicBool::new(false));
        let cloud_started = Arc::new(AtomicBool::new(false));
        let cloud_finished = Arc::new(AtomicBool::new(false));
        let draft_published = Arc::new(AtomicBool::new(false));
        // 云端 future 一开始：本地是否仍在进行。
        let cloud_started_before_local_done = Arc::new(AtomicBool::new(false));
        // 发布草稿那一刻：云端是否仍在进行。
        let draft_published_before_cloud_done = Arc::new(AtomicBool::new(false));

        // 本地较快（50ms），云端较慢（300ms）→ 确定性不靠 sleep 竞态。
        let local_finished_c = local_finished.clone();
        let local = move || {
            std::thread::sleep(Duration::from_millis(50));
            local_finished_c.store(true, Ordering::SeqCst);
            Ok(serde_json::json!({"local": true}))
        };

        let cloud_started_c = cloud_started.clone();
        let cloud_finished_c = cloud_finished.clone();
        let local_finished_c2 = local_finished.clone();
        let marker = cloud_started_before_local_done.clone();
        let cloud = async move {
            // 云端一被调度起来就必须记录：此时本地识别仍在跑。
            cloud_started_c.store(true, Ordering::SeqCst);
            marker.store(!local_finished_c2.load(Ordering::SeqCst), Ordering::SeqCst);
            // 云端耗时（明显长于本地）。
            tokio::time::sleep(Duration::from_millis(300)).await;
            cloud_finished_c.store(true, Ordering::SeqCst);
            Some(Ok(serde_json::json!({"cloud": true})))
        };

        let draft_published_c = draft_published.clone();
        let cloud_finished_c2 = cloud_finished.clone();
        let draft_marker = draft_published_before_cloud_done.clone();
        let on_local_done = move || {
            // 对应生产：本地完成即发布可编辑草稿（set_item_status_ready）。
            draft_published_c.store(true, Ordering::SeqCst);
            // 发布那一刻，云端是否仍在跑。
            draft_marker.store(!cloud_finished_c2.load(Ordering::SeqCst), Ordering::SeqCst);
        };

        let (local_result, cloud_result) = tauri::async_runtime::block_on(
            run_parallel_local_cloud(local, Some(cloud), on_local_done),
        );

        assert!(local_result.is_ok(), "本地识别应成功");
        assert!(
            cloud_result.expect("cloud 应返回 Some").is_ok(),
            "云端拉取应成功"
        );
        // 保证 1：云端在本地完成前就已起飞（并行核心保证，Defect 1）。
        assert!(cloud_started.load(Ordering::SeqCst), "云端任务必须被启动");
        assert!(
            cloud_started_before_local_done.load(Ordering::SeqCst),
            "云端模型调用必须在本地识别完成之前就已起飞（并行核心保证）"
        );
        // 保证 2：草稿在云端完成前就已发布（本地先出稿承诺，Defect 2）。
        assert!(
            draft_published.load(Ordering::SeqCst),
            "本地完成后必须立即发布草稿"
        );
        assert!(
            draft_published_before_cloud_done.load(Ordering::SeqCst),
            "可编辑草稿必须在云端模型调用完成之前就发布（本地先出稿承诺）"
        );
    }

    /// 目标 2（Fix 2）的 seam 验证：本地候选快照必须在草稿可编辑**之前**冻结，
    /// 云端裁决比对冻结快照而非用户编辑后的当前稿，从而「云端运行期间用户改了稿」
    /// 可被识别、迟到结果不覆盖用户修改。
    ///
    /// 这里直接复刻 `freeze_local_candidate_snapshot` 的落盘行为：按冻结时刻的稿投影本地
    /// 候选并写入 `local-candidate.json`（`batch_id` 由 `job_id + source_sha256 + 版本` 派生）。
    /// 随后模拟用户编辑（答案被改、当前稿变化），调用 `resolve_local_snapshot` 取快照——
    /// 必须返回**冻结时**的候选（答案仍为冻结值），而不是被编辑后当前稿重投影的结果。
    #[test]
    fn frozen_local_snapshot_takes_precedence_over_later_user_edits() {
        use crate::reconcile::engine::resolve_local_snapshot;
        use crate::schema::recognition_v1::ChainKindV1;
        use crate::util::{ensure_app_dirs, ensure_job_dirs, job_dir};
        use uuid::Uuid;

        let root =
            std::env::temp_dir().join(format!("pdf2test-freeze-{}", Uuid::new_v4().simple()));
        ensure_app_dirs(&root).unwrap();
        let job_id = "freeze-job";
        ensure_job_dirs(&job_dir(&root, job_id)).unwrap();

        // 冻结时刻的稿（base_edit_version = 0）：q1 答案 "frozen_answer"。
        let frozen_authoring = json!({
            "answerSlots": { "q1": { "questionNumber": 1, "answer": "frozen_answer" } },
            "answerKey": { "q1": "frozen_answer" },
            "taskGroups": [{
                "taskId": "t1", "taskType": "short_answer",
                "responseGroups": [{ "responseGroupId": "r1", "slotIds": ["q1"] }]
            }]
        });
        let source_sha256 = "a".repeat(64);
        let base_edit_version = 0_i64;
        let batch_id = commands::recognition_batch_id(job_id, &source_sha256, base_edit_version);

        // 等价于 `freeze_local_candidate_snapshot`：投影并落盘冻结快照。
        let snapshot = candidate::local_candidate_from_authoring(
            &frozen_authoring,
            &batch_id,
            job_id,
            job_id,
            job_id,
            &source_sha256,
            base_edit_version,
        );
        store::write_candidate(&root, &batch_id, &snapshot, store::LOCAL_CANDIDATE_FILE).unwrap();

        let stored = store::read_candidate(&root, job_id, &batch_id, store::LOCAL_CANDIDATE_FILE)
            .expect("冻结快照应已落盘");
        assert_eq!(stored.chain, ChainKindV1::Local);
        assert_eq!(stored.base_edit_version, base_edit_version);
        assert_eq!(stored.batch_id, batch_id);

        // 模拟用户编辑：q1 答案被改成 "edited_answer"（当前稿已变化）。
        let edited_authoring = json!({
            "answerSlots": { "q1": { "questionNumber": 1, "answer": "edited_answer" } },
            "answerKey": { "q1": "edited_answer" },
            "taskGroups": [{
                "taskId": "t1", "taskType": "short_answer",
                "responseGroups": [{ "responseGroupId": "r1", "slotIds": ["q1"] }]
            }]
        });
        // 同一 batch（source 与 base 版本未变）下，reconcile 取快照应命中冻结者。
        let resolved = resolve_local_snapshot(
            Some(stored),
            &edited_authoring,
            &batch_id,
            job_id,
            job_id,
            job_id,
            &source_sha256,
            base_edit_version,
        );
        // 关键不变量：返回的是冻结快照，答案仍是 "frozen_answer"，而非编辑稿重投影的
        // "edited_answer"——这才是「迟到结果不覆盖用户修改」的前提。
        let frozen_answer = resolved
            .slots
            .iter()
            .find(|slot| slot.slot_id == "q1")
            .and_then(|slot| slot.answer.as_ref())
            .and_then(|answer| answer.as_str());
        assert_eq!(
            frozen_answer,
            Some("frozen_answer"),
            "云端裁决应比对冻结快照，不得用编辑后当前稿重投影覆盖用户修改"
        );
        assert_eq!(resolved.batch_id, batch_id);
        assert_eq!(resolved.base_edit_version, base_edit_version);
        assert_eq!(resolved.source_sha256, source_sha256);

        // 反向对照：若从未冻结（stored=None），则按当前（已编辑）稿重投影，证明
        // 「冻结」本身才是上一条断言成立的原因。
        let projected = resolve_local_snapshot(
            None,
            &edited_authoring,
            &batch_id,
            job_id,
            job_id,
            job_id,
            &source_sha256,
            base_edit_version,
        );
        let projected_answer = projected
            .slots
            .iter()
            .find(|slot| slot.slot_id == "q1")
            .and_then(|slot| slot.answer.as_ref())
            .and_then(|answer| answer.as_str());
        assert_eq!(
            projected_answer,
            Some("edited_answer"),
            "未冻结时应按当前稿投影（对照，证明冻结才是关键）"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 目标 2（Fix 2）的**真函数**验证，补上此前被忽略的失败路径。
    ///
    /// 上一条测试的注释自陈是「直接复刻 `freeze_local_candidate_snapshot` 的落盘行为」，
    /// 因此它**永远测不到真函数内部的静默吞错**（连接失败 return、canonical 缺失 return、
    /// `let _ =` 忽略写盘失败）。这里直接调用真函数，双向断言：
    ///   1. canonical 未就绪 ⇒ 必须返回 `Err`（过去是静默 `return`）；
    ///   2. canonical 就绪 ⇒ 真正落盘，且 `resolve_local_snapshot` 复用该快照；
    ///   3. 返回的版本**就是**这趟读取到的行版本——批次 id 与实际快照必须同源。
    ///
    /// 为什么失败必须上抛：冻结失败会让 `resolve_local_snapshot` 退回「按当前稿重投影」，
    /// 于是迟到云端结果会覆盖用户修改。调度器正是据此丢弃云端结果、跳过裁决并把
    /// `FREEZE_SNAPSHOT_FAILED` 写入 `last_error_code`（而不是只打一行 stderr）。
    #[test]
    fn freeze_local_candidate_snapshot_surfaces_failure_and_writes_real_snapshot() {
        use crate::library::repository::{
            open_library_connection, seed_canonical_ds, upsert_item_shell, UpsertItemInput,
        };
        use crate::reconcile::engine::resolve_local_snapshot;
        use crate::schema::recognition_v1::ChainKindV1;
        use crate::util::{ensure_app_dirs, ensure_job_dirs, job_dir};
        use uuid::Uuid;

        let root =
            std::env::temp_dir().join(format!("pdf2test-freeze-real-{}", Uuid::new_v4().simple()));
        ensure_app_dirs(&root).unwrap();
        let job_id = "freeze-real-job";
        ensure_job_dirs(&job_dir(&root, job_id)).unwrap();

        // (1) canonical 未就绪：过去静默 return（调用方误以为已冻结），现在必须上抛。
        let error = freeze_local_candidate_snapshot(&root, job_id)
            .expect_err("canonical 未就绪时冻结必须失败并上抛，而不是静默返回");
        assert!(
            error.contains("canonical_not_seeded"),
            "失败原因应可定位，实际为：{error}"
        );

        // (2) canonical 就绪：真函数必须落盘，且 resolve 会复用它。
        let conn = open_library_connection(&root).unwrap();
        upsert_item_shell(
            &conn,
            &UpsertItemInput {
                id: job_id,
                modality: "reading",
                title: "t",
                status: "action_required",
                source_asset_id: None,
            },
        )
        .unwrap();
        seed_canonical_ds(
            &conn,
            job_id,
            &json!({
                "schemaVersion": "IeltsAuthoringIRV2",
                "answerSlots": { "q1": { "questionNumber": 1, "answer": "frozen_answer" } },
                "answerKey": { "q1": "frozen_answer" },
                "taskGroups": [{
                    "taskId": "t1", "taskType": "short_answer",
                    "responseGroups": [{ "responseGroupId": "r1", "slotIds": ["q1"] }]
                }]
            })
            .to_string(),
            "action_required",
        )
        .unwrap();
        drop(conn);

        let base_edit_version =
            freeze_local_candidate_snapshot(&root, job_id).expect("canonical 就绪时冻结必须成功");
        // (3) 返回的版本必须是**行里那个版本**（外壳行初始为 1），不是调用方凭空给的 0。
        assert_eq!(
            base_edit_version, 1,
            "冻结返回的版本必须来自本次 (稿, 版本) 同源读取，而不是调用方传入的占位值"
        );

        let source_sha256 = commands::source_sha256_for_job(&root, job_id);
        let batch_id = commands::recognition_batch_id(job_id, &source_sha256, base_edit_version);
        let stored = store::read_candidate(&root, job_id, &batch_id, store::LOCAL_CANDIDATE_FILE)
            .expect("真函数必须把本地候选快照真正落盘");
        assert_eq!(stored.chain, ChainKindV1::Local);
        assert_eq!(stored.base_edit_version, base_edit_version);

        // 用户随后改稿：resolve 仍须命中冻结快照，而非编辑后的当前稿。
        let edited = json!({
            "schemaVersion": "IeltsAuthoringIRV2",
            "answerSlots": { "q1": { "questionNumber": 1, "answer": "edited_answer" } },
            "answerKey": { "q1": "edited_answer" },
            "taskGroups": [{
                "taskId": "t1", "taskType": "short_answer",
                "responseGroups": [{ "responseGroupId": "r1", "slotIds": ["q1"] }]
            }]
        });
        let resolved = resolve_local_snapshot(
            Some(stored),
            &edited,
            &batch_id,
            job_id,
            job_id,
            job_id,
            &source_sha256,
            base_edit_version,
        );
        let answer = resolved
            .slots
            .iter()
            .find(|slot| slot.slot_id == "q1")
            .and_then(|slot| slot.answer.as_ref())
            .and_then(|answer| answer.as_str());
        assert_eq!(
            answer,
            Some("frozen_answer"),
            "真函数落盘的快照必须优先于用户编辑后的当前稿"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn freeze_uses_attempt_start_version_when_user_edits_during_local_recognition() {
        use crate::library::repository::{
            open_library_connection, seed_canonical_ds, upsert_item_shell, UpsertItemInput,
        };
        use crate::reconcile::store;
        use crate::util::{ensure_app_dirs, ensure_job_dirs, job_dir};
        use uuid::Uuid;

        let root =
            std::env::temp_dir().join(format!("pdf2test-freeze-race-{}", Uuid::new_v4().simple()));
        ensure_app_dirs(&root).unwrap();
        let job_id = "freeze-race-job";
        ensure_job_dirs(&job_dir(&root, job_id)).unwrap();
        let conn = open_library_connection(&root).unwrap();
        upsert_item_shell(
            &conn,
            &UpsertItemInput {
                id: job_id,
                modality: "reading",
                title: "t",
                status: "action_required",
                source_asset_id: None,
            },
        )
        .unwrap();
        let authoring = |answer: &str| {
            json!({
                "schemaVersion": "IeltsAuthoringIRV2",
                "answerSlots": { "q1": { "slotId":"q1", "questionNumber":1, "interaction":"text" } },
                "answerKey": { "q1": { "kind":"text", "normalization":"ielts_default", "values":[answer] } },
                "taskGroups": [{
                    "taskId":"t1", "taskType":"short_answer",
                    "displayRange":{"kind":"range", "start":1, "end":1},
                    "responseGroups":[{"responseGroupId":"r1", "slotIds":["q1"]}]
                }]
            })
        };
        let initial = authoring("initial");
        seed_canonical_ds(&conn, job_id, &initial.to_string(), "action_required").unwrap();

        // The UI can save after the attempt baseline was captured but before the shadow snapshot
        // is written. Its commit advances the canonical row; the batch must still use version 1.
        let edited = authoring("human edit");
        conn.execute(
            "UPDATE library_items_v2 SET canonical_ds_json = ?2, current_edit_version = 2 WHERE id = ?1",
            rusqlite::params![job_id, edited.to_string()],
        )
        .unwrap();
        let local = authoring("local recognition");
        std::fs::write(
            job_dir(&root, job_id).join(crate::authoring_v2_commands::AUTHORING_V2_SHADOW_FILE),
            serde_json::to_vec(&local).unwrap(),
        )
        .unwrap();
        drop(conn);

        let baseline =
            freeze_local_candidate_snapshot_for_attempt_with_baseline(&root, job_id, 0, Some(1))
                .expect("保存发生在基线之后时仍应按任务起始版本冻结本地挑战稿");
        assert_eq!(baseline, 1);

        let source_sha256 = commands::source_sha256_for_job(&root, job_id);
        let batch_id = commands::recognition_batch_id_for_attempt(job_id, &source_sha256, 1, 0);
        let snapshot = store::read_candidate(&root, job_id, &batch_id, store::LOCAL_CANDIDATE_FILE)
            .expect("冻结快照必须按任务起始版本落盘");
        assert_eq!(snapshot.base_edit_version, 1);
        assert_eq!(snapshot.batch_id, batch_id);
        assert_eq!(
            snapshot
                .slots
                .iter()
                .find(|slot| slot.slot_id == "q1")
                .and_then(|slot| slot.answer.as_ref())
                .and_then(|answer| answer.get("values"))
                .and_then(Value::as_array)
                .and_then(|values| values.first())
                .and_then(Value::as_str),
            Some("local recognition"),
            "本地快照必须来自本次识别 shadow，而不是并发编辑后的正式稿"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 目标 1（阶段一）的**顺序锁定**：初始化必须发生在冻结之前。
    ///
    /// 修复前的顺序是「冻结 → `set_item_status_ready`（它才播种）」：冻结读不到权威稿，
    /// 必然以 `canonical_not_seeded` 失败，于是无云导入整条比较链被跳过、有云导入失去
    /// 可信基线。本测试用真实数据把两个顺序都跑一遍——旧顺序必须失败，新顺序必须成立，
    /// 且**全程不打开工作区**（这正是「停留在题库页面也能完成处理」的含义）。
    #[test]
    fn initial_canonical_seeding_precedes_freeze_without_opening_the_workspace() {
        use crate::library::migration::ensure_initial_canonical;
        use crate::library::repository::{
            get_canonical_ds, open_library_connection, upsert_item_shell, UpsertItemInput,
        };
        use crate::util::{ensure_app_dirs, ensure_job_dirs, job_dir};
        use uuid::Uuid;

        let root =
            std::env::temp_dir().join(format!("pdf2test-init-order-{}", Uuid::new_v4().simple()));
        ensure_app_dirs(&root).unwrap();
        let job_id = "order-job";
        ensure_job_dirs(&job_dir(&root, job_id)).unwrap();

        // 本地识别 artifact（导入管道写出的 shadow，形状与真实产物一致）。
        let authoring = json!({
            "schemaVersion": "IeltsAuthoringIRV2",
            "exam": { "title": "order" },
            "taskGroups": [{
                "taskId": "t1", "taskType": "short_answer",
                "responseGroups": [{ "responseGroupId": "r1", "slotIds": ["q1"] }]
            }],
            "answerSlots": { "q1": { "questionNumber": 1, "answer": "seeded_answer" } },
            "answerKey": { "q1": "seeded_answer" }
        });
        std::fs::write(
            job_dir(&root, job_id).join(crate::authoring_v2_commands::AUTHORING_V2_SHADOW_FILE),
            serde_json::to_vec(&authoring).unwrap(),
        )
        .unwrap();

        // 入队时建的壳：有行、无稿（等价于 `queue_import` 之后、识别收尾之前的状态）。
        {
            let conn = open_library_connection(&root).unwrap();
            upsert_item_shell(
                &conn,
                &UpsertItemInput {
                    id: job_id,
                    modality: "reading",
                    title: "order",
                    status: "processing",
                    source_asset_id: None,
                },
            )
            .unwrap();
        }

        // 旧顺序（先冻结）：必须失败——这就是本修复要消灭的状态，写进断言以免回退。
        let old_order = freeze_local_candidate_snapshot(&root, job_id)
            .expect_err("冻结先于初始化时必然读不到权威稿");
        assert!(
            old_order.contains("canonical_not_seeded"),
            "旧顺序的失败原因应可定位，实际为：{old_order}"
        );

        // 新顺序（后台先初始化，再冻结）：不打开工作区即可建立首稿与批次。
        assert!(
            ensure_initial_canonical(&root, job_id).unwrap(),
            "本地 artifact 已产出，后台初始化必须建立首稿"
        );
        let version = freeze_local_candidate_snapshot(&root, job_id)
            .expect("初始化之后冻结必须成功——否则无云导入的比较链会被整条跳过");
        assert_eq!(version, 1, "冻结版本必须来自 (稿, 版本) 的同源读取");

        let source_sha256 = commands::source_sha256_for_job(&root, job_id);
        let batch_id = commands::recognition_batch_id(job_id, &source_sha256, version);
        let stored = store::read_candidate(&root, job_id, &batch_id, store::LOCAL_CANDIDATE_FILE)
            .expect("本地候选快照必须真正落盘，供后续比较复用");
        assert_eq!(stored.base_edit_version, version);

        // 幂等：重复初始化不重建、不覆盖、不推进版本（重试导入安全）。
        assert!(ensure_initial_canonical(&root, job_id).unwrap());
        let conn = open_library_connection(&root).unwrap();
        let (ds, version_after) = get_canonical_ds(&conn, job_id).unwrap().unwrap();
        assert_eq!(version_after, 1, "重复初始化不得推进/重置版本");
        assert_eq!(
            ds.pointer("/answerKey/q1").and_then(Value::as_str),
            Some("seeded_answer"),
            "重复初始化必须保留原有稿件"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// `not_run` 必须**原样透传**，不得被折叠成 `failed`。
    ///
    /// 这是「无云导入」在任务行里的唯一真相来源。折叠成 `failed` 会让用户去排查一个
    /// 根本不存在的云端故障（这正是修复前的实际表现）。四种已知状态逐一钉死；未知值
    /// 仍保守归为失败——不能因为「不认识」就报成功。
    #[test]
    fn chain_status_keeps_not_run_distinct_from_failed() {
        assert_eq!(chain_status_to_job_status("not_run"), "not_run");
        assert_eq!(chain_status_to_job_status("succeeded"), "succeeded");
        assert_eq!(chain_status_to_job_status("partial"), "partial");
        assert_eq!(chain_status_to_job_status("unusable"), "failed");
        assert_eq!(chain_status_to_job_status("something_new"), "failed");
    }

    /// 云端**真实跑过**时，任务行的 `cloud_status` 以修复循环的状态为准。
    ///
    /// 这条锁的是「本地周期看不见云端」这个接缝：本地周期以 `cloud_enabled = false` 运行，
    /// 它给出的 `not_run` 只表示「这次本地没找云端」，**不能**拿去描述一次真实云端修复。
    /// 四种已知修复状态逐一钉死；未知值保守归为 `failed`（不认识 ≠ 成功）。
    #[test]
    fn cloud_status_maps_real_repair_status_not_local_not_run() {
        use crate::cloud_repair::{
            REPAIR_STATUS_BUDGET_EXHAUSTED, REPAIR_STATUS_CANCELLED, REPAIR_STATUS_COMPLETED,
            REPAIR_STATUS_NEEDS_ATTENTION, REPAIR_STATUS_RUNNING, REPAIR_STATUS_UNAVAILABLE,
        };

        // 云端跑过 → 以修复状态为准（第 3 个参数 = 已落地修改数）。
        let cases = [
            (REPAIR_STATUS_COMPLETED, 0, "succeeded"),
            (REPAIR_STATUS_NEEDS_ATTENTION, 0, "partial"),
            (REPAIR_STATUS_BUDGET_EXHAUSTED, 0, "partial"),
            // 取消且**一处都没改** → 确实「本次没有云端参与」。
            (REPAIR_STATUS_CANCELLED, 0, "not_run"),
            // 取消但**已经改过稿** → 不能再说「没参与」：权威稿已经不是用户取消前
            // 看到的那份了。报 not_run 会让用户以为稿子没变。
            (REPAIR_STATUS_CANCELLED, 3, "partial"),
            (REPAIR_STATUS_UNAVAILABLE, 0, "failed"),
            // 运行中 / 未知值：不认识的不能报成功。
            (REPAIR_STATUS_RUNNING, 0, "failed"),
            ("something_new", 0, "failed"),
        ];
        for (repair_status, applied, expected) in cases {
            assert_eq!(
                cloud_status_for_job(true, Some(repair_status), applied).as_deref(),
                Some(expected),
                "repair_status={repair_status} applied={applied}"
            );
        }
    }

    #[test]
    fn repair_error_persists_unavailable_and_releases_the_edit_lock() {
        use crate::cloud_repair::REPAIR_STATUS_UNAVAILABLE;

        let root = std::env::temp_dir().join(format!(
            "processing-repair-terminal-{}",
            uuid::Uuid::new_v4().simple()
        ));
        crate::util::ensure_app_dirs(&root).expect("创建临时应用目录");
        let conn = open_library_connection(&root).expect("打开临时库");
        crate::library::schema::ensure_v2_schema(&conn).expect("创建应用 schema");
        conn.execute(
            "INSERT INTO library_items_v2 (id, modality, title, status, created_at, updated_at)
             VALUES ('item-1', 'reading', 't', 'processing', '2026-01-01', '2026-01-01')",
            [],
        )
        .expect("创建 library item");
        assert!(queue::enqueue(
            &conn,
            "job-1",
            "item-1",
            "asset-1",
            &json!({"cloudEnabled": true})
        )
        .expect("入队"));
        claim_next(&conn, "worker-a")
            .expect("认领任务")
            .expect("job must be claimable");
        advance_stage(
            &conn,
            "job-1",
            "worker-a",
            STAGE_RECONCILING,
            Some("succeeded"),
            Some("running"),
            Some("running"),
            Some(0),
            None,
        )
        .expect("推进到云端校核")
        .expect("lease must remain valid");
        assert!(queue::cloud_review_in_progress(&conn, "item-1").expect("检查编辑锁"));

        conn.execute(
            "INSERT INTO recognition_batches_v1
             (batch_id, library_item_id, job_id, base_edit_version, source_sha256,
              local_status, cloud_status, source_status, stages_json, created_at, updated_at)
             VALUES ('batch-1', 'item-1', 'job-1', 1, '', 'succeeded', 'running', 'not_run',
                     '{}', '2026-01-01', '2026-01-01')",
            [],
        )
        .expect("创建 recognition batch");
        crate::reconcile::store::write_batch_repair(
            &conn,
            "batch-1",
            &json!({"status": "running"}),
        )
        .expect("记录 running repair");
        let repair = crate::cloud_repair::unavailable_summary(
            &root,
            "item-1",
            "batch-1",
            "llm_http_500:upstream",
        );
        crate::reconcile::store::write_batch_repair(&conn, "batch-1", &repair)
            .expect("写入修复错误终态");
        let persisted = crate::reconcile::store::read_batch_repair(&conn, "batch-1")
            .expect("读取修复摘要")
            .expect("修复摘要必须存在");
        assert_eq!(persisted["status"], REPAIR_STATUS_UNAVAILABLE);
        assert_eq!(persisted["lastError"], "llm_http_500:upstream");

        let cloud_status = cloud_status_for_job(true, Some(REPAIR_STATUS_UNAVAILABLE), 0)
            .expect("真实修复错误必须映射为 cloud failed");
        advance_stage(
            &conn,
            "job-1",
            "worker-a",
            STAGE_READY_FOR_REVIEW,
            Some("succeeded"),
            Some(&cloud_status),
            Some("succeeded"),
            Some(0),
            Some("CLOUD_REPAIR_UNAVAILABLE"),
        )
        .expect("推进到可编辑终态")
        .expect("lease must remain valid");
        let row = get_job(&conn, "job-1")
            .expect("读取 processing job")
            .expect("job exists");
        assert_eq!(row.stage, STAGE_READY_FOR_REVIEW);
        assert_eq!(row.cloud_status, "failed");
        assert_eq!(row.lease_owner, None);
        assert!(!queue::cloud_review_in_progress(&conn, "item-1").expect("检查编辑锁已释放"));

        drop(conn);
        std::fs::remove_dir_all(&root).expect("清理临时应用目录");
    }

    /// 云端**起了但没拿到修复状态**（取消 / lease 丢失 / 冻结失败 / 将来漏设状态）：
    /// 必须报 `failed`，**绝不**报 `not_run`。
    ///
    /// `not_run` 的产品含义是「本次没有云端参与」——用户据此不会去排查云端。把一次真实
    /// 失败的云端运行标成 `not_run`，等于让用户以为「无云导入」，是谎报。同时，云端**从未
    /// 启动**时必须返回 `None`（保留本地周期给出的值），不能凭空造一个 `failed` 出来。
    #[test]
    fn cloud_status_never_reports_not_run_for_a_launched_but_resultless_cloud() {
        // 起了云端但没拿到修复状态 → failed。
        assert_eq!(
            cloud_status_for_job(true, None, 0).as_deref(),
            Some("failed")
        );
        // 压根没起云端 → None，保留本地周期如实给出的 not_run。
        assert_eq!(cloud_status_for_job(false, None, 0), None);
        // 对照：没起云端时即便有人误传了状态，也以状态为准（状态来自真实修复循环，
        // 比「有没有起云端」更可信）。
        assert_eq!(
            cloud_status_for_job(false, Some("completed"), 0).as_deref(),
            Some("succeeded")
        );
    }

    /// 批次行的 cloud 阶段必须跟着任务行走：**一次真实的云端失败不能在界面上与
    /// 「未启用云端」同形**。
    ///
    /// 这条复现的是 2026-09-20 真实网关跑 `demanding-reading-passage-3.pdf` 时的实测缺陷：
    /// 候选请求 134 秒超时，任务行如实记 `cloud_status=failed` +
    /// `llm_timeout_budget_exhausted`，但批次行仍是本地周期写下的 `CLOUD_DISABLED`
    /// （"本次导入未启用云端识别"）。前端状态行读批次行，于是用户看到的是
    /// 「题稿已生成，可以开始编辑」——那次超时在界面上彻底消失。
    #[test]
    fn batch_cloud_stage_follows_the_job_row_verdict_on_a_real_cloud_failure() {
        // 真实超时串（取自实测 `last_error_code`）→ 必须归到 MODEL_TIMEOUT，
        // 且状态是 `unusable`（"试过了，没拿到可用结果"），不是 `not_run`。
        let stage = batch_cloud_stage_for_job(
            true,
            "failed",
            None,
            Some("llm_timeout_budget_exhausted:llm_http_timeout:error sending request"),
        )
        .expect("云端起了又失败，必须改写批次行");
        assert_eq!(
            stage.stage_state, "unusable",
            "超时是「不可用」，不是「未运行」"
        );
        assert_eq!(stage.chain_status, "unusable");
        assert_eq!(
            stage.reason_code.as_deref(),
            Some(crate::schema::recognition_v1::reason::MODEL_TIMEOUT)
        );
        assert!(
            stage.message.contains("llm_timeout_budget_exhausted"),
            "必须保留真实错误细节供排查：{}",
            stage.message
        );

        // 没起云端 → 不改写（本地周期的 not_run 是实话）。
        assert_eq!(
            batch_cloud_stage_for_job(false, "not_run", None, None),
            None
        );

        // failed 但没有错误串：仍必须给出可行动的结论，不能沉默返回 None。
        let fallback =
            batch_cloud_stage_for_job(true, "failed", None, None).expect("failed 必须有结论");
        assert_eq!(fallback.stage_state, "unusable");
        assert_eq!(
            fallback.reason_code.as_deref(),
            Some(crate::schema::recognition_v1::reason::MODEL_INVALID_OUTPUT)
        );
        assert!(!fallback.message.trim().is_empty());
    }

    /// 云端**成功 / 部分成功 / 取消**之后，批次行的 cloud 阶段也必须说实话。
    ///
    /// 复现：修复成功后批次行仍是本地周期写下的 `not_run`，前端据此说
    /// 「题稿已生成，可以开始编辑」，同一面板的修复行却说「已自动修正 N 处」。
    #[test]
    fn batch_cloud_stage_reports_the_true_state_after_a_successful_or_partial_repair() {
        use crate::cloud_repair::{
            REPAIR_STATUS_CANCELLED, REPAIR_STATUS_COMPLETED, REPAIR_STATUS_NEEDS_ATTENTION,
        };
        let succeeded =
            batch_cloud_stage_for_job(true, "succeeded", Some(REPAIR_STATUS_COMPLETED), None)
                .expect("云端成功必须改写批次行，不能留着本地周期的 not_run");
        assert_eq!(succeeded.chain_status, "succeeded");
        assert_eq!(succeeded.stage_state, "succeeded");
        assert_eq!(succeeded.reason_code, None);

        let partial =
            batch_cloud_stage_for_job(true, "partial", Some(REPAIR_STATUS_NEEDS_ATTENTION), None)
                .expect("部分成功必须改写批次行");
        assert_eq!(partial.chain_status, "partial");
        assert_eq!(partial.stage_state, "partial");

        // 取消但已经改过稿 → partial（稿子已不是取消前的样子）。
        let cancelled_with_edits =
            batch_cloud_stage_for_job(true, "partial", Some(REPAIR_STATUS_CANCELLED), None)
                .expect("取消但已改稿必须改写批次行");
        assert_eq!(cancelled_with_edits.stage_state, "partial");

        // 取消且一处没改 → 阶段是 canceled，不是「没启用云端」。
        let cancelled =
            batch_cloud_stage_for_job(true, "not_run", Some(REPAIR_STATUS_CANCELLED), None)
                .expect("取消也是一次真实运行，不能留着 CLOUD_DISABLED");
        assert_eq!(cancelled.stage_state, "canceled");
        assert_eq!(cancelled.chain_status, "not_run");
        assert_ne!(
            cancelled.reason_code.as_deref(),
            Some(crate::schema::recognition_v1::reason::CLOUD_DISABLED)
        );
    }

    /// 重新识别用此刻的模型连接：跳过本地占位与未启用的 profile。
    #[test]
    fn current_cloud_profile_skips_placeholder_and_disabled_profiles() {
        let profiles = vec![
            serde_json::json!({"profileId": "profile-local-placeholder", "enabled": true}),
            serde_json::json!({"profileId": "off", "enabled": false}),
            serde_json::json!({"profileId": "real", "enabled": true}),
        ];
        assert_eq!(current_cloud_profile(&profiles).as_deref(), Some("real"));
        assert_eq!(current_cloud_profile(&profiles[..2]), None);
    }

    /// 凭据错误要有自己的原因码：前端据此把用户送去设置页，而不是说「暂时不可用」。
    #[test]
    fn batch_cloud_stage_classifies_credential_errors_separately() {
        let stage = batch_cloud_stage_for_job(
            true,
            "failed",
            None,
            Some("cloud_authoring_candidate_llm_http_401:{\"error\":\"invalid_api_key\"}"),
        )
        .expect("凭据失败必须改写批次行");
        assert_eq!(
            stage.reason_code.as_deref(),
            Some(crate::schema::recognition_v1::reason::MODEL_CREDENTIALS_INVALID)
        );
        assert_eq!(stage.stage_state, "unusable");
    }

    /// 端到端锁死「云端拉取失败」这一格：**任务行必须报 `failed`，不能报 `not_run`**。
    ///
    /// 这条复现的是修复前的真实缺陷：主链只用 `if let Some(Ok(raw))` 处理成功分支，
    /// `Some(Err(..))` 静默穿过，`repair_status` 停在 `None`，最后 `cloud_status` 沿用
    /// 本地周期的 `not_run`。用户看到 `not_run` 会以为「这次是无云导入」，压根不会去
    /// 排查一个真实存在的云端故障。
    ///
    /// 这里把主链那两段判定按原样串起来（拉取失败 → 修复状态 → 任务行状态），断言的是
    /// 串起来的**结果**，而不是单独某一格的映射表——单看映射表正确、接缝漏掉，正是这个
    /// 缺陷的形状。
    #[test]
    fn failed_cloud_fetch_is_reported_as_failed_never_as_not_run() {
        let failed_fetch: Option<Result<serde_json::Value, String>> =
            Some(Err("cloud_authoring_candidate_llm_http_500".to_string()));

        // 主链：先由拉取结果定出修复状态初值。
        let (repair_status, repair_error) =
            repair_status_for_failed_cloud_fetch(failed_fetch.as_ref())
                .expect("拉取失败必须产出显式的修复状态，不能静默穿过");
        assert_eq!(
            repair_status,
            crate::cloud_repair::REPAIR_STATUS_UNAVAILABLE
        );
        assert_eq!(repair_error, "cloud_authoring_candidate_llm_http_500");

        // 主链：再据此改写任务行状态（本地周期这次给出的是 not_run）。
        let cloud_status = cloud_status_for_job(true, Some(repair_status.as_str()), 0)
            .expect("云端跑过就必须由修复状态决定任务行状态");
        assert_eq!(cloud_status, "failed");
        assert_ne!(cloud_status, "not_run");

        // 对照：拉取成功时这一格**不**该插手（成功分支自己会设修复状态）。
        let ok_fetch: Option<Result<serde_json::Value, String>> =
            Some(Ok(serde_json::json!({"status": "ok"})));
        assert!(repair_status_for_failed_cloud_fetch(ok_fetch.as_ref()).is_none());
        // 对照：压根没起云端时同样不插手（保留本地周期的 not_run）。
        assert!(repair_status_for_failed_cloud_fetch(None).is_none());
    }

    /// 无云路径的**产品级**锁定（调度器这一层）。
    ///
    /// 修复前：`!launch_cloud` 分支在发布「可编辑」之后直接 `return`，reconcile 从未被调用，
    /// 于是本地候选快照 / 原文核验 / 批次与决策**全部没有落盘**——前端拿不到任何可解释的
    /// 证据链，产品语义上等于「没做识别」。修复后这条路径照常跑完核心，只把云端如实标成
    /// `not_run`（其注入点被显式设成返回 `Err`，因此一旦有人改坏前置判断，会得到显式错误
    /// 而不是静默的假成功）。
    ///
    /// 与 `reconcile::commands` 里同场景的核心层测试互补：那条证明**核心**行为正确，
    /// 这条证明**调度器确实接上了核心**——两者的接缝正是缺口所在。
    #[test]
    fn local_only_cycle_runs_reconcile_and_reports_cloud_not_run() {
        use crate::job_store::{make_job, save_job};
        use crate::library::repository::{
            open_library_connection, seed_canonical_ds, upsert_item_shell, UpsertItemInput,
        };
        use crate::reconcile::store::{read_candidate, read_current_batch, read_decision_file};
        use crate::util::{ensure_app_dirs, ensure_job_dirs, job_dir, write_json};
        use crate::{CreateJobInput, SourceFile, WorkflowStep};
        use uuid::Uuid;

        let root =
            std::env::temp_dir().join(format!("pdf2test-localonly-{}", Uuid::new_v4().simple()));
        ensure_app_dirs(&root).expect("app dirs");

        let mut job = make_job(CreateJobInput {
            title: Some("local-only".to_string()),
            category: Some("P1".to_string()),
            frequency: Some("medium".to_string()),
            tags: Some(vec!["t".to_string()]),
            llm_profile_id: None,
        });
        job.current_step = WorkflowStep::Authoring;
        job.source_files = vec![SourceFile {
            file_id: "file-1".to_string(),
            original_name: "source.pdf".to_string(),
            stored_name: "stored.pdf".to_string(),
            file_type: "pdf".to_string(),
            sha256: "0".repeat(64),
            size_bytes: 1,
            role: "MainQuestion".to_string(),
            imported_at: chrono::Utc::now(),
        }];
        save_job(&root, &job).expect("save job");
        ensure_job_dirs(&job_dir(&root, &job.job_id)).expect("job dirs");
        write_json(
            &job_dir(&root, &job.job_id).join("authoring-ir.json"),
            &serde_json::json!({"schemaVersion":"IeltsAuthoringIRV2","exam":{"title":"t"},"taskGroups":[],"answerSlots":{},"answerKey":{},"quality":{"coverageStatus":{"unassignedSourceNodeIds":[]}}}),
        )
        .expect("authoring-ir");
        write_json(
            &job_dir(&root, &job.job_id).join("document-ir.json"),
            &serde_json::json!({"pages":[{"pageIndex":0,"lines":[{"text":"A passage about birds."}]}]}),
        )
        .expect("document-ir");

        let canonical = serde_json::json!({
            "schemaVersion": "IeltsAuthoringIRV2",
            "exam": {"title": "t"},
            "taskGroups": [{
                "taskId": "task-1",
                "taskType": "sentence_completion",
                "displayRange": {"kind":"range","start":14,"end":14},
                "responseGroups": [{"responseGroupId":"rg-1","kind":"text_entry","slotIds":["slot-14"]}]
            }],
            "answerSlots": {
                "slot-14": {"slotId":"slot-14","questionNumber":14,"interaction":"text","sourceAnchors":[]}
            },
            "answerKey": {"slot-14": {"kind":"text","values":["stencilling"]}},
            "quality": {"coverageStatus": {"unassignedSourceNodeIds": []}}
        });
        {
            let conn = open_library_connection(&root).expect("db");
            upsert_item_shell(
                &conn,
                &UpsertItemInput {
                    id: &job.job_id,
                    modality: "reading",
                    title: "t",
                    status: "action_required",
                    source_asset_id: None,
                },
            )
            .expect("shell");
            seed_canonical_ds(
                &conn,
                &job.job_id,
                &canonical.to_string(),
                "action_required",
            )
            .expect("seed canonical");
        }

        let report = run_local_only_recognition_cycle(&root, &job.job_id, 0)
            .expect("无云路径必须跑通，而不是报错或跳过");

        assert_eq!(
            report.cloud_status, "not_run",
            "云端必须如实报 not_run，而不是 failed"
        );
        assert_eq!(report.reconcile_status, "succeeded", "裁决链必须跑完");

        // 落盘证据：跳过 reconcile 时这些东西一个都不会有。
        let batch_id = read_current_batch(&root, &job.job_id).expect("当前批次必须已登记");
        assert!(
            read_decision_file(&root, &job.job_id, &batch_id).is_some(),
            "无云路径也必须留下决策文件（本地候选 + 原文核验 + 裁决）"
        );
        assert!(
            read_candidate(
                &root,
                &job.job_id,
                &batch_id,
                crate::reconcile::store::LOCAL_CANDIDATE_FILE
            )
            .is_some(),
            "本地候选快照必须落盘，否则裁决无据可依"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 内容提交后的通知：**序号必须真的推高**，否则前端会把它当成重复事件丢掉。
    ///
    /// 这条链路唯一的失效点是「序号没变」——推不上去，通知会被 `processingClient.ts`
    /// 的单调去重**静默**丢弃，症状是「改了内容，识别建议 / 门禁面板不更新」，界面上
    /// 看起来只是慢。所以这里断言的是**严格变大**，而不是「函数没报错」。
    ///
    /// 同时断言事件携带的 `editVersion` 读的是**提交后**的版本：若它还是提交前的值，
    /// 前端会把它当成「自己保存的回声」而忽略，云端自主修复就永远传不到编辑器。
    #[test]
    fn content_change_notification_advances_the_sequence_and_carries_the_committed_version() {
        use crate::library::repository::{
            current_edit_version, open_library_connection, seed_canonical_ds, upsert_item_shell,
            UpsertItemInput,
        };
        use crate::processing::queue;
        use uuid::Uuid;

        let root =
            std::env::temp_dir().join(format!("pdf2test-notify-{}", Uuid::new_v4().simple()));
        crate::util::ensure_app_dirs(&root).expect("app dirs");

        let item_id = "item-1";
        let conn = open_library_connection(&root).expect("db");
        upsert_item_shell(
            &conn,
            &UpsertItemInput {
                id: item_id,
                modality: "reading",
                title: "t",
                status: "action_required",
                source_asset_id: None,
            },
        )
        .expect("shell");
        let ds = |title: &str| {
            serde_json::json!({
                "schemaVersion": "IeltsAuthoringIRV2",
                "exam": {"title": title},
                "taskGroups": [],
                "answerSlots": {},
                "answerKey": {},
                "quality": {"coverageStatus": {"unassignedSourceNodeIds": []}}
            })
        };
        seed_canonical_ds(&conn, item_id, &ds("t").to_string(), "action_required").expect("seed");
        queue::enqueue(&conn, "job-1", item_id, "asset-1", &serde_json::Value::Null)
            .expect("enqueue");

        let before_seq = queue::get_job(&conn, "job-1").unwrap().unwrap().event_seq;
        let before_version = current_edit_version(&conn, item_id)
            .unwrap()
            .expect("版本可读");

        // 模拟一次内容提交落盘：版本 +1（`apply_editor_commands_tx` 做的正是这件事）。
        conn.execute(
            "UPDATE library_items_v2 SET current_edit_version = ?2, canonical_ds_json = ?3 WHERE id = ?1",
            rusqlite::params![item_id, before_version + 1, ds("t2").to_string()],
        )
        .expect("bump version");

        let row = prepare_content_change_notification(&conn, item_id)
            .expect("通知准备不得失败")
            .expect("有任务行就必须产出通知");
        assert!(
            row.event_seq > before_seq,
            "序号必须严格变大，否则会被前端去重丢掉：{before_seq} -> {}",
            row.event_seq
        );

        // 断言的是**真正会发出去的那份载荷**，不是函数有没有报错。
        let committed_version = current_edit_version(&conn, item_id).unwrap();
        assert_eq!(
            committed_version,
            Some(before_version + 1),
            "前提：提交确实推进了版本"
        );
        let payload = item_updated_payload(&row, committed_version);
        assert_eq!(payload["libraryItemId"], item_id);
        assert_eq!(
            payload["stateVersion"], row.event_seq,
            "载荷里的序号必须与推高后的行一致，否则前端仍会按旧序号去重"
        );
        assert_eq!(
            payload["editVersion"],
            before_version + 1,
            "事件必须携带**提交后**的版本；若是提交前的值，前端会把它当成自己的回声而忽略"
        );

        // 没有任务行的条目：如实返回 None，**不是**错误（条目可能被手工新建、任务已被清理）。
        assert!(prepare_content_change_notification(&conn, "item-none")
            .unwrap()
            .is_none());

        drop(conn);
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── A3/A4 的真实异步调度边界（本轮修复的回归验证）─────────────────────

    /// 写一份**真的能被抽到文本**的 DOCX。
    ///
    /// 不能放空壳：非 PDF 的证据面由 `auto_pipeline::prepare_cloud_source_evidence`
    /// **直接读原文件**抽取，抽不出文本时核验会以
    /// `source_verification_source_text_unavailable` 提前失败，HTTP 请求根本发不出去
    /// ——那样用例测到的是「夹具没搭好」，而不是本次要验证的边界。
    fn write_minimal_docx(path: &Path, text: &str) {
        use std::io::Write;
        let file = std::fs::File::create(path).expect("create docx");
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file("word/document.xml", options)
            .expect("start document part");
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
<w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"
        );
        zip.write_all(xml.as_bytes()).expect("write document part");
        zip.finish().expect("finish docx");
    }

    /// 受控模型服务：**记录**每个请求体，并回一份合法的应答。
    ///
    /// 与 `reconcile::commands` 里的同名 helper 同一形态（先按 `Content-Length` 读完
    /// 请求体再回写，否则客户端还在发 body 时就收到 RST，得到一个与受控服务无关的
    /// 传输错误）。这里是**带请求留痕**的版本，因为本轮要断言的正是
    /// 「A3 请求到底发出去了没有」。
    ///
    /// **调用方不要 join 服务线程**：正常路径只发有限的几次请求，而 accept 循环会一直
    /// 等下一个连接，join 必然把用例挂死。
    fn spawn_recording_verification_service(
        response_body: String,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind controlled service");
        let addr = listener.local_addr().expect("local addr");
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_thread = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut request = Vec::<u8>::new();
                let mut chunk = [0u8; 4096];
                let mut header_end: Option<usize> = None;
                let mut content_length = 0usize;
                loop {
                    if let Some(end) = header_end {
                        if request.len() >= end + content_length {
                            break;
                        }
                    }
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            request.extend_from_slice(&chunk[..read]);
                            if header_end.is_none() {
                                if let Some(position) =
                                    request.windows(4).position(|window| window == b"\r\n\r\n")
                                {
                                    header_end = Some(position + 4);
                                    let headers = String::from_utf8_lossy(&request[..position])
                                        .to_lowercase();
                                    content_length = headers
                                        .lines()
                                        .find_map(|line| line.strip_prefix("content-length:"))
                                        .and_then(|value| value.trim().parse::<usize>().ok())
                                        .unwrap_or(0);
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                if let Ok(mut guard) = seen_thread.lock() {
                    guard.push(String::from_utf8_lossy(&request).to_string());
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    response_body.as_bytes().len(),
                    response_body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{}/v1", addr.port()), seen)
    }

    /// 标准 chat-completions 信封；`content` 里才是 A3 核验契约的输出。
    fn verification_response(slot_id: &str, question_number: u32, observed: &str) -> String {
        let content = json!({
            "findings": [{
                "slotId": slot_id,
                "questionNumber": question_number,
                "verdict": "contradicted",
                "quote": "the artist was stencilling the wall",
                "pageIndex": 1,
                "observedValue": {"kind": "text", "values": [observed], "normalization": "ielts_default"},
                "confidence": 0.9
            }]
        });
        json!({
            "id": "controlled-verify-0001",
            "object": "chat.completion",
            "model": "controlled-verify-v1",
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": content.to_string()}
            }]
        })
        .to_string()
    }

    /// A3 回归夹具：一个**能真正触发**核验模型通道的作业。
    ///
    /// 四条前提缺一条模型就不会被调用，用例也就覆盖不到这条边界：
    /// 1. 本地槽位**有值**（`answerKey`）——本地无值走的是「让模型发明答案」，A3 刻意不做；
    /// 2. 槽位带 `sourceAnchors`——`has_source_evidence` 只认它，「有答案」不等于「有原文证据」；
    /// 3. 页文本里出现该题号，但**没有**该题号的可读答案行——确定性核验因此判
    ///    `NotVerifiable`，这正是交给模型的那一类；原文里若已有 `14 stencilling` 这种
    ///    答案行，确定性结论先成立，模型**根本不会被调用**；
    /// 4. 非 PDF 来源的原文件能抽出原文文本（见 `write_minimal_docx`）。
    ///
    /// 本地值取 `painting`、受控服务回 `stencilling`：这样模型结论是「与原文不符」，
    /// 会落成一张带模型原文引用的建议卡，便于断言「核验结论确实来自模型通道」。
    fn seed_a3_verification_job(base_url: &str) -> (std::path::PathBuf, String) {
        use crate::job_store::{make_job, save_job};
        use crate::library::repository::{
            open_library_connection, seed_canonical_ds, upsert_item_shell, UpsertItemInput,
        };
        use crate::util::{ensure_app_dirs, ensure_job_dirs, job_dir, write_json};
        use crate::{CreateJobInput, SourceFile, WorkflowStep};
        use uuid::Uuid;

        let root =
            std::env::temp_dir().join(format!("pdf2test-a3-boundary-{}", Uuid::new_v4().simple()));
        ensure_app_dirs(&root).expect("app dirs");

        let mut job = make_job(CreateJobInput {
            title: Some("a3-boundary".to_string()),
            category: Some("P1".to_string()),
            frequency: Some("medium".to_string()),
            tags: Some(vec!["t".to_string()]),
            llm_profile_id: Some("controlled-verify".to_string()),
        });
        job.current_step = WorkflowStep::Authoring;
        job.source_files = vec![SourceFile {
            file_id: "file-1".to_string(),
            original_name: "source.docx".to_string(),
            stored_name: "stored.docx".to_string(),
            file_type: "docx".to_string(),
            sha256: "0".repeat(64),
            size_bytes: 1,
            role: "MainQuestion".to_string(),
            imported_at: chrono::Utc::now(),
        }];
        save_job(&root, &job).expect("save job");
        let dir = job_dir(&root, &job.job_id);
        ensure_job_dirs(&dir).expect("job dirs");

        write_json(
            &dir.join("authoring-ir.json"),
            &json!({"schemaVersion":"IeltsAuthoringIRV2","exam":{"title":"t"},"taskGroups":[],"answerSlots":{},"answerKey":{},"quality":{"coverageStatus":{"unassignedSourceNodeIds":[]}}}),
        )
        .expect("authoring-ir");
        write_json(
            &dir.join("document-ir.json"),
            &json!({"pages":[{"pageIndex":0,"lines":[{"text":"Question 14 asks about stencilling."}]}]}),
        )
        .expect("document-ir");
        let uploads = dir.join("uploads");
        std::fs::create_dir_all(&uploads).expect("uploads dir");
        write_minimal_docx(
            &uploads.join("stored.docx"),
            "Question 14 asks about stencilling.",
        );

        let canonical = json!({
            "schemaVersion": "IeltsAuthoringIRV2",
            "exam": {"title": "t"},
            "taskGroups": [{
                "taskId": "task-1",
                "taskType": "sentence_completion",
                "displayRange": {"kind":"range","start":14,"end":14},
                "responseGroups": [{"responseGroupId":"rg-1","kind":"text_entry","slotIds":["slot-14"]}]
            }],
            "answerSlots": {
                "slot-14": {
                    "slotId": "slot-14",
                    "questionNumber": 14,
                    "interaction": "text",
                    "sourceAnchors": [{
                        "sourceFileId": "file-1",
                        "pageIndex": 0,
                        "nodeIds": ["node-1"],
                        "extractionMode": "native",
                        "sourceHash": "0"
                    }]
                }
            },
            "answerKey": {"slot-14": {"kind":"text","values":["painting"]}},
            "quality": {"coverageStatus": {"unassignedSourceNodeIds": []}}
        });
        {
            let conn = open_library_connection(&root).expect("db");
            upsert_item_shell(
                &conn,
                &UpsertItemInput {
                    id: &job.job_id,
                    modality: "reading",
                    title: "t",
                    status: "action_required",
                    source_asset_id: None,
                },
            )
            .expect("shell");
            seed_canonical_ds(
                &conn,
                &job.job_id,
                &canonical.to_string(),
                "action_required",
            )
            .expect("seed canonical");
        }

        let profile = json!({
            "profileId": "controlled-verify",
            "name": "Controlled Verification Service",
            "provider": "OpenAiCompatible",
            "baseUrl": base_url,
            "model": "controlled-verify-v1",
            "temperature": 0,
            "timeoutMs": 30000,
            "forceJson": true,
            "enabled": true
        });
        crate::llm_profiles::save_profiles(&root, &[profile])
            .expect("profile 必须能落盘，否则网关取不到 baseUrl");

        (root, job.job_id)
    }

    /// **本次修复的核心回归**：A3 核验通道穿过**真实异步调度边界**打到本地受控服务。
    ///
    /// 为什么必须这样测：核验通道的 HTTP 客户端是 `reqwest::blocking`，它**不能**在
    /// async 运行时上下文里创建或释放（见 `run_cycle_in_blocking_boundary` 的说明）。
    /// 在同步单测里直接调用网关永远覆盖不到这条路——那里没有 async 上下文，
    /// 客户端用得完全正常，缺陷在测试里不可见。
    ///
    /// 断言四件事，缺一件都不算通过：
    /// 1. 受控服务**真的收到了** A3 请求（不是本地自己算完了）；
    /// 2. 周期在阻塞边界内跑完、没有 panic，也没有被 join 失败吞掉；
    /// 3. 结果落库：批次已登记、决策文件可读；
    /// 4. 核验结论确实来自**模型通道**——形态是 `ANSWER_SOURCE_CONFLICT` 项上的
    ///    `sourceValue` 等于受控服务回的那个值（逐条 `model_quote` 证据不进决策项，
    ///    详见下方 (3) 的说明）。
    #[test]
    fn a3_verification_crosses_the_real_async_boundary_and_reaches_the_controlled_service() {
        use crate::reconcile::store::{read_current_batch, read_decision_file};

        let (base_url, seen) = spawn_recording_verification_service(verification_response(
            "slot-14",
            14,
            "stencilling",
        ));
        let (root, job_id) = seed_a3_verification_job(&base_url);

        // 真实异步调度边界：与 `run_job_inner` 调用的是**同一个函数**。
        let report = tauri::async_runtime::block_on(run_cycle_in_blocking_boundary({
            let root = root.clone();
            let job_id = job_id.clone();
            move || {
                run_recognition_cycle(
                    &root,
                    &job_id,
                    Some("controlled-verify"),
                    true,
                    // 云端拉取不是本用例的重点（它会真的再打一次 HTTP）：显式注入失败，
                    // 让云端链如实标成 failed，核验通道照常跑。
                    Err("cloud_not_probed_in_this_regression".to_string()),
                    0,
                )
            }
        }))
        .expect("周期必须在阻塞边界内跑完：既不得 panic，也不得被 join 失败吞掉");

        // (1) 受控服务真的收到了 A3 请求。
        //
        // 注意断言的**不是**网关的命令名：命令名（`verify_source_answers`）只写在
        // `llm-calls.jsonl` 审计日志里，从不进 HTTP 请求体。请求体是 A3 的 prompt
        // 本体（messages[].content），所以这里断言 prompt 的特征语句 + 待核验槽位。
        // 这条错误断言曾是本用例唯一的红点，与产品缺陷无关——记下来以免下次重蹈。
        let requests = seen.lock().expect("requests lock").clone();
        assert!(!requests.is_empty(), "A3 核验必须真的发出 HTTP 请求");
        assert!(
            requests
                .iter()
                .any(|request| request.contains("against the ORIGINAL FILE")),
            "请求体必须是 A3 核验 prompt（应含 ORIGINAL FILE 核验声明）：{requests:?}"
        );
        assert!(
            requests.iter().any(|request| request.contains("slot-14")),
            "请求体必须带上待核验的槽位：{requests:?}"
        );

        // (2) 结果落库：批次可读取。
        let batch_id = read_current_batch(&root, &job_id).expect("批次必须已登记（结果落库）");
        let decision = read_decision_file(&root, &job_id, &batch_id).expect("决策文件必须可读");
        let dump = serde_json::to_string_pretty(&decision).unwrap_or_default();

        // (3) 结论确实来自**模型通道**。这里断言的是它在决策文件里的**真实形态**，
        // 不是我们「希望」有的形态——两者的差别踩过一次坑，写清楚免得再踩：
        //
        // 模型的 `model_quote` 证据（quote + pageIndex）由 `push_finding` 存进
        // `SourceVerificationV1.findings`，但 `decision.json` 的 `items[].evidence`
        // 只由本地/云端候选构成（`slot_anchor` / `group_quote`）；逐条模型证据**不会**
        // 被搬进决策项（见 rules.rs `compare_slots`，它只消费 `suggested` /
        // `is_confirmed` / `verdict`）。因此在这里找 `model_quote*` 永远找不到，
        // 那是断言写错了对象，不是链路没通。
        //
        // 模型结论的可观测形态是「`ANSWER_SOURCE_CONFLICT` + `sourceValue`」。
        // 用「只有模型才可能给出的值」来证明链路：本地值是 painting，受控服务回
        // stencilling，而原文件文本里**没有**任何答案行——stencilling 只可能来自模型通道。
        let from_model = decision
            .items
            .iter()
            .find(|item| item.code == "ANSWER_SOURCE_CONFLICT")
            .unwrap_or_else(|| {
                panic!("模型判「与原文不符」必须落成实质分歧项，而不是静默丢弃：{dump}")
            });
        assert_eq!(
            from_model
                .source_value
                .as_ref()
                .and_then(|value| value.get("values")),
            Some(&json!(["stencilling"])),
            "sourceValue 必须是受控服务回的那个值（本地值 painting 与之不同，故只可能来自模型）：{dump}"
        );
        assert!(
            from_model.proposed_patch.is_some(),
            "实质分歧必须带可一键采用的建议 patch：{dump}"
        );
        assert!(
            !from_model.auto_applied,
            "模型结论不得被自动写入题稿（deterministic = false）：{dump}"
        );
        assert_eq!(report.reconcile_status, "succeeded", "周期本身应跑完");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// 反向对照：**不加边界**的同一段调用在 async 上下文里必然 panic。
    ///
    /// 这条用例锁定的是「本次修复针对的到底是什么」。没有它，将来有人把
    /// `spawn_blocking` 去掉、改成直接调用时，上面那条回归用例可能因为下游还有别的
    /// `spawn_blocking` 而看起来仍然绿——缺陷就会以「测试没覆盖到」的方式复活。
    ///
    /// 断言两种运行时 panic **任一**出现，因为它们是同一个缺陷的两副面孔，
    /// 具体撞上哪一副取决于 `reqwest` 在 `wait::timeout` 里走到哪一步：
    /// - `Cannot start a runtime from within a runtime.`
    ///   （`tokio::runtime::context::runtime::enter`：`wait::timeout` 在 debug 构建里
    ///   新建 shell runtime 并 `enter()`）；
    /// - `Cannot drop a runtime in a context where blocking is not allowed.`
    ///   （`tokio::runtime::blocking::shutdown`：同一 shell runtime 在 async 上下文里析构）。
    ///
    /// 产品侧实测到的正是后者，日志原文：
    /// `thread 'tokio-rt-worker' panicked at tokio-1.52.3/src/runtime/blocking/shutdown.rs:51`
    /// —— 也就是「A3 输入缓存写了、调用记录与输出都没有、受控服务零 POST」那一刻的根因。
    /// 因此这里刻意不断言具体是哪一条，只断言「在不该发生的上下文里发生了运行时 panic」。
    #[test]
    fn calling_the_cycle_inside_the_async_context_without_the_boundary_panics() {
        let (base_url, _seen) = spawn_recording_verification_service(verification_response(
            "slot-14",
            14,
            "stencilling",
        ));
        let (root, job_id) = seed_a3_verification_job(&base_url);

        // 刻意**不**经过 `run_cycle_in_blocking_boundary`：这正是修复前的写法。
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = tauri::async_runtime::block_on(async {
                run_recognition_cycle(
                    &root,
                    &job_id,
                    Some("controlled-verify"),
                    true,
                    Err("cloud_not_probed_in_this_regression".to_string()),
                    0,
                )
            });
        }));
        let payload = caught.expect_err(
            "在 async 上下文里直接跑这条同步周期必须 panic（它内部构造 blocking HTTP 客户端）",
        );
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|text| text.to_string()))
            .unwrap_or_default();
        assert!(
            message.contains("Cannot start a runtime from within a runtime")
                || message
                    .contains("Cannot drop a runtime in a context where blocking is not allowed"),
            "panic 必须是运行时上下文冲突那两类之一，实际为：{message}"
        );
    }

    /// 周期失败必须被**如实分类**，而不是折叠成同一个东西：
    /// panic 是 `Joined`（任务没跑完），返回 Err 是 `Failed`（跑完了但失败）。
    ///
    /// 两者的机器码不同，事故复盘才能回答「进程里到底 panic 过没有」。
    #[test]
    fn cycle_failure_distinguishes_a_join_failure_from_a_failed_cycle() {
        let joined = tauri::async_runtime::block_on(run_cycle_in_blocking_boundary(
            || -> Result<RecognitionCycleReport, String> {
                panic!("cycle exploded on purpose");
            },
        ))
        .expect_err("阻塞任务 panic 必须变成 join 失败，而不是被吞掉");
        assert!(matches!(joined, CycleFailure::Joined(_)), "{joined:?}");
        assert_eq!(
            joined.code(),
            CYCLE_JOIN_FAILED,
            "join 失败必须有独立的机器码"
        );

        let failed = tauri::async_runtime::block_on(run_cycle_in_blocking_boundary(|| {
            Err("read_canonical_failed:boom".to_string())
        }))
        .expect_err("周期返回 Err 必须上抛");
        assert!(matches!(failed, CycleFailure::Failed(_)), "{failed:?}");
        assert_eq!(failed.code(), CYCLE_FAILED);
    }
}
