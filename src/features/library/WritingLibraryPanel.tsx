import { useEffect, useState } from "react";
import { listWritingJobs, exportWritingLibrary } from "../../api/tauriCommands";
import { chooseExportDirectory } from "../../api/desktopDialogs";
import { go, writingWorkspacePath } from "../../app/router";
import { toUserFacingError } from "../../utils/userFacingError";
import type { WritingJob, WritingJobStatus } from "../../types";

const STATUS: Record<WritingJobStatus, string> = { Draft: "草稿", ExportReady: "可导出", Exported: "已导出" };
/** Catalog only: persisted records, filters and read-only preview. Authoring lives elsewhere. */
export function WritingLibraryPanel() {
  const [jobs, setJobs] = useState<WritingJob[]>([]);
  const [selected, setSelected] = useState<string>();
  const [search, setSearch] = useState("");
  const [task, setTask] = useState("all");
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const [notice, setNotice] = useState<string>();
  async function reload() {
    try { setJobs(await listWritingJobs()); setError(undefined); }
    catch (cause) { setError(toUserFacingError(cause, "写作题库读取失败，请稍后重试。").userMessage); }
    finally { setLoading(false); }
  }
  useEffect(() => {
    let active = true;
    let stop: (() => void) | undefined;
    void reload();
    if ("__TAURI_INTERNALS__" in window) {
      import("@tauri-apps/api/event").then(({ listen }) => listen("mixed-import://completed", () => { if (active) void reload(); }))
        .then((unlisten) => { if (active) stop = unlisten; else unlisten(); }).catch(() => undefined);
    }
    return () => { active = false; stop?.(); };
  }, []);
  const visible = jobs.filter((job) => (task === "all" || job.taskType === task)
    && `${job.title} ${job.examId} ${job.promptText}`.toLowerCase().includes(search.trim().toLowerCase()));
  const current = visible.find((job) => job.jobId === selected) ?? visible[0];
  async function exportLibrary() {
    const ready = jobs.filter((job) => job.status === "ExportReady" || job.status === "Exported");
    const task1 = ready.find((job) => job.taskType === "task1"), task2 = ready.find((job) => job.taskType === "task2");
    if (!task1 || !task2) { setNotice("还没有各一道可导出的 Task 1 和 Task 2，可打开已有题目核对并设置状态。"); return; }
    const folder = await chooseExportDirectory();
    if (!folder) return;
    setBusy(true); setError(undefined);
    try { await exportWritingLibrary({ jobIds: [task1.jobId, task2.jobId], exportDir: folder }); await reload(); setNotice("写作题库已导出。"); }
    catch (cause) { setError(toUserFacingError(cause, "导出未完成，请稍后重试。").userMessage); }
    finally { setBusy(false); }
  }
  return <section className="writing-library-panel" data-testid="writing-library-panel">
    <div className="library-controls library-workspace-controls">
      <div className="library-filter-area"><h2>写作题库 <span className="writing-list-count">{jobs.length} 题</span></h2>
        <div className="library-part-filter" role="group" aria-label="写作题型筛选">
          {[{ value: "all", label: "全部" }, { value: "task1", label: "Task 1" }, { value: "task2", label: "Task 2" }].map(({ value, label }) => <button key={value} className={`chip${task === value ? " is-active" : ""}`} aria-pressed={task === value} onClick={() => setTask(value)}>{label}</button>)}
        </div>
      </div>
      <input type="search" className="library-search" value={search} onChange={(event) => setSearch(event.target.value)} aria-label="搜索写作题目" placeholder="搜索标题、编号或题干…" />
      <button className="ghost small" data-testid="writing-export" disabled={busy} onClick={() => void exportLibrary()}>导出写作题库</button>
    </div>
    {loading ? <p role="status">正在读取写作题库…</p> : null}
    {error ? <p className="error-text" role="alert">{error}</p> : null}
    {notice ? <p className="library-notice" data-testid="writing-notice" role="status">{notice}</p> : null}
    <div className={`writing-catalog-layout${current ? "" : " is-empty"}`}>
      <div className="writing-catalog-table">
        <table data-testid="writing-library-table"><thead><tr><th>题目</th><th>题型</th><th>状态</th><th>更新日期</th><th>操作</th></tr></thead><tbody>
          {visible.map((job) => <tr key={job.jobId} data-writing-id={job.jobId} className={current?.jobId === job.jobId ? "is-selected" : undefined}>
            <td><button className="ghost small" onClick={() => setSelected(job.jobId)} aria-label={`预览 ${job.title}`}>{job.title}</button><small>{job.examId}</small></td>
            <td>{job.taskType === "task1" ? "Task 1" : "Task 2"}</td><td>{STATUS[job.status]}</td><td>{job.updatedAt.slice(0, 10) || "—"}</td>
            <td><button className="ghost small" onClick={() => go(writingWorkspacePath(job.jobId))}>编辑</button></td>
          </tr>)}
        </tbody></table>
        {!loading && !visible.length ? <p className="empty">{jobs.length ? "没有符合筛选条件的写作题目。" : "暂无已保存的写作题目。"}</p> : null}
      </div>
      {current ? <aside className="writing-catalog-preview" aria-label="写作题目预览">
        <h3>{current.title}</h3><p className="drawer-hint">{current.taskType === "task1" ? "Task 1" : "Task 2"} · 建议 {current.suggestedWordCount} 词 · {STATUS[current.status]}</p>
        <p className="writing-catalog-prompt">{current.promptText || "尚未填写题干。"}</p>
        {current.promptImage && current.taskType === "task1" ? <img className="writing-prompt-image" src={current.promptImage} alt="Task 1 已保存图表" /> : null}
      </aside> : null}
    </div>
  </section>;
}
