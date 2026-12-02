// @vitest-environment jsdom
// Real canvas with product prompt examples. Component evidence, not Tauri acceptance.
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { ExamCanvas } from "./ExamCanvas";
import { compileStructureAction } from "./structureActions";
import { applyAuthoringV2Patches, inverseAuthoringPatch } from "../services/authoringV2Patches";
import { instructionTextNodes } from "./instructionFormatting";
import type { IeltsAuthoringIRV2, ContentNodeV2 } from "../types";
import base from "../../fixtures/golden/synthetic/ielts/early-approaches-authoring-v2.json";
import example from "../../src-tauri/resources/cloud-direct/listening/example-response-layout.json";
vi.mock("../api/tauriCommands", () => ({ resolveAuthoringAssetPreview: vi.fn(async () => undefined), command: vi.fn(async () => undefined) }));
afterEach(cleanup);
function draft(): IeltsAuthoringIRV2 {
  return structuredClone({ ...base, modality: "listening", passage: undefined,
    taskGroups: example.taskGroups, answerSlots: example.answerSlots, answerKey: example.answerKey,
    listening: { scope: "partial_practice", parts: example.parts }
  }) as unknown as IeltsAuthoringIRV2;
}
describe("listening task presentation and editing", () => {
  it.each(["author", "student"] as const)("keeps partial table blanks unique and missing blanks reachable in %s", mode => {
    const source = draft();
    // A source group with one reconstructed inline blank and one missing blank.
    const removeBlank = (value: unknown): unknown => {
      if (Array.isArray(value)) return value.filter(node => !(node?.type === "answer_slot" && node.slotId === "q12")).map(removeBlank);
      if (value && typeof value === "object") return Object.fromEntries(Object.entries(value).map(([key, child]) => [key, removeBlank(child)]));
      return value;
    };
    source.taskGroups[0].stimulus = removeBlank(source.taskGroups[0].stimulus) as ContentNodeV2[];
    const {container} = render(<ExamCanvas authoring={source} mode={mode}/>);
    expect(container.querySelectorAll('input[name="q11"]')).toHaveLength(1);
    expect(container.querySelectorAll('input[name="q12"]')).toHaveLength(1);
    expect(container.querySelector('input[name="q12"]')?.closest('.v2-slot-question')).not.toBeNull();
    if (mode === "student") {
      fireEvent.change(container.querySelector('input[name="q11"]')!, { target: { value: "nine" } });
      expect(container.querySelector<HTMLInputElement>('input[name="q11"]')?.value).toBe("nine");
    }
  });
  it("makes cell settings reachable by click and keyboard without changing its content", () => {
    const source = draft(); const selected = vi.fn();
    const {container} = render(<ExamCanvas authoring={source} mode="author" onSelect={selected}/>);
    const cell = container.querySelector('[data-editor-id="cell-q11"]')!;
    fireEvent.click(cell); expect(selected).toHaveBeenLastCalledWith("cell-q11");
    fireEvent.keyDown(cell, {key:"Enter"}); expect(selected).toHaveBeenLastCalledWith("cell-q11");
    expect(source.answerSlots.q11.hostNodeId).toBe("cell-q11");
  });
  it("inserting a table blank preserves cell binding and can be undone", () => {
    const source = draft();
    const patch = compileStructureAction(source, {type:"answer-slot.insert", afterNodeId:"blank-q11"})!;
    expect(patch.op).toBe("insertAnswerSlot");
    if (patch.op !== "insertAnswerSlot") throw new Error("expected insert");
    expect(patch.slot.hostType).toBe("table_cell");
    expect(patch.slot.hostNodeId).toBe("cell-q11");
    const after = applyAuthoringV2Patches(source, [patch]);
    const {container} = render(<ExamCanvas authoring={after} mode="author"/>);
    expect(container.querySelector('[data-editor-id="cell-q11"]')?.querySelectorAll('input')).toHaveLength(2);
    expect(applyAuthoringV2Patches(after, [inverseAuthoringPatch(source,patch)!])).toEqual(source);
  });
  it.each(["author", "student"] as const)("keeps short-answer stems beside their own numbers in %s", mode => {
    const {container} = render(<ExamCanvas authoring={draft()} mode={mode}/>);
    expect(container.querySelector('[data-question-id="q13"]')?.textContent).toContain("Which room is used for group study?");
    expect(container.querySelector('[data-question-id="q14"]')?.textContent).toContain("Who can arrange an evening visit?");
    expect(container.querySelector('[data-question-id="q13"]')?.textContent).not.toContain("Response");
    expect(container.querySelector('[data-question-id="q19"] .v2-slot-question-label')?.textContent).toBe("19");
  });
  it("renders map letters once and preserves an editable printed option-bank title", () => {
    const source = draft(); source.answerKey.q17 = {kind:"option", labels:["A"], assignment:"per_slot"};
    const bank = source.taskGroups.find(task=>task.taskId==='g17')!.optionBank!;
    bank.title = [{type:"text",id:"map-title",text:"Locations",sourceAnchors:[],provenanceStatus:"source"}];
    const {container} = render(<ExamCanvas authoring={source} mode="author" onTextCommand={vi.fn()}/>);
    const drop = container.querySelector('[data-answer-drop-slot="q17"]')!;
    expect(drop.textContent).toBe("A");
    expect(container.querySelector('[data-option-pool-task="g17"] .v2-option-bank-title')?.textContent).toBe("Locations");
    expect(instructionTextNodes(bank.title)[0].text).toBe("Locations");
  });
});
