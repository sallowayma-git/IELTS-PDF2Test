// Real Tauri UI + Rust gateway + persisted imports; inference is a controlled
// HTTP service, so this verifies integration rather than recognition accuracy.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import http from 'node:http';
import { DatabaseSync } from 'node:sqlite';
import { assertBuildFresh, launchTauriAppCdp, repoRoot, sleep } from './lib/tauri-cdp-harness.mjs';

const runDir = path.join(repoRoot, 'artifacts/e2e-cdp', `dual-protocol-${new Date().toISOString().replace(/[:.]/g, '-')}`);
const exePath = path.join(repoRoot, 'src-tauri/target/debug/ielts-author-studio.exe');
const report = { controlledModel: true, evidenceLevel: 'real-tauri-ui-and-backend', diagnosticRun: false, cases: [], requests: [] };
fs.mkdirSync(path.join(runDir, 'pdfs'), { recursive: true });
let session;
let responseMode = 'sse';
const paragraph = (id, text) => ({ type: 'paragraph', id, children: [{ type: 'text', id: `${id}-text`, text }] });
const document = {
  meta: { title: 'Dual protocol reading', language: 'en', category: 'P1' },
  passage: { content: [paragraph('passage-A', 'This reading passage describes scientific discoveries and their lasting effects on everyday life.')], paragraphMap: {} },
  taskGroups: [{ taskId: 'group-1', taskType: 'true_false_not_given', displayRange: { kind: 'range', start: 1, end: 1 },
    instructions: [paragraph('instruction', 'Questions 1 Do the following statements agree with the passage? Write TRUE FALSE NOT GIVEN.')],
    responseGroups: [{ responseGroupId: 'group-1-r1', kind: 'choice', slotIds: ['q1'], prompt: [paragraph('prompt', 'The passage describes a scientific discovery.')] }] }],
  answerSlots: { q1: { slotId: 'q1', questionNumber: 1, displayLabel: '1', hostType: 'prompt', hostNodeId: 'prompt', interaction: 'radio', participation: 'scoring', confidence: 1 } },
  answerKey: { q1: { kind: 'option', labels: ['TRUE'], assignment: 'per_slot' } }, warnings: []
};
const suggestion = { kind: 'short_answer', confidence: 0.5, patch: [], questions: [], warnings: [], evidence: { sourceBlockIds: [], quotes: [] } };
const server = http.createServer(async (req, res) => {
  try {
    let raw = ''; for await (const chunk of req) raw += chunk;
    const body = JSON.parse(raw);
    const responses = req.url === '/v1/responses';
    assert(responses || req.url === '/v1/chat/completions');
    if (responses) { assert.equal(body.store, false); assert.equal(body.text.format.type, 'json_object'); assert(!body.messages); }
    const messages = responses ? body.input : body.messages;
    const content = messages.flatMap(m => typeof m.content === 'string' ? [{ text: m.content }] : m.content);
    const text = content.map(p => p.text ?? '').join('\n');
    const test = text.includes('Task: test_profile.');
    const images = content.filter(p => p.type === 'input_image' || p.type === 'image_url').length;
    report.requests.push({ endpoint: req.url, images, test, responseMode });
    const output = test ? suggestion : { documents: [{ sourcePages: [1], answerPages: [], document }], warnings: [] };
    if (!responses) {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ choices: [{ message: { content: JSON.stringify(output) }, finish_reason: 'stop' }], usage: { prompt_tokens: 100, completion_tokens: 30, total_tokens: 130 } }));
      return;
    }
    const response = { status: 'completed', output: [{ type: 'reasoning', summary: [] }, { type: 'message', content: [{ type: 'output_text', text: JSON.stringify(output) }] }], usage: { input_tokens: 100, output_tokens: 30, total_tokens: 130, input_tokens_details: { cached_tokens: 40 } } };
    if (responseMode === 'json') { res.writeHead(200, { 'content-type': 'application/json' }); res.end(JSON.stringify(response)); return; }
    res.writeHead(200, { 'content-type': 'text/event-stream' });
    const event = `data: ${JSON.stringify({ type: responseMode === 'interrupted' ? 'response.output_text.delta' : 'response.completed', delta: '{}', response })}\r\n\r\n`;
    // Split an event over transport chunks to exercise real body collection.
    res.write(event.slice(0, 27)); await sleep(25); res.end(event.slice(27));
  } catch (error) { res.writeHead(500); res.end(JSON.stringify({ error: String(error) })); }
});
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
const base = `http://127.0.0.1:${server.address().port}/v1`;
async function invoke(name, args = {}) { const r = await session.invoke(name, args); assert(r.ok, `${name}: ${r.error}`); return r.value; }
async function input(selector, value) {
  await session.evaluate(`(() => { const e=document.querySelector(${JSON.stringify(selector)}); const proto=e.tagName==='SELECT'?HTMLSelectElement.prototype:HTMLInputElement.prototype; Object.getOwnPropertyDescriptor(proto,'value').set.call(e,${JSON.stringify(value)}); e.dispatchEvent(new Event('input',{bubbles:true}));e.dispatchEvent(new Event('change',{bubbles:true})); })()`);
}

try {
  report.build = assertBuildFresh({ exePath });
  for (const protocol of ['chat_completions', 'responses']) for (const scan of [false, true]) {
    const caseDir = path.join(runDir, `${protocol}-${scan ? 'scan' : 'text'}`);
    const source = path.join(repoRoot, 'fixtures/parser', scan ? 'image-only-reading.pdf' : 'complex-reading.pdf');
    session = await launchTauriAppCdp({ exePath, runDir: caseDir, extraBrowserArgs: '', appEnv: { PDF2TEST_AUTOMATION_SOURCE_FILES: source, EPIC8_PDFIUM_LIB: path.join(repoRoot, 'src-tauri/lib/pdfium-windows/pdfium.dll') } });
    // Each case is isolated, including native SQLite, staged PDFs and profiles.
    const caseData = path.join(caseDir, 'appdata/data');
    await session.waitFor(`!!document.querySelector('[data-testid="nav-settings"]')`, { timeoutMs: 30000 });
    await session.clickSelector('[data-testid="nav-settings"]');
    await session.waitFor(`!!document.querySelector('[data-testid="settings-base-url"]')`);
    await input('[data-testid="settings-base-url"]', base);
    await input('[data-testid="settings-model"]', 'controlled-model');
    await input('[data-testid="settings-api-key"]', 'synthetic-test-key');
    await input('[data-testid="settings-protocol"]', protocol);
    await session.clickSelector('[data-testid="settings-save-test"]');
    await session.waitFor(`document.querySelector('[data-testid="settings-test-result"]')?.textContent.includes('连接正常')`, { timeoutMs: 20000 });
    await session.waitFor(`!document.querySelector('[data-testid="settings-save-test"]').disabled && document.querySelector('[data-testid="settings-cloud-enabled"]').checked`, { timeoutMs: 10000 });
    const profiles = await invoke('list_llm_profiles'); const profile = profiles.find(p => p.enabled && p.profileId !== 'profile-local-placeholder');
    assert.equal(profile.protocol, protocol);
    const firstRequest = report.requests.length;
    await session.clickSelector('[data-testid="nav-library"]');
    await session.waitFor(`!!document.querySelector('[data-testid="library-import"]')`);
    await session.clickSelector('[data-testid="library-import"]');
    await session.waitFor(`!!document.querySelector('[data-testid="import-pick-files"]')`);
    await session.clickSelectorWhenStable('[data-testid="import-pick-files"]');
    await session.waitFor(`document.querySelectorAll('[data-testid="import-picked-files"] li').length===1`);
    await session.clickSelector('[data-testid="import-start"]');
    let imported;
    const deadline = Date.now() + 90000;
    while (Date.now() < deadline) {
      const file = path.join(caseData, 'authoring_hub.db');
      if (fs.existsSync(file)) {
        const db = new DatabaseSync(file, { readOnly: true });
        try {
          db.exec('PRAGMA busy_timeout=5000');
          const jobs = db.prepare('SELECT id,stage,last_error_code,lease_owner FROM processing_jobs_v2').all();
          if (jobs.some(j => j.stage === 'failed')) throw new Error(JSON.stringify(jobs));
          if (jobs.length && jobs.every(j => j.stage === 'ready_for_review' && !j.lease_owner)) {
            imported = db.prepare('SELECT id,canonical_ds_json FROM library_items_v2').get(); break;
          }
        } finally { db.close(); }
      }
      await sleep(300);
    }
    assert(imported, 'persisted imported item');
    const ds = JSON.parse(imported.canonical_ds_json); assert.equal(ds.audit.source, 'cloud_direct');
    assert.deepEqual(ds.answerKey.q1.labels, ['TRUE']);
    const requests = report.requests.slice(firstRequest); assert(requests.some(r => !r.test));
    if (scan) assert(requests.some(r => r.images > 0), 'scan must reach the native gateway as image input');
    await session.waitFor(`!!document.querySelector('[data-item-id="${imported.id}"]')`, { timeoutMs: 20000 });
    await session.clickSelector(`[data-item-id="${imported.id}"] .library-row-main`);
    await session.waitFor(`!!document.querySelector('[data-testid="workspace-title"]')`, { timeoutMs: 20000 });
    const workspace = await invoke('get_workspace_item', { itemId: imported.id }); assert.equal(workspace.ds.audit.source, 'cloud_direct');
    await session.clickSelector('[data-testid="workspace-mode-student"]');
    await session.waitFor(`!!document.querySelector('.v2-passage-pane')`, { timeoutMs: 15000 });
    assert((await session.evaluate(`document.querySelector('.v2-passage-pane').innerText`)).includes('scientific discoveries'));
    await session.cdp.send('Page.reload');
    await session.waitFor(`!!document.querySelector('[data-testid="workspace-title"]')`, { timeoutMs: 20000 });
    assert.deepEqual((await invoke('get_workspace_item', { itemId: imported.id })).ds.answerKey.q1.labels, ['TRUE']);
    const calls = fs.readFileSync(path.join(caseData, 'jobs', imported.id, 'llm-calls.jsonl'), 'utf8').trim().split(/\r?\n/).map(JSON.parse);
    assert(calls.some(c => c.ok && c.prompt_tokens === 100 && c.completion_tokens === 30));
    if (protocol === 'responses') {
      responseMode = 'json'; assert((await invoke('test_llm_profile', { profileId: profile.profileId })).ok);
      responseMode = 'interrupted'; assert.equal((await invoke('test_llm_profile', { profileId: profile.profileId })).ok, false);
      responseMode = 'sse';
    }
    report.cases.push({ protocol, scan, itemId: imported.id, requests, usage: calls.map(c => ({ ok: c.ok, input: c.prompt_tokens, output: c.completion_tokens })), screenshot: await session.screenshot('import-preview-reopened'), passed: true });
    await invoke('delete_llm_profile', { profileId: profile.profileId });
    await session.close(); session = null;
  }
  report.verdict = 'passed';
} catch (error) { report.verdict = 'failed'; report.error = String(error); process.exitCode = 1; if (session) report.screenshot = await session.screenshot('failure').catch(() => null); }
finally { if (session) report.appOutput = (await session.close()).appOutput; await new Promise(resolve => server.close(resolve)); fs.writeFileSync(path.join(runDir, 'report.json'), JSON.stringify(report, null, 2)); console.log(path.join(runDir, 'report.json')); }
