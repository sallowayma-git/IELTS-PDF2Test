// @vitest-environment jsdom
import { expect, it } from "vitest";
import { parseSubjectPages, planMixedImport, commitMixedImport } from "./mixedImportClient";
it("parses inclusive page ranges and rejects invalid ranges without clamping away pages",()=>{
 expect(parseSubjectPages("1-4, 7、9",9)).toEqual([1,2,3,4,7,9]);
 expect(parseSubjectPages("0-4",9)).toBeUndefined();expect(parseSubjectPages("7-11",9)).toBeUndefined();expect(parseSubjectPages("4-1",9)).toBeUndefined();
});
it("browser preview never invents PDF classifications or successful backend imports",async()=>{
 const result=await planMixedImport({files:[{path:"mixed.pdf",name:"mixed.pdf",sizeBytes:1}],cloudEnabled:true,cloudTokenBudget:300000});
 expect(result.plans[0].sections[0].modality).toBe("unknown");expect(result.plans[0].pageCount).toBe(0);
 const imported=await commitMixedImport(result.plans,true);expect(imported.created).toEqual([]);expect(imported.warnings.join("")).toContain("前端预览");
});
