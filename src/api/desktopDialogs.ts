import type { DocumentIr } from "../types";
import { command } from "./tauriCommands";

/**
 * 自动化钩子的返回体。`null` 字段 = 该选择器**没有装钩子**，必须弹真实对话框
 * （而不是返回空清单把对话框悄悄跳过去）。
 */
interface AutomationAudioSelection {
  files: string[] | null;
  folder: string | null;
}

const isTauriRuntime = () => typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
// 与 tauriCommands 同款：devFallback 只在显式开启时按需加载（计划 §16.15）。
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
const DEV_PICKED_PATHS_KEY = "ielts-author-studio.dev-fallback-picked-paths.v1";

export interface PickedPath {
  path: string;
  name: string;
  sizeBytes: number;
  titleHint?: string;
  answerFiles?: string[];
  /** 整套阅读卷子：后端按 READING PASSAGE 标题拆成多篇，各建一条（导入抽屉里确认）。 */
  splitPassages?: boolean;
  textContent?: string;
  binaryContentBase64?: string;
  parsedDocumentIr?: DocumentIr;
  requiresDesktopParser?: boolean;
}

interface TauriPickedPath {
  path: string;
  name: string;
  sizeBytes: number;
  titleHint?: string;
  requiresDesktopParser?: boolean;
}

function nameFromPath(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

function takeDevPickedPath(): PickedPath | null {
  const fromQuery = new URLSearchParams(window.location.search).get("epic8DevPickedPath");
  if (fromQuery) {
    const name = nameFromPath(fromQuery);
    return { path: fromQuery, name, sizeBytes: 0, titleHint: cleanFileStem(name), requiresDesktopParser: false };
  }

  const raw = window.localStorage.getItem(DEV_PICKED_PATHS_KEY);
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as Array<string | Partial<PickedPath>>;
    if (!Array.isArray(parsed) || parsed.length === 0) return null;
    const [first, ...rest] = parsed;
    if (rest.length) {
      window.localStorage.setItem(DEV_PICKED_PATHS_KEY, JSON.stringify(rest));
    } else {
      window.localStorage.removeItem(DEV_PICKED_PATHS_KEY);
    }
    const path = typeof first === "string" ? first : first.path;
    if (!path) return null;
    const name = typeof first === "string" ? nameFromPath(path) : first.name ?? nameFromPath(path);
    const preset = typeof first === "string" ? undefined : first;
    return {
      path,
      name,
      sizeBytes: preset?.sizeBytes ?? 0,
      titleHint: preset?.titleHint ?? cleanFileStem(name),
      // 预置项声明的是 Partial<PickedPath>，因此必须把真实内容一起带出来。
      // 之前这里丢掉了 textContent/binaryContentBase64，导致浏览器开发预览下
      // 预置文件永远拿不到真实解析内容（只能走桌面解析）。
      textContent: preset?.textContent,
      binaryContentBase64: preset?.binaryContentBase64,
      requiresDesktopParser: preset?.requiresDesktopParser ?? !/\.(txt|md|pdf|docx)$/i.test(name)
    };
  } catch {
    window.localStorage.removeItem(DEV_PICKED_PATHS_KEY);
    return null;
  }
}

export async function chooseSourceFiles(): Promise<PickedPath[]> {
  if (isTauriRuntime()) {
    const { invoke } = await import("@tauri-apps/api/core");
    const automated = await invoke<TauriPickedPath[] | null>("automation_source_files");
    if (automated?.length) return automated;
    const { open } = await import("@tauri-apps/plugin-dialog");
    const selected = await open({
      multiple: true,
      directory: false,
      filters: [{ name: "IELTS source documents", extensions: ["pdf", "docx", "txt", "md"] }]
    });
    if (!selected) return [];
    const selectedPaths = Array.isArray(selected) ? selected : [selected];
    return selectedPaths.map((path) => {
      const name = nameFromPath(path);
      return { path, name, sizeBytes: 0, titleHint: cleanFileStem(name) };
    });
  }

  const preset = takeDevPickedPath();
  if (preset) return [preset];

  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.multiple = true;
    input.accept = ".pdf,.docx,.txt,.md,application/pdf,text/plain,text/markdown,application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    input.style.position = "fixed";
    input.style.left = "-9999px";
    input.addEventListener("change", async () => {
      const files = Array.from(input.files ?? []);
      input.remove();
      if (!files.length) {
        resolve([]);
        return;
      }
      const picked = await Promise.all(files.map(async (file) => ({
        path: file.name,
        name: file.name,
        sizeBytes: file.size,
        ...(await browserFileMetadata(file))
      })));
      resolve(picked);
    }, { once: true });
    document.body.appendChild(input);
    input.click();
  });
}

export async function choosePdfFolderSources(): Promise<PickedPath[]> {
  if (isTauriRuntime()) {
    const { invoke } = await import("@tauri-apps/api/core");
    return invoke<TauriPickedPath[]>("pick_pdf_folder_sources");
  }

  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.multiple = true;
    (input as HTMLInputElement & { webkitdirectory?: boolean }).webkitdirectory = true;
    input.accept = ".pdf,application/pdf";
    input.style.position = "fixed";
    input.style.left = "-9999px";
    input.addEventListener("change", async () => {
      const files = Array.from(input.files ?? []).filter((file) => /\.pdf$/i.test(file.name));
      input.remove();
      if (!files.length) {
        resolve([]);
        return;
      }
      const picked = await Promise.all(files.map(async (file) => ({
        path: file.webkitRelativePath || file.name,
        name: file.name,
        sizeBytes: file.size,
        titleHint: cleanFileStem(file.name),
        binaryContentBase64: await fileToBase64(file),
        requiresDesktopParser: false
      })));
      resolve(picked);
    }, { once: true });
    document.body.appendChild(input);
    input.click();
  });
}

/** Desktop returns local paths; browser preview registers selected file names. */
export async function chooseAudioFiles(): Promise<string[]> {
  if (!isTauriRuntime()) return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file"; input.multiple = true; input.accept = ".mp3,.m4a,.wav";
    input.addEventListener("change", () => { const names = Array.from(input.files ?? []).map((file) => file.name); input.remove(); resolve(names); }, { once: true });
    input.addEventListener("cancel", () => { input.remove(); resolve([]); }, { once: true });
    input.hidden = true; document.body.appendChild(input); input.click();
  });
  const automated = await command<AutomationAudioSelection>("automation_audio_selection_from_env");
  if (automated.files?.length) return automated.files;
  const { open } = await import("@tauri-apps/plugin-dialog");
  const selected = await open({
    multiple: true,
    directory: false,
    filters: [{ name: "Listening audio", extensions: ["mp3", "m4a", "wav"] }]
  });
  if (!selected) return [];
  return Array.isArray(selected) ? selected : [selected];
}

/** A folder whose MP3 files become Part 1..n in natural name order. Desktop only. */
export async function chooseAudioFolder(): Promise<string | null> {
  if (!isTauriRuntime()) return null;
  const automated = await command<AutomationAudioSelection>("automation_audio_selection_from_env");
  if (automated.folder) return automated.folder;
  const { open } = await import("@tauri-apps/plugin-dialog");
  const selected = await open({ multiple: false, directory: true });
  if (!selected) return null;
  return Array.isArray(selected) ? selected[0] ?? null : selected;
}

/**
 * Native file drops onto the window (Tauri webview drag-drop event). Returns an unlisten
 * function; outside the desktop runtime it is a no-op.
 */
export async function listenForFileDrops(handlers: {
  onDrop: (paths: string[]) => void;
  onHover?: (hovering: boolean) => void;
}): Promise<() => void> {
  if (!isTauriRuntime()) return () => undefined;
  const { getCurrentWebview } = await import("@tauri-apps/api/webview");
  return getCurrentWebview().onDragDropEvent((event) => {
    const payload = event.payload;
    if (payload.type === "enter" || payload.type === "over") handlers.onHover?.(true);
    else if (payload.type === "leave") handlers.onHover?.(false);
    else if (payload.type === "drop") {
      handlers.onHover?.(false);
      handlers.onDrop(payload.paths);
    }
  });
}

export async function chooseSourceFile(): Promise<PickedPath | null> {
  const files = await chooseSourceFiles();
  return files[0] ?? null;
}

function cleanFileStem(name: string): string {
  return name
    .replace(/\.[^.]+$/, "")
    .replace(/[_-]+/g, " ")
    .replace(/\s+/g, " ")
    .trim();
}

async function fileToBase64(file: File): Promise<string> {
  const buffer = await file.arrayBuffer();
  let binary = "";
  const bytes = new Uint8Array(buffer);
  const chunkSize = 0x8000;
  for (let index = 0; index < bytes.length; index += chunkSize) {
    binary += String.fromCharCode(...bytes.subarray(index, index + chunkSize));
  }
  return window.btoa(binary);
}

async function browserFileMetadata(file: File): Promise<Pick<PickedPath, "titleHint" | "textContent" | "binaryContentBase64" | "requiresDesktopParser">> {
  if (/\.(txt|md)$/i.test(file.name) || /^text\//.test(file.type)) {
    const text = await file.text();
    const candidate = text
      .split(/\r?\n/)
      .map((line) => line.replace(/^#+\s*/, "").trim())
      .find((line) => line.length >= 4
        && line.length <= 120
        && !/^questions?\s+\d/i.test(line)
        && !/^answers?\b/i.test(line)
        && !/^reading passage\s+\d/i.test(line)
        && !/^you should spend\b/i.test(line));
    return { titleHint: candidate || cleanFileStem(file.name) || undefined, textContent: text };
  }

  const fromName = cleanFileStem(file.name);
  if (/\.(pdf|docx)$/i.test(file.name)) {
    return { titleHint: fromName || undefined, binaryContentBase64: await fileToBase64(file) };
  }
  return { titleHint: fromName || undefined, requiresDesktopParser: true };
}

export async function chooseExportDirectory(): Promise<string | null> {
  if (isTauriRuntime()) {
    const { invoke } = await import("@tauri-apps/api/core");
    return invoke<string | null>("choose_export_dir");
  }

  // 生产构建里 `import.meta.env.DEV` 会被静态替换为 false，整条分支随之消失，
  // 测试替身因此不会进入 bundle；运行时开关只用于开发预览。
  if (!import.meta.env.DEV || !devFallbackRequested()) return null;
  const backend = await import("../services/devFallbackBackend");
  const fallback = await backend.devFallbackInvoke<string | null>("choose_export_dir");
  return fallback ?? "local://exports";
}

/** Optional printed listening answer evidence, staged before recognition starts. */
export async function chooseAnswerFiles(): Promise<string[]> {
  if (!isTauriRuntime()) return [];
  const { open } = await import("@tauri-apps/plugin-dialog");
  const selected = await open({ multiple: true, directory: false, filters: [{ name: "答案文件", extensions: ["pdf", "png", "jpg", "jpeg", "txt", "md"] }] });
  return selected ? (Array.isArray(selected) ? selected : [selected]) : [];
}
