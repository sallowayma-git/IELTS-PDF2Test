import { useCallback, useEffect, useRef, useState, type DragEvent } from "react";
import { chooseAnswerFiles, chooseAudioFiles, chooseAudioFolder, listenForFileDrops } from "../../api/desktopDialogs";
import { formatPageRanges, planListeningParts, type ImportSplitPreview } from "../../api/processingClient";
import { listListeningAudioFolder, probeListeningAudioFiles } from "../../api/listeningAudioClient";
import {
  addAudioEntries,
  addAudioLaterDecision,
  assignmentNotices,
  describeIssues,
  formatDuration,
  listeningDecision,
  moveEntry,
  probeSummaryFrom,
  readingDecision,
  removeEntry,
  setEntryPart,
  MAX_LISTENING_PARTS,
  withProbe,
  type AudioEntry,
  type ListeningImportDecision
} from "./listeningAudioPlan";

// 识别到听力试卷后弹出：确认听力并提供音频（拖入 MP3、选文件、选文件夹），
// 或改回阅读。文件名优先建议 Part 对应，支持选择 Part 或上下调整；检查仅作提醒。
// 「稍后添加音频」也可以：条目照常建立，但在补齐音频之前不算音频就绪。
export function ListeningAudioDialog({
  paperName,
  paperPath,
  cues,
  explicitListening = false,
  onDecide,
  onCancel
}: {
  paperName: string;
  paperPath?: string;
  cues: string[];
  explicitListening?: boolean;
  onDecide: (decision: ListeningImportDecision) => void;
  onCancel: () => void;
}) {
  const [answerFiles, setAnswerFiles] = useState<string[]>([]);
  const [entries, setEntries] = useState<AudioEntry[]>([]);
  const [hovering, setHovering] = useState(false);
  const [notice, setNotice] = useState<string>();
  const alive = useRef(true);
  const probeVersion = useRef(0);
  const [preview, setPreview] = useState<ImportSplitPreview>();
  const [partChecking, setPartChecking] = useState(false);
  const [partSkipped, setPartSkipped] = useState(false);
  const [probing, setProbing] = useState<Set<string>>(new Set());
  const partCheckVersion = useRef(0);
  useEffect(() => {
    if (!paperPath) return;
    const version = ++partCheckVersion.current;
    setPartChecking(true);
    planListeningParts(paperPath).then((result) => {
      if (partCheckVersion.current === version) setPreview(result);
    }).catch(() => {
      if (partCheckVersion.current === version) setNotice("Part 检查未完成，可跳过后继续导入。");
    }).finally(() => { if (partCheckVersion.current === version) setPartChecking(false); });
    return () => { partCheckVersion.current += 1; };
  }, [paperPath]);

  const entriesRef = useRef<AudioEntry[]>([]);
  const commit = useCallback((next: AudioEntry[]) => {
    entriesRef.current = next;
    setEntries(next);
  }, []);

  const addPaths = useCallback((incoming: Array<string | AudioEntry>) => {
    const version = probeVersion.current;
    const current = entriesRef.current;
    const { entries: next, ignored } = addAudioEntries(current, incoming);
    const known = new Set(current.map((entry) => entry.path));
    const added = next.filter((entry) => !known.has(entry.path));
    commit(next);
    setNotice(ignored.length ? `已忽略非音频文件：${ignored.join("、")}` : undefined);
    if (!added.length) return;
    setProbing((current) => new Set([...current, ...added.map((entry) => entry.path)]));
    probeListeningAudioFiles(added.map((entry) => entry.path))
      .then((results) => {
        if (!alive.current || probeVersion.current !== version) return;
        commit(
          added.reduce((acc, entry, index) => {
            const summary = probeSummaryFrom(results[index]);
            return summary ? withProbe(acc, entry.path, summary) : acc;
          }, entriesRef.current)
        );
      })
      .catch(() => { if (alive.current && probeVersion.current === version) setNotice("音频检查暂未完成，可按当前顺序继续或跳过，稍后再核对。"); })
      .finally(() => { if (alive.current && probeVersion.current === version) setProbing((current) => new Set([...current].filter((path) => !added.some((entry) => entry.path === path)))); });
  }, [commit]);
  useEffect(() => {
    alive.current = true;
    let unlisten: (() => void) | undefined;
    listenForFileDrops({ onDrop: (paths) => addPaths(paths), onHover: setHovering })
      .then((stop) => {
        if (alive.current) unlisten = stop;
        else stop();
      })
      .catch(() => undefined);
    return () => {
      alive.current = false;
      unlisten?.();
    };
  }, [addPaths]);

  const pickFolder = async () => {
    const folder = await chooseAudioFolder();
    if (!folder) return;
    const files = await listListeningAudioFolder(folder).catch(() => []);
    if (!files.length) {
      setNotice("该文件夹里没有 MP3 / M4A / WAV 音频。");
      return;
    }
    addPaths(files.map((file) => ({ path: file.path, name: file.name, sizeBytes: file.sizeBytes })));
  };

  // 浏览器开发预览：没有真实路径，只按文件名登记（桌面端由 Tauri 拖放事件提供路径）。
  const onHtmlDrop = (event: DragEvent<HTMLDivElement>) => {
    event.preventDefault();
    setHovering(false);
    const names = Array.from(event.dataTransfer?.files ?? []).map((file) => file.name);
    if (names.length) addPaths(names);
  };

  const notices = assignmentNotices(entries, preview?.segments.length ? [...new Set(preview.segments.map((part) => part.passage))] : undefined);

  return (
    <div className="drawer-scrim listening-dialog-scrim" role="presentation" onClick={(event) => event.stopPropagation()}>
      <aside
        className="drawer drawer-wide listening-audio-dialog"
        role="dialog"
        aria-modal="true"
        aria-label="确认听力试卷并添加音频"
        data-testid="listening-audio-dialog"
        onClick={(event) => event.stopPropagation()}
      >
        <header className="drawer-head">
          <h2>{explicitListening ? "关联听力音频" : "这是一份听力试卷吗？"}</h2>
          <button className="ghost small" onClick={onCancel} aria-label="关闭">×</button>
        </header>

        <div className="drawer-body">
          <p className="drawer-hint">
            <strong className="file-name">{paperName}</strong>{explicitListening ? "：请核对本份试卷与音频的对应关系。" : ` 看起来是雅思听力（${cues.length ? `${cues.length} 处听力特征` : "听力特征"}）。`}
            请提供每个 Part 的 MP3 / M4A / WAV 音频，音频会复制到应用内保存，之后移动或删除原文件也不影响。
          </p>

          <p className="drawer-hint">一份 PDF 可以包含多个 Part，题稿会按 Part 划分题目，音频分别关联对应 Part。文件名中的 Part / Section / P / S 编号会用于建议顺序；无法识别时请调整，或直接跳过。</p>
          <section className="split-plan-panel" aria-label="听力 Part 切分预览" data-testid="listening-part-preview">
            <h3>PDF 内的 Part</h3>
            {partChecking ? <p className="drawer-hint">正在检查 Part 标题和题号，可直接跳过，无需等待。</p> : null}
            {preview?.segments.length ? <ul className="split-plan-segments">
              {preview.segments.map((part, index) => <li key={`${part.passage}-${index}`}>
                <strong>{part.label}</strong> · 第 {formatPageRanges(part.pages)} 页
                {part.questionRange ? ` · 题 ${part.questionRange[0]}–${part.questionRange[1]}` : " · 题号待核对"}
              </li>)}
            </ul> : !partChecking ? <p className="drawer-hint">{partSkipped ? "已跳过 Part 检查，导入后仍可核对。" : "未确认 PDF 内的 Part 边界，可继续导入后核对。"}</p> : null}
            {preview?.warnings.map((warning) => <p className="drawer-hint" key={warning}>{warning}</p>)}
            <button className="ghost small" data-testid="listening-skip-part-check" onClick={() => {
              partCheckVersion.current += 1; setPartChecking(false); setPartSkipped(true); setPreview(undefined);
            }}>跳过 Part 检查</button>
          </section>
          <div
            className={`audio-drop-zone${hovering ? " is-hovering" : ""}`}
            data-testid="listening-audio-drop"
            onDragOver={(event) => {
              event.preventDefault();
              setHovering(true);
            }}
            onDragLeave={() => setHovering(false)}
            onDrop={onHtmlDrop}
          >
            <p>把 MP3 / M4A / WAV 拖到这里</p>
            <div className="button-row">
              <button className="ghost" data-testid="listening-audio-pick-files" onClick={() => chooseAudioFiles().then(addPaths)}>
                选择音频文件
              </button>
              <button className="ghost" data-testid="listening-audio-pick-folder" onClick={pickFolder}>
                选择文件夹
              </button>
            </div>
          </div>

          {entries.length ? (
            <ol className="picked-file-list audio-part-list" data-testid="listening-audio-parts">
              {entries.map((entry, index) => (
                <li key={entry.path} data-part={entry.partOrdinal ?? index + 1}>
                  <label className="audio-part-label">
                    <select aria-label={`${entry.name} 对应的 Part`} value={entry.partOrdinal ?? index + 1}
                      onChange={(event) => commit(setEntryPart(entriesRef.current, entry.path, Number(event.target.value)))}>
                      {Array.from({ length: Math.max(MAX_LISTENING_PARTS, entries.length) }, (_, part) => <option key={part} value={part + 1}>Part {part + 1}</option>)}
                    </select>
                  </label>
                  <span className="file-name">{entry.name}<small className="drawer-hint"> · {entry.assignmentSource === "filename" ? "按文件名识别" : entry.assignmentSource === "manual" ? "手动对应" : "临时顺序，待核对"}</small></span>
                  <span className={`audio-probe audio-probe-${entry.probe?.status ?? "pending"}`}>
                    {entry.probe
                      ? entry.probe.status === "passed"
                        ? formatDuration(entry.probe.durationMs) || "可播放"
                        : describeIssues(entry.probe.issueCodes) || "无法通过检查"
                      : probing.has(entry.path) ? "检查中，可跳过" : "未完成检查，可继续"}
                  </span>
                  <span className="audio-part-actions">
                    <button className="ghost small" aria-label={`上移 ${entry.name}`} disabled={index === 0}
                      onClick={() => commit(moveEntry(entriesRef.current, index, -1))}>↑</button>
                    <button className="ghost small" aria-label={`下移 ${entry.name}`} disabled={index === entries.length - 1}
                      onClick={() => commit(moveEntry(entriesRef.current, index, 1))}>↓</button>
                    <button className="ghost small" aria-label={`移除 ${entry.name}`}
                      onClick={() => commit(removeEntry(entriesRef.current, index))}>移除</button>
                  </span>
                </li>
              ))}
            </ol>
          ) : (
            <p className="empty compact">尚未添加音频。</p>
          )}

          {preview?.segments.length && entries.some((entry) => !preview.segments.some((part) => part.passage === entry.partOrdinal)) ? <p className="drawer-hint">部分音频对应的 Part 尚未在 PDF 中确认，请核对或跳过；不会阻止导入。</p> : null}
          <button className="ghost small" data-testid="listening-skip-audio-check" onClick={() => {
            probeVersion.current += 1; setProbing(new Set()); setNotice("已跳过音频检查与排序确认，可以按当前对应关系继续导入。");
          }}>跳过音频检查与排序确认</button>
          {notices.map((item) => (
            <p key={item.kind} className={item.kind === "blocked" ? "error-text" : "drawer-hint"}>{item.message}</p>
          ))}
          <div className="button-row">
            <button className="ghost" data-testid="listening-answer-pick" onClick={() => chooseAnswerFiles().then(setAnswerFiles)}>附加答案文件（可选）</button>
            {answerFiles.length > 0 && <button className="ghost" onClick={() => setAnswerFiles([])}>清除答案文件</button>}
          </div>
          <p className="drawer-hint">{answerFiles.length ? answerFiles.map(path => path.split(/[\\/]/).pop()).join("、") : "答案可稍后补充，不影响本次导入。"}</p>
          {notice ? <p className="drawer-hint">{notice}</p> : null}
        </div>

        <footer className="drawer-foot">
          <button className="ghost" data-testid="listening-switch-reading" onClick={() => onDecide(readingDecision())}>
            这是阅读题
          </button>
          <button className="ghost" data-testid="listening-audio-later" onClick={() => onDecide({ ...addAudioLaterDecision(), answerFiles })}>
            跳过音频，继续导入
          </button>
          <button
            className="primary"
            data-testid="listening-confirm"
            onClick={() => onDecide({ ...listeningDecision(entries), answerFiles })}
          >
            按当前对应关系导入
          </button>
        </footer>
      </aside>
    </div>
  );
}
