// Prepare with PDF2TEST_LISTENING_FAMILIES_FIXTURE="$PWD/output/qa/listening-families.json"
// cargo test --manifest-path src-tauri/Cargo.toml --lib listening_all_task_families_import
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import {ensureVite,launchChrome,createPage,evaluate,navigate,setViewport,waitFor,repoRoot,screenshot} from '../lib/cdp.mjs';
const {draft}=JSON.parse(fs.readFileSync(path.join(repoRoot,'output/qa/listening-families.json'),'utf8'));
const vite=await ensureVite(),chrome=await launchChrome();
let cdp;
const run=(fn,arg)=>evaluate(cdp,'('+fn.toString()+')('+JSON.stringify(arg)+')');
async function part(index,groupId) {
  await run(i=>document.querySelectorAll('.part-nav-section')[i].querySelector('button.part-nav-info')?.click(),index);
  await waitFor('show '+groupId,()=>run(id=>!!document.querySelector('[data-group-id="'+id+'"]'),groupId));
}
async function dragOption(id,slot) {
  const points=await run(({id,slot})=>{
    const group=document.querySelector('[data-group-id="'+id+'"]');
    group.scrollIntoView({block:'center'});
    const point=el=>{const r=el.getBoundingClientRect();return {x:r.x+r.width/2,y:r.y+r.height/2};};
    return [point(group.querySelector('[data-option-label="A"]')),point(group.querySelector('[data-answer-drop-slot="'+slot+'"]'))];
  },{id,slot});
  const [a,b]=points;
  await cdp.send('Input.dispatchMouseEvent',{type:'mouseMoved',...a});
  await cdp.send('Input.dispatchMouseEvent',{type:'mousePressed',...a,button:'left',buttons:1,clickCount:1});
  for(let i=1;i<=8;i++) await cdp.send('Input.dispatchMouseEvent',{type:'mouseMoved',buttons:1,x:a.x+(b.x-a.x)*i/8,y:a.y+(b.y-a.y)*i/8});
  await cdp.send('Input.dispatchMouseEvent',{type:'mouseReleased',...b,button:'left',buttons:0,clickCount:1});
  await waitFor('accepted '+slot,()=>run(slot=>document.querySelector('[data-answer-drop-slot="'+slot+'"]')?.getAttribute('aria-pressed')==='true',slot));
}
try {
  ({cdp}=await createPage(chrome.port));
  await setViewport(cdp,{width:1440,height:960});
  await navigate(cdp,'http://127.0.0.1:1420/scripts/e2e/fixtures/listening-families.html');
  await waitFor('author canvas',()=>run(()=>!!document.querySelector('[data-group-id]')));
  for (const mode of ['author','student']) {
    if(mode==='student') await run(()=>document.querySelector('#preview').click());
    for(const [i,p] of draft.listening.parts.entries()){
      await part(i,p.taskIds[0]);
      for(const groupId of p.taskIds){
        const group=draft.taskGroups.find(g=>g.taskId===groupId);
        const slot=group.responseGroups[0].slotIds[0];
        const kind=draft.answerSlots[slot].interaction;
        const counts=await run(id=>{
          const g=document.querySelector('[data-group-id="'+id+'"]');
          return ['input[type=text]','input[type=radio]','input[type=checkbox]','[data-answer-drop-slot]'].map(s=>g.querySelectorAll(s).length);
        },groupId);
        assert.deepEqual(counts,{text:[1,0,0,0],radio:[0,3,0,0],checkbox:[0,0,3,0],dragdrop:[0,0,0,1]}[kind],mode+' '+groupId+' '+group.taskType);
        if(group.taskType.includes('_label_completion')) await waitFor('PDF pixels '+groupId,()=>run(id=>document.querySelector('[data-group-id="'+id+'"] figure img')?.naturalWidth>0,groupId));
        if(mode==='author') continue;
        if(kind==='dragdrop') await dragOption(groupId,slot);
        else await run(({groupId,kind})=>{
          const g=document.querySelector('[data-group-id="'+groupId+'"]');
          if(kind==='text'){
            const input=g.querySelector('input[type=text]');
            Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(input,'north');
            input.dispatchEvent(new Event('input',{bubbles:true}));
          }else{
            const inputs=g.querySelectorAll('input[type='+kind+']');
            inputs[0].click();
          }
        },{groupId,kind});
        if(kind==='checkbox') {
          await waitFor('first checkbox',()=>run(id=>document.querySelectorAll('[data-group-id="'+id+'"] input:checked').length===1,groupId));
          await run(id=>document.querySelectorAll('[data-group-id="'+id+'"] input[type=checkbox]')[1].click(),groupId);
        }
      }
      if(mode==='student') {
        const out=path.join(repoRoot,'output/playwright/listening-families');
        fs.mkdirSync(out,{recursive:true});
        await screenshot(cdp,path.join(out,p.partId+'.png'));
      }
      if(mode==='student') await waitFor('all answered in '+p.partId,()=>run(n=>document.querySelectorAll('.part-nav-section.active .q-item.answered').length===n,p.expectedQuestionNumbers.length));
    }
  }
  console.log('Passed author and student controls for 21 task variants; answered all 22 questions across four parts.');
} catch(error) {
  console.error(await run(()=>({mode:document.querySelector('.exam-canvas-v2')?.className,nav:[...document.querySelectorAll('.q-item')].map(e=>[e.textContent,e.className]),checked:[...document.querySelectorAll('input')].map(e=>[e.type,e.name,e.value,e.checked])})));
  throw error;
} finally {cdp?.close();chrome.close();vite.close();}
