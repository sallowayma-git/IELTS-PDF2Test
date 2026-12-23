// @vitest-environment jsdom
// Actual workspace and canonical-editor hook; mocked IPC.
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const mocks = vi.hoisted(() => ({
  workspace: vi.fn(), processing: vi.fn(), retry: vi.fn(), restore: vi.fn(),
}));
vi.mock("../../api/workspaceClient", async () => {
  const { default: ds } = await import("../../../fixtures/golden/synthetic/ielts/early-approaches-authoring-v2.json");
  const withNote = { ...ds, quality: { ...ds.quality, issues: [{ issueId: "n1", code: "CLOUD_DIRECT_PAGES_UNCOVERED", severity: "warning", message: "原文件第 5 页没有进入任何题稿，请核对是否漏了内容。", targetType: "document", targetId: "d", sourceAnchors: [], suggestedActions: [] }] } };
  mocks.workspace.mockResolvedValue({ ds: withNote, item: { title: "t", sourcePurged: false }, editVersion: 1 });
  return { getWorkspaceItem: mocks.workspace, getLibraryItemProcessing: mocks.processing, listLibraryItems: vi.fn(),
    getPublishPreflight: vi.fn(async () => ({ passed: true, blockers: [], warnings: [] })), applyEditorCommands: vi.fn() };
});
vi.mock("../../api/tauriCommands", () => ({ command: vi.fn(async () => ({})), getJob: vi.fn(async () => null) }));
vi.mock("../../api/recognitionClient", () => ({ getRecognitionDecision: vi.fn(async () => ({})) }));
vi.mock("../../api/processingClient", () => ({
  subscribeProcessing: vi.fn(async () => () => {}),
  describeRetryOutcome: () => "", retryProcessing: mocks.retry, retryAnswerPageRecognition: vi.fn(), cancelProcessing: vi.fn(),
  restorePreviousRecognition: mocks.restore,
}));
import { ExamWorkspacePage } from "./ExamWorkspacePage";

beforeEach(() => {
  vi.clearAllMocks(); localStorage.clear();
  globalThis.ResizeObserver = class { observe() {} unobserve() {} disconnect() {} } as never;
  mocks.processing.mockResolvedValue({ stage: "ready_for_review", localStatus: "succeeded", cloudStatus: "not_run", actionableCount: 0, eventSeq: 1,
    progress: { cloudDirectFallback: "网络不通或请求超时", cloudDirectFallbackMultiPassage: true }, hasPreviousRecognition: true });
  mocks.retry.mockResolvedValue(true);
  mocks.restore.mockResolvedValue({ editVersion: 2 });
});
afterEach(() => { cleanup(); vi.restoreAllMocks(); });

it("shows the AI fallback and run warnings, and asks before replacing or restoring the draft", async () => {
  const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
  render(<ExamWorkspacePage itemId="item" />);
  await waitFor(() => expect(screen.getByTestId("workspace-cloud-fallback-notice").textContent).toContain("网络不通"));
  expect(screen.getByTestId("workspace-cloud-fallback-notice").textContent).toContain("多篇文章");
  expect((await screen.findByTestId("workspace-cloud-direct-notes")).textContent).toContain("第 5 页");
  const open = () => fireEvent.click(screen.getByRole("button", { name: "更多操作" }));
  open();
  await act(async () => { fireEvent.click(screen.getByTestId("workspace-rerun-recognition")); });
  expect(mocks.retry).not.toHaveBeenCalled();
  confirm.mockReturnValue(true);
  if (!screen.queryByTestId("workspace-rerun-recognition")) open();
  await act(async () => { fireEvent.click(screen.getByTestId("workspace-rerun-recognition")); });
  await waitFor(() => expect(mocks.retry).toHaveBeenCalledWith("item"));
  if (!screen.queryByTestId("workspace-restore-previous")) open();
  await act(async () => { fireEvent.click(screen.getByTestId("workspace-restore-previous")); });
  await waitFor(() => expect(mocks.restore).toHaveBeenCalledWith("item", 1));
});
