// Exercise the shipped source selectors with a synthetic transport. No real
// daemon, network connection, or approval decision is used.
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';

const app = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
function fn(name) {
  const start = app.search(new RegExp('  (?:async )?function ' + name + '\\('));
  assert.ok(start >= 0, name);
  return app.slice(start, app.indexOf('\n  }', start) + 4);
}
function fixture() {
  const requests = [], rollbacks = [];
  const S = { channel: {}, ws: {}, conn: 1, selectedTool: 'A', approvals: [] };
  function h(tag, attrs, ...children) {
    return { tag, attrs, children: children.flat(), hidden: attrs?.hidden, isConnected: true, textContent: '',
      addEventListener(event, cb) { this[event] = cb; },
      replaceChildren(...kids) { this.children = kids; } };
  }
  const ctx = vm.createContext({ S, h,
    uiFormat: (value, options) => options?.dateStyle === 'medium'
      ? new Intl.DateTimeFormat('en-US', { ...options, timeZone: 'Asia/Bangkok' }).format(value)
      : String(value),
    approvalText: s => String(s).replace(/\u200b/g, '[hidden]'),
    request: args => new Promise((resolve, reject) => requests.push({ args, resolve, reject })),
  });
  vm.runInContext(['loadRegistrySource','approvalSource','registryHistory'].map(fn).join('\n'), ctx);
  function history(kind, legacy = false) {
    const d = { [kind]: { id: 'A', name: 'entry', current_version: 3 },
      versions: [{ version: 3, author: 'user', code: 'current()' }] };
    const rows = [1,2,3].map(version => ({ version, author: 'user', created_at: '2026-10-20T21:00:00Z', size_bytes: 11 }));
    if (legacy) d.versions = rows.map(v => ({ ...v, code: 'old daemon' }));
    else d.version_summaries = rows;
    S[kind + 'Detail'] = d;
    const [select, pre, action] = ctx.registryHistory(kind, d, v => rollbacks.push(v)).children;
    const choose = v => { select.value = String(v); return select.change(); };
    return { select, pre, action, choose };
  }
  function approval() {
    const req = { id: 'held', tool_id: 'A', version: 1 };
    S.approvals = [req];
    const details = ctx.approvalSource(req);
    const toggle = open => { details.open = open; return details.attrs.ontoggle(); };
    return { details, pre: details.children[1], toggle };
  }
  return { S, requests, rollbacks, approval, history };
}

for (const kind of ['tool','module']) {
  test(kind + ': history fetches only a selected body; rollback is a separate action', async () => {
    const f = fixture(), view = f.history(kind);
    assert.equal(view.select.children.length,3);
    assert.equal(view.select.children[2].attrs.selected,true);
    assert.match(view.select.children[2].children[0], /Oct 21, 2026 · 11 B/, 'format the local date, not the UTC date prefix');
    assert.equal(f.requests.length,0);
    const pending = view.choose(1);
    assert.equal(f.requests.length,1);
    assert.deepEqual(JSON.parse(JSON.stringify(f.requests[0].args)),{type:'get_'+kind,id:'A',versions:{version:1}});
    assert.equal(view.action.children.length,0);
    f.requests[0].resolve({ [kind]:{id:'A'}, versions:[{version:1,code:'earlier()'}] });
    await pending;
    assert.equal(view.pre.textContent,'earlier()');
    assert.deepEqual(f.rollbacks,[]);
    view.action.children[0].attrs.onclick();
    assert.deepEqual(f.rollbacks,[1]);
    f.S.conn++;
    view.action.children[0].attrs.onclick();
    assert.deepEqual(f.rollbacks,[1], 'preview belongs to the old connection');
    await view.choose(3);
    assert.equal(view.action.children.length,0);
    assert.equal(view.pre.textContent,'');
    assert.equal(view.pre.hidden,true);
    assert.equal(f.requests.length,1);
  });

  test(kind + ': old detail and late replies respect the selected version and current connection', async () => {
    const f = fixture(), view = f.history(kind, true);
    assert.equal(view.select.children.length,3);
    const older = view.choose(1), newer = view.choose(2);
    f.requests[1].resolve({[kind]:{id:'A'},versions:[{version:2,code:'chosen()'},{version:3,code:'latest()'}]});
    await newer;
    f.requests[0].resolve({[kind]:{id:'A'},versions:[{version:1,code:'old()'}]});
    await older;
    assert.equal(view.pre.textContent,'chosen()');
    const late = view.choose(1);
    f.S.conn++;
    f.requests[2].resolve({[kind]:{id:'A'},versions:[{version:1,code:'old()'}]});
    await late;
    assert.notEqual(view.pre.textContent,'old()');
    assert.equal(view.action.children.length,0);
  });
}

test('approval fetches exactly its version once, showing invisible controls even for an older daemon',async () => {
  const f = fixture(), view = f.approval();
  await view.toggle(false);
  assert.equal(f.requests.length,0);
  const pending = view.toggle(true);
  await view.toggle(false); await view.toggle(true);
  assert.equal(f.requests.length,1);
  assert.deepEqual(JSON.parse(JSON.stringify(f.requests[0].args)), {type:'get_tool',id:'A',versions:{version:1}});
  f.requests[0].resolve({tool:{id:'A'},versions:[{version:1,code:'early\u200b()'},{version:2,code:'latest()'}]});
  await pending;
  assert.equal(view.pre.textContent,'early[hidden]()');
  await view.toggle(true);
  assert.equal(f.requests.length,1);
  assert.equal(f.S.approvals.length,1);
});

test('wrong tool, missing version, late approval and disconnected source never fall back to latest',async () => {
  for (const [id,version,invalidate] of [
    ['B',1,()=>{}], ['A',2,()=>{}], ['A',1,f=>{f.S.approvals=[{id:'different'}];}],
    ['A',1,f=>{f.S.ws={};}], ['A',1,(_,v)=>{v.pre.isConnected=false;}],
  ]) {
    const f = fixture(), view = f.approval(), pending = view.toggle(true);
    invalidate(f,view);
    f.requests[0].resolve({tool:{id},versions:[{version,code:'unrelated()'}]});
    await pending;
    assert.ok(!view.pre.textContent.includes('unrelated()'));
  }
});

test('failed source load is retryable without a decision',async () => {
  const f = fixture(), view = f.approval(), first = view.toggle(true);
  f.requests[0].reject(new Error('temporary'));
  await first;
  assert.equal(view.pre.textContent,'temporary');
  await view.toggle(false);
  const retry = view.toggle(true);
  f.requests[1].resolve({tool:{id:'A'},versions:[{version:1,code:'right()'}]});
  await retry;
  assert.equal(view.pre.textContent,'right()');
  assert.equal(f.requests.length,2);
});
