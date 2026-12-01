import { go } from "../../app/router";
import { WritingImportSource } from "./WritingImportSource";
import { WritingImageInput } from "./WritingImageInput";
import { useEffect, useRef, useState } from "react";
import {
  createWritingJob,
  deleteWritingJob,
  listWritingJobs,
  updateWritingJob
} from "../../api/tauriCommands";
import { toUserFacingError } from "../../utils/userFacingError";
import type { WritingJob, WritingJobStatus, WritingTaskType } from "../../types";

// 写作录入/编辑面板。题库有独立的只读目录组件，不在题库页挂载此表单。

const TASK_DEFAULTS: Record<WritingTaskType, { suggested: number; label: string }> = {
  task1: { suggested: 150, label: "图表描述题 (Task 1)" },
  task2: { suggested: 250, label: "议论文 (Task 2)" }
};
const WRITING_STATUS_LABEL: Record<WritingJobStatus, string> = {
  Draft: "草稿", ExportReady: "可导出", Exported: "已导出"
};

export function WritingPanel({ refresh, mode = "import", initialJobId }: { refresh: () => void; mode?: "editor" | "import"; initialJobId?: string }) {
  const [jobs, setJobs] = useState<WritingJob[]>([]);
  const [selectedJobId, setSelectedJobId] = useState<string | undefined>(initialJobId);
  const [editing, setEditing] = useState<WritingJob | undefined>();
  const [busy, setBusy] = useState(false);
  const [imageLoading, setImageLoading] = useState(false);
  const [error, setError] = useState<string | undefined>();
  const [notice, setNotice] = useState<string | undefined>();
  const [creatingTaskType, setCreatingTaskType] = useState<WritingTaskType>("task1");
  const [newTitle, setNewTitle] = useState("");
  const editingRef = useRef(editing); editingRef.current = editing;
  const jobsRef = useRef(jobs); jobsRef.current = jobs;
  const selectedRef = useRef(selectedJobId); selectedRef.current = selectedJobId;


  function showError(error: unknown, fallback?: string) {
    const facing = toUserFacingError(error, fallback);
    console.error("[writing-panel]", facing.internalDetail);
    setError(facing.userMessage);
  }

  async function reload(selected = selectedJobId) {
    try {
      const list = await listWritingJobs();
      setJobs(list);
      if (!selected && list.length) setSelectedJobId(list[0].jobId);
      const current = list.find((j) => j.jobId === selected);
      if (current) setEditing({ ...current });
    } catch (e) {
      showError(e, "写作任务列表加载失败，请稍后重试。");
    }
  }

  useEffect(() => {
    void reload();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (!("__TAURI_INTERNALS__" in window)) return;
    let active = true;
    let stop: (() => void) | undefined;
    import("@tauri-apps/api/event").then(({ listen }) => listen("mixed-import://completed", () => {
      if (!active) return;
      const current = editingRef.current;
      const saved = jobsRef.current.find((job) => job.jobId === current?.jobId);
      if (current && JSON.stringify(current) !== JSON.stringify(saved)) {
        setNotice("新的导入已完成，保存当前题目后列表将更新。");
      } else { void reload(selectedRef.current); }
    }))
      .then((unlisten) => { if (active) stop = unlisten; else unlisten(); }).catch(() => undefined);
    return () => { active = false; stop?.(); };
  }, []);

  useEffect(() => {
    const current = jobs.find((j) => j.jobId === selectedJobId);
    setEditing(current ? { ...current } : undefined);
  }, [selectedJobId, jobs]);

  async function handleCreate() {
    setBusy(true);
    setError(undefined);
    try {
      const job = await createWritingJob({
        title: newTitle.trim() || `写作题 ${creatingTaskType}`,
        taskType: creatingTaskType,
        suggestedWordCount: TASK_DEFAULTS[creatingTaskType].suggested
      });
      setNewTitle("");
      await reload();
      setSelectedJobId(job.jobId);
      refresh();
    } catch (e) {
      showError(e, "创建写作任务失败，请稍后重试。");
    } finally {
      setBusy(false);
    }
  }

  async function handleSave() {
    if (!editing) return;
    setBusy(true);
    setError(undefined);
    try {
      await updateWritingJob(editing.jobId, {
        title: editing.title,
        taskType: editing.taskType,
        examId: editing.examId,
        promptText: editing.promptText,
        promptImage: editing.promptImage ?? "",
        suggestedWordCount: editing.suggestedWordCount,
        status: editing.status
      });
      await reload();
      refresh();
    } catch (e) {
      showError(e, "保存写作任务失败，请稍后重试。");
    } finally {
      setBusy(false);
    }
  }

  async function handleMarkReady() {
    if (!editing) return;
    if (!editing.promptText.trim()) {
      setError("题目内容不能为空。");
      return;
    }
    setBusy(true);
    setError(undefined);
    try {
      const updated = await updateWritingJob(editing.jobId, {
        title: editing.title, taskType: editing.taskType, examId: editing.examId,
        promptText: editing.promptText, promptImage: editing.promptImage ?? "",
        suggestedWordCount: editing.suggestedWordCount, status: "ExportReady" as WritingJobStatus
      });
      setEditing({ ...updated });
      await reload();
      refresh();
    } catch (e) {
      showError(e, "标记可导出失败，请稍后重试。");
    } finally {
      setBusy(false);
    }
  }

  async function handleDelete() {
    if (!editing) return;
    if (!window.confirm(`确认删除写作任务「${editing.title}」？此操作不可恢复。`)) return;
    setBusy(true);
    setError(undefined);
    try {
      await deleteWritingJob(editing.jobId);
      setSelectedJobId(undefined);
      setEditing(undefined);
      await reload();
      refresh();
      if (mode === "editor") go("/library?modality=writing");
    } catch (e) {
      showError(e, "删除写作任务失败，请稍后重试。");
    } finally {
      setBusy(false);
    }
  }

  return (
    <section className={`writing-panel${mode === "editor" ? " writing-editor-workspace" : ""}`} data-testid="writing-authoring-panel">
      <div className="library-writing-header">
        <div>
          <h2>{mode === "import" ? "导入写作题目" : "编辑写作题目"}</h2>
          <p className="library-background-note">录入 Task 1 / Task 2 题干；Task 1 可上传、拖入或粘贴图表，保存后可在写作题库继续编辑。</p>
        </div>
        {mode === "editor" ? <button className="ghost" disabled={busy || imageLoading} onClick={() => go("/library?modality=writing")}>返回写作题库</button> : null}
      </div>

      {notice ? <p className="library-notice" role="status" data-testid="writing-notice">{notice}<button className="ghost small" onClick={() => setNotice(undefined)} aria-label="关闭提示">×</button></p> : null}

      <div className="two-column">
        {mode === "import" ? <section>
          <div className="section-heading">
            <h3>新建题目</h3>
          </div>
          <div className="writing-create-form">
            <label>
              <span>题目类型</span>
              <select value={creatingTaskType} onChange={(e) => setCreatingTaskType(e.target.value as WritingTaskType)}>
                <option value="task1">Task 1（图表描述，建议 150 词）</option>
                <option value="task2">Task 2（议论文，建议 250 词）</option>
              </select>
            </label>
            <label>
              <span>标题（可选）</span>
              <input value={newTitle} onChange={(e) => setNewTitle(e.target.value)} placeholder={`写作题 ${creatingTaskType}`} />
            </label>
            <button className="primary" disabled={busy || imageLoading} onClick={handleCreate}>{busy ? "创建中…" : "新建写作任务"}</button>
          </div>

          <div className="section-heading" style={{ marginTop: 24 }}>
            <h3>题目列表 <span className="writing-list-count">{jobs.length} 题</span></h3>
          </div>
          <div className="job-table" data-testid="writing-job-table">
            {jobs.map((job) => (
              <button
                key={job.jobId}
                className={`job-row${job.jobId === selectedJobId ? " is-active" : ""}`}
                aria-current={job.jobId === selectedJobId ? "true" : undefined}
                onClick={() => setSelectedJobId(job.jobId)}
              >
                <span>
                  <strong>{job.title}</strong>
                  <small>{job.taskType === "task1" ? "Task 1 · 图表描述" : "Task 2 · 议论文"}</small>
                </span>
                <span className={`status-pill status-${job.status.toLowerCase()}`}>{WRITING_STATUS_LABEL[job.status]}</span>
                <span>{job.updatedAt.slice(0, 10)}</span>
              </button>
            ))}
            {!jobs.length ? <p className="empty">暂无写作任务。在上方创建一个。</p> : null}
          </div>
        </section> : null}

        <aside className="inspector writing-editor-pane">
          {editing ? (
            <>
              <div className="section-heading">
                <h3>编辑题目</h3>
                <p className="library-background-note">{editing.title}</p>
              </div>
              <WritingImportSource jobId={editing.jobId} />
              <div className="writing-edit-form">
                <label>
                  <span>标题</span>
                  <input value={editing.title} onChange={(e) => setEditing({ ...editing, title: e.target.value })} />
                </label>
                <label>
                  <span>题目类型</span>
                  <select
                    value={editing.taskType}
                    onChange={(e) => setEditing({ ...editing, taskType: e.target.value as WritingTaskType })}
                  >
                    <option value="task1">Task 1</option>
                    <option value="task2">Task 2</option>
                  </select>
                </label>
                <label>
                  <span>建议字数</span>
                  <input
                    type="number"
                    min={1}
                    value={editing.suggestedWordCount}
                    onChange={(e) => setEditing({ ...editing, suggestedWordCount: Math.max(1, Number(e.target.value) || 0) })}
                  />
                </label>
                <label>
                  <span>题目编号</span>
                  <input value={editing.examId} onChange={(e) => setEditing({ ...editing, examId: e.target.value })} />
                </label>
                <label>
                  <span>题目内容</span>
                  <textarea
                    className="writing-prompt-textarea"
                    value={editing.promptText}
                    onChange={(e) => setEditing({ ...editing, promptText: e.target.value })}
                    placeholder="输入写作题目全文（含图表说明、写作要求等）…"
                    rows={14}
                  />
                </label>
                {editing.taskType === "task1" ? (
                  <WritingImageInput
                    key={editing.jobId}
                    value={editing.promptImage}
                    disabled={busy}
                    onLoadingChange={setImageLoading}
                    onChange={(promptImage) => setEditing((current) => current ? { ...current, promptImage } : current)}
                  />
                ) : null}
                <div className="writing-edit-actions">
                  <button className="primary" disabled={busy || imageLoading} onClick={handleSave}>保存</button>
                  <button className="ghost" disabled={busy || imageLoading || editing.status !== "Draft"} onClick={handleMarkReady}>标记可导出</button>
                  <button className="ghost" disabled={busy || imageLoading} onClick={handleDelete}>删除</button>
                </div>
                <p className="writing-status-hint">
                  当前状态：<span className={`status-pill status-${editing.status.toLowerCase()}`}>{WRITING_STATUS_LABEL[editing.status]}</span>
                  {editing.status === "Exported" ? "（已导出，仍可编辑后重新导出）" : ""}
                </p>
              </div>
            </>
          ) : (
            <p className="empty">{mode === "editor" ? "该写作题目不存在或尚未读取。" : "选择一个草稿继续录入，或新建写作题目。"}</p>
          )}
          {error ? <p className="error-text" style={{ marginTop: 12 }}>{error}</p> : null}
        </aside>
      </div>
    </section>
  );
}
