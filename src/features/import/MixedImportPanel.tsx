import { useEffect, useRef, useState } from "react";
import { choosePdfFolderSources, chooseSourceFiles, type PickedPath } from "../../api/desktopDialogs";
import { listLlmProfiles } from "../../api/tauriCommands";
import { commitMixedImport, parseSubjectPages, planMixedImport, type MixedImportResult, type MixedPlan, type SubjectModality } from "../../api/mixedImportClient";
import { go, workspacePath } from "../../app/router";
import { readAppSettings } from "../settings/appSettings";
import { toUserFacingError } from "../../utils/userFacingError";

const SUBJECTS: Array<{ value: SubjectModality; label: string }> = [
  { value: "reading", label: "阅读 → 分篇识别" }, { value: "listening", label: "听力 → P1–P4 合为一道题" },
  { value: "writing", label: "写作 → Task 1 / Task 2 草稿" }, { value: "unknown", label: "待分类 → 保留来源，暂存待确认" }
];
export function MixedImportPanel({ onImported }: { onImported: () => void }) {
  const [files, setFiles] = useState<PickedPath[]>([]);
  const [plans, setPlans] = useState<MixedPlan[]>([]);
  const [busy, setBusy] = useState<"plan" | "commit">();
  const [error, setError] = useState<string>();
  const [profileId, setProfileId] = useState<string>();
  const [useAi, setUseAi] = useState(false);
  const [useAiWriting, setUseAiWriting] = useState(false);
  const [result, setResult] = useState<MixedImportResult>();
  const version = useRef(0);
  useEffect(() => {
    let active = true;
    listLlmProfiles().then((profiles) => { if (active) setProfileId(profiles.find((p) => p.enabled && p.profileId !== "profile-local-placeholder")?.profileId); }).catch(() => undefined);
    return () => { active = false; version.current += 1; };
  }, []);
  function add(picked: PickedPath[]) {
    setFiles((current) => [...new Map([...current, ...picked].map((file) => [file.path, file])).values()]);
    setPlans([]); setResult(undefined); setError(undefined);
  }
  function showError(cause: unknown) { setError(toUserFacingError(cause, "本次处理未完成，原文件仍保留，可以跳过 AI 后重试。").userMessage); }
  async function inspect(skipClassification = false) {
    const token = ++version.current;
    setBusy("plan"); setError(undefined); setResult(undefined);
    try {
      const response = await planMixedImport({ files, cloudEnabled: Boolean(profileId), classifyWithAi: useAi, cloudProfileId: profileId, cloudTokenBudget: readAppSettings().cloudTokenBudget, skipClassification });
      if (version.current !== token) return;
      setPlans(response.plans);
      if (response.rejected.length) setResult({ created: [], warnings: [], rejected: response.rejected });
    } catch (cause) { if (version.current === token) showError(cause); }
    finally { if (version.current === token) setBusy(undefined); }
  }
  async function commit() {
    setBusy("commit"); setError(undefined);
    try { const outcome = await commitMixedImport(plans, useAiWriting); setResult(outcome); onImported(); }
    catch (cause) { showError(cause); }
    finally { setBusy(undefined); }
  }
  return <section className="import-page-card mixed-import-panel" data-testid="mixed-import-panel">
    <header><h2>整卷 / 文件夹导入</h2><p className="drawer-hint">一份 PDF 可以同时包含阅读、听力和写作。先按科目粗切，再分别进入对应识别流程。</p></header>
    <ol className="mixed-import-flow" aria-label="整卷导入流程">
      <li>识别科目与页码</li><li>阅读分篇 · 听力 P1–P4 整合 · 写作提取</li><li>检查并继续编辑</li>
    </ol>
    <div className="button-row">
      <button className="ghost" disabled={Boolean(busy)} onClick={() => chooseSourceFiles().then(add).catch(showError)}>选择整卷 PDF</button>
      <button className="ghost" disabled={Boolean(busy)} onClick={() => choosePdfFolderSources().then(add).catch(showError)}>选择 PDF 文件夹</button>
    </div>
    {files.length ? <ul className="picked-file-list">{files.map((file) => <li key={file.path}><span className="file-name">{file.name}</span><button className="ghost small" disabled={Boolean(busy)} onClick={() => { setFiles((current) => current.filter((f) => f.path !== file.path)); setPlans([]); }}>移除</button></li>)}</ul> : <p className="empty compact">可一次选择多份整卷，或导入整个文件夹中的 PDF。</p>}
    <label className="mixed-import-option"><input type="checkbox" checked={useAi} disabled={Boolean(busy)} onChange={(event) => setUseAi(event.target.checked)} />仅在本地无法判断时使用 AI（可选）</label>
    <p className="drawer-hint">默认按标题和页码在本地粗切，不调用 AI。开启辅助后，也只核对少量不确定页面；同一文件的有效结果会复用。</p>
    {!profileId ? <p className="drawer-hint">尚未连接可用 AI，仍可按标题粗切、人工调整分类并继续；手动录入入口保留在上方。</p> : null}
    <div className="button-row">
      <button className="primary" disabled={!files.length || Boolean(busy)} onClick={() => void inspect()}>{busy === "plan" ? "正在识别科目…" : "识别科目并预览粗切"}</button>
      {files.length && busy !== "commit" ? <button className="ghost" onClick={() => void inspect(true)}>跳过粗切检查，整份保留待分类</button> : null}
    </div>
    {busy === "commit" ? <button className="ghost" onClick={() => go("/library")}>跳过等待，后台继续</button> : null}
    {busy ? <p role="status">{busy === "plan" ? "正在读取来源和识别科目；可以跳过，原文件会保留。" : "正在路由到各科流程，写作可能需要 AI 提取。"}</p> : null}
    {plans.map((plan, planIndex) => <section className="mixed-plan" key={plan.planId}>
      <h3>{plan.sourceName}</h3>
      {plan.warnings.map((warning, index) => <p className="drawer-hint" key={index}>{warning}</p>)}
      {plan.sections.map((section, sectionIndex) => <div className="mixed-section-row" key={section.id}>
        <label><span>{section.label || `片段 ${sectionIndex + 1}`} · 科目</span><select aria-label={`${plan.sourceName} 片段 ${sectionIndex + 1} 科目`} value={section.modality} disabled={Boolean(busy)} onChange={(event) => setPlans((current) => current.map((p, pi) => pi === planIndex ? { ...p, sections: p.sections.map((s, si) => si === sectionIndex ? { ...s, modality: event.target.value as SubjectModality } : s) } : p))}>
          {SUBJECTS.map(({ value, label }) => <option value={value} key={value}>{label}</option>)}
        </select></label>
        <label><span>原 PDF 页码</span><input aria-label={`${plan.sourceName} 片段 ${sectionIndex + 1} 页码`} key={`${plan.planId}-${section.id}-${section.pages.join(",")}`} defaultValue={section.pages.join(", ")} placeholder={plan.pageCount ? "例如 1-4, 7" : "桌面端识别页码"} disabled={Boolean(busy) || !plan.pageCount} onBlur={(event) => {
          const pages = parseSubjectPages(event.target.value, plan.pageCount);
          if (!pages) { setError("页码未能识别，已保留原范围；可继续或重新调整。"); event.target.value = section.pages.join(", "); return; }
          setPlans((current) => current.map((p, pi) => pi === planIndex ? { ...p, sections: p.sections.map((s, si) => si === sectionIndex ? { ...s, pages } : s) } : p));
        }} /></label>
        <button className="ghost small" disabled={Boolean(busy)} onClick={() => setPlans((current) => current.map((p, pi) => pi === planIndex ? { ...p, sections: p.sections.filter((_, si) => si !== sectionIndex) } : p))}>移除此片段</button>
      </div>)}
      <p className="drawer-hint">未覆盖的原 PDF 页面会保留为待分类，不会丢弃。</p>
      <button className="ghost small" disabled={Boolean(busy)} onClick={() => {
        setPlans((current) => current.map((p, pi) => pi === planIndex ? {
          ...p, sections: [...p.sections, {
            id: `manual-${Date.now()}`, modality: "unknown", label: "人工片段",
            pages: Array.from({ length: p.pageCount }, (_, index) => index + 1)
          }]
        } : p));
      }}>添加科目片段</button>
    </section>)}
    {plans.length ? <><label className="mixed-import-option"><input type="checkbox" checked={useAiWriting} disabled={Boolean(busy)} onChange={(event) => setUseAiWriting(event.target.checked)} />写作需要进一步提取时使用 AI（默认先本地提取，可选）</label>
      <p className="drawer-hint">听力 P1–P4 会在同一道题内交给听力 AI 整合，音频可稍后关联。分类不确定、缺少音频和答案都只提示，不阻止建立题稿。</p>
      <button className="primary" disabled={Boolean(busy)} onClick={() => void commit()}>按当前分类导入</button></> : null}
    {error ? <p className="error-text" role="alert">{error}</p> : null}
    {result ? <section className="mixed-import-result" role="status">
      {result.created.length ? <p>已建立 {result.created.length} 道题目；阅读和听力在后台继续识别。</p> : null}
      {result.warnings.map((warning, index) => <p className="drawer-hint" key={index}>{warning}</p>)}
      {result.created.map((item) => <button className="ghost small" key={item.itemId} onClick={() => go(item.modality === "writing" ? "/library?modality=writing" : workspacePath(item.itemId))}>{item.title} · 打开</button>)}
      {result.rejected.map((item, index) => <p className="error-text" key={index}>{item.name}：{item.reason}</p>)}
    </section> : null}
  </section>;
}
