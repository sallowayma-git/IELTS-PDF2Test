import type { ContentNodeV2 } from "../types";

export interface InstructionTextRange {
  nodeId: string;
  /** Browser Range/textarea offsets are UTF-16, unlike replaceText patches. */
  from: number;
  to: number;
}

export function instructionTextNodes(nodes: ContentNodeV2[]): Extract<ContentNodeV2, { type: "text" }>[] {
  return nodes.flatMap(node => {
    if (node.type === "text") return [node];
    if ("children" in node) return instructionTextNodes(node.children);
    if ("items" in node) return instructionTextNodes(node.items);
    if ("rows" in node) return instructionTextNodes(node.rows);
    if ("cells" in node) return instructionTextNodes(node.cells);
    if ("steps" in node) return instructionTextNodes(node.steps);
    if ("caption" in node && node.caption) return instructionTextNodes(node.caption);
    return [];
  });
}

export function instructionRangeIsBold(nodes: ContentNodeV2[], ranges: InstructionTextRange[]): boolean {
  const byId = new Map(instructionTextNodes(nodes).map(node => [node.id, node]));
  return ranges.length > 0 && ranges.every(range => byId.get(range.nodeId)?.marks?.includes("bold"));
}

/** Split only selected text leaves; preserve containers, other marks and source anchors. */
export function toggleInstructionBold(nodes: ContentNodeV2[], ranges: InstructionTextRange[]): ContentNodeV2[] {
  const byId = new Map(instructionTextNodes(nodes).map(node => [node.id, node]));
  const selected = new Map(ranges.map(range => [range.nodeId, range]));
  if (!ranges.length || selected.size !== ranges.length) throw new Error("请选择题目说明中的文字。");
  const boundary = (text: string, offset: number) => !(offset > 0 && offset < text.length
    && /[\uD800-\uDBFF]/u.test(text[offset - 1]) && /[\uDC00-\uDFFF]/u.test(text[offset]));
  for (const range of ranges) {
    const node = byId.get(range.nodeId);
    if (!node || !Number.isInteger(range.from) || !Number.isInteger(range.to)
      || range.from < 0 || range.to <= range.from || range.to > node.text.length
      || !boundary(node.text, range.from) || !boundary(node.text, range.to)) throw new Error("文字选区已变化，请重新选择。");
  }
  const remove = instructionRangeIsBold(nodes, ranges);
  const visit = (content: ContentNodeV2[]): ContentNodeV2[] => content.flatMap(node => {
    const range = selected.get(node.id);
    if (node.type === "text" && range) {
      const pieces: ContentNodeV2[] = [];
      const add = (text: string, changed: boolean) => {
        if (!text) return;
        const copy = { ...node, id: pieces.length ? `${node.id}-fmt-${crypto.randomUUID()}` : node.id, text };
        if (changed) {
          copy.marks = [...(node.marks ?? []).filter(mark => mark !== "bold"), ...(remove ? [] : ["bold" as const])];
          copy.provenanceStatus = "user_edited";
        }
        pieces.push(copy);
      };
      add(node.text.slice(0, range.from), false);
      add(node.text.slice(range.from, range.to), true);
      add(node.text.slice(range.to), false);
      return pieces;
    }
    // All of these arrays contain ContentDoc nodes; retaining their container shape
    // keeps paragraph IDs, table structure and embedded answer slots unchanged.
    const copy = { ...node };
    for (const key of ["children", "items", "rows", "cells", "steps", "caption"] as const) {
      if (key in node) {
        const record = copy as unknown as Record<string, ContentNodeV2[] | undefined>;
        if (record[key]) record[key] = visit(record[key]);
      }
    }
    return [copy];
  });
  return visit(structuredClone(nodes));
}
