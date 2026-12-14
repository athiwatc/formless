import { installEventRenderFixture } from './test-web-render.mjs';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';
const source=readFileSync(new URL('./web/app.js',import.meta.url),'utf8');
const fn=name=>{const start=source.search(new RegExp('  (?:async )?function '+name+'\\('));assert.ok(start>=0,name);return source.slice(start,source.indexOf('\n  }',start)+4);};
const deferred=()=>{let resolve;const promise=new Promise(r=>resolve=r);return{promise,resolve};};
const metadata=(run,status,time='2026-11-02T01:00:00Z')=>({run_id:run,updated_at:time,run_status:status,previous_task:false,origin:'live'});
const recap=(status,count)=>({status,total_calls:count,unfinished_calls:2,steps:4,duration_ms:1000,used:['same ×'+Math.max(0,count-2)],built:['created example v1'],files:[],steered:1,untracked_writes_possible:true});
const snapshot=run=>({session:{id:'s'},messages:[],queued_items:[],running:false,pending_events:[],plan:[{content:'original step',status:'in_progress'}],plan_state:metadata(run,'paused'),latest_run:{run_id:run,status:'paused'},last_recap:{run_id:run,recap:recap('paused',7)}});
const text=node=>typeof node==='string'?node:(node?.children||[]).map(text).join(' ');
function setup(){
  const elements=new Map();const h=(tag,props,...children)=>({tag,props,children:children.flat(Infinity).filter(x=>x!=null),replaceChildren(...kids){this.children=kids.flat(Infinity);},classList:{toggle(){}}});
  const $=id=>{if(!elements.has(id))elements.set(id,h('div',{}));return elements.get(id);};
  let renders=0;
  const c=vm.createContext({S:{current:'s',view:'chat',sessions:[],messages:[],liveTools:[],running:new Set(),approvals:[],questions:[]},h,$,tr:x=>x,uiLocale:()=>"en-US",forecastRevision:0,scheduleForecast(){},branchSummaryEvent(){},notifyFor(){},note(){},invalidateBranchSummary(){},closeSidebar(){},renderHistory(){renders++;},renderRunTools(){},renderStatus(){},renderComposer(){},renderQueue(){},renderChips(){},renderStep(){},renderRunBanner(){},renderWakeLock(){},renderAll(){},renderLive(){},renderApproval(){},showQuestion(){},cancelAsk(){},setActivity(){},clearQuestions(){},addApproval(){},queueQuestion(){},rendered:new Map(),prefs:{set(){}},loadDraft:()=>'',refreshAttachmentInventory:async()=>[],sessionCacheKey:(scope,id)=>(scope||'')+'\u0000'+id,sessionStorageKey:scope=>scope?'session:'+scope:'session',flushOutbox(){},request:async()=>({}),act:async()=>snapshot('r1'),isRunning:()=>c.S.running.has(c.S.current)});
  installEventRenderFixture(c, fn);
  c.renderWakeLock = () => {};
  c.request = request => request.type === 'get_session_page' ? c.act({ type: 'get_session', id: request.id }) : Promise.resolve({});
  vm.runInContext(['sessionPageOptions','mergeMessagePage','mergeSessionPage','loadSessionPage'].map(fn).join('\n')+'\nconst TRANSCRIPT_PAGE_SIZE=100;',c);
  vm.runInContext(['uiFormat','trFormat','relTime','planStateLabel','renderPlan','runFilesCaveat','recordedDuration','recapBlock','completedRunAnswer','restoreSessionRunState','applySessionLiveState','openSession','snapshotRetryActivity','onEvent','pullTracking','clearPullTracking','clearLiveState'].map(fn).join('\n')+'\nlet sessionSeq=0;const CLIENT_LABEL="fixture";const attachmentDrafts={};',c);
  return{c,elements,renders:()=>renders};
}
test('actual openSession restores exact terminal recap and lifecycle; clear and legacy remain honest',async()=>{
  const{c,elements}=setup();await c.openSession('s');
  assert.equal(c.S.recapRunId,'r1');assert.equal(c.S.recap.total_calls,7);assert.equal(c.S.planState.run_status,'paused');
  assert.match(text(elements.get('plan')),/paused/);assert.match(text(elements.get('plan')),/original step/);
  const block=c.recapBlock(c.S.recap);assert.match(text(block.children[0]),/paused.*7 calls.*2 unfinished calls/);assert.match(text(block),/programs.*MCP tools/);
  c.act=async()=>({...snapshot('r2'),last_recap:null,plan_state:null});await c.openSession('s');assert.equal(c.S.recap,null);assert.equal(c.S.planState,null);
});
test('reload restores the exact verdict and toggling bad off sends no comment or new prompt',async()=>{
  const {c,elements}=setup(), sent=[];
  vm.runInContext(['rateButtons','currentRunTarget','ensureRunTarget','renderRunBanner'].map(fn).join('\n'),c);
  c.ask=()=>assert.fail('clearing a verdict must not re-prompt');
  c.act=async req=>{
    if(req.type==='get_session')return {...snapshot('r1'),messages:[{id:'a',seq:2,role:'assistant',content:'answer'}],
      latest_run:{run_id:'r1',status:'completed',start_message_seq:1,end_message_seq:2},
      last_finished_run:{run_id:'r1',rating:'bad'},step_limit:{run_id:null,max_steps:4,profile_steps:19,waived:false}};
    sent.push(req);return {run_id:req.run_id,rating:req.rating};
  };
  await c.openSession('s');
  assert.match(text(elements.get('run-banner')),/Next Run: 4 steps/);
  const bad=c.rateButtons('a').children[1];
  assert.equal(bad.props['aria-pressed'],'true');
  await bad.props.onclick();
  assert.deepEqual(JSON.parse(JSON.stringify(sent)),[{type:'rate_run',session_id:'s',run_id:'r1',rating:'',comment:null}]);
  assert.equal(c.rateButtons('a').children[1].props['aria-pressed'],'false');
  c.act=async()=>({...snapshot('other'),session:{id:'other-session'}});
  await c.openSession('other-session');
  assert.equal(c.S.stepLimit,null);assert.equal(c.S.rated,null);
  assert.equal(text(elements.get('run-banner')),'');
});
test('legacy completion without bounds can be rated and cleared only by its exact Run in the banner',async()=>{
  const {c,elements}=setup(), sent=[], pending=deferred();
  vm.runInContext(['rateButtons','currentRunTarget','ensureRunTarget','renderRunBanner'].map(fn).join('\n'),c);
  let rating='bad', wait=false;
  c.ask=()=>assert.fail('clearing a verdict must not re-prompt');
  c.act=async req=>{
    if(req.type==='get_session')return {...snapshot('legacy'),messages:[{id:'previous',seq:2,role:'assistant',content:'earlier answer'}],
      latest_run:{run_id:'legacy',status:'completed',start_message_seq:null,end_message_seq:null},
      last_finished_run:{run_id:'legacy',rating}};
    sent.push(req);
    if(wait)return pending.promise;
    rating=req.rating;
    return {run_id:req.run_id,rating};
  };
  const banner=()=>elements.get('run-banner');
  const buttons=()=>banner().children.find(n=>n.props.class==='rate').children;
  await c.openSession('s');
  assert.match(text(banner()),/Last finished Run legacy: rated bad/);
  assert.equal(c.rateButtons('previous').children.some(b=>'aria-pressed' in b.props),false);
  assert.equal(buttons().length,2);
  assert.equal(buttons()[1].props['aria-pressed'],'true');
  await buttons()[1].props.onclick();
  assert.deepEqual(JSON.parse(JSON.stringify(sent)),[{type:'rate_run',session_id:'s',run_id:'legacy',rating:'',comment:null}]);
  assert.equal(buttons()[1].props['aria-pressed'],'false');
  await buttons()[0].props.onclick();
  assert.equal(sent[1].run_id,'legacy');
  assert.equal(sent[1].rating,'good');
  assert.equal(buttons()[0].props['aria-pressed'],'true');
  // Same Session and Run after reconnect; a stale clear must not win.
  wait=true;
  const stale=buttons()[0], clearing=stale.props.onclick();
  assert.equal(sent.length,3);
  await c.openSession('s');
  pending.resolve({run_id:'legacy',rating:''});
  await clearing;
  await stale.props.onclick();
  assert.equal(sent.length,3);
  assert.equal(c.S.rated.rating,'good');
  assert.equal(buttons()[0].props['aria-pressed'],'true');
});
test('live and racing transitions keep feedback and one-shot caps bound to the right Run',async()=>{
  const {c,elements}=setup(), wait=deferred();
  vm.runInContext(['rateButtons','currentRunTarget','renderRunBanner'].map(fn).join('\n'),c);
  c.act=()=>wait.promise;
  const loading=c.openSession('s');
  c.onEvent({type:'run_started',session_id:'s',run_id:'r2'});
  wait.resolve({...snapshot('r1'),last_finished_run:{run_id:'r1',rating:'good'},
    step_limit:{run_id:null,max_steps:4,profile_steps:19,waived:false}});
  await loading;
  const banner=()=>text(elements.get('run-banner'));
  assert.match(banner(),/This Run: 4 steps.*Last finished Run: rated good/);
  assert.equal(c.rateButtons('old').children[0].props['aria-pressed'],undefined);
  c.onEvent({type:'run_finished',session_id:'s',run_id:'r1',status:'completed'});
  assert.match(banner(),/This Run: 4 steps/);
  c.onEvent({type:'run_finished',session_id:'s',run_id:'r2',status:'completed'});
  assert.equal(banner(),'Next Run: 19 steps');assert.equal(c.S.rated,null);
  c.S.stepLimit={run_id:null,max_steps:7,profile_steps:19,waived:false};
  c.onEvent({type:'run_finished',session_id:'s',run_id:'r2',status:'completed'});
  assert.equal(banner(),'Next Run: 7 steps');
  c.clearLiveState();assert.equal(banner(),'');
});
test('a rated interruption without an answer has its own banner and cannot clear via an old answer',async()=>{
  const {c,elements}=setup(),sent=[];
  vm.runInContext(['rateButtons','currentRunTarget','ensureRunTarget','renderRunBanner','retryRun'].map(fn).join('\n'),c);
  const messages=[{id:'a',seq:2,role:'assistant',content:'prior answer'},{id:'q',seq:3,role:'user',content:'next'}];
  let latest={run_id:'r1',status:'completed',start_message_seq:1,end_message_seq:2};
  c.act=async req=>{
    if(req.type==='get_session')return {...snapshot(latest.run_id),messages,latest_run:latest,
      last_finished_run:{run_id:latest.run_id,rating:latest.run_id==='r1'?'good':'bad'}};
    sent.push(req);return {};
  };
  await c.openSession('s');
  const stale=c.rateButtons('a').children[0];
  assert.equal(stale.props['aria-pressed'],'true');
  for(const bounds of [[3,3],[null,null],[2,3],[0,1]]) {
    latest={run_id:'r2',status:'interrupted',start_message_seq:bounds[0],end_message_seq:bounds[1]};
    await c.openSession('s');
    assert.match(text(elements.get('run-banner')),/Last finished Run: rated bad/);
    assert.equal(c.rateButtons('a').children.some(b=>'aria-pressed' in b.props),false);
  }
  await stale.props.onclick();
  assert.equal(sent.length,0);
  const actions=c.rateButtons('a');
  c.ask=async()=>true;
  assert.equal(text(actions.children[0]),'Retry');
  await actions.children[0].props.onclick();
  assert.equal(sent.length,1);assert.equal(sent[0].type,'retry_run');assert.equal(sent[0].expected_run_id,'r2');
});
test('Main Chat cap honors the admitted backend until the active Run ends',async()=>{
  const {c,elements}=setup();
  vm.runInContext(fn('renderRunBanner'),c);
  c.S.mainChat={id:'s'};c.renderTopicContext=()=>{};
  c.act=async()=>({...snapshot('r1'),step_limit:{run_id:null,max_steps:null,profile_steps:19,harness_steps:4,next_harness:true,waived:false}});
  await c.openSession('s');
  const banner=()=>text(elements.get('run-banner'));
  assert.match(banner(),/not enforced \(4 configured\)/);
  c.onEvent({type:'run_started',session_id:'s',run_id:'r2'});
  c.onEvent({type:'main_chat_backend_changed',backend:{kind:'inherit'}});
  assert.match(banner(),/not enforced \(4 configured\)/);
  c.onEvent({type:'run_finished',session_id:'s',run_id:'r2',status:'completed'});
  assert.equal(banner(),'Next Run: 19 steps');
  c.onEvent({type:'run_started',session_id:'s',run_id:'r3'});
  c.onEvent({type:'main_chat_backend_changed',backend:{kind:'harness'}});
  assert.equal(banner(),'This Run: 19 steps');
  c.onEvent({type:'run_finished',session_id:'s',run_id:'r3',status:'completed'});
  assert.match(banner(),/not enforced \(19 configured\)/);
  c.onEvent({type:'main_chat_backend_changed',backend:{kind:'provider'}});
  assert.equal(banner(),'Next Run: 19 steps');
});
test('opening an active run seeds final-answer announcement tracking',async()=>{
  const{c}=setup();const heard=[];
  c.announceChat=text=>heard.push(text);
  c.commitReadingStream=()=>{};
  c.act=async()=>({...snapshot('r-live'),running:true,latest_run:{run_id:'r-live',status:'running'},plan_state:metadata('r-live','running'),messages:[{id:'prior',role:'assistant',seq:4,content:'Earlier answer'}]});
  await c.openSession('s');
  assert.equal(vm.runInContext('announcedRun.afterSeq',c),4);
  c.onEvent({type:'message_complete',session_id:'s',message:{id:'final',role:'assistant',seq:5,content:'The final answer',meta:'{}'}});
  const finished={type:'run_finished',session_id:'s',run_id:'r-live',status:'completed'};
  c.onEvent(finished);c.onEvent(finished);
  assert.deepEqual(heard,['Answer finished. The final answer']);
});
test('switching to a running session without retry state clears the previous countdown',async()=>{
  const{c}=setup();c.S.current='old-session';
  c.S.activity={label:'rate limited',retryAt:2000000005000,retryUntil:2000000035000,count:'(2/5)',model:'old-model'};
  c.act=async()=>({...snapshot('r-live'),session:{id:'new-session'},running:true,latest_run:{run_id:'r-live',status:'running'},provider_retrying:undefined});
  await c.openSession('new-session');
  assert.ok(c.S.running.has('new-session'));
  assert.equal(c.S.activity,null);
});
test('compaction during session reload suppresses only its completed retry and preserves a newer live retry',async()=>{
  const retry=(run,model)=>({type:'provider_retrying',session_id:'s',run_id:run,reason:'rate limited',retry_at_ms:2000000005000,wait_secs:8,attempt:2,max_attempts:5,model});
  const first=setup(),wait=deferred();first.c.act=()=>wait.promise;
  first.c.truncate=value=>value;
  first.c.expireRetryActivity=()=>{};
  const loading=first.c.openSession('s');
  first.c.onEvent({type:'compaction_notice',session_id:'s',run_id:'r1',summary_preview:'done'});
  wait.resolve({...snapshot('r1'),running:true,latest_run:{run_id:'r1',status:'running'},provider_retrying:retry('r1','alternate-model')});
  await loading;
  assert.notEqual(first.c.S.activity?.runId,'r1');
  assert.notEqual(first.c.S.activity?.model,'alternate-model');

  const second=setup(),next=deferred();second.c.act=()=>next.promise;
  second.c.truncate=value=>value;
  second.c.RETRY_OUTCOME_GRACE_MS=30000;
  second.c.expireRetryActivity=()=>{};
  const nextLoading=second.c.openSession('s');
  second.c.onEvent({type:'compaction_notice',session_id:'s',run_id:'r1',summary_preview:'done'});
  second.c.onEvent(retry('r2','latest-model'));
  next.resolve({...snapshot('r1'),running:true,latest_run:{run_id:'r1',status:'running'},provider_retrying:retry('r1','alternate-model')});
  await nextLoading;
  assert.equal(second.c.S.activity?.runId,'r2');
  assert.equal(second.c.S.activity?.model,'latest-model');
});
test('snapshot races preserve newest plan and recap without replaying or duplicate rendering',async()=>{
  const{c,renders}=setup(),wait=deferred();c.act=()=>wait.promise;
  const loading=c.openSession('s');
  c.onEvent({type:'run_started',session_id:'s',run_id:'r2'});
  c.onEvent({type:'plan_updated',session_id:'s',items:[{content:'new task',status:'in_progress'}],plan_state:metadata('r2','running','2026-11-02T02:00:00Z')});
  c.onEvent({type:'run_recap',session_id:'s',run_id:'r2',recap:recap('failed',42)});
  c.onEvent({type:'run_recap',session_id:'s',run_id:'r1',recap:recap('completed',1)});
  c.onEvent({type:'run_finished',session_id:'s',run_id:'r1',status:'completed'});
  wait.resolve(snapshot('r1'));await loading;
  assert.equal(c.S.plan[0].content,'new task');assert.equal(c.S.planState.run_id,'r2');assert.equal(c.S.recapRunId,'r2');assert.equal(c.S.recap.total_calls,42);assert.ok(c.S.running.has('s'));
  c.flushEventRender();const before=renders();c.onEvent({type:'run_recap',session_id:'s',run_id:'r2',recap:recap('failed',42)});c.flushEventRender();assert.equal(renders(),before);
});
test('older owned plan event cannot overwrite current state; copied interrupted plan stays visible',()=>{
  const{c,elements}=setup();c.S.liveRun={id:'r2',ended:false};
  c.onEvent({type:'plan_updated',session_id:'s',items:[{content:'current',status:'pending'}],plan_state:metadata('r2','running','2026-11-02T02:00:00Z')});
  c.onEvent({type:'plan_updated',session_id:'s',items:[{content:'old',status:'in_progress'}],plan_state:metadata('r1','paused')});assert.equal(c.S.plan[0].content,'current');
  c.S.plan=[{content:'copied step',status:'completed'}];c.S.planState={...metadata(null,'interrupted'),origin:'copied',previous_task:true};c.renderPlan();
  assert.match(text(elements.get('plan')),/previous task.*interrupted.*copied/);assert.match(text(elements.get('plan')),/copied step/);
});
test('connection replacement discards delayed stored recap and plan',async()=>{
  const{c}=setup(),wait=deferred();c.act=()=>wait.promise;const loading=c.openSession('s');c.clearLiveState();wait.resolve(snapshot('r1'));await loading;assert.equal(c.S.recap,null);assert.equal(c.S.planState,null);
});
test('terminal RunFinished clears an earlier pause instead of offering stale recovery',()=>{
  for(const status of ['abandoned','cancelled','completed','failed','error']) {
    const{c,elements}=setup();
    vm.runInContext(fn('renderRunBanner'),c);
    c.S.liveRun={id:'r',ended:false};c.S.running.add('s');
    c.onEvent({type:'run_paused',session_id:'s',run_id:'r',error:'raw provider error',explained:{message:'The provider request failed.'}});
    assert.match(text(elements.get('run-banner')),/Resume.*Abandon/);
    c.onEvent({type:'run_finished',session_id:'s',run_id:'r',status});
    assert.equal(c.S.unfinished,null,status);
    assert.equal(text(elements.get('run-banner')),'',status);
    assert.ok(!c.S.running.has('s'));
  }
});
test('resumable completion preserves the matching pause explanation and not another run error',()=>{
  const{c,elements}=setup();vm.runInContext(fn('renderRunBanner'),c);
  c.S.liveRun={id:'r',ended:false};
  c.onEvent({type:'run_paused',session_id:'s',run_id:'r',error:'raw error',explained:{message:'A readable reason'}});
  c.onEvent({type:'run_finished',session_id:'s',run_id:'r',status:'paused'});
  assert.match(text(elements.get('run-banner')),/A readable reason.*raw error.*Resume/);
  c.S.liveRun={id:'new',ended:false};
  c.onEvent({type:'run_finished',session_id:'s',run_id:'new',status:'interrupted'});
  assert.equal(c.S.unfinished.status,'interrupted');
  assert.doesNotMatch(text(elements.get('run-banner')),/raw error|A readable reason/);
  assert.match(text(elements.get('run-banner')),/Resume/);
  c.S.unfinished={status:'abandoned'};c.renderRunBanner();
  assert.equal(text(elements.get('run-banner')),'','a terminal snapshot cannot render recovery controls');
});
test('explicit native Abandon clears recovery and replaces the paused footer only after acknowledgement',async()=>{
  const{c,elements}=setup(),notes=[];
  vm.runInContext(['abandonRun','renderRunBanner'].map(fn).join('\n'),c);
  c.note=(message,error)=>notes.push({message,error:!!error});
  c.S.unfinished={run_id:'r',status:'paused'};
  c.renderRunBanner();
  const abandon=elements.get('run-banner').children.find(n=>text(n)==='Abandon');
  c.act=async()=>null;await abandon.props.onclick();
  assert.equal(c.S.unfinished.run_id,'r');assert.equal(notes.length,0);
  c.act=async()=>({abandoned:true});await abandon.props.onclick();
  assert.equal(c.S.unfinished,null);assert.equal(text(elements.get('run-banner')),'');
  assert.equal(notes[0].error,false);assert.match(notes[0].message,/has ended.*cannot be resumed/);
  const waiting=deferred();c.act=()=>waiting.promise;c.S.unfinished={run_id:'old',status:'paused'};
  const abandoning=c.abandonRun();c.S.unfinished={run_id:'new',status:'paused'};
  waiting.resolve({abandoned:true});await abandoning;
  assert.equal(c.S.unfinished.run_id,'new','a delayed old acknowledgement cannot erase new recovery state');
});
test('all unfinished calls are a subset of total and never labeled finished outcomes',()=>{
  const{c}=setup();
  const block=c.recapBlock({...recap('paused',5),unfinished_calls:5,used:[],built:[]});
  assert.match(text(block.children[0]),/5 calls.*5 unfinished calls/);
  assert.doesNotMatch(text(block),/5 finished calls|success/);
  assert.ok(!block.children.some(node=>text(node)==='Used'));
});

const completedItems = [{content:'finished item',status:'completed'}];
test('current live and resumed successful plans collapse despite lifecycle timestamps',()=>{
  for(const origin of ['live','resumed']) {
    const {c,elements}=setup();c.S.plan=completedItems;c.S.planState={...metadata('r','completed'),origin};c.renderPlan();
    const plan=elements.get('plan');assert.equal(plan.children.length,1);assert.equal(text(plan),'✓ Plan done (1/1)');
    const title=plan.children[0].props.title;
    const localDate = new Intl.DateTimeFormat("en-US", {year:"numeric", month:"long", day:"numeric"}).format(new Date(c.S.planState.updated_at));
    assert.ok(title.includes(localDate));assert.match(title,/\d{2}:\d{2}:\d{2}/);assert.doesNotMatch(title,/2026-11-02T/);
  }
});
test('metadata-free completed plans retain compact behavior but active and incomplete plans do not',()=>{
  for(const state of [null,{}, {origin:"live", previous_task:false, run_status:null, updated_at:null}]) {
    const {c,elements}=setup();c.S.plan=completedItems;c.S.planState=state;c.renderPlan();
    assert.equal(text(elements.get('plan')),'✓ Plan done (1/1)');
    c.S.running.add('s');c.renderPlan();assert.match(text(elements.get('plan')),/finished item/);
    c.S.running.clear();c.S.plan=[{content:'pending item',status:'pending'}];c.renderPlan();assert.match(text(elements.get('plan')),/pending item/);
  }
});
test('non-success and historical provenance retain lifecycle and item details',()=>{
  const cases=[...['paused','failed','interrupted'].map(status=>metadata('r',status)),
    ...['copied','imported','legacy'].map(origin=>({...metadata('r','completed'),origin})),
    {...metadata('r','completed'),previous_task:true}];
  for(const state of cases) {
    const {c,elements}=setup();c.S.plan=completedItems;c.S.planState=state;c.renderPlan();
    const plan=elements.get('plan');assert.equal(plan.children.length,2);assert.match(text(plan),/finished item/);
    assert.ok(text(plan).includes(state.run_status));assert.ok(!text(plan).includes(state.updated_at));
    if(state.previous_task)assert.match(text(plan),/previous task/);
    if(state.origin!=='live')assert.ok(text(plan).includes(state.origin));
  }
});
test('plan timestamps use relative display and localized full dates, never malformed raw values',()=>{
  const {c,elements}=setup();c.S.plan=completedItems;c.S.planState=metadata('r','paused',new Date(Date.now()-120000).toISOString());
  c.renderPlan();assert.match(text(elements.get('plan')),/updated 2m ago/);
  c.uiLocale=()=> 'th-TH-u-ca-gregory-nu-latn';c.renderPlan();
  assert.match(elements.get('plan').children[0].props.title,/[\u0E00-\u0E7F]/);
  c.S.planState.updated_at='not-a-date';c.renderPlan();assert.doesNotMatch(text(elements.get('plan')),/not-a-date|updated/);
  assert.equal(elements.get('plan').children[0].props.title,null);
});

// Captured from a disposable Windows daemon, synthetic streaming provider and
// a --plain client granting a one-time approval. Keep only the run transcript,
// tool and approval frames, with stable session/run/message/call identifiers.
// Use the browser dispatcher and event handler; no server or credentials needed.
test('golden daemon stream: deltas, tool, approval, answer and terminal state', () => {
  const { c } = setup();
  vm.runInContext(['onMessage', 'runningTool', 'addApproval'].map(fn).join('\n'), c);
  const frames = readFileSync(new URL('./fixtures/web-run.jsonl', import.meta.url), 'utf8').trim().split('\n');
  assert.equal(frames.length, 14);
  const steps = [];
  const announcements = [];
  c.announceChat = text => announcements.push(text);
  for (const line of frames) {
    const frame = JSON.parse(line);
    c.onMessage(frame);
    const { running, streaming, liveTools, approvals } = c.S;
    if (frame.type === 'message_delta') steps.push(streaming);
    if (frame.type === 'run_started') assert.ok(running.has('s'));
    if (frame.type === 'tool_call_started') {
      assert.equal(streaming, '');
      assert.equal(liveTools.length, 1);
      assert.equal(liveTools[0].invocationId, 'i');
      assert.equal(liveTools[0].name, 'remember');
      assert.equal(liveTools[0].status, 'running');
    }
    if (frame.type === 'approval_requested') {
      assert.equal(approvals.length, 1);
      assert.equal(approvals[0].id, 'a');
      assert.equal(approvals[0].tool_name, 'memory');
    }
    if (frame.type === 'approval_answered') assert.equal(approvals.length, 0);
    if (frame.type === 'tool_call_finished') {
      assert.equal(liveTools[0].status, 'ok');
      assert.equal(liveTools[0].elapsedMs, 562);
    }
  }
  c.flushEventRender();
  assert.deepEqual(steps, ['Checking the sample.', 'first', 'first middle', 'first middle last']);
  assert.deepEqual(Array.from(c.S.messages, m => [m.id, m.seq, m.role]), [
    ['m1', 1, 'user'], ['m2', 2, 'assistant'], ['m3', 3, 'tool'], ['m4', 4, 'assistant'],
  ]);
  const [user, call, result, answer] = c.S.messages;
  assert.equal(user.content, 'Please remember the synthetic sample.');
  assert.equal(call.content, 'Checking the sample.');
  assert.equal(JSON.parse(call.meta).tool_calls[0].id, JSON.parse(result.meta).tool_call_id);
  assert.equal(JSON.parse(result.content).saved, 'new');
  assert.equal(answer.content, 'first middle last');
  assert.deepEqual(announcements, ['Run started', 'Running remember', 'Approval needed', 'Answer finished. first middle last']);
  assert.equal(c.S.liveRun.id, 'r');
  assert.equal(c.S.liveRun.ended, true);
  assert.equal(c.S.running.size, 0);
  assert.equal(c.S.approvals.length, 0);
  assert.equal(c.S.liveTools.length, 0);
  assert.equal(c.S.streaming, '');
  assert.equal(c.S.thinking, '');
});
