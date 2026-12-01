// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const mocks=vi.hoisted(()=>({list:vi.fn(),update:vi.fn(),go:vi.fn()}));
vi.mock("../../api/tauriCommands",()=>({listWritingJobs:mocks.list,updateWritingJob:mocks.update,createWritingJob:vi.fn(),deleteWritingJob:vi.fn(),exportWritingLibrary:vi.fn(),command:vi.fn(async()=>null)}));
vi.mock("../../api/desktopDialogs",()=>({chooseExportDirectory:vi.fn(),listenForFileDrops:vi.fn(async()=>()=>{})}));
vi.mock("../../app/router",()=>({go:mocks.go,writingWorkspacePath:(id:string)=>`/writing-items/${id}`}));
import { WritingLibraryPanel } from "./WritingLibraryPanel";
import { WritingPanel } from "./WritingPanel";
const task=(id:string,type:"task1"|"task2",title:string)=>({jobId:id,title,taskType:type,examId:id,promptText:`Saved prompt ${id}`,suggestedWordCount:type==="task1"?150:250,status:"Draft",createdAt:"2026-12-01",updatedAt:"2026-12-01"});
beforeEach(()=>{vi.clearAllMocks();mocks.list.mockResolvedValue([task("w1","task1","城市交通图表"),task("w2","task2","教育议论文")]);mocks.update.mockImplementation(async(id,patch)=>({...task(id,"task1","城市交通图表"),...patch}));});
afterEach(cleanup);
it("shows persisted records and a read-only preview, without creation or upload controls",async()=>{
 render(<WritingLibraryPanel/>);await screen.findByRole("button",{name:"预览 城市交通图表"});
 expect(screen.getByText("Saved prompt w1")).toBeTruthy();expect(screen.queryByRole("textbox",{name:"题目内容"})).toBeNull();
 expect(screen.queryByRole("button",{name:"新建写作任务"})).toBeNull();expect(screen.queryByTestId("writing-image-input")).toBeNull();
 fireEvent.click(screen.getByRole("button",{name:"预览 教育议论文"}));expect(screen.getByText("Saved prompt w2")).toBeTruthy();
 fireEvent.click(within(screen.getByTestId("writing-library-table")).getAllByRole("button",{name:"编辑"})[1]);
 expect(mocks.go).toHaveBeenCalledWith("/writing-items/w2");expect(mocks.update).not.toHaveBeenCalled();
});
it("searches saved questions and filters by Task without changing any stored record",async()=>{
 render(<WritingLibraryPanel/>);await screen.findByText("Saved prompt w1");
 fireEvent.click(screen.getByRole("button",{name:"Task 2"}));
 expect(screen.queryByRole("button",{name:"预览 城市交通图表"})).toBeNull();
 expect(screen.getByRole("button",{name:"预览 教育议论文"})).toBeTruthy();
 fireEvent.change(screen.getByRole("searchbox",{name:"搜索写作题目"}),{target:{value:"no-result"}});
 expect(screen.getByText("没有符合筛选条件的写作题目。")).toBeTruthy();expect(mocks.update).not.toHaveBeenCalled();
});
it("existing writing opens in a dedicated editor without a creation form or catalog list",async()=>{
 render(<WritingPanel mode="editor" initialJobId="w1" refresh={vi.fn()}/>);
 await screen.findByDisplayValue("Saved prompt w1");expect(screen.queryByRole("button",{name:"新建写作任务"})).toBeNull();
 expect(screen.queryByTestId("writing-job-table")).toBeNull();expect(screen.queryByTestId("writing-library-table")).toBeNull();
 fireEvent.change(screen.getByRole("textbox",{name:"题目内容"}),{target:{value:"Updated saved task"}});
 fireEvent.click(screen.getByRole("button",{name:"保存"}));await waitFor(()=>expect(mocks.update).toHaveBeenCalledWith("w1",expect.objectContaining({promptText:"Updated saved task"})));
});
