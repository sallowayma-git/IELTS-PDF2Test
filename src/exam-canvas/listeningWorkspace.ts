import type { ListeningAudioAsset } from "../api/listeningAudioClient";
import type { IeltsAuthoringIRV2 } from "../types";

// Listening workspace projection: parts, their managed audio, and which task groups show.
// Audio bindings live in the backend table (keyed by item + part ordinal) until the IR
// carries per-part media; IR parts, when present, provide labels and task mapping.

export const DEFAULT_LISTENING_PARTS = 4;

export interface ListeningPartView {
  ordinal: number;
  label: string;
  /** All groups are shown only when no part in the entire draft maps tasks yet. */
  taskIds: string[];
  audio?: ListeningAudioAsset;
}

export function isListening(authoring: Pick<IeltsAuthoringIRV2, "modality">): boolean {
  return authoring.modality === "listening";
}

export function listeningStructureMissing(authoring: Pick<IeltsAuthoringIRV2, "taskGroups">): boolean {
  return !authoring.taskGroups?.length;
}

export function listeningParts(
  authoring: Pick<IeltsAuthoringIRV2, "listening">,
  bindings: readonly ListeningAudioAsset[]
): ListeningPartView[] {
  const irParts = authoring.listening?.parts ?? [];
  // Printed identity survives partial imports (e.g. only part-3); array order
  // is never an audio binding key. Keep four placeholders only before recognition.
  const irByOrdinal = new Map(irParts.map((part, index) => {
    const match = /^part-([1-9]\d*)$/.exec(part.partId);
    return [match ? Number(match[1]) : index + 1, part] as const;
  }));
  const ordinals = new Set(irParts.length ? irByOrdinal.keys() : Array.from({ length: DEFAULT_LISTENING_PARTS }, (_, index) => index + 1));
  for (const binding of bindings) ordinals.add(binding.partOrdinal);
  const byOrdinal = new Map(bindings.map((binding) => [binding.partOrdinal, binding]));
  return [...ordinals].sort((a, b) => a - b).map((ordinal) => {
    const irPart = irByOrdinal.get(ordinal);
    return {
      ordinal,
      label: irPart?.displayLabel || `Part ${ordinal}`,
      taskIds: irPart?.taskIds ?? [],
      audio: byOrdinal.get(ordinal)
    };
  });
}

export function visibleTaskIds(allTaskIds: readonly string[], parts: readonly ListeningPartView[], selected?: number): string[] {
  const part = parts.find((candidate) => candidate.ordinal === selected);
  if (!part || !parts.some((candidate) => candidate.taskIds.length)) return [...allTaskIds];
  const wanted = new Set(part.taskIds);
  return allTaskIds.filter((taskId) => wanted.has(taskId));
}
