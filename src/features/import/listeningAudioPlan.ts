// Pure logic for the listening import dialog: which files are audio, how they map to
// parts, and what the dialog hands back to the importer. Kept free of React/Tauri so the
// ordering and assignment rules are unit-testable. (`toUserFacingError` is a pure
// string-mapping util — no React/Tauri.)

import { toUserFacingError } from "../../utils/userFacingError";

export type ImportModalityChoice = "reading" | "listening";

export interface AudioProbeSummary {
  status: "passed" | "blocked";
  durationMs?: number;
  issueCodes: string[];
}

export interface AudioEntry {
  path: string;
  name: string;
  sizeBytes?: number;
  probe?: AudioProbeSummary;
  partOrdinal?: number;
  detectedPart?: number;
  assignmentSource?: "filename" | "manual" | "fallback";
}

export interface AudioAssignment {
  partOrdinal: number;
  path: string;
  name: string;
}

export interface ListeningImportDecision {
  modality: ImportModalityChoice;
  /** Empty means "add audio later": the item is created but is not audio-ready. */
  audio: AudioAssignment[];
  answerFiles?: string[];
}

export const AUDIO_EXTENSIONS = ["mp3", "m4a", "wav"] as const;
export const EXPECTED_LISTENING_PARTS = 4;
export const MAX_LISTENING_PARTS = 8;

export function fileNameOf(path: string): string {
  return path.split(/[\\/]/).filter(Boolean).pop() ?? path;
}

export function isAudioPath(path: string): boolean {
  const match = /\.([a-z0-9]+)$/i.exec(path);
  return Boolean(match && (AUDIO_EXTENSIONS as readonly string[]).includes(match[1].toLowerCase()));
}

/** "Part 2" < "Part 10"; case-insensitive; ties broken by the raw string. Mirrors the backend. */
export function naturalCompare(left: string, right: string): number {
  const tokens = (value: string) => value.toLowerCase().match(/\d+|\D+/g) ?? [];
  const a = tokens(left);
  const b = tokens(right);
  for (let index = 0; index < Math.min(a.length, b.length); index += 1) {
    const x = a[index];
    const y = b[index];
    const xNum = /^\d/.test(x);
    const yNum = /^\d/.test(y);
    if (xNum && yNum) {
      const diff = Number(x) - Number(y);
      if (diff !== 0) return diff;
    } else if (xNum !== yNum) {
      return xNum ? -1 : 1;
    } else if (x !== y) {
      return x < y ? -1 : 1;
    }
  }
  if (a.length !== b.length) return a.length - b.length;
  return left < right ? -1 : left > right ? 1 : 0;
}

/** Only explicit Part/Section markers or a standalone number are trusted.
 * Test numbers, book numbers and track numbers are not Part numbers. */
export function detectAudioPart(name: string): number | undefined {
  const stem = fileNameOf(name).replace(/\.[^.]+$/, "");
  const matches = [...stem.matchAll(/(?:^|[^a-z0-9])(?:part|section|p|s)[\s_.-]*0*([1-8])(?=$|[^0-9])/gi)]
    .map((match) => Number(match[1]));
  for (const match of stem.matchAll(/第?([一二三四五六七八1-8])(?:部分|部份|节)/g)) {
    matches.push(Number(match[1]) || "一二三四五六七八".indexOf(match[1]) + 1);
  }
  if (/^0*[1-8]$/.test(stem.trim())) matches.push(Number(stem.trim()));
  const unique = [...new Set(matches)];
  return unique.length === 1 ? unique[0] : undefined;
}

/** Keep existing assignments, reserve named Parts before assigning unnamed files,
 * and never silently drop excess audio. Every suggestion remains editable. */
export function addAudioEntries(
  current: readonly AudioEntry[],
  incoming: ReadonlyArray<string | AudioEntry>
): { entries: AudioEntry[]; ignored: string[] } {
  const known = new Set(current.map((entry) => entry.path));
  const ignored: string[] = [];
  const fresh: AudioEntry[] = [];
  for (const item of incoming) {
    const entry: AudioEntry = typeof item === "string" ? { path: item, name: fileNameOf(item) } : item;
    if (!isAudioPath(entry.name || entry.path)) { ignored.push(entry.name || entry.path); continue; }
    if (known.has(entry.path)) continue;
    known.add(entry.path);
    fresh.push({ ...entry, detectedPart: detectAudioPart(entry.name) });
  }
  fresh.sort((left, right) => left.detectedPart && right.detectedPart
    ? left.detectedPart - right.detectedPart || naturalCompare(left.name, right.name)
    : naturalCompare(left.name, right.name));
  const entries = current.map((entry, index) => ({ ...entry, partOrdinal: entry.partOrdinal ?? index + 1 }));
  const used = new Set(entries.map((entry) => entry.partOrdinal));
  // Named files take their actual Part even when earlier Parts are missing.
  for (const entry of fresh) {
    if (entry.detectedPart && !used.has(entry.detectedPart)) {
      entry.partOrdinal = entry.detectedPart;
      entry.assignmentSource = "filename";
      used.add(entry.detectedPart);
    }
  }
  for (const entry of fresh) {
    if (!entry.partOrdinal) {
      let ordinal = 1;
      while (used.has(ordinal)) ordinal += 1;
      entry.partOrdinal = ordinal;
      entry.assignmentSource = "fallback";
      used.add(ordinal);
    }
  }
  return { entries: [...entries, ...fresh].sort((a, b) => a.partOrdinal! - b.partOrdinal!), ignored };
}

/** Reordering is an explicit override of the two files' Part assignments. */
export function moveEntry(entries: readonly AudioEntry[], index: number, delta: -1 | 1): AudioEntry[] {
  const target = index + delta;
  if (index < 0 || index >= entries.length || target < 0 || target >= entries.length) return [...entries];
  const next = [...entries];
  next[index] = { ...entries[target], partOrdinal: entries[index].partOrdinal ?? index + 1, assignmentSource: "manual" };
  next[target] = { ...entries[index], partOrdinal: entries[target].partOrdinal ?? target + 1, assignmentSource: "manual" };
  return next;
}

/** Selecting an occupied Part swaps assignments instead of overwriting an audio. */
export function setEntryPart(entries: readonly AudioEntry[], path: string, ordinal: number): AudioEntry[] {
  const selected = entries.find((entry) => entry.path === path);
  if (!selected) return [...entries];
  const old = selected.partOrdinal ?? entries.indexOf(selected) + 1;
  return entries.map((entry, index) => entry.path === path
    ? { ...entry, partOrdinal: ordinal, assignmentSource: "manual" as const }
    : (entry.partOrdinal ?? index + 1) === ordinal
      ? { ...entry, partOrdinal: old, assignmentSource: "manual" as const } : entry)
    .sort((a, b) => a.partOrdinal! - b.partOrdinal!);
}

/** Removing Part 2 must not relabel an explicitly identified Part 3 as Part 2. */
export function removeEntry(entries: readonly AudioEntry[], index: number): AudioEntry[] {
  return entries.filter((_, position) => position !== index);
}

export function withProbe(entries: readonly AudioEntry[], path: string, probe: AudioProbeSummary): AudioEntry[] {
  return entries.map((entry) => (entry.path === path ? { ...entry, probe } : entry));
}

/** Part identity is explicit; list position is only a legacy fallback. */
export function assignParts(entries: readonly AudioEntry[]): AudioAssignment[] {
  return entries.map((entry, index) => ({ partOrdinal: entry.partOrdinal ?? index + 1, path: entry.path, name: entry.name }));
}

export interface AssignmentNotice {
  kind: "count" | "blocked" | "order";
  message: string;
}

/** Advisory only: nothing here blocks the import; blocked audio is stored and shown later. */
export function assignmentNotices(entries: readonly AudioEntry[], expectedParts?: readonly number[]): AssignmentNotice[] {
  const notices: AssignmentNotice[] = [];
  const expectedCount = expectedParts?.length || EXPECTED_LISTENING_PARTS;
  if (entries.length && entries.length !== expectedCount) {
    notices.push({
      kind: "count",
      message: expectedParts?.length
        ? `当前 ${entries.length} 个音频，PDF 中识别到 ${expectedCount} 个 Part，可核对后继续或跳过。`
        : `当前 ${entries.length} 个音频，雅思听力通常为 ${EXPECTED_LISTENING_PARTS} 个 Part，可继续或跳过。`
    });
  }
  if (entries.some((entry) => entry.assignmentSource === "fallback")) {
    notices.push({ kind: "order", message: "部分音频文件名无法确定 Part，或多个文件标记了同一 Part。已给出临时顺序，请上下调整或选择对应 Part；也可跳过，按当前对应关系继续。" });
  }
  const blocked = entries
    .map((entry, index) => ({ entry, part: entry.partOrdinal ?? index + 1 }))
    .filter(({ entry }) => entry.probe?.status === "blocked");
  if (blocked.length) {
    notices.push({
      kind: "blocked",
      message: `Part ${blocked.map(({ part }) => part).join("、")} 的音频无法通过检查，导入后需要替换。`
    });
  }
  return notices;
}

export function listeningDecision(entries: readonly AudioEntry[]): ListeningImportDecision {
  return { modality: "listening", audio: assignParts(entries) };
}

/** 一次导入批次里被拒绝的单个文件 / 音频段（LibraryPage 的 rejected 清单渲染它们）。 */
export interface ImportRejection { name: string; reason: string }

/**
 * 逐段绑定一份听力卷的音频（导入抽屉的「边导边绑」路径）。
 *
 * 任何一段失败都**不得吞掉**：转成 rejected 条目如实上报，绝不显示成「已添加」；
 * 同时不中断后续段——失败的 part 之后可以在工作区补绑。Rust 侧绑定命令在镜像没落盘时
 * 也会报错（`LISTENING_AUDIO_MEDIA_NOT_MIRRORED` 等）；这里保证那些错误一定走到界面。
 */
export async function bindListeningAssignments(
  itemId: string,
  itemTitle: string,
  assignments: readonly AudioAssignment[],
  bind: (itemId: string, partOrdinal: number, path: string) => Promise<void>
): Promise<ImportRejection[]> {
  const rejected: ImportRejection[] = [];
  for (const assignment of assignments) {
    try {
      await bind(itemId, assignment.partOrdinal, assignment.path);
    } catch (cause) {
      rejected.push({
        name: assignment.name,
        reason: `音频未能添加到「${itemTitle}」的 Part ${assignment.partOrdinal}，可在工作区「添加音频」补充。${toUserFacingError(cause, "").userMessage}`
      });
    }
  }
  return rejected;
}

export function readingDecision(): ListeningImportDecision {
  return { modality: "reading", audio: [] };
}

export function addAudioLaterDecision(): ListeningImportDecision {
  return { modality: "listening", audio: [] };
}

export function formatDuration(ms?: number): string {
  if (ms === undefined || !Number.isFinite(ms)) return "";
  const total = Math.round(ms / 1000);
  const minutes = Math.floor(total / 60);
  const seconds = total % 60;
  return `${minutes}:${String(seconds).padStart(2, "0")}`;
}

const ISSUE_LABEL: Record<string, string> = {
  AUDIO_DECODE_FAILED: "无法解码",
  AUDIO_CODEC_UNSUPPORTED: "格式不支持",
  AUDIO_HASH_MISMATCH: "文件已变化",
  AUDIO_SEVERE_CLIPPING: "严重削波",
  AUDIO_NEAR_SILENT: "几乎无声",
  AUDIO_PROBE_UNREADABLE: "检查结果不可读"
};

export function describeIssues(codes: readonly string[]): string {
  return codes.map((code) => ISSUE_LABEL[code] ?? code).join("、");
}

export function probeSummaryFrom(raw: unknown): AudioProbeSummary | undefined {
  if (typeof raw !== "object" || raw === null) return undefined;
  const record = raw as { durationMs?: unknown; probe?: { status?: unknown; issueCodes?: unknown } };
  const status = record.probe?.status;
  if (status !== "passed" && status !== "blocked") return undefined;
  const issueCodes = Array.isArray(record.probe?.issueCodes)
    ? record.probe!.issueCodes.filter((code): code is string => typeof code === "string")
    : [];
  return {
    status,
    durationMs: typeof record.durationMs === "number" ? record.durationMs : undefined,
    issueCodes
  };
}

export interface ImportDetectionLike {
  path: string;
  modality: "listening" | "reading" | "unknown";
  cues: string[];
}

export interface ListeningCandidate<F> {
  file: F;
  cues: string[];
}

/** Files the dialog must ask about: detected as listening, in the user's selection order. */
export function listeningCandidates<F extends { path: string }>(
  files: readonly F[],
  detections: readonly ImportDetectionLike[]
): ListeningCandidate<F>[] {
  const byPath = new Map(detections.map((detection) => [detection.path, detection]));
  return files.flatMap((file) => {
    const detection = byPath.get(file.path);
    return detection?.modality === "listening" ? [{ file, cues: detection.cues }] : [];
  });
}

export interface ListeningImportEntry<F> {
  file: F;
  audio: AudioAssignment[];
  answerFiles?: string[];
}

/**
 * Reading files (including ones the user switched back to reading) go in one batch; each
 * confirmed listening paper is imported on its own so its created item can be bound to
 * exactly its audio.
 */
export function splitImportPlan<F extends { path: string }>(
  files: readonly F[],
  decisions: Readonly<Record<string, ListeningImportDecision>>
): { reading: F[]; listening: ListeningImportEntry<F>[] } {
  const reading: F[] = [];
  const listening: ListeningImportEntry<F>[] = [];
  for (const file of files) {
    const decision = decisions[file.path];
    if (decision?.modality === "listening") listening.push({ file, audio: decision.audio, answerFiles: decision.answerFiles });
    else reading.push(file);
  }
  return { reading, listening };
}
