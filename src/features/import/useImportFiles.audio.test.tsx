// @vitest-environment jsdom
// Hook-level evidence: real import orchestration, mocked Tauri IPC.
import { act, renderHook, cleanup } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
const mocks = vi.hoisted(() => ({ enqueue: vi.fn(), bind: vi.fn() }));
vi.mock("../../api/tauriCommands", () => ({ listLlmProfiles: vi.fn(async () => []), getPipelineSettings: vi.fn(async () => ({ pipelineMode: "direct" })) }));
vi.mock("../../api/processingClient", () => ({ importFiles: mocks.enqueue }));
vi.mock("../../api/listeningAudioClient", () => ({ bindListeningAudio: mocks.bind }));
import { useImportFiles } from "./useImportFiles";
afterEach(() => { cleanup(); vi.clearAllMocks(); });
const files = [{ path: "/test-a.pdf", name: "test-a.pdf", sizeBytes: 1 }, { path: "/test-b.pdf", name: "test-b.pdf", sizeBytes: 1 }];
const decisions = Object.fromEntries(files.map((f, index) => [f.path, { modality: "listening" as const, audio: [{ partOrdinal: 1, path: `/audio-${index}.mp3`, name: `audio-${index}.mp3` }] }]));

it("binds each source's audio to the ID returned for that source", async () => {
  mocks.enqueue.mockResolvedValueOnce({ created: [{ itemId: "item-a", title: "A" }], rejected: [] })
    .mockResolvedValueOnce({ created: [{ itemId: "item-b", title: "B" }], rejected: [] });
  mocks.bind.mockResolvedValue({});
  const { result } = renderHook(() => useImportFiles(vi.fn()));
  await act(async () => { await result.current.importFiles(files, { decisions }); });
  expect(mocks.bind.mock.calls).toEqual([["item-a", 1, "/audio-0.mp3"], ["item-b", 1, "/audio-1.mp3"]]);
});

it("reports ambiguous multiple outputs without binding audio to the first item", async () => {
  mocks.enqueue.mockResolvedValueOnce({ created: [{ itemId: "item-a", title: "A" }, { itemId: "item-b", title: "B" }], rejected: [] });
  const { result } = renderHook(() => useImportFiles(vi.fn()));
  let rejected: unknown;
  await act(async () => { rejected = (await result.current.importFiles([files[0]], { decisions })).rejected; });
  expect(mocks.bind).not.toHaveBeenCalled();
  expect(rejected).toEqual([{ name: "test-a.pdf", reason: expect.stringContaining("音频尚未绑定") }]);
});
