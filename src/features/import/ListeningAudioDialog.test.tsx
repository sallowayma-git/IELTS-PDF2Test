// @vitest-environment jsdom
// Real dialog interactions with mocked desktop IPC and an advisory PDF preview.
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const mocks = vi.hoisted(() => ({ pick: vi.fn(), probe: vi.fn(), preview: vi.fn() }));
vi.mock("../../api/desktopDialogs", () => ({
  chooseAudioFiles: mocks.pick, chooseAudioFolder: vi.fn(async () => null), chooseAnswerFiles: vi.fn(async () => []),
  listenForFileDrops: vi.fn(async () => () => {})
}));
vi.mock("../../api/listeningAudioClient", () => ({ probeListeningAudioFiles: mocks.probe, listListeningAudioFolder: vi.fn() }));
vi.mock("../../api/processingClient", () => ({ planListeningParts: mocks.preview, formatPageRanges: (pages: number[]) => pages.join("、") }));
import { ListeningAudioDialog } from "./ListeningAudioDialog";
beforeEach(() => { vi.clearAllMocks(); mocks.preview.mockResolvedValue(undefined); mocks.probe.mockResolvedValue([]); });
afterEach(cleanup);
function open(onDecide = vi.fn()) {
  render(<ListeningAudioDialog paperName="one-test.pdf" paperPath="/one-test.pdf" cues={[]} explicitListening onCancel={vi.fn()} onDecide={onDecide} />);
  return onDecide;
}
it("allows importing with no audio while Part inspection is still pending", async () => {
  mocks.preview.mockReturnValue(new Promise(() => {}));
  const onDecide = open();
  fireEvent.click(screen.getByTestId("listening-confirm"));
  expect(onDecide).toHaveBeenCalledWith({ modality: "listening", audio: [], answerFiles: [] });
  expect(screen.getByTestId("listening-skip-part-check")).toBeTruthy();
  expect(screen.getByTestId("listening-audio-later")).toBeTruthy();
});
it("binds four shuffled filename Parts to their actual ordinals", async () => {
  mocks.pick.mockResolvedValue(["/x/Z_Part4.mp3", "/x/B_Section2.mp3", "/x/A_Part3.mp3", "/x/C_S1.mp3"]);
  const onDecide = open();
  fireEvent.click(screen.getByTestId("listening-audio-pick-files"));
  await screen.findByText("Z_Part4.mp3");
  fireEvent.click(screen.getByTestId("listening-confirm"));
  expect(onDecide.mock.calls[0][0].audio.map((a: { partOrdinal: number; name: string }) => [a.partOrdinal, a.name])).toEqual([
    [1, "C_S1.mp3"], [2, "B_Section2.mp3"], [3, "A_Part3.mp3"], [4, "Z_Part4.mp3"]
  ]);
});
it("allows manual assignment and skipping when filenames and audio checks are uncertain", async () => {
  mocks.pick.mockResolvedValue(["/a/unknown.mp3", "/a/recording.mp3"]);
  mocks.probe.mockRejectedValue(new Error("probe unavailable"));
  const onDecide = open();
  fireEvent.click(screen.getByTestId("listening-audio-pick-files"));
  await screen.findByText(/音频检查暂未完成/);
  fireEvent.change(screen.getByRole("combobox", { name: "unknown.mp3 对应的 Part" }), { target: { value: "4" } });
  fireEvent.click(screen.getByTestId("listening-skip-audio-check"));
  fireEvent.click(screen.getByTestId("listening-confirm"));
  expect(onDecide.mock.calls[0][0].audio).toContainEqual({ partOrdinal: 4, path: "/a/unknown.mp3", name: "unknown.mp3" });
});
it("shows PDF Parts 2–4 and never invents a missing Part 1", async () => {
  mocks.preview.mockResolvedValue({ segments: [2, 3, 4].map((part) => ({ passage: part, label: `Part ${part}`, pages: [part], questionRange: [(part - 1) * 10 + 1, part * 10] })), warnings: [] });
  open();
  await screen.findByText("Part 4");
  expect(screen.getByTestId("listening-part-preview").textContent).toContain("题 31–40");
  expect(screen.queryByText("Part 1", { exact: true })).toBeNull();
});
it("ignores a late PDF inspection after skipping it", async () => {
  let finish!: (result: unknown) => void;
  mocks.preview.mockReturnValue(new Promise((resolve) => { finish = resolve; }));
  open();
  fireEvent.click(screen.getByTestId("listening-skip-part-check"));
  finish({ segments: [{ label: "Part 4", passage: 4, pages: [1] }], warnings: [] });
  await waitFor(() => expect(screen.getByTestId("listening-part-preview").textContent).toContain("已跳过"));
  expect(screen.queryByText("Part 4", { exact: true })).toBeNull();
});
