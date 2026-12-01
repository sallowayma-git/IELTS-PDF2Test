import { useEffect, useState } from "react";
import { command } from "../../api/tauriCommands";
import { toUserFacingError } from "../../utils/userFacingError";
interface WritingSource { originalName: string; originalPages: number[]; warnings?: string[]; task?: { warnings?: string[] } }
export function WritingImportSource({ jobId }: { jobId: string }) {
  const [source, setSource] = useState<WritingSource>();
  const [error, setError] = useState<string>();
  useEffect(() => {
    let active = true;
    setSource(undefined); setError(undefined);
    async function load() {
      try { const metadata = await command<WritingSource | null>("get_writing_import_source", { jobId }); if (active) setSource(metadata ?? undefined); }
      catch { /* Legacy/manual tasks and browser preview have no retained PDF metadata. */ }
    }
    void load();
    return () => { active = false; };
  }, [jobId]);
  if (!source) return null;
  return <section aria-label="写作导入来源" className="split-plan-panel">
    <p className="drawer-hint">来源：{source.originalName} · 原 PDF 第 {source.originalPages.join("、")} 页</p>
    {[...(source.warnings ?? []), ...(source.task?.warnings ?? [])].map((warning, index) => <p className="drawer-hint" key={index}>{warning}</p>)}
    <button className="ghost small" onClick={async () => { try { await command("open_writing_source", { jobId }); } catch (cause) { setError(toUserFacingError(cause, "来源 PDF 暂未打开，请稍后重试。").userMessage); } }}>打开来源 PDF 核对</button>
    {error ? <p className="error-text">{error}</p> : null}
  </section>;
}
