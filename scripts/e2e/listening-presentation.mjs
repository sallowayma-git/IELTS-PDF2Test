// Real product canvas and CSS in Chrome. Synthetic draft; no Tauri IPC/media/model acceptance.
import fs from 'node:fs';
import path from 'node:path';
import {ensureVite,launchChrome,createPage,evaluate,navigate,screenshot,setViewport,waitFor,repoRoot} from '../lib/cdp.mjs';
const vite=await ensureVite(); const chrome=await launchChrome(); let cdp;
const out=path.join(repoRoot,'output/playwright/listening-presentation');
const run=(fn,arg)=>evaluate(cdp,'('+fn.toString()+')('+JSON.stringify(arg)+')');
const assert=(ok,message)=>{if(!ok)throw new Error(message);};
try{
 ({cdp}=await createPage(chrome.port));await setViewport(cdp,{width:1440,height:960});
 await navigate(cdp,'http://127.0.0.1:1420/scripts/e2e/fixtures/listening-presentation.html');
 await waitFor('listening canvas',()=>run(()=>!!document.querySelector('.is-listening')));
 for(const mode of ['author','student']){
  assert(await run(()=>document.querySelector('.part-nav-section.active .part-nav-name').textContent.includes('SECTION 3')),'partial practice starts at printed Part 3');
  assert(await run(()=>!!document.querySelector('input[aria-label="Answer 21"]')&&!document.querySelector('input[aria-label="Answer 31"]')),'only current part questions render');
  assert(await run(()=>!!document.querySelector('.listening-audio-row').textContent.includes('SECTION 3')),'audio header uses printed identity');
  assert(await run(()=>document.querySelectorAll('input[aria-label="Answer 21"]').length===1),'nested notes blank appears exactly once');
  assert(await run(()=>document.querySelectorAll('.v2-table input[aria-label="Answer 22"]').length===1&&document.querySelectorAll('input[aria-label="Answer 22"]').length===1),'table blank appears exactly once');
  if(mode==='student'){
   await run(()=>{const el=document.querySelector('input[aria-label="Answer 21"]');Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(el,'biology');el.dispatchEvent(new Event('input',{bubbles:true}));});
   await run(()=>{const el=document.querySelector('input[aria-label="Answer 22"]');Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(el,'office');el.dispatchEvent(new Event('input',{bubbles:true}));});
   await waitFor('answer progress',()=>run(()=>document.querySelector('.part-nav-section.active .part-nav-status').textContent==='2 of 2'));
   await run(()=>document.querySelector('#submit-btn').click());
  }else await run(()=>document.querySelector('.part-nav-section.is-switchable button').click());
  await waitFor('Part 4 rendered',()=>run(()=>!!document.querySelector('input[aria-label="Answer 31"]')));
  assert(await run(()=>!document.querySelector('input[aria-label="Answer 21"]')&&document.querySelectorAll('input[aria-label="Answer 31"]').length===1),'flow-chart blank appears once, Part 3 hidden');
  await screenshot(cdp,path.join(out,mode+'-part4.png'));
  if(mode==='author'){await run(()=>document.querySelector('#toggle-mode').click());await waitFor('student canvas',()=>run(()=>!!document.querySelector('.is-student')));}
 }
 await run(()=>document.querySelector('.part-nav-section.is-switchable button').click());
 await waitFor('answer preserved',()=>run(()=>document.querySelector('input[aria-label="Answer 21"]')?.value==='biology'));
 await setViewport(cdp,{width:900,height:700});await screenshot(cdp,path.join(out,'student-part3-compact.png'));
 const report={status:'passed',evidence:'Chrome real ExamCanvas/CSS, synthetic partial listening draft; no Tauri IPC, audio, live AI, NAS or external student runtime verified',checks:['author/student printed Part identity','part question isolation','nested notes, table and flow blanks once','cross-part unanswered navigation','answers retained across parts','1440 and 900px viewport screenshots']};
 fs.mkdirSync(out,{recursive:true});fs.writeFileSync(path.join(out,'report.json'),JSON.stringify(report,null,2));console.log(JSON.stringify(report));
}finally{cdp?.close();chrome.close();vite.close();}
