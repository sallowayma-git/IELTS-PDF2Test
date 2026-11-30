/** Synthetic recognized draft -> real Tauri UI, persisted edits and student preview. */
import fs from "node:fs";
import path from "node:path";
import { assertBuildFresh, launchTauriAppCdp, repoRoot, sleep } from "./lib/tauri-cdp-harness.mjs";
import { seedReadingJob, waitForRows } from "./lib/paper-publish-steps.mjs";

const stamp = new Date().toISOString().replace(/[:.]/g, "-");
const runDir = path.join(repoRoot, "artifacts/e2e-cdp", `heading-layout-${stamp}`);
const exeArgument = process.argv.find(arg => arg.startsWith("--exe="))?.slice("--exe=".length);
const exePath = path.resolve(repoRoot, exeArgument ?? "src-tauri/target/debug/ielts-author-studio.exe");
const draft = JSON.parse(fs.readFileSync(path.join(repoRoot, "fixtures/golden/synthetic/ielts/early-approaches-authoring-v2.json"), "utf8"));
const text = (id, value) => ({ id, type: "text", text: value, sourceAnchors: [], provenanceStatus: "manual" });
const paragraph = (id, label) => ({ id, type: "paragraph", paragraphLabel: label, children: [text(`${id}-text`, `The complete source text of paragraph ${label} remains here.`)], sourceAnchors: [], provenanceStatus: "manual" });
draft.passage = { content: [paragraph("passage-a", "A"), paragraph("passage-b", "B")], paragraphMap: { A: "passage-a", B: "passage-b" }, sourceAnchors: [] };
const task = draft.taskGroups[0];
task.taskType = task.instructionSignature.taskType = "matching_headings";
task.instructions = [text("heading-instructions", "Questions 14–15. Choose the correct heading for paragraphs A and B.")];
task.optionBank.options = ["i", "ii", "iii"].map((label, index) => ({ optionId: `heading-${label}`, label, content: [text(`heading-${label}-text`, ["A chance discovery", "Tea around the world", "The art of tea"][index])], sourceAnchors: [] }));
const response = task.responseGroups[0];
Object.assign(response, { kind: "matching", assignment: "per_slot", scoringPolicy: "per_slot_binary", cardinality: { min: 1, max: 1, exact: 1 }, prompt: [text("old-prompt", "Paragraph A / Paragraph B"), text("extra-note", "There are more headings than paragraphs.")] });
for (const [index, slotId] of response.slotIds.entries()) {
  Object.assign(draft.answerSlots[slotId], { hostType: "passage_paragraph", hostNodeId: index ? "passage-b" : "passage-a", interaction: "dragdrop", constraints: { acceptedOptionLabels: ["i", "ii", "iii"] } });
  draft.answerKey[slotId] = { kind: "option", labels: [index ? "ii" : "i"], assignment: "per_slot" };
}
const seeded = seedReadingJob(path.join(runDir, "appdata/data"), "heading-layout", draft, stamp);
const report = { runDir, evidenceLevel: "synthetic recognized draft; real Tauri UI + Rust save/reload; no PDF import or NAS publication", assertions: [], screenshots: [], verdict: "failed" };
const testFormatting = process.argv.includes("--instruction-bold");
let session;
function check(name, ok, detail) {
  report.assertions.push({ name, ok: Boolean(ok), detail });
  console.log(`[heading-layout] ${ok ? "PASS" : "FAIL"} ${name}`);
  if (!ok) throw new Error(`${name}: ${JSON.stringify(detail)}`);
}
async function workspace() {
  const result = await session.invoke("get_workspace_item", { itemId: seeded.jobId });
  if (!result.ok) throw new Error(JSON.stringify(result));
  return result.value.ds;
}
async function open() {
  await session.evaluate(`location.hash=${JSON.stringify(`#/items/${seeded.jobId}`)}`);
  await session.waitFor(`!!document.querySelector('[data-answer-drop-slot="q14"]')`);
}
async function selectInstructionWord(word) {
  const points = await session.evaluate(`(() => {
    const spans=[...document.querySelectorAll('.v2-instruction .v2-text')];
    const span=spans.find(el=>el.textContent.includes(${JSON.stringify(word)}));
    span.scrollIntoView({block:'center'});
    const from=span.textContent.indexOf(${JSON.stringify(word)});
    const range=document.createRange(); range.setStart(span.firstChild,from); range.setEnd(span.firstChild,from+${word.length});
    const rect=range.getBoundingClientRect();
    return {a:{x:rect.left+1,y:rect.top+rect.height/2},b:{x:rect.right-1,y:rect.top+rect.height/2}};
  })()`);
  await session.cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", ...points.a });
  await session.cdp.send("Input.dispatchMouseEvent", { type: "mousePressed", ...points.a, button: "left", buttons: 1, clickCount: 1 });
  for (let step=1; step<=8; step++) {
    await session.cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", x:points.a.x+(points.b.x-points.a.x)*step/8,y:points.a.y,button:"left",buttons:1 });
    await sleep(40);
  }
  await session.cdp.send("Input.dispatchMouseEvent", { type: "mouseReleased", ...points.b, button:"left",buttons:0,clickCount:1 });
  report.selectionTrace ??= [];
  report.selectionTrace.push({points, ...await session.evaluate(`(() => { const s=window.getSelection();return {text:s?.toString(),startOffset:s?.anchorOffset,endOffset:s?.focusOffset}; })()`)});
  await session.waitFor(`!!document.querySelector('.instruction-format-toolbar')`);
  check("real-mouse-selects-exact-instruction-word", await session.evaluate(`window.getSelection().toString()`) === word);
}
async function instructionBoldFlow() {
  await selectInstructionWord("correct heading");
  await session.clickSelector('.instruction-format-toolbar button');
  await session.waitFor(`document.querySelector('.v2-instruction .is-bold')?.textContent === 'correct heading'`);
  await session.clickSelector('button[aria-label="撤销"]');
  await session.waitFor(`!document.querySelector('.v2-instruction .is-bold')`);
  await session.clickSelector('button[aria-label="重做"]');
  await session.waitFor(`document.querySelector('.v2-instruction .is-bold')?.textContent === 'correct heading'`);
  await session.clickSelector('[data-testid="workspace-save"]');
  await session.waitFor(`document.querySelector('[data-testid="workspace-save-state"]')?.classList.contains('saved') && document.querySelector('[data-testid="workspace-save"]')?.disabled === false`);
  const saved = await workspace();
  check("instruction-bold-persists-with-text-unchanged-after-undo-redo", saved.taskGroups[0].instructions.map(node=>node.text).join("") === task.instructions[0].text
    && saved.taskGroups[0].instructions.find(node=>node.text === "correct heading")?.marks?.includes("bold"), saved.taskGroups[0].instructions);
  report.screenshots.push(await session.screenshot("instruction-bold-author"));
}
async function layout(mode) {
  const state = await session.evaluate(`(() => {
    const root=document.querySelector('[data-testid="exam-canvas-v2-${mode}"]');
    return { targets: root.querySelectorAll('.v2-passage-content [data-answer-drop-slot]').length,
      rows: root.querySelectorAll('.v2-question-pane .v2-slot-question').length,
      prompt: root.querySelector('.v2-question-pane .v2-response-prompt')?.innerText,
      options: root.querySelectorAll('[data-option-pool-task] [data-option-label]').length,
      deleteInPassage: root.querySelectorAll('.v2-passage-content .v2-question-delete').length,
      texts: Array.from(root.querySelectorAll('[data-answer-drop-slot]'), el=>el.innerText) };
  })()`);
  check(`${mode}-passage-targets-without-duplicate-right-rows`, state.targets === 2 && state.rows === 0 && state.prompt === "There are more headings than paragraphs." && state.options === 3, state);
  return state;
}
try {
  report.build = assertBuildFresh({ exePath });
  session = await launchTauriAppCdp({ exePath, runDir, extraBrowserArgs: "" });
  report.browserArgs = session.browserArgs;
  await waitForRows(session, [seeded.jobId], 30000);
  await open();
  if (testFormatting) await instructionBoldFlow();
  const state = await layout("author");
  check("delete-controls-live-beside-the-passage-questions", state.deleteInPassage === 2, state);
  report.screenshots.push(await session.screenshot("author-heading-layout"));
  await session.clickSelector('[data-answer-drop-slot="q14"]');
  await session.waitFor(`document.querySelector('[data-answer-drop-slot="q14"]').innerText.includes('Drop heading here')`);
  const points = await session.evaluate(`(() => {
    const a=document.querySelector('[data-option-label="iii"]').getBoundingClientRect();
    const b=document.querySelector('[data-answer-drop-slot="q14"]').getBoundingClientRect();
    return { a: { x:a.x+a.width/2, y:a.y+a.height/2 }, b: { x:b.x+b.width/2, y:b.y+b.height/2 } };
  })()`);
  await session.cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", ...points.a });
  await session.cdp.send("Input.dispatchMouseEvent", { type: "mousePressed", ...points.a, button: "left", buttons: 1, clickCount: 1 });
  for (let step = 1; step <= 8; step++) {
    await session.cdp.send("Input.dispatchMouseEvent", { type: "mouseMoved", x: points.a.x + (points.b.x - points.a.x) * step / 8, y: points.a.y + (points.b.y - points.a.y) * step / 8, button: "left", buttons: 1 });
    await sleep(50);
  }
  await session.cdp.send("Input.dispatchMouseEvent", { type: "mouseReleased", ...points.b, button: "left", buttons: 0, clickCount: 1 });
  await session.clickSelector('[data-testid="workspace-save"]');
  await session.waitFor(`document.querySelector('[data-testid="workspace-save-state"]')?.classList.contains('saved') && document.querySelector('[data-testid="workspace-save"]')?.disabled === false`);
  const saved = await workspace();
  check("dragged-heading-saved-with-slots-hosts-and-other-answer-intact", saved.answerKey.q14.labels?.[0] === "iii" && saved.answerKey.q15.labels?.[0] === "ii" && Object.keys(saved.answerSlots).length === 2 && saved.answerSlots.q14.hostNodeId === "passage-a" && saved.answerSlots.q15.hostNodeId === "passage-b", saved.answerKey);
  await session.evaluate(`location.hash='#/library'`);
  await session.waitFor(`!!document.querySelector('[data-testid="library-page"]')`);
  await open();
  check("saved-heading-survives-reopen", (await workspace()).answerKey.q14.labels?.[0] === "iii");
  await session.clickSelector('[data-testid="workspace-mode-student"]');
  await session.waitFor(`!!document.querySelector('[data-testid="exam-canvas-v2-student"]')`);
  const student = await layout("student");
  if (testFormatting) {
    check("student-preview-preserves-partial-bold-without-author-toolbar", await session.evaluate(`document.querySelector('.v2-instruction .is-bold')?.textContent === 'correct heading' && !document.querySelector('[aria-label="题目说明格式"]')`));
    report.screenshots.push(await session.screenshot("instruction-bold-preview"));
  }
  check("student-preview-does-not-expose-answer-key-or-author-delete", student.deleteInPassage === 0 && student.texts.every(value => value.includes("Drop heading here")), student);
  report.screenshots.push(await session.screenshot("student-heading-layout"));
  if (testFormatting) {
    await session.clickSelector('[data-testid="workspace-mode-edit"]');
    await session.waitFor(`!!document.querySelector('[data-testid="exam-canvas-v2-author"]')`);
    await selectInstructionWord("correct heading");
    await session.clickSelector('.instruction-format-toolbar button[aria-label="取消加粗"]');
    await session.waitFor(`!document.querySelector('.v2-instruction .is-bold')`);
    await session.clickSelector('[data-testid="workspace-save"]');
    await session.waitFor(`document.querySelector('[data-testid="workspace-save-state"]')?.classList.contains('saved') && document.querySelector('[data-testid="workspace-save"]')?.disabled === false`);
    const cleared = await workspace();
    check("removing-bold-persists-without-deleting-text", cleared.taskGroups[0].instructions.every(node=>!node.marks?.includes("bold")) && cleared.taskGroups[0].instructions.map(node=>node.text).join("") === task.instructions[0].text);
    const leafId = cleared.taskGroups[0].instructions.find(node=>node.text === "correct heading").id;
    await session.clickSelector(`[data-editor-id="${leafId}"]`);
    await session.waitFor(`!!document.querySelector('.v2-instruction textarea')`);
    const selectAll = async () => {
      await session.cdp.send("Input.dispatchKeyEvent", { type:"keyDown",key:"a",code:"KeyA",windowsVirtualKeyCode:65,modifiers:2 });
      await session.cdp.send("Input.dispatchKeyEvent", { type:"keyUp",key:"a",code:"KeyA",windowsVirtualKeyCode:65,modifiers:2 });
    };
    await selectAll();
    await session.cdp.send("Input.insertText", { text:"correct title" });
    await selectAll();
    await session.waitFor(`document.querySelector('.instruction-inline-format button')?.disabled === false`);
    report.screenshots.push(await session.screenshot("instruction-inline-format"));
    await session.clickSelector('.instruction-inline-format button');
    await session.clickSelector('[data-testid="workspace-save"]');
    await session.waitFor(`document.querySelector('[data-testid="workspace-save-state"]')?.classList.contains('saved') && document.querySelector('[data-testid="workspace-save"]')?.disabled === false`);
    const edited = await workspace();
    check("inline-text-edit-and-selected-bold-save-together", edited.taskGroups[0].instructions.find(node=>node.text === "correct title")?.marks?.includes("bold")
      && edited.taskGroups[0].instructions.map(node=>node.text).join("") === task.instructions[0].text.replace("correct heading","correct title"), edited.taskGroups[0].instructions);
  }
  report.verdict = "passed";
} catch (error) {
  report.error = String(error.stack ?? error);
  if (session) report.failureState = await session.evaluate(`(() => { const s=window.getSelection(); return { selection:s?.toString(), start:s?.anchorNode?.parentElement?.outerHTML, end:s?.focusNode?.parentElement?.outerHTML, startOffset:s?.anchorOffset,endOffset:s?.focusOffset,formatToolbar:document.querySelector('[aria-label="题目说明格式"]')?.outerHTML,active:document.activeElement?.outerHTML,save:document.querySelector('[data-testid="workspace-save-message"]')?.innerText }; })()`).catch(() => null);
  if (session) report.screenshots.push(await session.screenshot("failure").catch(() => null));
  process.exitCode = 1;
} finally {
  if (session) await session.close();
  fs.mkdirSync(runDir, { recursive: true });
  fs.writeFileSync(path.join(runDir, "report.json"), JSON.stringify(report, null, 2));
  console.log(`[heading-layout] ${report.verdict}: ${path.join(runDir, "report.json")}`);
  if (report.error) console.error(report.error);
}
