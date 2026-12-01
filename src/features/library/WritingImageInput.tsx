import { useEffect, useRef, useState } from "react";
import { listenForFileDrops } from "../../api/desktopDialogs";
import { command } from "../../api/tauriCommands";

const MAX_BYTES = 10 * 1024 * 1024;
const IMAGE_TYPES = ["image/png", "image/jpeg", "image/webp"];

export function WritingImageInput({ value, onChange, disabled, onLoadingChange }: {
  value?: string; onChange: (value: string) => void; disabled: boolean; onLoadingChange?: (loading: boolean) => void;
}) {
  const [error, setError] = useState<string>();
  const [hovering, setHovering] = useState(false);
  const [loading, setLoading] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const dropZone = useRef<HTMLDivElement>(null);
  const generation = useRef(0);
  const processing = useRef(false);
  const onChangeRef = useRef(onChange);
  onChangeRef.current = onChange;

  useEffect(() => () => { generation.current += 1; }, []);
  useEffect(() => { onLoadingChange?.(loading); return () => onLoadingChange?.(false); }, [loading, onLoadingChange]);

  async function addFiles(files: File[]) {
    if (disabled || processing.current || !files.length) return;
    if (files.length !== 1) { setError("请一次添加一张题目图片。"); return; }
    const file = files[0];
    if (!IMAGE_TYPES.includes(file.type)) { setError("请选择 PNG、JPG 或 WebP 图片。"); return; }
    if (file.size > MAX_BYTES) { setError("图片不能超过 10 MB。"); return; }
    const token = ++generation.current;
    processing.current = true;
    setLoading(true); setError(undefined);
    try {
      const data = await new Promise<string>((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(String(reader.result));
        reader.onerror = () => reject(new Error("read_failed"));
        reader.readAsDataURL(file);
      });
      if (generation.current === token) onChangeRef.current(data);
    } catch { if (generation.current === token) setError("图片读取失败，请重试。"); }
    finally { processing.current = false; if (generation.current === token) setLoading(false); }
  }

  useEffect(() => {
    if (disabled) return;
    let active = true;
    let stop: (() => void) | undefined;
    listenForFileDrops({ onHover: (hovering) => {
      if (!dropZone.current?.closest("[hidden]")) setHovering(hovering);
    }, onDrop: (paths) => {
      if (!active || processing.current || dropZone.current?.closest("[hidden]")) return;
      if (paths.length !== 1) { setError("请一次添加一张题目图片。"); return; }
      processing.current = true;
      setLoading(true); setError(undefined);
      command<string>("read_writing_image", { path: paths[0] })
        .then((data) => { if (active) onChangeRef.current(data); })
        .catch(() => { if (active) setError("图片读取失败，请使用不超过 10 MB 的 PNG、JPG 或 WebP 图片。"); })
        .finally(() => { processing.current = false; if (active) setLoading(false); });
    } }).then((unlisten) => { if (active) stop = unlisten; else unlisten(); }).catch(() => undefined);
    return () => { active = false; stop?.(); };
  }, [disabled]);

  return <section aria-label="Task 1 题目图片" data-testid="writing-image-input">
    <div ref={dropZone} className={`audio-drop-zone${hovering ? " is-hovering" : ""}`} tabIndex={0}
      onDragOver={(event) => { event.preventDefault(); setHovering(true); }}
      onDragLeave={() => setHovering(false)}
      onDrop={(event) => { event.preventDefault(); setHovering(false); void addFiles(Array.from(event.dataTransfer.files)); }}
      onPaste={(event) => {
        const files = Array.from(event.clipboardData.files);
        if (files.length) { event.preventDefault(); void addFiles(files); }
      }}>
      <p>Task 1 题目图片</p>
      <p className="drawer-hint">上传、拖入图片，或点击此区域后粘贴。支持 PNG / JPG / WebP，最大 10 MB。</p>
      <input ref={input} type="file" accept="image/png,image/jpeg,image/webp" hidden disabled={disabled || loading}
        onChange={(event) => { void addFiles(Array.from(event.target.files ?? [])); event.target.value = ""; }} />
      <button className="ghost" type="button" disabled={disabled || loading} onClick={() => input.current?.click()}>{loading ? "读取图片中…" : value ? "替换图片" : "上传图片"}</button>
      {value ? <><img className="writing-prompt-image" src={value} alt="Task 1 题目图表" /><button type="button" className="ghost small" disabled={disabled || loading} onClick={() => onChange("")}>移除图片</button></> : null}
    </div>
    {error ? <p className="error-text" role="alert">{error}</p> : null}
    <p className="drawer-hint">图片随题目保存，点击「保存」后生效。</p>
  </section>;
}
