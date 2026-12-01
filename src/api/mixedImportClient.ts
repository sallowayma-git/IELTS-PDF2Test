import { command } from "./tauriCommands";
import type { PickedPath } from "./desktopDialogs";
export type SubjectModality = "reading" | "listening" | "writing" | "unknown";
export interface SubjectSection { id: string; modality: SubjectModality; pages: number[]; label: string }
export interface MixedPlan { planId: string; sourceName: string; pageCount: number; sections: SubjectSection[]; warnings: string[]; cloudEnabled: boolean; cloudProfileId?: string; cloudTokenBudget: number }
export interface MixedImportResult { created: Array<{ itemId: string; title: string; modality: "reading" | "listening" | "writing" }>; rejected: Array<{ name: string; reason: string }>; warnings: string[] }
export interface MixedPlanOptions { files: PickedPath[]; cloudEnabled: boolean; cloudProfileId?: string; cloudTokenBudget: number; skipClassification?: boolean; classifyWithAi?: boolean }
const desktop = () => "__TAURI_INTERNALS__" in window;

export async function planMixedImport(input: MixedPlanOptions): Promise<{ plans: MixedPlan[]; rejected: MixedImportResult["rejected"] }> {
  if (desktop()) return command("plan_mixed_import", { input });
  // Browser preview has no native PDF reader: never manufacture classifications.
  return { plans: input.files.map((file, index) => ({
    planId: `browser-preview-${index}`, sourceName: file.name, pageCount: 0,
    sections: [{ id: "section-1", modality: "unknown", pages: [], label: "待分类" }],
    warnings: ["当前为前端预览。桌面端会读取 PDF 页码并执行粗切；这里可以查看科目分流与跳过操作。"],
    cloudEnabled: false, cloudTokenBudget: input.cloudTokenBudget,
  })), rejected: [] };
}
export async function commitMixedImport(plans: MixedPlan[], useAiWriting: boolean): Promise<MixedImportResult> {
  if (desktop()) return command("commit_mixed_import", { input: { plans: plans.map(({ planId, sections }) => ({ planId, sections })), useAiWriting } });
  return { created: [], rejected: [], warnings: ["当前为前端预览，未执行真实 PDF 分流，也没有建立虚拟识别任务。请在桌面应用中导入这些文件。"] };
}

export function parseSubjectPages(text: string, pageCount: number): number[] | undefined {
  const pages = new Set<number>();
  for (const token of text.split(/[,，、\s]+/).filter(Boolean)) {
    const match = /^(\d+)(?:[-–](\d+))?$/.exec(token);
    if (!match) return undefined;
    const first = Number(match[1]), last = Number(match[2] ?? match[1]);
    if (first < 1 || last < first || last > pageCount) return undefined;
    for (let n = first; n <= last; n += 1) pages.add(n);
  }
  return pages.size ? [...pages].sort((a, b) => a - b) : undefined;
}
