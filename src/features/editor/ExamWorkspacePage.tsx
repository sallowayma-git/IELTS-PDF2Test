import { useEffect, useMemo, useRef, useState } from "react";
import { ArrowLeft, Undo2, Redo2, MoreHorizontal, FileSearch, X } from "lucide-react";
import { command, getJob } from "../../api/tauriCommands";
import { describeRetryOutcome, retryAnswerPageRecognition, retryProcessing, cancelProcessing, restorePreviousRecognition, subscribeProcessing } from "../../api/processingClient";
import { getWorkspaceItem } from "../../api/workspaceClient";
import { SOURCE_PURGED_EXPLANATION, saveToLibrary, sourceActionsAvailable } from "./finalVersion";
import { go, libraryPath, libraryPickPath, type LibraryIntent } from "../../app/router";
import { StudentFontSizeControls, type StudentFontSize } from "../../exam-canvas/StudentReadingTools";
import { ExamCanvas, type ExamCanvasStructureAction } from "../../exam-canvas/ExamCanvas";
import { compileStructureAction } from "../../exam-canvas/structureActions";
import { confirmRenumber, type RenumberAction } from "../../exam-canvas/renumber";
import { SelectionInspector } from "./SelectionInspector";
import type { IeltsAuthoringIRV2, JobDetail } from "../../types";
import { readAppSettings } from "../settings/appSettings";
import { deriveActionableIssues, mergePublishGateIssues, type ActionableIssueV1 } from "./actionableIssues";
import { getRecognitionDecision } from "../../api/recognitionClient";
import {
  buildEditingAids,
  rootCausesOf,
  type RepairAidInputV1,
  splitVisibleTasks,
  type UserTaskActionV1,
  type UserTaskV1
} from "./userTasks";
import { compilePreviewSource, describePreviewPublishLimitation, type PreviewCompileResult } from "./studentPreview";
import { RecognitionPanel } from "./RecognitionPanel";
import { useCanonicalEditor } from "./useCanonicalEditor";
import { describeDeferredRemoteRefresh } from "./remoteVersion";
import { toUserFacingError } from "../../utils/userFacingError";
import { getPublishPreflight, getLibraryItemProcessing, type PublishCheckResultV1 } from "../../api/workspaceClient";
import type { ProcessingState } from "../../api/processingClient";
import { processingNoteOf, cloudReviewInProgress } from "./workspaceStatus";
import { answerPageStatusOf, describeAnswerPageRetry } from "./answerPageStatus";
import { findTargetElement } from "./locate";
import { useConfirmedHints } from "./useConfirmedHints";
import { CloudComparison, chooseComparison, type ComparisonChoice } from "./CloudComparison";

// 题目工作区（计划 §16.6 / §9.10）。
// 打开就是最终 IELTS 题面；左侧 passage、右侧 questions 由 ExamCanvas 渲染。
// 顶部有「编辑 / 学生预览」开关：两者渲染同一份草稿、同一套交互语义，只有作答状态来源不同。
// 已取代的页面：LibraryExamDetail、UnifiedPreview、StructuredAuthoringEditorV2 的主职责。

const SAVE_LABEL = {
  idle: "",
  saving: "正在保存…",
  saved: "已保存",
  // 冲突与失败对用户是**同一件事**：这次没存上，再试一次。
  // 「保存冲突」是内部机制的说法（本轮任务书第一节），不进普通界面。
  failed: "保存失败，请重试",
  conflict: "保存失败，请重试",
  // 云端校核锁：不是失败，是暂缓——解锁后自动补发。
  locked: "云端校核中，暂缓保存"
} as const;

/** 降级文案分层（计划 §9.10 / findings F-M0-3）：普通用户只看到人话，
 *  原始错误码与路径只在开发者模式下作为附注出现。 */
function describeLoadError(raw?: string): string {
  if (!raw) return "这道题还没有可编辑的题稿。";
  if (raw.includes("AUTHORING_V2_NOT_AVAILABLE") || raw.includes("ITEM_DS_NOT_SEEDED")) {
    return "这道题还没有生成可编辑的题稿。运行本地识别后就能编辑。";
  }
  if (raw.includes("ITEM_NOT_FOUND")) return "这道题已不在题库中，请返回题库刷新。";
  return "这道题暂时打不开，请稍后重试。";
}

/**
 * 选项增删/拖动引用的实体在**最新草稿**里是否仍然存在；不存在时返回给用户看的一句话。
 *
 * 结构动作是松手/点击那一刻才提交的，而识别进行中的后台刷新会随时把 `editor.draft`
 * 换成新对象（选项被改写、删掉、题组重建）。`compileStructureAction` 对找不到的实体
 * 一律静默返回 `undefined`——在旧草稿上编译还会「成功」，产出的补丁会把后台刚写入的
 * 内容覆盖回去。所以必须先按最新草稿分辨「还能做 / 做不了」，做不了就走 showError
 * 响亮失败，绝不静默。
 */
function missingStructureActionMessage(draft: IeltsAuthoringIRV2, action: ExamCanvasStructureAction): string | undefined {
  if (action.type === "answer-slot.host.set") {
    if (!draft.answerSlots[action.slotId]) return "这个答案位刚被后台刷新移除，这次段落修改没有生效，请重试。";
    if (!Object.values(draft.passage?.paragraphMap ?? {}).includes(action.hostNodeId)) return "目标段落已不在当前稿件中，这次修改没有生效，请重试。";
    return undefined;
  }
  if (action.type !== "option.add" && action.type !== "option.move" && action.type !== "option.delete") return undefined;
  const task = draft.taskGroups.find((candidate) => candidate.taskId === action.taskId);
  const group = task?.responseGroups.find((candidate) => candidate.responseGroupId === action.responseGroupId);
  if (!task || !group) return "这个题组刚被后台刷新改过，这次修改没有生效，请重试。";
  const shared = task.optionBank && (!group.options?.length || group.optionBankRef === task.optionBank.optionBankId);
  const options = shared ? task.optionBank!.options : group.options ?? [];
  if (action.type === "option.delete" && !options.some((option) => option.optionId === action.optionId)) {
    return "要删除的选项已不在当前题稿里，这次删除没有生效。";
  }
  if (action.type === "option.move") {
    if (!options.some((option) => option.optionId === action.optionId)) {
      return "被拖动的选项已不在当前题稿里，这次移动没有生效，请重新拖动。";
    }
    if (action.beforeOptionId !== undefined && !options.some((option) => option.optionId === action.beforeOptionId)) {
      return "落点选项已不在当前题稿里，这次移动没有生效，请重新拖动。";
    }
  }
  if (action.type === "option.add" && action.afterOptionId !== undefined && !options.some((option) => option.optionId === action.afterOptionId)) {
    return "插入位置已不在当前题稿里，这次添加没有生效，请重试。";
  }
  return undefined;
}

export function ExamWorkspacePage({ itemId, intent }: { itemId: string; intent?: LibraryIntent }) {
  const editor = useCanonicalEditor(itemId);
  // 拖动/增删等结构动作在松手那一刻才提交，而识别进行中的后台刷新会随时把
  // `editor.draft` 换成新对象。用渲染闭包里的草稿编译，会用旧选项列表覆盖后台刚
  // 写入的内容；这里永远给 onStructureAction 最新草稿（验收缺陷的另一半根因）。
  const latestDraftRef = useRef<IeltsAuthoringIRV2 | undefined>(undefined);
  latestDraftRef.current = editor.draft;
  const [detail, setDetail] = useState<JobDetail | undefined>();
  const [sourceOpen, setSourceOpen] = useState(false);
  const [issuesOpen, setIssuesOpen] = useState(true);
  /** 最近一次「点了问题却在题面上找不到位置」的目标 id；用于给出如实说明而不是静默无反应。 */
  const [locateMiss, setLocateMiss] = useState<string | undefined>();
  const [recognitionOpen, setRecognitionOpen] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const [selectedId, setSelectedId] = useState<string | undefined>();
  const [busyAction, setBusyAction] = useState<string | undefined>();
  const [notice, setNotice] = useState<string | undefined>();
  const [noticeDetail, setNoticeDetail] = useState<string | undefined>();
  const [titleEditing, setTitleEditing] = useState(false);
  const [preflight, setPreflight] = useState<PublishCheckResultV1 | undefined>();
  // 预检拉取失败必须让用户看见：`mergePublishGateIssues` 在 preflight 为 undefined 时
  // 只返回本地启发式检查，界面会显示「没有需要确认的问题」，而点发布仍会被服务端拦下。
  const [preflightError, setPreflightError] = useState<string | undefined>();
  // 窄窗（<980px）下两栏改为顶部 tab 切换，而不是把 passage 与 questions 堆成一长列。
  const [narrowPane, setNarrowPane] = useState<"passage" | "questions">("questions");
  // 编辑 / 学生预览。预览不是新页面，而是同一工作区里的另一个渲染模式。
  const [studentFontSize, setStudentFontSize] = useState<StudentFontSize>("normal");
  const [mode, setMode] = useState<"edit" | "student">("edit");
  // 学生预览的作答状态重置令牌：草稿一变就重新挂载预览，避免把旧题面的作答带到新题面。
  const previewTokenRef = useRef(0);
  const [previewToken, setPreviewToken] = useState(0);
  /** 本题每收到一次处理事件就 +1。识别建议面板靠它感知「识别阶段推进/结果落地」。 */
  const [processingTick, setProcessingTick] = useState(0);

  useEffect(() => {
    previewTokenRef.current += 1;
    setPreviewToken(previewTokenRef.current);
  }, [editor.draft]);

  // 切题后迟到的上一题响应不得落到这一题上。
  const currentItemRef = useRef(itemId);
  currentItemRef.current = itemId;
  const refreshDetail = (onError?: () => void) => {
    const requested = itemId;
    getJob(requested)
      .then((value) => { if (currentItemRef.current === requested) setDetail(value); })
      .catch(() => { if (currentItemRef.current === requested) onError?.(); });
  };

  useEffect(() => {
    refreshDetail(() => setDetail(undefined));
  }, [itemId]);

  // 题库保存：发布后原文件已删除的题目，需要原文件的操作要禁用并说明原因。
  const [sourcePurged, setSourcePurged] = useState(false);
  const refreshSourcePurged = () => {
    getWorkspaceItem(itemId)
      .then((workspace) => setSourcePurged(Boolean(workspace.item.sourcePurged)))
      .catch(() => {});
  };
  useEffect(refreshSourcePurged, [itemId]);
  const sourceActionsEnabled = sourceActionsAvailable(sourcePurged);
  // 处理任务的真实阶段（标题下那行进度小字的依据），每收到一次处理事件就重读。
  const [processingState, setProcessingState] = useState<ProcessingState | null | undefined>();
  // 用户在锁定横幅上点了「停止云端校核」：后端 cancel_requested_at 会立即解锁，但处理状态
  // 里没有这个字段，故本地先行解锁；阶段离开校核集时复位，让下一轮校核仍能重新锁上。
  const [cloudStopRequested, setCloudStopRequested] = useState(false);
  useEffect(() => {
    let cancelled = false;
    getLibraryItemProcessing(itemId)
      .then((state) => { if (!cancelled) setProcessingState(state); })
      .catch(() => {});
    return () => { cancelled = true; };
  }, [itemId, processingTick]);

  // 云端校核进行中锁定人工编辑；已请求停止则本地先行解锁。
  const cloudReviewing = cloudReviewInProgress(processingState) && !cloudStopRequested;
  useEffect(() => {
    if (!cloudReviewInProgress(processingState)) setCloudStopRequested(false);
  }, [processingState]);
  // 解锁瞬间补发校核期间被暂存（locked）的保存：待保存队列在锁期一直保留，这里让它落库。
  const wasCloudReviewingRef = useRef(false);
  useEffect(() => {
    const was = wasCloudReviewingRef.current;
    wasCloudReviewingRef.current = cloudReviewing;
    if (was && !cloudReviewing) void editor.flush().catch(() => {});
  }, [cloudReviewing, editor.flush]);

  useEffect(() => {
    let stopped = false;
    let stop: (() => void) | undefined;
    subscribeProcessing((update) => {
      if (update.itemId !== itemId) return;
      // 每次阶段推进/终态落地都记一票，作为识别建议面板的重拉信号（见下）。
      setProcessingTick((value) => value + 1);
      refreshDetail();
      // 是否重拉由编辑器判定，这里**不**用 `pendingCount` 提前短路。
      //
      // 以前这里写的是 `if (!editor.pendingCount) editor.reload()`：有未保存修改时
      // 整条事件被丢掉，且丢得没有痕迹——云端在后台自主修复了内容，编辑器永远不会
      // 知道，用户继续在过期题面上改，直到某次保存撞上版本冲突才发现。
      // 现在把事件携带的 `editVersion` 交给编辑器：它据此区分「自己保存的回声」
      // （忽略）、「本地脏时的远端变更」（先记下，保存排空后补读）与「本地干净时的
      // 远端变更」（立即重读）。规则见 `remoteVersion.ts`。
      editor.noteRemoteVersion(update.editVersion);
    }).then((unlisten) => { if (stopped) unlisten(); else stop = unlisten; }).catch(console.error);
    return () => { stopped = true; stop?.(); };
  }, [itemId, editor.noteRemoteVersion]);

  const localIssues = useMemo(() => deriveActionableIssues(editor.draft), [editor.draft]);
  // 识别过程本身的提醒（漏页、跳过的文章、缺题号……）指不到题面某一处，单独列出。
  const cloudDirectNotes = useMemo(
    () => [...new Set((editor.draft?.quality?.issues ?? [])
      .filter((issue) => issue.code.startsWith("CLOUD_DIRECT_") && issue.targetType === "document")
      .map((issue) => issue.message))],
    [editor.draft]
  );
  // 学生预览：当前草稿过 Rust 编译器（P2 单一编译入口）。编译失败就**不**渲染预览，
  // 而是给出可定位的问题，避免用户对着过期画面继续编辑。
  const [preview, setPreview] = useState<PreviewCompileResult | undefined>();
  useEffect(() => {
    let stopped = false;
    // 草稿引用进闭包：连续编辑时只有最后一次编译结果可以落状态，
    // 旧的异步返回不得覆盖新草稿的结论（预览永远跟着最新草稿走）。
    const draft = editor.draft;
    void compilePreviewSource(draft).then((result) => {
      if (!stopped) setPreview(result);
    });
    return () => {
      stopped = true;
    };
  }, [editor.draft]);
  // 学生预览发现的「答案形式与题目不匹配」也并进同一份清单（预览里不再另列一份）。
  const previewIssues = useMemo<ActionableIssueV1[]>(
    () => (preview?.ok ? preview.summary.answerKeyIssues : []).map((item) => ({
      issueId: `preview:${item.code}:${item.targetId}`,
      targetId: item.targetId,
      severity: "warning" as const,
      code: item.code,
      userMessage: "",
      source: "local" as const,
      rootCause: item.code
    })),
    [preview]
  );
  const issues = useMemo(
    () => [...mergePublishGateIssues(localIssues, preflight), ...previewIssues],
    [localIssues, preflight, previewIssues]
  );
  // 云端修复后剩下的（读取时按当前稿重算）。并进同一份清单，识别「详情」里不再另列。
  const [repairAids, setRepairAids] = useState<RepairAidInputV1[]>([]);
  const comparisons = useMemo(() => {
    const units = new Map<string, RepairAidInputV1>();
    for (const task of repairAids) if (task.comparisonUnitId && task.localCandidate && task.cloudCandidate) units.set(task.comparisonUnitId, task);
    return [...units.values()];
  }, [repairAids]);
  const comparisonAnchor = (task: RepairAidInputV1) => task.taskIds?.find((id) => editor.draft?.taskGroups.some((group) => group.taskId === id));
  const renderComparison = (task: RepairAidInputV1) => <CloudComparison key={task.comparisonUnitId} task={task} disabled={Boolean(busyAction) || cloudReviewing} onOpenSource={sourceActionsEnabled ? () => setSourceOpen(true) : undefined} onChoose={(choice: ComparisonChoice) => withBusy("comparison", async () => {
    await chooseComparison(itemId, task.comparisonUnitId!, choice, editor.flush);
    editor.reload();
    const result = await getRecognitionDecision(itemId);
    setRepairAids((result.repair?.remainingTasks ?? []) as RepairAidInputV1[]);
    setNotice(`已采用${choice === "cloud" ? "云端" : "本地"}题组。`);
  })} />;
  const [cloudAdoptionNotice, setCloudAdoptionNotice] = useState<string | undefined>();
  // **唯一**一份编辑辅助清单（产品决定 2）：安静、不带门槛话术，每个题位只出一条，
  // 修好了就消失。它不是「能不能发布」的判断——按「发布」本身就是确认。
  const confirmedHints = useConfirmedHints(itemId);
  const taskSummary = useMemo(
    () => buildEditingAids(editor.draft, issues, repairAids.filter((task) => !task.comparisonUnitId)),
    [editor.draft, issues, repairAids]
  );
  const pendingTasks = taskSummary.tasks.filter((task) => !confirmedHints.isConfirmed(task));
  // 后端质量警告：题号不连续。给一个全卷重新编号的快捷入口（仍需二次确认）。
  const numberingIssue = issues.some((issue) => issue.code === "QUESTION_NUMBER_NONCONTIGUOUS" || issue.rootCause === "QUESTION_NUMBER_NONCONTIGUOUS");
  const hintCount = pendingTasks.length + comparisons.length;
  function confirmHint(task: UserTaskV1) {
    try { confirmedHints.confirm(task); }
    catch { setNotice("确认状态未能保存，请重试。"); }
  }
  const confirmButton = (task: UserTaskV1) => <button className="ghost small" disabled={cloudReviewing} aria-label={`已确认：${task.title}`} onClick={(event) => { event.stopPropagation(); confirmHint(task); }}>已确认</button>;
  // Put each actionable question-level issue beside its editable group; the header
  // retains only tasks which cannot be attached to a current question group.
  const taskAnchor = (task: UserTaskV1) => {
    const targets = task.actions.map((action) => action.targetId).filter((id) => id && id !== "document");
    const contains = (value: unknown): boolean => {
      if (Array.isArray(value)) return value.some(contains);
      if (!value || typeof value !== "object") return false;
      const object = value as Record<string, unknown>;
      return [object.taskId, object.slotId, object.id, object.responseGroupId].some((id) => typeof id === "string" && targets.includes(id)) || Object.values(object).some(contains) || (Array.isArray(object.slotIds) && object.slotIds.some((id) => targets.includes(id)));
    };
    return editor.draft?.taskGroups.find((group) => contains(group))?.taskId;
  };
  const renderGroupTasks = (taskId: string) => {
    const tasks = pendingTasks.filter((task) => taskAnchor(task) === taskId);
    return issuesOpen && tasks.length ? <aside className="workspace-group-tasks" aria-label="这组题需要处理的内容"><ul>{tasks.map((task) => <li key={task.taskId} data-task-id={task.taskId}>
      <span>{task.title}</span>{task.detail ? <small>{task.detail}</small> : null}
      {task.comparison ? <div className="workspace-task-comparison"><p>当前稿：<del>{task.comparison.current || "（空）"}</del></p><p>{task.comparison.cloudLabel}：<ins>{task.comparison.cloud || "（空）"}</ins></p></div> : null}
      <div className="button-row">{confirmButton(task)}{task.actions.map((action) => <button key={action.id} className="ghost small" disabled={Boolean(busyAction)} onClick={(event) => { event.stopPropagation(); runTaskAction(task, action); }}>{action.label}</button>)}
      {!task.actions.some((action) => action.id === "view-source") ? <button className="ghost small" disabled={!sourceActionsEnabled} onClick={(event) => { event.stopPropagation(); setSourceOpen(true); }}>对照原文件</button> : null}</div>
    </li>)}</ul></aside> : null;
  };
  const [tasksExpanded, setTasksExpanded] = useState(false);
  const visibleTasks = splitVisibleTasks(pendingTasks.filter((task) => !taskAnchor(task)), tasksExpanded);

  const previewLimitation = useMemo(
    () => describePreviewPublishLimitation({
      pendingCount: editor.pendingCount,
      blockerCount: 0,
      // 预览能渲染 ≠ 学生端能提交：答案键类型不匹配时题面照常画出，但真实学生端会在
      // 提交阶段拒绝整份提交。这个数字必须进限制说明，否则预览就是「假完成」。
      runtimeIssueCount: preview?.ok ? preview.summary.answerKeyIssues.length : 0
    }),
    [editor.pendingCount, preview]
  );
  // 学生预览概要文案（P5：与修订提示一起从题面上方挪进子栏说明区，元素与 data-testid 不变，
  // 只是渲染位置变了；编译失败时没有概要可显示）。
  const previewSummary = preview?.ok
    ? preview.summary.modality === "listening"
      ? `听力 · ${preview.summary.listeningParts} 个 Section · ${preview.summary.slots} 个答案位 · ${preview.summary.assets} 段音频`
      : `${preview.summary.taskGroups} 个题组 · ${preview.summary.slots} 个答案位 · ${preview.summary.assets} 个资源`
    : undefined;
  // 发布前检查的读取状态只作为验收脚本可等待的锚点（`data-preflight-state`），不进用户文案。
  const preflightState: "loading" | "loaded" | "error" = preflightError ? "error" : preflight ? "loaded" : "loading";
  const answerPageStatus = useMemo(
    () => answerPageStatusOf(detail?.pipelineReport),
    [detail?.pipelineReport]
  );

  // 识别建议的重拉时机：保存完成、版本变化、识别阶段推进。
  //
  // **`processingTick` 是必需的，不是装饰**（F-R14-1）：识别建议（批次）是裁决之后才落盘的，
  // 而落地那一刻 `version`/`pendingCount`/`saveState` 都不会变，`job.currentStep` 也不会变
  // ——它在本地识别结束时就已是 `Authoring`，之后的云端识别、原文件核验、裁决都不再动它
  // （实测 `job.json` 的终值就是 `Authoring`）。只用前四个分量时，面板会永远停在
  // 「识别还没有产出可核对的结果」，而 IPC 早已能读到几十条候选：界面在说假话。
  // 处理事件覆盖了「阶段推进」与「终态落地」，正是缺的那个分量。
  const recognitionRefreshKey = `${editor.version}:${editor.pendingCount}:${editor.saveState}:${detail?.job.currentStep ?? ""}:${processingTick}`;

  /** 把问题/建议定位到题面上的对应节点（与问题列表同一套 data-* 约定）。 */
  /** 点击问题定位到题面上对应的位置。返回是否真的找到了可定位的元素。 */
  function locateTarget(targetId: string): boolean {
    setSelectedId(targetId);
    // 三跳查找（slotId → hostNodeId → 内容节点 id）抽到 locate.ts：
    // 底部题号导航（QuestionNavBar）点击后要走同一套规则，两边不允许漂移。
    // 历史背景见 locate.ts 顶注——前两跳在内联填空上都会落空，实测确有第三跳。
    const target = findTargetElement(targetId, editor.draft);
    target?.scrollIntoView({ block: "center", behavior: "smooth" });
    // 文档级问题（`SIGNIFICANT_REGION_UNASSIGNED` / `RUNTIME_COMPILER_FAILED` 的 targetId 是
    // "document"）在题面上没有对应元素。以前这里静默什么都不做，用户会以为按钮坏了；
    // 现在如实说明这条问题不在题面上、需要别的手段处理。
    setLocateMiss(target ? undefined : targetId);
    return Boolean(target);
  }

  /**
   * 执行一条用户任务上的动作。
   *
   * 任务书第 5 条：**每个按钮必须有真实作用**。三个动作都绑到工作区里真实存在的能力上，
   * 没有一个按钮是「点了不改门禁」的装饰：
   *   - `fill-answer`  → 把答案控件滚进视野并选中（用户接着在题面上填）；
   *   - `view-source`  → 打开原文件抽屉，并把题面上的对应题组滚进视野；
   *
   * 条目上不挂「重新识别」：它是整份替换题稿，修不了单处问题（整题入口在「更多操作」里，带确认）。
   * 查看与定位不改变提示；用户可另行确认并保存当前提示的查看状态。
   */
  function runTaskAction(_task: UserTaskV1, action: UserTaskActionV1) {
    if (action.id === "view-source") setSourceOpen(true);
    // 定位失败时 `locateTarget` 会给出「这条不在题面上」的如实说明，不会静默无反应。
    locateTarget(action.targetId);
  }

  // 云端修复后剩下的条目：读取时后端已按当前稿重算，版本 / 处理事件一变就重读。
  // W2（2026-09-25 真实链证据）：修复循环的收尾阶段处理事件会先停下，而本 effect 只在
  // 依赖变化时重跑——若最后一次读到的 `repair.status` 仍是 `running`，清单被置空后就
  // 再也没有人重读，`cloud-question:*`（云端交还用户的疑问）整个会话都不出现。
  // 处理小字会因另一次读取而消失，用户看到的是「处理完了但清单少一截」。所以这里
  // 读到「未完成」必须自己安排重读：定时重读兜的正是「事件停了」的那个窗口。
  useEffect(() => {
    let cancelled = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    // 连续 IPC 失败计数。重试上限 20 次 × 1.5s ≈ 30s：足够跨过一次 IPC 抖动或后端
    // 短暂繁忙，又不会在后端持续不可用时退化成无限热轮询；失败不清空旧条目，
    // 所以到达上限也只是停止刷新，用户已看到的清单还在。
    let consecutiveFailures = 0;
    const read = () => {
      getRecognitionDecision(itemId)
        .then((view) => {
          if (cancelled) return;
          const repair = view.repair;
          if (!repair) {
            // 本题从没跑过云端修复：没有条目就是终态，不轮询。
            setRepairAids([]);
            setCloudAdoptionNotice(undefined);
            return;
          }
          const adoption = repair.candidateAdoption;
          if (adoption?.adopted === true) {
            setCloudAdoptionNotice(
              repair.undoAvailable
                ? "已采用云端识别结果，可撤销。"
                : "已采用云端识别结果，校核结束后可撤销。"
            );
          } else if (adoption?.adopted === false) {
            setCloudAdoptionNotice(
              `未采纳云端候选，继续按本地稿校核：${adoption.reason || "候选未通过采纳条件。"}`
            );
          } else {
            setCloudAdoptionNotice(undefined);
          }
          if (repair.status === "running") {
            // 修复进行中不挂任何云端条目：上一轮留下的旧条目必须**立刻**清掉，
            // 不能挂着让人去点（W2 返工：running 分支漏了置空，重跑修复时旧条目
            // 还在清单里）。置空之后**安排重读**——收尾阶段处理事件停了之后，
            // 这次重读是 cloud-question 条目进入清单的唯一机会；成功读到（哪怕是
            // running）说明链路是通的，失败计数归零。
            setRepairAids([]);
            consecutiveFailures = 0;
            retryTimer = setTimeout(read, 1500);
            return;
          }
          // 终态：remainingTasks 就是后端按当前稿算好的完整清单，读到即停止轮询，
          // 之后的重读仍交给依赖变化（版本 / 处理事件）触发。
          setRepairAids((repair.remainingTasks ?? []) as RepairAidInputV1[]);
        })
        .catch(() => {
          if (cancelled) return;
          // 一次瞬态失败不能把用户正看着的清单洗掉：保留旧值，安排重读。
          consecutiveFailures += 1;
          if (consecutiveFailures <= 20) retryTimer = setTimeout(read, 1500);
        });
    };
    read();
    return () => {
      cancelled = true;
      if (retryTimer) clearTimeout(retryTimer);
    };
  }, [itemId, editor.version, processingTick]);

  // 发布门禁是后端对「已保存的权威稿」的判断，也是点「发布」时真正会拦下的东西。
  // 待保存队列清空后重新取一次，让界面问题列表与发布门禁保持一致。
  // `editor.loading` 也是依赖：工作区加载会播种权威稿，加载完成后门禁必须重新求值，
  // 否则一次早于加载完成的预检会一直停在过期结论上。
  useEffect(() => {
    if (editor.pendingCount > 0) return;
    let cancelled = false;
    getPublishPreflight(itemId)
      .then((result) => {
        if (cancelled) return;
        setPreflight(result);
        setPreflightError(undefined);
      })
      .catch((error) => {
        if (cancelled) return;
        // 读不到门禁时列表必然不完整，必须显式降级，而不是留一个绿色的空列表。
        setPreflight(undefined);
        setPreflightError(toUserFacingError(error, "暂时读不到发布检查结果。").userMessage);
      });
    return () => { cancelled = true; };
  }, [itemId, editor.pendingCount, editor.saveState, editor.loading]);

  useEffect(() => {
    if (intent === "publish") setNotice("点右上角「去组卷发布」，到题库的组卷栏把这道题与另两篇阅读一起发布为当前试卷。");
  }, [intent]);

  /** 失败提示一律经用户文案层收敛；机器码/路径只进日志与开发者附注（audit A7-F04）。 */
  function showError(error: unknown, fallback?: string) {
    const { userMessage, internalDetail } = toUserFacingError(error, fallback);
    if (internalDetail && internalDetail !== userMessage) console.error("[workspace]", internalDetail);
    setNotice(userMessage);
    setNoticeDetail(internalDetail);
  }
  function clearNotice() {
    setNotice(undefined);
    setNoticeDetail(undefined);
  }
  // 结构修改（选项增删等）被后端规则拒绝时，提示在页面顶部；编辑者多半正在画布下方操作，
  // 所以出现时把提示滚动到可见处。
  const noticeRef = useRef<HTMLParagraphElement | null>(null);
  const scrollNoticeIntoView = useRef(false);
  function structureError(error: unknown, fallback: string) {
    scrollNoticeIntoView.current = true;
    showError(error, fallback);
  }
  /** 画布与顶栏的结构动作共用这一条路径：按最新草稿分辨、编译、应用；失败响亮报错。 */
  function applyStructureAction(action: ExamCanvasStructureAction) {
    const draft = latestDraftRef.current;
    if (!draft) return;
    // 先按**最新**草稿分辨「做不了」：compileStructureAction 对找不到的实体静默返回 undefined，
    // 这里必须响亮失败而不是静默吞掉这次操作。
    const missing = missingStructureActionMessage(draft, action);
    if (missing) {
      structureError(new Error(missing), "这个结构修改没有生效，请重试。");
      return;
    }
    try {
      const patch = compileStructureAction(draft, action);
      if (patch) editor.applyPatch(patch);
    } catch (error) { structureError(error, "这个结构修改没有生效，请重试。"); }
  }
  /** 全卷按顺序重新编号：二次确认（写明题号前后变化），通过后走同一条结构动作路径，可撤销。 */
  function renumberWholeExam() {
    const draft = latestDraftRef.current;
    if (!draft || cloudReviewing) return;
    const action: RenumberAction = { type: "questions.renumber", scope: "exam" };
    if (confirmRenumber(draft, action)) applyStructureAction(action);
  }
  // Ctrl+Z 撤销、Ctrl+Shift+Z / Ctrl+Y 重做（与工具栏按钮同一条路径）。焦点在文本框里时交给浏览器自己的文字撤销。
  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
      const key = event.key.toLowerCase();
      if (key !== "z" && key !== "y") return;
      const target = event.target as HTMLElement | null;
      if (target && (target.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName))) return;
      if (mode !== "edit" || cloudReviewing) return;
      if (key === "z" && !event.shiftKey) {
        if (!editor.canUndo) return;
        event.preventDefault();
        editor.undo();
      } else if (key === "y" || event.shiftKey) {
        if (!editor.canRedo) return;
        event.preventDefault();
        editor.redo();
      }
    }
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [editor.canUndo, editor.canRedo, editor.undo, editor.redo, mode, cloudReviewing]);
  useEffect(() => {
    if (!notice || !scrollNoticeIntoView.current) return;
    scrollNoticeIntoView.current = false;
    noticeRef.current?.scrollIntoView?.({ block: "nearest", behavior: "smooth" });
  }, [notice]);

  async function withBusy(key: string, work: () => Promise<void>) {
    setBusyAction(key);
    setMenuOpen(false);
    try {
      await work();
    } catch (error) {
      // work() 的所有后续步骤（导航/发布等）都排在失败 await 点之后，失败时
      // 本就不会执行，防导航靠的是这个结构而不是 re-throw；onClick 产生的
      // promise 无人接住，re-throw 只会变成 unhandledrejection（5548f7a 的
      // 错误归因，D0 复核修正）。这里只负责把失败暴露给用户。
      showError(error);
    } finally {
      setBusyAction(undefined);
    }
  }

  /**
   * 单题发布已取消（契约 V1.1 第5条）：保存后把这道题带到题库的组卷栏预选，
   * 由题库页统一发布为当前试卷。没有 Part 的题，题库页会提示先设 Part。
   */
  async function publish() {
    await withBusy("publish", async () => {
      await editor.flush();
      go(libraryPickPath(itemId));
    });
  }

  async function save() {
    await withBusy("save", async () => {
      setNotice(await saveToLibrary(editor.flush));
    });
  }

  const title = editor.draft?.exam.title ?? detail?.job.title ?? itemId;
  // 以处理任务的真实阶段为准（`job.currentStep` 在本地识别结束后就停在 Authoring，不能用）。
  const processingNote = processingNoteOf(processingState);
  const llmUsage = detail?.llmUsage;
  const formatTokens = (value: number) => new Intl.NumberFormat("zh-CN").format(value);

  return (
    <section
      className="workspace-page"
      data-testid="exam-workspace"
      // 当前已保存版本号只作为**机器可读**的并发/隔离判据存在，不进任何用户可见文本
      // （本轮任务书第一节）。验收脚本用它断言「在学生预览里作答不会产生新的编辑修订」——
      // 那条断言此前读的是可见文案里的 `v7`，去版本化之后必须换成这个属性，
      // 否则它会退化成「两次读到同一段静态文字」，永远通过。
      data-edit-version={editor.version}
      data-pending-count={editor.pendingCount}
    >
      <header className="workspace-header">
        <div className="workspace-header-left">
          <button
            className="workspace-back-button icon-button"
            data-testid="workspace-back"
            onClick={() => withBusy("leave", async () => {
              await editor.flush();
              go(libraryPath());
            })}
            aria-label="返回题库"
            title="返回题库"
          >
            <ArrowLeft size={16} />
          </button>
          <div className="workspace-title">
            <EditableTitle
              title={editor.title ?? title}
              editing={titleEditing && !cloudReviewing}
              onBegin={() => { if (!cloudReviewing) setTitleEditing(true); }}
              onCommit={(next) => {
                setTitleEditing(false);
                if (!cloudReviewing) editor.setTitle(next);
              }}
              onCancel={() => setTitleEditing(false)}
            />
            {processingNote ? <small data-testid="workspace-processing-note">{processingNote}</small> : null}
            {llmUsage ? (
              <small data-testid="workspace-llm-usage">
                {llmUsage.budgetReached
                  ? llmUsage.unknownUsageCalls > 0
                    ? "云端用量信息缺失，已停止该试卷后续云端请求。"
                    : `本次云端用量 ${formatTokens(llmUsage.totalTokens)} / ${formatTokens(llmUsage.tokenBudget)} tokens，已达到上限，后续云端请求已停止。`
                  : llmUsage.totalTokens > llmUsage.promptTokens + llmUsage.completionTokens
                    ? `本次云端用量 ${formatTokens(llmUsage.totalTokens)} / ${formatTokens(llmUsage.tokenBudget)} tokens（服务商未提供完整输入/输出明细）`
                    : `本次云端用量 ${formatTokens(llmUsage.promptTokens)} 输入 + ${formatTokens(llmUsage.completionTokens)} 输出 / ${formatTokens(llmUsage.tokenBudget)} tokens${llmUsage.cacheUsageAvailable ? ` · 缓存命中 ${formatTokens(llmUsage.cacheHitTokens)}` : ""}`}
              </small>
            ) : null}
          </div>
          {editor.draft && (!editor.draft.modality || editor.draft.modality === "reading") ? (
            <div className="workspace-part-control">
              <select
                className="workspace-part-select"
                aria-label="Part 归属"
                data-testid="workspace-part-select"
                value={editor.draft.exam.category}
                disabled={cloudReviewing || editor.loading || editor.conflictRecovering}
                onChange={(event) => {
                  if (!cloudReviewing && !editor.loading && !editor.conflictRecovering) editor.applyPatch({ op: "setExamCategory", category: event.target.value as "P1" | "P2" | "P3" });
                }}
              >
                {["P1", "P2", "P3"].map((part) => <option key={part} value={part}>{part}</option>)}
              </select>
            </div>
          ) : null}
        </div>

        <div className="workspace-header-right">
          <div className="workspace-header-actions">
            {editor.saveState !== "idle" ? (
              <span className={`save-state ${editor.saveState}`} data-testid="workspace-save-state">
                {SAVE_LABEL[editor.saveState]}
              </span>
            ) : null}
            <button data-testid="workspace-source" aria-label="查看原文件" onClick={() => setSourceOpen(true)}><FileSearch size={16} /></button>
            <button
              data-testid="workspace-issues"
              aria-expanded={issuesOpen}
              // 两个辅助面板**互斥**：打开一个就关掉另一个。它们共用 `.workspace-aside`
              // 这一个有总高度上限的区域，同时展开会把题稿挤到只剩一百多像素。
              onClick={() => setIssuesOpen((open) => {
                const next = !open;
                if (next) setRecognitionOpen(false);
                return next;
              })}
              aria-label={taskSummary.ready ? `${issuesOpen ? "收起" : "展开"}文档提示，${hintCount} 条` : "正在打开这道题"}
            >
              {/* 编辑辅助，不是门槛：只报「还有几处可以补充」，不报阻断。 */}
              {taskSummary.ready ? `文档提示 ${hintCount}` : "待补充 …"}
            </button>
            <button
              data-testid="workspace-recognition-toggle"
              aria-expanded={recognitionOpen}
              // 与「问题」按钮对称的互斥逻辑（见上）。
              onClick={() => setRecognitionOpen((open) => {
                const next = !open;
                if (next) setIssuesOpen(false);
                return next;
              })}
              title="识别详情：云端自动修正了什么、逐项撤销"
            >详情</button>
            <button title="撤销" aria-label="撤销" disabled={!editor.canUndo || cloudReviewing} onClick={editor.undo}><Undo2 size={16} /></button>
            <button title="重做" aria-label="重做" disabled={!editor.canRedo || cloudReviewing} onClick={editor.redo}><Redo2 size={16} /></button>
            <button data-testid="workspace-save" disabled={Boolean(busyAction) || cloudReviewing} onClick={save}>
              {busyAction === "save" ? "正在保存…" : "保存"}
            </button>
            {/* 顶栏唯一的主操作：底色/悬停对齐基准的提交类按钮（见 workspace.css 的
                .workspace-publish-btn）。data-testid 与点击行为不变。 */}
            <button className="workspace-publish-btn" data-testid="workspace-publish" disabled={Boolean(busyAction) || cloudReviewing} onClick={publish}>
              {busyAction === "publish" ? "正在保存…" : "去组卷发布"}
            </button>
            <button aria-label="更多操作" aria-expanded={menuOpen} aria-haspopup="menu" title="更多操作" onClick={() => setMenuOpen((open) => !open)}><MoreHorizontal size={16} /></button>
          </div>

          {menuOpen ? (
            <div className="workspace-menu" role="menu">
              <button role="menuitem" disabled={!confirmedHints.confirmedCount} onClick={() => {
                try { confirmedHints.reset(); setIssuesOpen(true); setRecognitionOpen(false); setMenuOpen(false); }
                catch { setNotice("提示未能恢复，请重试。"); }
              }}>恢复已确认提示</button>
              <button
                role="menuitem"
                data-testid="workspace-rerun-recognition"
                disabled={!sourceActionsEnabled}
                title={sourceActionsEnabled ? undefined : SOURCE_PURGED_EXPLANATION}
                onClick={() => withBusy("local", async () => {
                  await editor.flush();
                  // 重新识别成功会整份替换题稿（含人工修改），先问清楚。
                  if (editor.draft && !window.confirm("重新识别会用新的识别结果整份替换当前题稿，包括你手动改过的内容。\n替换前的版本会保留，可在「更多操作」里恢复。\n确定重新识别？")) return;
                  // 唯一的「重新识别」入口。后端按此刻的云端设置重跑，并如实回报有没有入队。
                  const queued = await retryProcessing(itemId);
                  setNotice(describeRetryOutcome(queued));
                })}
              >重新识别</button>
              {!sourceActionsEnabled ? (
                <small className="workspace-menu-note" data-testid="workspace-source-purged-note">{SOURCE_PURGED_EXPLANATION}</small>
              ) : null}
              {processingState?.hasPreviousRecognition ? (
                <button
                  role="menuitem"
                  data-testid="workspace-restore-previous"
                  disabled={cloudReviewing || Boolean(busyAction)}
                  onClick={() => withBusy("local", async () => {
                    setMenuOpen(false);
                    if (!window.confirm("把题稿换回上一次重新识别之前的版本？当前版本会保留，可以再换回来。")) return;
                    await editor.flush();
                    await restorePreviousRecognition(itemId, editor.version);
                    editor.reload();
                    setNotice("已换回重新识别之前的版本。");
                  })}
                >恢复重新识别前的版本</button>
              ) : null}
              <button
                role="menuitem"
                data-testid="workspace-renumber-exam"
                disabled={!editor.draft || cloudReviewing}
                title={cloudReviewing ? "云端校核进行中，暂时不能修改题目结构" : "按当前顺序把全卷题号改为 1 起连续编号"}
                onClick={() => { setMenuOpen(false); renumberWholeExam(); }}
              >全卷按顺序重新编号</button>
              <button role="menuitem" onClick={() => withBusy("cancel", async () => {
                await cancelProcessing(itemId);
                setNotice("已请求停止识别。");
              })}>停止识别</button>
            </div>
          ) : null}
        </div>
      </header>

      {/* 阅读 Part 来自权威稿 category；听力切换信息在底部题号导航。 */}
      <div className="workspace-sub-header">
        <span className="workspace-sub-header-label">
          {editor.draft?.modality === "listening" ? "LISTENING" : `READING · Part ${(editor.draft?.exam.category ?? "P1").slice(1)}`}
        </span>
        <div className="workspace-mode-toggle" role="tablist" aria-label="编辑与学生预览">
          <button
            role="tab"
            aria-selected={mode === "edit"}
            className={mode === "edit" ? "active" : ""}
            data-testid="workspace-mode-edit"
            onClick={() => setMode("edit")}
          >编辑</button>
          <button
            role="tab"
            aria-selected={mode === "student"}
            className={mode === "student" ? "active" : ""}
            data-testid="workspace-mode-student"
            onClick={() => setMode("student")}
          >学生预览</button>
        </div>
        {/* 学生预览时说明区放修订提示与概要（原来在题面上方的通知带，data-testid 不变）；
            与已保存内容有差异时（level === "warning"）在行尾追加红色小标记，原因见 title。 */}
        {mode === "student" ? <StudentFontSizeControls value={studentFontSize} onChange={setStudentFontSize} /> : null}
        <span className={`workspace-sub-header-meta${mode === "student" ? " is-preview" : ""}`}>
          {mode === "student" ? (
            <>
              <span
                className="workspace-preview-revision"
                role="status"
                data-testid="workspace-preview-revision"
                title={previewLimitation.message}
              >
                {previewLimitation.message}
              </span>
              {previewSummary ? (
                <span
                  className="workspace-preview-summary"
                  data-testid="workspace-preview-summary"
                  title={previewSummary}
                >
                  {previewSummary}
                </span>
              ) : null}
            </>
          ) : (
            `编辑模式 · 保存后到「题库」组卷发布${comparisons.length ? ` · ${comparisons.length} 组待选择` : ""}`
          )}
        </span>
        {mode === "student" && previewLimitation.level === "warning" ? (
          <span
            className="workspace-preview-warning-flag"
            role="img"
            aria-label="预览与已保存的内容存在差异"
            title={previewLimitation.message}
          />
        ) : null}
      </div>

      {cloudReviewing ? (
        <div className="workspace-notice" role="status" data-testid="workspace-cloud-review-banner">
          <span>云端正在校核，可滚动查看，暂不能编辑{processingNote ? `（${processingNote}）` : ""}。</span>
          <button
            className="ghost small"
            data-testid="workspace-cloud-review-stop"
            disabled={Boolean(busyAction)}
            onClick={() => void withBusy("stop-cloud", async () => {
              // Unlock/retry only after the durable cancellation commits. An
              // optimistic unlock races flush against the still-active lock.
              await cancelProcessing(itemId);
              setCloudStopRequested(true);
              setNotice("已请求停止云端校核，当前题稿保持不变。");
            })}
          >停止云端校核</button>
        </div>
      ) : null}
      {notice ? (
        <p className="workspace-notice" role="status" ref={noticeRef}>
          {notice}
          {noticeDetail && noticeDetail !== notice && readAppSettings().developerMode ? (
            <small className="workspace-notice-detail">技术详情：{noticeDetail}</small>
          ) : null}
          <button className="ghost small" onClick={clearNotice} aria-label="关闭提示">×</button>
        </p>
      ) : null}
      {cloudAdoptionNotice ? (
        <p className="workspace-notice" role="status" data-testid="workspace-cloud-adoption-notice">
          {cloudAdoptionNotice}
        </p>
      ) : null}
      {editor.saveMessage ? (
        <p className="workspace-notice warning" role="alert" data-testid="workspace-save-message">
          {editor.saveMessage}
          {readAppSettings().developerMode && editor.saveErrorDetail ? (
            <small className="workspace-notice-detail" data-testid="workspace-save-error-detail">技术详情：{editor.saveErrorDetail}</small>
          ) : null}
        </p>
      ) : null}
      {editor.deferredRemoteRefresh ? (
        <p className="workspace-notice" role="status" data-testid="workspace-remote-pending">
          {describeDeferredRemoteRefresh(editor.deferredRemoteRefresh)}
        </p>
      ) : null}
      {editor.saveNotice ? (
        <p className="workspace-notice warning" role="alert" data-testid="workspace-save-notice">
          {editor.saveNotice}
          <button className="ghost small" onClick={editor.dismissSaveNotice} aria-label="知道了">×</button>
        </p>
      ) : null}
      {processingState?.progress?.cloudDirectFallback ? (
        <p className="workspace-notice warning" role="alert" data-testid="workspace-cloud-fallback-notice">
          云端识别失败（{processingState.progress.cloudDirectFallback}），当前题稿由本地规则生成，准确度较低，请对照原文件逐项核对。
          {processingState.progress.cloudDirectFallbackMultiPassage ? "原文件看起来含有多篇文章，本地规则可能把它们合并成了一篇，请检查题号和正文。" : ""}
        </p>
      ) : null}
      {cloudDirectNotes.length ? (
        <div className="workspace-notice warning" role="status" data-testid="workspace-cloud-direct-notes">
          {cloudDirectNotes.map((message) => <p key={message}>{message}</p>)}
        </div>
      ) : null}
      {answerPageStatus ? (
        <div
          className="workspace-notice warning"
          role={answerPageStatus.canRetry ? "alert" : "status"}
          data-testid="workspace-answer-page-status"
          data-answer-page-state={answerPageStatus.state}
          data-answer-page-reason={answerPageStatus.stateReason ?? ""}
        >
          <span>{answerPageStatus.message}</span>
          {answerPageStatus.detail ? <small className="workspace-notice-detail">{answerPageStatus.detail}</small> : null}
          {answerPageStatus.canRetry && !sourceActionsEnabled ? (
            <small className="workspace-notice-detail" data-testid="workspace-answer-page-purged">{SOURCE_PURGED_EXPLANATION}</small>
          ) : null}
          {answerPageStatus.canRetry ? (
            <button
              className="primary small"
              data-testid="workspace-answer-page-retry"
              disabled={Boolean(busyAction) || !sourceActionsEnabled}
              onClick={() => withBusy("answer-page-retry", async () => {
                await editor.flush();
                // 只重跑答案页这一步：不重新入队整条流水线，也不重跑十分钟的云端修复。
                const result = await retryAnswerPageRecognition(itemId);
                setNotice(describeAnswerPageRetry(result));
                editor.reload();
                refreshDetail();
              })}
            >
              重试答案页识别
            </button>
          ) : null}
        </div>
      ) : null}
      {editor.saveState === "conflict" || editor.saveState === "failed" ? (
        <div className="workspace-save-recovery" data-testid="workspace-save-recovery">
          <button
            className="primary small"
            data-testid="workspace-save-retry"
            disabled={editor.conflictRecovering}
            onClick={() => { void editor.recoverFromConflict(); }}
          >
            {editor.conflictRecovering ? "正在重新应用…" : "重试保存"}
          </button>
          <button
            className="ghost small"
            data-testid="workspace-save-discard"
            disabled={editor.conflictRecovering}
            onClick={() => editor.discardLocalChanges()}
          >
            放弃本地修改并重新加载
          </button>
        </div>
      ) : null}

      {/* 两个辅助面板**互斥展开**，并共用**一个**有总高度上限的区域。
          此前它们各自带 `max-height: 34vh` / `46vh`，同时展开会吃掉约 80vh
          （56px 顶栏 + 34px 模式栏之外几乎不剩），题稿被压到约 150px。
          互斥由上面两个按钮的 onClick 保证，共用上限由 `.workspace-aside` 保证——
          两层都要有：只设互斥的话，单个面板仍可能独占大半屏；只设共用上限的话，
          两个面板仍会同时展开去抢同一个上限。 */}
      {(recognitionOpen || (issuesOpen && (!taskSummary.ready || pendingTasks.some((task) => !taskAnchor(task))))) && mode === "edit" ? (
      <div className="workspace-aside" data-testid="workspace-aside">
      {issuesOpen && (!taskSummary.ready || pendingTasks.some((task) => !taskAnchor(task))) ? (
        <aside
          className="workspace-issues"
          aria-label="还可以补充的内容"
          data-testid="workspace-issue-list"
          data-task-count={hintCount}
          data-merged-rows={taskSummary.mergedRowCount}
          data-preflight-state={preflightState}
          data-tasks-ready={taskSummary.ready ? "true" : "false"}
        >
          {/* 题稿还没读进来时**不渲染任务**。
              `preflight`（后端门禁）与草稿是两条并行的异步链，门禁完全可能先返回；此时
              `buildUserTasks` 拿不到 `answerSlots`，`slotIdsOfTarget` 一律返回空，带题号的
              缺答问题会退化成 `missing-answer:unnumbered`。任务卡看起来正常，点「去填写」
              却定位不到任何元素——因为题面上还没有那道题。实测这是**间歇**的：同一份构建、
              同一份夹具，一次任务 id 是 `missing-answer:q27+…+q40`（题号解析成功、定位命中
              `group-1-stimulus-b032`），另一次退化成 `unnumbered` 且定位失败（F-R15-5）。
              判据用 `taskSummary.ready`（领域规则，可单测），不用 `editor.loading`。 */}
          {numberingIssue && mode === "edit" ? (
            <p className="workspace-renumber-hint" data-testid="workspace-renumber-hint">
              <span>题号不连续。答案与统计不受影响，可以按顺序重新编号。</span>{" "}
              <button className="ghost small" data-testid="workspace-renumber-hint-action" disabled={Boolean(busyAction) || cloudReviewing} onClick={renumberWholeExam}>重新编号（全卷）</button>
            </p>
          ) : null}
          {!taskSummary.ready ? (
            <p className="empty compact" data-testid="workspace-tasks-loading">{taskSummary.headline}</p>
          ) : visibleTasks.visible.length ? (
            <>
              <p className="workspace-issues-headline" data-testid="workspace-tasks-headline">
                {taskSummary.headline}
              </p>
              <ul>
                {visibleTasks.visible.map((task) => (
                  <li
                    key={task.taskId}
                    className={task.severity}
                    data-severity={task.severity}
                    data-task-id={task.taskId}
                    data-task-kind={task.kind}
                    // 合并后的每项任务都保留**底层问题关联**（任务书第 3 条）：原始问题行不再
                    // 单独渲染，但「门禁报出的每个根因都被某条任务接住」必须仍然可查。
                    // 验收脚本据此断言「合并发生了」而不是「渲染时把行吞掉了」。
                    data-task-covers={rootCausesOf(issues, task).join(",")}
                  >
                    <span className="workspace-task-title" data-testid={`workspace-task-title-${task.taskId}`}>
                      {task.title}
                    </span>
                    {task.detail ? <small className="workspace-task-detail">{task.detail}</small> : null}
                    {task.comparison ? (
                      <div className="workspace-task-comparison" aria-label="当前稿与云端识别的差异">
                        <p>当前稿：<del>{task.comparison.current || "（空）"}</del></p>
                        <p>{task.comparison.cloudLabel}：<ins>{task.comparison.cloud || "（空）"}</ins></p>
                      </div>
                    ) : null}
                    <div className="button-row">
                      {confirmButton(task)}
                      {task.actions.map((action) => (
                        <button
                          key={action.id}
                          className={action.id === "fill-answer" ? "primary small" : "ghost small"}
                          data-testid={`workspace-task-action-${task.taskId}-${action.id}`}
                          data-action-id={action.id}
                          data-action-target={action.targetId}
                          onClick={() => runTaskAction(task, action)}
                        >
                          {action.label}
                        </button>
                      ))}
                    </div>
                  </li>
                ))}
              </ul>
              {/* 分组后仍然很多时才折叠，且明确告诉用户还剩几组（不再有「仅显示前 N 条」）。 */}
              {visibleTasks.hiddenCount ? (
                <button
                  className="ghost small"
                  data-testid="workspace-tasks-more"
                  onClick={() => setTasksExpanded(true)}
                >
                  还有 {visibleTasks.hiddenCount} 条
                </button>
              ) : null}
            </>
          ) : (
            // 没有条目就只留一句安静的话——不是「可以导出」这种结论。
            <p className="empty compact" data-testid="workspace-tasks-clear">没有待查看的文档提示。</p>
          )}
          {locateMiss ? (
            <p className="empty compact" role="status" data-testid="workspace-locate-miss">
              {locateMiss === "document"
                // 文档级目标在题面上本来就没有对应元素，这是正常的，如实说明即可。
                ? "这一条说的是整份题稿，页面上没有可以跳过去的位置，可以打开原文件对照。"
                // **不是**文档级：说明题面上确实找不到这个位置（例如填空是内联渲染在题干里的，
                // 宿主元素带的是内容节点 id 而不是答案位 id）。旧文案把这两种情况都说成
                // 「是整份文档级别」，对着一道具体题目说这种话是**假信息**，会让用户以为
                // 自己点错了地方。这里只陈述事实，不编造原因。
                : "这一条在当前题面上找不到对应的位置，请直接在题面上找到它修改。"}
            </p>
          ) : null}
        </aside>
      ) : null}

      {recognitionOpen ? (
        <RecognitionPanel
          itemId={itemId}
          editVersion={editor.version}
          refreshKey={recognitionRefreshKey}
          locked={cloudReviewing}
          onLocate={locateTarget}
          // 文档级剩余任务（云端读不到原文件某一块、模型留下无法定位到题面的疑问）
          // 唯一真能推进的动作就是打开原文件抽屉。
          onOpenSource={() => setSourceOpen(true)}
          onApplied={() => editor.reload()}
          // 接受/驳回/撤销识别建议是人工来源写入、会推进正式稿版本；提交前先 flush 编辑器的
          // 待保存修改，避免用户随后撞上「和自己冲突」。与本页其它写正式稿的操作一致。
          beforeApply={editor.flush}
          // 「这一项撤销过了吗」的权威答案是后端持久化的 `status === "undone"`；
          // 权威稿的答案位只作为次要判据（兜住废弃编辑器补丁路径写下的历史数据）。
          // 撤销本身走正式后端命令，面板自己发，不再经由编辑器补丁。
          answerKey={editor.draft?.answerKey as Record<string, unknown> | undefined}
        />
      ) : null}
      </div>
      ) : null}

      <div className="workspace-pane-tabs" role="tablist" aria-label="切换原文与题目">
        <button role="tab" aria-selected={narrowPane === "passage"} className={narrowPane === "passage" ? "active" : ""} onClick={() => setNarrowPane("passage")}>原文</button>
        <button role="tab" aria-selected={narrowPane === "questions"} className={narrowPane === "questions" ? "active" : ""} onClick={() => setNarrowPane("questions")}>题目</button>
      </div>

      <div className="workspace-body" data-narrow-pane={narrowPane}>
        {editor.loading ? <p className="empty">正在打开这道题…</p> : null}
        {editor.loadError ? (
          <div className="workspace-load-error">
            <p className="error-text">{describeLoadError(editor.loadError)}</p>
            {readAppSettings().developerMode && editor.loadError ? (
              <p className="empty compact"><small>技术详情：{editor.loadError}</small></p>
            ) : null}
            <div className="button-row">
              <button className="primary small" disabled={!sourceActionsEnabled} title={sourceActionsEnabled ? undefined : SOURCE_PURGED_EXPLANATION} onClick={() => withBusy("local", async () => {
                setNotice(describeRetryOutcome(await retryProcessing(itemId)));
              })}>
                运行本地识别
              </button>
            </div>
          </div>
        ) : null}
        {editor.draft && mode === "edit" ? (
          // 云端校核期间仅禁用编辑：保留滚动、题号导航、选择及原文件查看。
          <ExamCanvas
            authoring={editor.draft}
            mode="author"
            locked={cloudReviewing}
            taskAdornment={(taskId) => issuesOpen ? <>{comparisons.filter((task) => comparisonAnchor(task) === taskId).map(renderComparison)}{renderGroupTasks(taskId)}</> : null}
            unanchoredTaskAdornment={issuesOpen ? comparisons.filter((task) => !comparisonAnchor(task)).map(renderComparison) : null}
            selectedId={selectedId}
            onSelect={setSelectedId}
            onTextCommand={cloudReviewing ? undefined : ({ nodeId, expectedText, text }) =>
              editor.applyCommand({ op: "set_text", nodeId, expectedText, text })
            }
            onInstructionFormat={cloudReviewing ? undefined : editor.applyPatch}
            onAnswerChange={cloudReviewing ? undefined : (slotId, value) => editor.applyCommand({ op: "set_answer", slotId, value })}
            onStructureAction={cloudReviewing ? undefined : applyStructureAction}
          />
        ) : null}

        {editor.draft && mode === "student" ? (
          <div className="workspace-student-preview" data-testid="workspace-student-preview">
            {/* 修订提示（workspace-preview-revision）与概要（workspace-preview-summary）已挪进
                子栏说明区；这里只剩编译失败面板与预览画布本身。 */}
            {preview && !preview.ok ? (
              // 编译失败：不显示任何题面，只给出可定位的问题。
              <div className="workspace-preview-error" role="alert" data-testid="workspace-preview-error">
                <p className="error-text">这份草稿还不能按学生端要求编译，预览已暂停（避免显示过期画面）。</p>
                <ul>
                  <li data-preview-issue-code={preview.issue.code} data-preview-issue-target={preview.issue.targetId}>
                    {preview.issue.message}
                    <small>（{preview.issue.code} · {preview.issue.targetId}）</small>
                  </li>
                </ul>
                <div className="button-row">
                  <button className="primary small" data-testid="workspace-preview-back" onClick={() => setMode("edit")}>回到编辑</button>
                  <button
                    className="ghost small"
                    onClick={() => {
                      const target = Array.from(document.querySelectorAll<HTMLElement>(
                        "[data-editor-id], [data-question-id], [data-response-group-id]"
                      )).find((element) => [
                        element.dataset.editorId,
                        element.dataset.questionId,
                        element.dataset.responseGroupId
                      ].includes(preview.issue.targetId));
                      if (!target) {
                        setMode("edit");
                        return;
                      }
                      setMode("edit");
                      setSelectedId(preview.issue.targetId);
                      target.scrollIntoView({ block: "center", behavior: "smooth" });
                    }}
                  >定位到问题</button>
                </div>
              </div>
            ) : null}
            {preview?.ok ? (
              // key 绑草稿版本令牌：草稿一变，预览的作答状态整体重置。
              <ExamCanvas key={`student-preview-${previewToken}`} authoring={editor.draft} mode="student" studentFontSize={studentFontSize} locked={cloudReviewing} />
            ) : null}
          </div>
        ) : null}
      </div>

      {editor.draft && mode === "edit" ? <SelectionInspector draft={editor.draft} selectedId={selectedId} locked={cloudReviewing} onPatch={editor.applyPatch} onClose={() => setSelectedId(undefined)} /> : null}

      {sourceOpen ? (
        <div className="drawer-scrim" role="presentation" onClick={() => setSourceOpen(false)}>
          <aside className="drawer drawer-wide" role="dialog" aria-modal="true" aria-label="原文件" onClick={(event) => event.stopPropagation()}>
            <header className="drawer-head">
              <h2>原文件</h2>
              <button className="ghost small" onClick={() => setSourceOpen(false)} aria-label="关闭">×</button>
            </header>
            <div className="drawer-body">
              {!sourceActionsEnabled ? (
                <p className="empty compact" data-testid="workspace-source-purged">{SOURCE_PURGED_EXPLANATION}</p>
              ) : detail?.job.sourceFiles.length ? (
                <ul className="picked-file-list">
                  {detail.job.sourceFiles.map((file) => (
                    <li key={file.fileId}>
                      <span className="file-name">{file.originalName}</span>
                      <span>{file.role === "AnswerKey" ? "答案文件" : "主文件"}</span>
                      <button className="ghost small" onClick={() => withBusy("source", async () => { await command("open_source_file", { itemId, fileId: file.fileId }); })}>打开原文件</button>
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="empty compact">没有找到原文件记录。</p>
              )}
              {detail?.documentIr?.pages?.length ? (
                <div className="source-pages">
                  {detail.documentIr.pages.map((page, index) => (
                    <details key={index}>
                      <summary>第 {index + 1} 页</summary>
                      <pre>{page.blocks?.map((block) => block.text).join("\n") ?? ""}</pre>
                    </details>
                  ))}
                </div>
              ) : null}
            </div>
          </aside>
        </div>
      ) : null}
    </section>
  );
}

/** 工作区标题原位编辑（计划 §9.10「标题（可编辑）」，M1 落地）。
 *  与正文编辑同一条版本化保存链：setTitle 只是排队，flush 时随命令批次一起进事务。 */
function EditableTitle({
  title,
  editing,
  onBegin,
  onCommit,
  onCancel
}: {
  title: string;
  editing: boolean;
  onBegin: () => void;
  onCommit: (next: string) => void;
  onCancel: () => void;
}) {
  if (!editing) {
    return (
      <strong className="file-name workspace-title-editable" data-testid="workspace-title">
        <span
          role="button"
          tabIndex={0}
          aria-label={`重命名：${title}`}
          onClick={onBegin}
          onKeyDown={(event) => {
            if (event.key === "Enter" || event.key === " ") {
              event.preventDefault();
              onBegin();
            }
          }}
        >
          {title}
        </span>
      </strong>
    );
  }
  return (
    <strong className="file-name">
      <input
        className="workspace-title-input"
        data-testid="workspace-title-input"
        defaultValue={title}
        aria-label="题目标题"
        autoFocus
        onBlur={(event) => onCommit(event.currentTarget.value)}
        onKeyDown={(event) => {
          if (event.key === "Enter") {
            event.preventDefault();
            onCommit(event.currentTarget.value);
          } else if (event.key === "Escape") {
            event.preventDefault();
            onCancel();
          }
        }}
      />
    </strong>
  );
}
