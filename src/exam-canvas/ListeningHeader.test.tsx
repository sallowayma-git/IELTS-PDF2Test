// @vitest-environment jsdom
import {afterEach, describe, expect, it, vi} from "vitest";
import {cleanup, fireEvent, render, screen, waitFor} from "@testing-library/react";
import {ListeningHeader} from "./ListeningHeader";
import {chooseAudioFiles} from "../api/desktopDialogs";
import {bindListeningAudio} from "../api/listeningAudioClient";
vi.mock("../api/desktopDialogs", () => ({chooseAudioFiles: vi.fn()}));
vi.mock("../api/listeningAudioClient", () => ({bindListeningAudio: vi.fn(async () => ({})), managedAudioUrl: vi.fn()}));
afterEach(() => {cleanup(); vi.clearAllMocks();});
describe("partial listening audio binding in product header", () => {
  it("binds first upload to the actual printed parts instead of array offsets", async () => {
    vi.mocked(chooseAudioFiles).mockResolvedValue(["/audio/part4.mp3", "/audio/part3.mp3"]);
    const changed=vi.fn();
    render(<ListeningHeader itemId="partial" mode="author" selectedPart={3} parts={[
      {ordinal:3,label:"SECTION 3",taskIds:["g3"]}, {ordinal:4,label:"SECTION 4",taskIds:["g4"]}
    ]} onAudioChanged={changed}/>);
    fireEvent.click(screen.getByRole("button",{name:"添加音频"}));
    await waitFor(() => expect(changed).toHaveBeenCalledOnce());
    expect(vi.mocked(bindListeningAudio).mock.calls).toEqual([
      ["partial",3,"/audio/part3.mp3"], ["partial",4,"/audio/part4.mp3"]
    ]);
  });
});
