// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import fixture from "../../fixtures/golden/synthetic/ielts/early-approaches-authoring-v2.json";
import type { IeltsAuthoringIRV2 } from "../types";
import { ExamCanvas } from "./ExamCanvas";
import { applyAuthoringV2Patches } from "../services/authoringV2Patches";
import { compileEditorCommand } from "./editorCommands";
vi.mock("../api/tauriCommands", () => ({ resolveAuthoringAssetPreview: vi.fn(async () => undefined) }));
afterEach(() => { cleanup(); window.getSelection()?.removeAllRanges(); });
const draft = () => {
  const value = structuredClone(fixture) as IeltsAuthoringIRV2;
  value.taskGroups[0].instructions = [{ type: "text", id: "instruction", text: "Choose TWO letters.", sourceAnchors: [], provenanceStatus: "source" }];
  return value;
};
function select(start: Node, from: number, end: Node = start, to = from + 3) {
  const range = document.createRange(); range.setStart(start, from); range.setEnd(end, to);
  range.getBoundingClientRect = () => ({ top: 150, left: 50, bottom: 170 } as DOMRect);
  window.getSelection()!.removeAllRanges(); window.getSelection()!.addRange(range);
  fireEvent(document, new Event("selectionchange"));
}
describe("instruction formatting UI", () => {
  it("keeps drag selection, applies partial bold, renders it in preview and supports Ctrl+B removal", () => {
    let source = draft(); const onInstructionFormat = vi.fn(); const onTextCommand = vi.fn();
    const { container, rerender } = render(<ExamCanvas authoring={source} mode="author" onInstructionFormat={onInstructionFormat} onTextCommand={onTextCommand} />);
    const span = container.querySelector('[data-editor-id="instruction"]')!;
    select(span.firstChild!, 7);
    fireEvent.click(span);
    expect(screen.queryByRole("textbox")).toBeNull();
    const toolbar = screen.getByRole("toolbar", { name: "题目说明格式" });
    expect(fireEvent.mouseDown(toolbar)).toBe(false);
    fireEvent.click(screen.getByRole("button", { name: "加粗" }));
    source = applyAuthoringV2Patches(source, [onInstructionFormat.mock.calls[0][0]]);
    rerender(<ExamCanvas authoring={source} mode="author" onInstructionFormat={onInstructionFormat} onTextCommand={onTextCommand} />);
    expect(container.querySelector(".v2-instruction .is-bold")?.textContent).toBe("TWO");
    expect(container.querySelector(".v2-instruction")?.textContent).toBe("Choose TWO letters.");
    select(container.querySelector(".v2-instruction .is-bold")!.firstChild!, 0);
    expect(screen.getByRole("button", { name: "取消加粗" })).toBeTruthy();
    fireEvent.keyDown(document, { key: "b", ctrlKey: true });
    const removed = applyAuthoringV2Patches(source, [onInstructionFormat.mock.calls[1][0]]);
    rerender(<ExamCanvas authoring={removed} mode="author" onTextCommand={onTextCommand} />);
    expect(container.querySelector(".v2-instruction .is-bold")).toBeNull();
    fireEvent.click(container.querySelector(".v2-instruction .v2-text")!);
    expect(screen.getByRole("textbox", { name: "编辑题目文字" })).toBeTruthy();
    rerender(<ExamCanvas authoring={source} mode="student" onInstructionFormat={onInstructionFormat} />);
    expect(container.querySelector(".v2-instruction .is-bold")?.textContent).toBe("TWO");
    expect(screen.queryByRole("toolbar", { name: "题目说明格式" })).toBeNull();
  });
  it("invalidates a cached selection after a remote refresh or a cloud lock", () => {
    const source = draft(); const onInstructionFormat = vi.fn();
    const { container, rerender } = render(<ExamCanvas authoring={source} mode="author" onInstructionFormat={onInstructionFormat} />);
    select(container.querySelector(".v2-instruction .v2-text")!.firstChild!, 7);
    expect(screen.getByRole("button", { name: "加粗" })).toBeTruthy();
    rerender(<ExamCanvas authoring={structuredClone(source)} mode="author" onInstructionFormat={onInstructionFormat} />);
    expect(screen.queryByRole("toolbar", { name: "题目说明格式" })).toBeNull();
    select(container.querySelector(".v2-instruction .v2-text")!.firstChild!, 7);
    rerender(<ExamCanvas authoring={source} mode="author" locked onInstructionFormat={onInstructionFormat} />);
    fireEvent.keyDown(document, { key: "b", ctrlKey: true });
    expect(onInstructionFormat).not.toHaveBeenCalled();
    expect(screen.queryByRole("toolbar", { name: "题目说明格式" })).toBeNull();
  });
  it("ignores selections crossing out of a task instruction", () => {
    const { container } = render(<ExamCanvas authoring={draft()} mode="author" onInstructionFormat={vi.fn()} />);
    const from = container.querySelector(".v2-instruction .v2-text")!.firstChild!;
    const to = container.querySelector(".v2-response-prompt .v2-text")!.firstChild!;
    select(from, 0, to, 3);
    expect(screen.queryByRole("toolbar", { name: "题目说明格式" })).toBeNull();
  });
  it("formats a selection in the inline editor after typing, without a blur commit losing the edit", () => {
    let source = draft(); const onInstructionFormat = vi.fn(); const onTextCommand = vi.fn();
    onTextCommand.mockImplementation(command => { source = applyAuthoringV2Patches(source, [compileEditorCommand({ op: "set_text", ...command }, source)]); });
    onInstructionFormat.mockImplementation(patch => { source = applyAuthoringV2Patches(source, [patch]); });
    const { container, rerender } = render(<ExamCanvas authoring={source} mode="author" onInstructionFormat={onInstructionFormat} onTextCommand={onTextCommand} />);
    fireEvent.click(container.querySelector(".v2-instruction .v2-text")!);
    const textarea = screen.getByRole("textbox") as HTMLTextAreaElement;
    fireEvent.change(textarea, { target: { value: "Choose THREE letters." } });
    textarea.setSelectionRange(7, 12); fireEvent.mouseUp(textarea);
    fireEvent.click(screen.getByRole("button", { name: "加粗" }));
    expect(onTextCommand).toHaveBeenCalledTimes(1);
    expect(onInstructionFormat).toHaveBeenCalledTimes(1);
    rerender(<ExamCanvas authoring={source} mode="author" onInstructionFormat={onInstructionFormat} onTextCommand={onTextCommand} />);
    expect(container.querySelector(".v2-instruction .is-bold")?.textContent).toBe("THREE");
    expect(container.querySelector(".v2-instruction")?.textContent).toBe("Choose THREE letters.");
  });
  it("formats across text leaves and paragraphs without losing existing emphasis", () => {
    const source = draft();
    source.taskGroups[0].instructions.push({ type: "paragraph", id: "next-p", sourceAnchors: [], provenanceStatus: "source", children: [
      { type: "text", id: "next-t", text: "Read carefully.", marks: ["italic"], sourceAnchors: [], provenanceStatus: "source" }
    ] });
    const onInstructionFormat = vi.fn();
    const { container } = render(<ExamCanvas authoring={source} mode="author" onInstructionFormat={onInstructionFormat} />);
    select(container.querySelector('[data-editor-id="instruction"]')!.firstChild!, 7, container.querySelector('[data-editor-id="next-t"]')!.firstChild!, 4);
    fireEvent.click(screen.getByRole("button", { name: "加粗" }));
    const formatted = applyAuthoringV2Patches(source, [onInstructionFormat.mock.calls[0][0]]);
    const paragraph = formatted.taskGroups[0].instructions.at(-1)!;
    expect(paragraph.type === "paragraph" && paragraph.children[0]).toMatchObject({ text: "Read", marks: ["italic", "bold"] });
  });
  it("keeps one keyboard entry for instructions so formatted leaf boundaries remain mouse-selectable", () => {
    const { container } = render(<ExamCanvas authoring={draft()} mode="author" onInstructionFormat={vi.fn()} onTextCommand={vi.fn()} />);
    const instruction = screen.getByRole("group", { name: "题目说明，选中文字可加粗，按回车编辑" });
    expect(instruction.tabIndex).toBe(0);
    expect(container.querySelector(".v2-instruction .v2-text[tabindex]")).toBeNull();
    fireEvent.keyDown(instruction, { key: "Enter" });
    expect(screen.getByRole("textbox", { name: "编辑题目文字" })).toBeTruthy();
  });
});
