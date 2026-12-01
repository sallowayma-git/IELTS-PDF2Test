// @vitest-environment jsdom
// Component-level interaction evidence; native file commands are mocked.
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { WritingImageInput } from "./WritingImageInput";
const mocks = vi.hoisted(() => ({ command: vi.fn(), drop: undefined as undefined | ((paths: string[]) => void) }));
vi.mock("../../api/tauriCommands", () => ({ command: mocks.command }));
vi.mock("../../api/desktopDialogs", () => ({ listenForFileDrops: vi.fn(async (handlers) => { mocks.drop = handlers.onDrop; return () => {}; }) }));
afterEach(() => { cleanup(); vi.clearAllMocks(); });
const file = () => new File([new Uint8Array([137, 80, 78, 71])], "chart.png", { type: "image/png" });

it.each(["upload", "drop", "paste"])("reads a Task 1 image via %s", async (action) => {
  const onChange = vi.fn();
  const { container } = render(<WritingImageInput onChange={onChange} disabled={false} />);
  const zone = screen.getByTestId("writing-image-input").querySelector(".audio-drop-zone")!;
  if (action === "upload") fireEvent.change(container.querySelector('input[type="file"]')!, { target: { files: [file()] } });
  if (action === "drop") fireEvent.drop(zone, { dataTransfer: { files: [file()] } });
  if (action === "paste") fireEvent.paste(zone, { clipboardData: { files: [file()] } });
  await waitFor(() => expect(onChange).toHaveBeenCalledWith(expect.stringMatching(/^data:image\/png;base64,/)));
});

it("keeps the current image when an invalid file is dropped", () => {
  const onChange = vi.fn();
  render(<WritingImageInput value="data:image/png;base64,old" onChange={onChange} disabled={false} />);
  fireEvent.drop(screen.getByTestId("writing-image-input").querySelector(".audio-drop-zone")!, { dataTransfer: { files: [new File(["text"], "notes.txt", { type: "text/plain" })] } });
  expect(screen.getByRole("alert").textContent).toContain("PNG");
  expect(onChange).not.toHaveBeenCalled();
});

it("uses the native path reader for a desktop drop", async () => {
  const onChange = vi.fn();
  mocks.command.mockResolvedValue("data:image/png;base64,new");
  render(<WritingImageInput onChange={onChange} disabled={false} />);
  await waitFor(() => expect(mocks.drop).toBeTypeOf("function"));
  mocks.drop!(["/tmp/chart.png"]);
  await waitFor(() => expect(onChange).toHaveBeenCalledWith("data:image/png;base64,new"));
  expect(mocks.command).toHaveBeenCalledWith("read_writing_image", { path: "/tmp/chart.png" });
});


it("does not attach native drops to a hidden writing panel", async () => {
  const onChange = vi.fn();
  render(<section hidden><WritingImageInput onChange={onChange} disabled={false} /></section>);
  await waitFor(() => expect(mocks.drop).toBeTypeOf("function"));
  mocks.drop!(["/tmp/chart.png"]);
  expect(mocks.command).not.toHaveBeenCalled();
  expect(onChange).not.toHaveBeenCalled();
});
