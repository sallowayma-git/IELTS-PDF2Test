// @vitest-environment jsdom
// Real UI, mocked native commands. Does not claim real PDF or live AI evidence.
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
const mocks=vi.hoisted(()=>({pick:vi.fn(),folder:vi.fn(),plan:vi.fn(),commit:vi.fn()}));
vi.mock("../../api/desktopDialogs",()=>({chooseSourceFiles:mocks.pick,choosePdfFolderSources:mocks.folder}));
vi.mock("../../api/tauriCommands",()=>({listLlmProfiles:vi.fn(async()=>[{profileId:"cloud",enabled:true}])}));
vi.mock("../../api/mixedImportClient",async(original)=>({...await original<typeof import("../../api/mixedImportClient")>(),planMixedImport:mocks.plan,commitMixedImport:mocks.commit}));
import { MixedImportPanel } from "./MixedImportPanel";
const file={path:"/exam/mixed.pdf",name:"mixed.pdf",sizeBytes:10};
const plan={planId:"plan-1",sourceName:file.name,pageCount:9,warnings:[],cloudEnabled:true,cloudProfileId:"cloud",cloudTokenBudget:300000,sections:[
 {id:"section-1",modality:"listening",pages:[1,2,3,4],label:"听力"},{id:"section-2",modality:"reading",pages:[5,6,7],label:"阅读"},{id:"section-3",modality:"writing",pages:[8,9],label:"写作"}
]};
beforeEach(()=>{vi.clearAllMocks();mocks.pick.mockResolvedValue([file]);mocks.folder.mockResolvedValue([file,{...file,path:"/exam/sub/second.pdf",name:"second.pdf"}]);mocks.plan.mockResolvedValue({plans:[plan],rejected:[]});mocks.commit.mockResolvedValue({created:[{itemId:"listening-one",title:"整套听力",modality:"listening"}],warnings:[],rejected:[]});});
afterEach(cleanup);
async function pickAndPlan(){fireEvent.click(screen.getByRole("button",{name:"选择整卷 PDF"}));await screen.findByText(file.name);fireEvent.click(screen.getByRole("button",{name:"识别科目并预览粗切"}));await screen.findByRole("combobox",{name:"mixed.pdf 片段 1 科目"});}
it("previews coarse subject routing, keeps four listening Parts together, and allows correcting a subject",async()=>{
 const changed=vi.fn();render(<MixedImportPanel onImported={changed}/>);await pickAndPlan();
 expect((screen.getByRole("combobox",{name:"mixed.pdf 片段 1 科目"}) as HTMLSelectElement).value).toBe("listening");
 expect((screen.getByRole("textbox",{name:"mixed.pdf 片段 1 页码"}) as HTMLInputElement).value).toBe("1, 2, 3, 4");
 fireEvent.change(screen.getByRole("combobox",{name:"mixed.pdf 片段 3 科目"}),{target:{value:"unknown"}});
 fireEvent.click(screen.getByRole("button",{name:"按当前分类导入"}));
 await waitFor(()=>expect(changed).toHaveBeenCalledTimes(1));
 expect(mocks.commit.mock.calls[0][0][0].sections[2].modality).toBe("unknown");
 expect(mocks.commit.mock.calls[0][0][0].sections[0].pages).toEqual([1,2,3,4]);
});
it("folder selection sends every PDF for classification",async()=>{
 render(<MixedImportPanel onImported={vi.fn()}/>);fireEvent.click(screen.getByRole("button",{name:"选择 PDF 文件夹"}));await screen.findByText("second.pdf");
 fireEvent.click(screen.getByRole("button",{name:"识别科目并预览粗切"}));await waitFor(()=>expect(mocks.plan).toHaveBeenCalled());
 expect(mocks.plan.mock.calls[0][0].files).toHaveLength(2);
});
it("skipping the coarse AI request keeps a usable plan and ignores its late result",async()=>{
 let finish!:(value:unknown)=>void;mocks.plan.mockImplementationOnce(()=>new Promise(resolve=>{finish=resolve;})).mockResolvedValueOnce({plans:[{...plan,sections:[{id:"whole",modality:"unknown",pages:[1,2,3,4,5,6,7,8,9],label:"待分类"}]}],rejected:[]});
 render(<MixedImportPanel onImported={vi.fn()}/>);fireEvent.click(screen.getByRole("button",{name:"选择整卷 PDF"}));await screen.findByText(file.name);fireEvent.click(screen.getByRole("button",{name:"识别科目并预览粗切"}));
 await waitFor(()=>expect(mocks.plan).toHaveBeenCalledTimes(1));fireEvent.click(screen.getByRole("button",{name:"跳过粗切检查，整份保留待分类"}));
 await screen.findByRole("combobox",{name:"mixed.pdf 片段 1 科目"});finish({plans:[plan],rejected:[]});
 await waitFor(()=>expect((screen.getByRole("combobox",{name:"mixed.pdf 片段 1 科目"}) as HTMLSelectElement).value).toBe("unknown"));
 expect(mocks.plan.mock.calls[1][0].skipClassification).toBe(true);
 expect((screen.getByRole("button",{name:"按当前分类导入"}) as HTMLButtonElement).disabled).toBe(false);
});
it("skipping AI boundary classification still enables the selected AI for downstream recognition",async()=>{
 render(<MixedImportPanel onImported={vi.fn()}/>);await waitFor(()=>expect(screen.queryByText(/尚未连接可用 AI/)).toBeNull());
 expect((screen.getByRole("checkbox",{name:"仅在本地无法判断时使用 AI（可选）"}) as HTMLInputElement).checked).toBe(false);await pickAndPlan();
 expect(mocks.plan.mock.calls[0][0]).toMatchObject({classifyWithAi:false,cloudEnabled:true});
});
