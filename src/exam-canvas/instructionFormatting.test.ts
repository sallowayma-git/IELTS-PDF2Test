import { describe, expect, it } from "vitest";
import fixture from "../../fixtures/golden/synthetic/ielts/early-approaches-authoring-v2.json";
import type { ContentNodeV2, IeltsAuthoringIRV2, AuthoringPatchV2 } from "../types";
import { instructionTextNodes, toggleInstructionBold } from "./instructionFormatting";
import { applyAuthoringV2Patches, inverseAuthoringPatch } from "../services/authoringV2Patches";
import { rebasePendingPatches } from "../features/editor/conflictRecovery";

const content: ContentNodeV2[] = [{ id: "p", type: "paragraph", sourceAnchors: [], provenanceStatus: "source", children: [
  { id: "t", type: "text", text: "Select 😀 TWO letters", marks: ["italic", { link: "https://example.com" }], sourceAnchors: [], provenanceStatus: "source" },
  { id: "u", type: "text", text: ". Read carefully.", marks: ["underline", "bold"], sourceAnchors: [], provenanceStatus: "source" }
] }];
describe("instruction range formatting", () => {
  it("splits only selected leaves, preserves Unicode/text/other marks and toggles mixed selections together", () => {
    const result = toggleInstructionBold(content, [{ nodeId: "t", from: 7, to: 13 }, { nodeId: "u", from: 0, to: 6 }]);
    const leaves = instructionTextNodes(result);
    expect(leaves.map(node => node.text).join("")).toBe(instructionTextNodes(content).map(node => node.text).join(""));
    expect(leaves.map(node => node.text)).toEqual(["Select ", "😀 TWO", " letters", ". Read", " carefully."]);
    expect(leaves[1].marks).toEqual(["italic", { link: "https://example.com" }, "bold"]);
    expect(leaves[0].marks).toEqual(instructionTextNodes(content)[0].marks);
    expect(new Set(leaves.map(node => node.id)).size).toBe(leaves.length);
    expect(result[0].id).toBe("p");
    const removed = toggleInstructionBold(result, [{ nodeId: leaves[1].id, from: 0, to: 6 }]);
    expect(instructionTextNodes(removed)[1].marks).toEqual(["italic", { link: "https://example.com" }]);
    expect(instructionTextNodes(content)[0].marks).not.toContain("bold");
  });
  it("rejects stale ranges and boundaries inside surrogate pairs", () => {
    expect(() => toggleInstructionBold(content, [{ nodeId: "t", from: 8, to: 13 }])).toThrow();
    expect(() => toggleInstructionBold(content, [{ nodeId: "missing", from: 0, to: 2 }])).toThrow();
  });
  it("saves and undoes as one patch and rejects a stale format during conflict recovery", () => {
    const draft = structuredClone(fixture) as IeltsAuthoringIRV2;
    draft.taskGroups[0].instructions = structuredClone(content);
    const patch: AuthoringPatchV2 = { op: "replaceContent", target: { kind: "taskInstructions", taskId: draft.taskGroups[0].taskId }, expectedContent: content,
      content: toggleInstructionBold(content, [{ nodeId: "t", from: 10, to: 13 }]) };
    const inverse = inverseAuthoringPatch(draft, patch)!;
    const changed = applyAuthoringV2Patches(draft, [patch]);
    expect(applyAuthoringV2Patches(changed, [inverse])).toEqual(draft);
    expect(applyAuthoringV2Patches(applyAuthoringV2Patches(changed, [inverse]), [patch])).toEqual(changed);
    const remote = structuredClone(draft);
    instructionTextNodes(remote.taskGroups[0].instructions)[0].text = "Updated instructions from another writer";
    expect(() => applyAuthoringV2Patches(remote, [patch])).toThrow("AUTHORING_PATCH_CONTENT_CONFLICT");
    const rebase = rebasePendingPatches(remote, [patch]);
    expect(rebase.dropped).toBe(1);
    expect(rebase.rebased).toEqual(remote);
    expect(() => applyAuthoringV2Patches(remote, [inverse])).toThrow("AUTHORING_PATCH_CONTENT_CONFLICT");
  });
});
