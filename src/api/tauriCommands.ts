import type {
  AuthoringPatch,
  CreateJobInput,
  DocumentIr,
  ExportNasLibraryInput,
  ExportReadingJsInput,
  ExportResult,
  ImportJob,
  JsExportResult,
  NasExportResult,
  JobFilter,
  JobMetaPatch,
  DiagnosticsSettings,
  DocumentIrV2OverlayResult,
  PipelineSettingsV1,
  EnvironmentPreflightReport,
  LlmProfilePublic,
  LlmSuggestion,
  LlmTestResult,
  ManualTranscriptionInput,
  VisionTranscriptionInput,
  AutoPipelineReport,
  JobArtifactStatusV2,
  ParseOptions,
  PreviewAssets,
  ReadingAuthoringIr,
  SaveLlmProfileInput,
  SourceFile,
  SourceFileRole,
  SourceReview,
  SplitCandidates,
  ValidationPolicy,
  ValidationReport,
  WritingJob,
  CreateWritingJobInput,
  WritingJobPatch,
  WritingJobFilter,
  ExportWritingLibraryInput,
  WritingExportResult,
  LibraryFilter,
  LibraryExamSummary,
  LibraryExamDetail,
  LibraryMetaPatch,
  LibraryStats,
  AuthoringEditorSessionV2,
  AuthoringV2ExportResultV2
} from "../types";
import type { IeltsAuthoringIRV2, JobDetail } from "../types";
// M1（计划 §16.14/§16.15）：devFallbackBackend 退出生产 bundle。
// 只在显式开启（浏览器冒烟/开发预览通过 URL 参数或 localStorage 打开）时按需动态加载，
// Tauri 生产环境永不 import 该模块（vite 会把它拆成独立 chunk，不进主包）。
const DEV_FALLBACK_FLAG = "pdf2test.dev-fallback.enabled";

function devFallbackRequested(): boolean {
  try {
    return (
      new URLSearchParams(window.location.search).has("devFallback")
      || window.localStorage.getItem(DEV_FALLBACK_FLAG) === "1"
    );
  } catch {
    return false;
  }
}

async function devFallbackInvokeLazy<T>(name: string, args?: Record<string, unknown>): Promise<T> {
  // 生产构建里 `import.meta.env.DEV` 静态为 false，动态 import 会被摇树移除，
  // 测试替身不会进入 bundle；运行时开关只用于开发预览与浏览器冒烟。
  if (!import.meta.env.DEV || !devFallbackRequested()) {
    throw new Error(`requires_tauri_runtime:${name}`);
  }
  const backend = await import("../services/devFallbackBackend");
  return backend.devFallbackInvoke<T>(name, args);
}

const isTauriRuntime = () => typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

export async function command<T>(name: string, args?: Record<string, unknown>): Promise<T> {
  if (isTauriRuntime()) {
    const { invoke } = await import("@tauri-apps/api/core");
    return invoke<T>(name, args);
  }
  return devFallbackInvokeLazy<T>(name, args);
}

export async function createImportJob(input: CreateJobInput): Promise<ImportJob> {
  return command("create_import_job", { input });
}

export async function listJobs(filter: JobFilter = {}): Promise<ImportJob[]> {
  return command("list_jobs", { filter });
}

export async function getJob(jobId: string): Promise<JobDetail> {
  return command("get_job", { jobId });
}

export async function updateJobMeta(jobId: string, patch: JobMetaPatch): Promise<ImportJob> {
  return command("update_job_meta", { jobId, patch });
}

export async function deleteJob(jobId: string): Promise<void> {
  return command("delete_job", { jobId });
}

export async function importSourceFile(
  jobId: string,
  filePath: string,
  role: SourceFileRole,
  sizeBytes = 0,
  textContent?: string,
  binaryContentBase64?: string
): Promise<SourceFile> {
  return command("import_source_file", { jobId, filePath, role, sizeBytes, textContent, binaryContentBase64 });
}

export async function parseDocument(jobId: string, options: ParseOptions): Promise<DocumentIr> {
  return command("parse_document", { jobId, options });
}

export async function debugDocumentIrV2Overlay(jobId: string): Promise<DocumentIrV2OverlayResult> {
  if (!isTauriRuntime()) {
    throw new Error("document_ir_v2_overlay_requires_tauri_runtime");
  }
  return command("debug_document_ir_v2_overlay", { jobId });
}

export async function getJobArtifactStatus(jobId: string): Promise<JobArtifactStatusV2> {
  if (!isTauriRuntime()) {
    throw new Error("job_artifact_status_requires_tauri_runtime");
  }
  return command("get_job_artifact_status", { jobId });
}

export async function rerunOcr(jobId: string, pageIndices: number[]): Promise<DocumentIr> {
  return command("rerun_ocr", { jobId, pageIndices });
}

export async function applyManualTranscription(jobId: string, input: ManualTranscriptionInput): Promise<DocumentIr> {
  return command("apply_manual_transcription", { jobId, input });
}

export async function applyVisionTranscription(jobId: string, input?: VisionTranscriptionInput): Promise<DocumentIr> {
  return command("apply_vision_transcription", { jobId, input });
}

export async function resolveSourceReview(jobId: string, note?: string): Promise<SourceReview> {
  return command("resolve_source_review", { jobId, note });
}

export async function runRuleSplit(jobId: string, input?: { allowOverwrite?: boolean }): Promise<SplitCandidates> {
  return command("run_rule_split", { jobId, input });
}

export async function saveSplitAdjustments(jobId: string, patch: SplitCandidates): Promise<SplitCandidates> {
  return command("save_split_adjustments", { jobId, patch });
}

export async function buildAuthoringIr(jobId: string, input?: { allowOverwrite?: boolean }): Promise<ReadingAuthoringIr> {
  return command("build_authoring_ir", { jobId, input });
}

export async function updateAuthoringIr(jobId: string, patch: AuthoringPatch): Promise<ReadingAuthoringIr> {
  return command("update_authoring_ir", { jobId, patch });
}

export async function getAuthoringV2(jobId: string): Promise<AuthoringEditorSessionV2> {
  return command("get_authoring_v2", { jobId });
}

export interface AuthoringAssetPreview {
  assetId: string;
  mime: string;
  widthPx?: number;
  heightPx?: number;
  resourceUri: string;
}

export async function resolveAuthoringAssetPreview(jobId: string, assetId: string): Promise<AuthoringAssetPreview | undefined> {
  if (!isTauriRuntime()) return undefined;
  return command("resolve_authoring_asset_preview", { jobId, assetId });
}

// M1：authoring 覆盖 + editVersion = DB 权威稿直通发布（typed preflight 路径）。
export async function exportAuthoringV2(input: {
  jobId: string;
  exportDir: string;
  revision?: number;
  editVersion?: number;
  authoring?: IeltsAuthoringIRV2;
}): Promise<AuthoringV2ExportResultV2> {
  return command("export_authoring_v2", { input });
}

export async function renderGroupHtml(jobId: string, groupId: string): Promise<{ groupId: string; bodyHtml: string }> {
  return command("render_group_html", { jobId, groupId });
}

export async function listLlmProfiles(): Promise<LlmProfilePublic[]> {
  return command("list_llm_profiles");
}

export async function runEnvironmentPreflight(): Promise<EnvironmentPreflightReport> {
  return command("run_environment_preflight");
}

export async function getDiagnosticsSettings(): Promise<DiagnosticsSettings> {
  return command("get_diagnostics_settings");
}

export interface AppBuildInfo {
  version: string;
  revision: string;
  dirty: boolean;
  builtAtUnix: number;
}

export async function getAppBuildInfo(): Promise<AppBuildInfo> {
  return command("get_app_build_info");
}

export async function saveDiagnosticsSettings(settings: DiagnosticsSettings): Promise<DiagnosticsSettings> {
  return command("save_diagnostics_settings", { settings });
}

/** 读取流水线模式（云端直出 / 旧链）。读取失败时调用方按默认 `direct` 兜底。 */
export async function getPipelineSettings(): Promise<PipelineSettingsV1> {
  return command<PipelineSettingsV1>("get_pipeline_settings");
}

export async function savePipelineSettings(settings: PipelineSettingsV1): Promise<PipelineSettingsV1> {
  return command<PipelineSettingsV1>("save_pipeline_settings", { settings });
}

export async function saveLlmProfile(input: SaveLlmProfileInput): Promise<LlmProfilePublic> {
  return command("save_llm_profile", { input });
}

export async function deleteLlmProfile(profileId: string): Promise<LlmProfilePublic[]> {
  return command("delete_llm_profile", { profileId });
}

export async function testLlmProfile(profileId: string): Promise<LlmTestResult> {
  return command("test_llm_profile", { profileId });
}

export interface ChatGptLoginState {
  state: "pending" | "done" | "failed" | "cancelled";
  profileId?: string;
  error?: string;
}
export function startChatGptLogin(profileId?: string): Promise<{ attemptId: string; profileId: string }> {
  return command("start_chatgpt_login", { profileId });
}
export function getChatGptLoginState(attemptId: string): Promise<ChatGptLoginState> {
  return command("get_chatgpt_login_state", { attemptId });
}
export function cancelChatGptLogin(attemptId: string): Promise<ChatGptLoginState> {
  return command("cancel_chatgpt_login", { attemptId });
}
export function listChatGptModels(profileId: string): Promise<Array<{ slug: string; displayName: string }>> {
  return command("list_chatgpt_models", { profileId });
}
export function disconnectChatGpt(profileId: string): Promise<{ connected: boolean; revoked: boolean }> {
  return command("disconnect_chatgpt", { profileId });
}
export function openChatGptUsage(): Promise<void> { return command("open_chatgpt_usage"); }

export async function llmClassifyGroup(jobId: string, groupId: string, profileId: string): Promise<LlmSuggestion> {
  return command("llm_classify_group", { jobId, groupId, profileId });
}

export async function llmExtractGroup(jobId: string, groupId: string, profileId: string): Promise<LlmSuggestion> {
  return command("llm_extract_group", { jobId, groupId, profileId });
}

/** `baseEditVersion` = 候选产出时的编辑版本；服务端据此拒绝过期候选覆盖新编辑。 */
export async function applyLlmSuggestion(
  jobId: string,
  suggestionId: string,
  selectedPaths: string[],
  options?: { questionIds?: string[]; userConfirmed?: boolean; baseEditVersion?: number }
): Promise<ReadingAuthoringIr> {
  return command("apply_llm_suggestion", {
    jobId,
    suggestionId,
    selectedPaths,
    questionIds: options?.questionIds,
    userConfirmed: options?.userConfirmed ?? false,
    baseEditVersion: options?.baseEditVersion
  });
}

export async function applyVisionAnswerCandidates(
  jobId: string,
  decisions: { questionNumber: string; accept: boolean; answer?: unknown }[]
): Promise<{
  authoringIr: ReadingAuthoringIr;
  acceptedQuestionIds: string[];
  rejectedQuestionIds: string[];
  alreadyAnsweredQuestionIds?: string[];
  unmatchedQuestionNumbers: string[];
}> {
  return command("apply_vision_answer_candidates", {
    jobId,
    decisions
  });
}

export async function validateAuthoringIr(jobId: string): Promise<ValidationReport> {
  return command("validate_authoring_ir", { jobId });
}

export async function generatePreviewAssets(jobId: string): Promise<PreviewAssets> {
  return command("generate_preview_assets", { jobId });
}

export async function runPreviewE2e(jobId: string): Promise<ValidationReport> {
  return command("run_preview_e2e", { jobId });
}

export async function runAutoPipeline(jobId: string, input?: { profileId?: string; confidenceThreshold?: number; parseMode?: ParseOptions["mode"]; executionMode?: "localOnly" | "full"; target?: "editableDraft"; allowOverwrite?: boolean }): Promise<AutoPipelineReport> {
  return command("run_auto_pipeline", { jobId, input });
}

export async function runCloudReview(jobId: string, input?: { profileId?: string }): Promise<AutoPipelineReport> {
  return command("run_cloud_review", { jobId, input });
}

export async function exportReadingAssets(jobId: string, exportDir = "local://exports", validationPolicy: ValidationPolicy = "strict"): Promise<ExportResult> {
  return command("export_reading_assets", { jobId, exportDir, validationPolicy });
}

export async function exportReadingJs(input: ExportReadingJsInput): Promise<JsExportResult> {
  return command("export_reading_js", { input });
}

export async function exportNasLibrary(input: ExportNasLibraryInput): Promise<NasExportResult> {
  return command("export_nas_library", { input });
}

// ---------- 写作题库命令 ----------
export async function createWritingJob(input: CreateWritingJobInput): Promise<WritingJob> {
  return command("create_writing_job", { input });
}

export async function listWritingJobs(filter: WritingJobFilter = {}): Promise<WritingJob[]> {
  return command("list_writing_jobs", { filter });
}

export async function getWritingJob(jobId: string): Promise<WritingJob> {
  return command("get_writing_job", { jobId });
}

export async function updateWritingJob(jobId: string, patch: WritingJobPatch): Promise<WritingJob> {
  return command("update_writing_job", { jobId, patch });
}

export async function deleteWritingJob(jobId: string): Promise<{ deleted: true; jobId: string }> {
  return command("delete_writing_job", { jobId });
}

export async function exportWritingLibrary(input: ExportWritingLibraryInput): Promise<WritingExportResult> {
  return command("export_writing_library", { input });
}

// ---------- 题库管理命令 ----------
export async function listLibraryExams(filter: LibraryFilter = {}): Promise<LibraryExamSummary[]> {
  return command("list_library_exams", { filter });
}

export async function getLibraryExam(id: string): Promise<LibraryExamDetail | null> {
  return command("get_library_exam", { id });
}

export async function updateLibraryExamMeta(id: string, patch: LibraryMetaPatch): Promise<LibraryExamSummary | null> {
  return command("update_library_exam_meta", { id, patch });
}

export async function deleteLibraryExam(id: string): Promise<boolean> {
  return command("delete_library_exam", { id });
}

export async function searchLibraryExams(query: string): Promise<LibraryExamSummary[]> {
  return command("search_library_exams", { query });
}

export async function getLibraryStats(): Promise<LibraryStats> {
  return command("get_library_stats");
}

export async function restoreLibraryExam(id: string): Promise<boolean> {
  return command("restore_library_exam", { id });
}

export async function listTrashedExams(): Promise<LibraryExamSummary[]> {
  return command("list_trashed_exams");
}

/** 永久删除单个回收站条目（不可恢复）。调用方须先二次确认。 */
export async function permanentlyDeleteExam(id: string): Promise<boolean> {
  return command("permanently_delete_library_exam", { id });
}

export interface EmptyRecycleBinResult {
  deleted: number;
  skipped: Array<{ id: string; reason: string }>;
}

/** 清空回收站（不可恢复）。仍在识别/排队中的条目会被跳过并回报原因。 */
export async function emptyRecycleBin(): Promise<EmptyRecycleBinResult> {
  return command("empty_recycle_bin");
}

/** 手动设置题库条目的 Part 标签。`label` 传 null 表示清除手动值、回到自动判定。 */
export async function setLibraryItemPart(itemId: string, label: string | null): Promise<boolean> {
  return command("set_library_item_part", { itemId, label });
}
