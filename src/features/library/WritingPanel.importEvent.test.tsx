// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { WritingJob } from "../../types";
const mocks=vi.hoisted(()=>({jobs:[] as WritingJob[],list:vi.fn(),update:vi.fn(),listener:undefined as undefined|(()=>void)}));
vi.mock("../../api/desktopDialogs",()=>({chooseExportDirectory:vi.fn(),listenForFileDrops:vi.fn(async()=>()=>{})}));
vi.mock("../../api/tauriCommands",()=>({listWritingJobs:mocks.list,updateWritingJob:mocks.update,createWritingJob:vi.fn(),deleteWritingJob:vi.fn(),exportWritingLibrary:vi.fn(),command:vi.fn(async()=>null)}));
vi.mock("@tauri-apps/api/event",()=>({listen:vi.fn(async(_event,handler)=>{mocks.listener=handler;return()=>{};})}));
import { WritingPanel } from "./WritingPanel";
function job(id:string):WritingJob{return {jobId:id,title:id,examId:id,taskType:"task2",promptText:"Original task prompt",suggestedWordCount:250,status:"Draft",createdAt:"2026-12-01",updatedAt:"2026-12-01"};}
beforeEach(()=>{
 vi.clearAllMocks();mocks.listener=undefined;mocks.jobs=[job("manual-task")];
 (window as Window & {__TAURI_INTERNALS__?:unknown}).__TAURI_INTERNALS__={};
 mocks.list.mockImplementation(async()=>mocks.jobs.map(j=>({...j})));
 mocks.update.mockImplementation(async(id,patch)=>{mocks.jobs=mocks.jobs.map(j=>j.jobId===id?{...j,...patch}:j);return mocks.jobs.find(j=>j.jobId===id);});
});
afterEach(()=>{cleanup();delete (window as Window & {__TAURI_INTERNALS__?:unknown}).__TAURI_INTERNALS__;});
it("a completed mixed import never overwrites unsaved manual writing edits",async()=>{
 render(<WritingPanel refresh={vi.fn()}/>);await screen.findByDisplayValue("Original task prompt");
 fireEvent.change(screen.getByRole("textbox",{name:"题目内容"}),{target:{value:"Unsaved manual edits"}});
 mocks.jobs.push(job("new-ai-task"));await waitFor(()=>expect(mocks.listener).toBeTypeOf("function"));
 act(()=>mocks.listener!());
 expect((screen.getByRole("textbox",{name:"题目内容"}) as HTMLTextAreaElement).value).toBe("Unsaved manual edits");
 expect(screen.getByText("新的导入已完成，保存当前题目后列表将更新。")).toBeTruthy();
 expect(mocks.list).toHaveBeenCalledTimes(1);
 fireEvent.click(screen.getByRole("button",{name:"保存"}));
 await waitFor(()=>expect(screen.getByTestId("writing-job-table").querySelectorAll("button")).toHaveLength(2));
 expect((screen.getByRole("textbox",{name:"题目内容"}) as HTMLTextAreaElement).value).toBe("Unsaved manual edits");
});
it("refreshes a clean writing list when mixed import finishes, keeping the selected task",async()=>{
 render(<WritingPanel refresh={vi.fn()}/>);await screen.findByDisplayValue("Original task prompt");
 mocks.jobs.unshift(job("new-ai-task"));await waitFor(()=>expect(mocks.listener).toBeTypeOf("function"));
 act(()=>mocks.listener!());
 await waitFor(()=>expect(screen.getByTestId("writing-job-table").querySelectorAll("button")).toHaveLength(2));
 expect((screen.getByRole("textbox",{name:"题目编号"}) as HTMLInputElement).value).toBe("manual-task");
});
