import { useEffect, useRef, useState, type RefObject } from "react";
import type { AuthoringPatchV2, ContentNodeV2, IeltsAuthoringIRV2 } from "../types";
import { instructionRangeIsBold, instructionTextNodes, toggleInstructionBold, type InstructionTextRange } from "./instructionFormatting";

type ContentPatch = Extract<AuthoringPatchV2, { op: "replaceContent" }>;
interface SelectedInstruction {
  taskId: string;
  expectedContent: ContentNodeV2[];
  ranges: InstructionTextRange[];
  bold: boolean;
  top: number;
  left: number;
}

/** Author formatting edits ContentDoc through the normal save/undo path, never the DOM. */
export function InstructionFormattingTools({ root, authoring, onPatch }: {
  root: RefObject<HTMLDivElement | null>;
  authoring: IeltsAuthoringIRV2;
  onPatch: (patch: ContentPatch) => void;
}) {
  const [selected, setSelected] = useState<SelectedInstruction>();
  const selectionRef = useRef<SelectedInstruction | undefined>(undefined);
  const onPatchRef = useRef(onPatch);
  onPatchRef.current = onPatch;
  const finish = () => { selectionRef.current = undefined; setSelected(undefined); };
  const apply = () => {
    const current = selectionRef.current;
    if (!current) return;
    const content = toggleInstructionBold(current.expectedContent, current.ranges);
    onPatchRef.current({ op: "replaceContent", target: { kind: "taskInstructions", taskId: current.taskId }, expectedContent: current.expectedContent, content });
    window.getSelection()?.removeAllRanges();
    finish();
  };
  const applyRef = useRef(apply);
  applyRef.current = apply;

  useEffect(() => {
    finish();
    const container = root.current;
    if (!container) return;
    const instructionFor = (node: Node) => (node.nodeType === Node.ELEMENT_NODE ? node as Element : node.parentElement)?.closest<HTMLElement>("[data-instruction-task]");
    const capture = () => {
      const selection = window.getSelection();
      if (!selection?.rangeCount || selection.isCollapsed || !selection.toString().trim()) { finish(); return; }
      const range = selection.getRangeAt(0);
      const instruction = instructionFor(range.startContainer);
      if (!instruction || !container.contains(instruction) || instruction !== instructionFor(range.endContainer)
        || instruction.querySelector("textarea")) { finish(); return; }
      const task = authoring.taskGroups.find(task => task.taskId === instruction.dataset.instructionTask);
      if (!task) { finish(); return; }
      const nodes = new Map(instructionTextNodes(task.instructions).map(node => [node.id, node]));
      const ranges: InstructionTextRange[] = [];
      for (const element of instruction.querySelectorAll<HTMLElement>(".v2-text[data-editor-id]")) {
        const node = nodes.get(element.dataset.editorId!);
        if (!node || !range.intersectsNode(element)) continue;
        // Clamp to this text leaf using DOM boundary points. This handles selection
        // beginning/ending on a paragraph element as well as a text node.
        const portion = document.createRange();
        portion.selectNodeContents(element);
        if (range.compareBoundaryPoints(Range.START_TO_START, portion) > 0) portion.setStart(range.startContainer, range.startOffset);
        if (range.compareBoundaryPoints(Range.END_TO_END, portion) < 0) portion.setEnd(range.endContainer, range.endOffset);
        if (portion.collapsed || !element.contains(portion.startContainer) || !element.contains(portion.endContainer)) continue;
        const prefix = document.createRange();
        prefix.selectNodeContents(element);
        prefix.setEnd(portion.startContainer, portion.startOffset);
        const from = prefix.toString().length;
        const to = from + portion.toString().length;
        if (to > from && element.textContent === node.text) ranges.push({ nodeId: node.id, from, to });
      }
      if (!ranges.length) { finish(); return; }
      const rect = range.getBoundingClientRect();
      const next: SelectedInstruction = { taskId: task.taskId, expectedContent: structuredClone(task.instructions), ranges,
        bold: instructionRangeIsBold(task.instructions, ranges), top: Math.max(8, rect.top - 42),
        left: Math.max(8, Math.min(rect.left, window.innerWidth - 150)) };
      selectionRef.current = next;
      setSelected(next);
    };
    const shortcut = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === "b" && selectionRef.current) {
        event.preventDefault();
        applyRef.current();
      }
      if (event.key === "Escape") finish();
    };
    document.addEventListener("selectionchange", capture);
    container.addEventListener("mouseup", capture);
    container.addEventListener("scroll", finish, true);
    document.addEventListener("keydown", shortcut);
    return () => {
      document.removeEventListener("selectionchange", capture);
      container.removeEventListener("mouseup", capture);
      container.removeEventListener("scroll", finish, true);
      document.removeEventListener("keydown", shortcut);
      selectionRef.current = undefined;
    };
  }, [root, authoring]);

  if (!selected) return null;
  return <div className="instruction-format-toolbar" role="toolbar" aria-label="题目说明格式"
    style={{ top: selected.top, left: selected.left }} onPointerDown={event => event.preventDefault()} onMouseDown={event => event.preventDefault()}>
    <button type="button" aria-label={selected.bold ? "取消加粗" : "加粗"} aria-pressed={selected.bold}
      title="加粗 / 取消加粗 (Ctrl+B)" onClick={apply}><strong>B</strong> {selected.bold ? "取消加粗" : "加粗"}</button>
  </div>;
}
