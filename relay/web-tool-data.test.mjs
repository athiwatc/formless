import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
function fn(name, end) {
  const prefix = name === 'importToolData' ? '  function ' : '  async function ';
  const start = source.indexOf(prefix + name + '(');
  assert.ok(start >= 0, name);
  return source.slice(start, source.indexOf('\n' + end, start));
}

function section(start, end) {
  const from = source.indexOf(start), to = source.indexOf(end, from);
  assert.ok(from >= 0 && to > from, start);
  return source.slice(from, to);
}

function fixture(exportAsText = true) {
  const confirmations = [], requests = [], downloads = [], dialogs = [], toasts = [];
  let accepted = true, input, listener;
  const bundle = {format:'formless.tool-data',version:2,tool:'fixture',namespace:'store:team',values:{wide:'9007199254740993'}};
  const objectUrls = new Map();
  let nextObjectUrl = 0;
  const context = vm.createContext({
    window: {},
    act: async request => { requests.push(request); return request.type === 'export_tool_data' ? (exportAsText ? JSON.stringify(bundle) : bundle) : {value:'masked',masked:true}; },
    ask: async dialog => { confirmations.push(dialog); dialogs.push(dialog); return accepted; },
    selectTool: async () => {}, slug: value => value,
    toast: (...args) => toasts.push(args),
    Blob,
    URL: {
      createObjectURL: blob => { const href = 'blob:tool-data-' + (++nextObjectUrl); objectUrls.set(href, blob); return href; },
      revokeObjectURL: () => {},
    },
    setTimeout: callback => { callback(); return 0; },
    document: {
      body: {append: () => {}},
      createElement: tag => {
        if (tag === 'a') return {
          tagName: 'A', classList: {contains: () => false}, style: {},
          setAttribute(name, value) { this[name] = value; },
          addEventListener() {},
          click() { downloads.push({name: this.download, blob: objectUrls.get(this.href)}); },
          remove() {},
        };
        return (input = {tagName: tag.toUpperCase(), addEventListener: (_name, callback) => { listener = callback; }, click: () => {}});
      },
    },
  });
  const names = ['showToolData','removeToolData','clearToolData','exportToolData','importToolData'];
  const ends = ['  async function removeToolData','  async function clearToolData','  async function exportToolData','  function importToolData','  function renderToolData'];
  const productionDownload = [
    section('  function h(', '  /** Machine-readable'),
    section('  function configureTextInput(', '  const prefs ='),
    section('  function download(name, value)', '  function pickJson()'),
  ];
  vm.runInContext([...productionDownload, ...names.map((name, i) => fn(name, ends[i]))].join('\n'), context);
  return {context, confirmations, requests, downloads, dialogs, toasts, bundle,
    setAccepted: value => { accepted = value; }, getInput: () => input, getListener: () => listener};
}

test('Tool data web actions confirm, respect cancellation, acknowledge shared clear, and preserve large JSON integers', async () => {
  const f = fixture(), tool = {id:'tool',name:'fixture'}, shared = {shared:true,writers:['known-writer'],potential_writers:['possible-writer']};
  f.setAccepted(false);
  await f.context.removeToolData(tool, 'store:team', 'cursor');
  assert.equal(f.requests.length, 0);
  f.setAccepted(true);
  await f.context.showToolData(tool, 'store:team', 'cursor', true);
  assert.equal(f.requests[0].reveal, true);
  assert.match(f.confirmations[0].text, /audit logged/);
  await f.context.clearToolData(tool, 'store:team', shared);
  assert.equal(f.requests.at(-1).acknowledge_shared, true);
  assert.match(f.confirmations.at(-1).text, /known-writer/);
  assert.match(f.confirmations.at(-1).text, /possible-writer/);
  assert.match(f.confirmations.at(-1).text, /declared capability only/);
  await f.context.exportToolData(tool, 'store:team');
  const raw = await f.downloads[0].blob.text();
  const downloaded = JSON.parse(raw);
  assert.equal(typeof downloaded, 'object');
  assert.equal(downloaded.values.wide, '9007199254740993');
  assert.equal(f.downloads[0].blob.type, 'application/json');
  assert.match(f.confirmations.at(-1).text, /may include secrets/);
  const file = {name:f.downloads[0].name,size:f.downloads[0].blob.size,text:() => f.downloads[0].blob.text()};
  await f.context.importToolData(tool, 'store:team');
  f.getInput().files = [file];
  await f.getListener()();
  assert.equal(f.requests.at(-1).bundle.values.wide, '9007199254740993');
  assert.equal(f.requests.at(-1).bundle.format, 'formless.tool-data');
  assert.match(f.confirmations.at(-1).text, /Import 1 value/);
});

test('oversized web import is rejected before dispatch', async () => {
  const f = fixture(), tool = {id:'tool',name:'fixture'};
  f.setAccepted(true);
  f.context.importToolData(tool, 'store:team');
  f.getInput().files = [{name:'large.json',size:28 * 1024 * 1024 + 1,text:async () => '{}'}];
  await f.getListener()();
  assert.equal(f.requests.length, 0);
  assert.match(f.toasts[0][0], /28 MiB/);
});

test('Tool data web export serializes the daemon object response as a bundle', async () => {
  const f = fixture(false), tool = {id:'tool',name:'fixture'};
  f.setAccepted(true);
  await f.context.exportToolData(tool, 'store:team');
  const bundle = JSON.parse(await f.downloads[0].blob.text());
  assert.equal(bundle.format, 'formless.tool-data');
  assert.equal(bundle.values.wide, '9007199254740993');
  assert.equal(f.downloads[0].blob.type, 'application/json');
});

test('Tool data panel resumes after its last key and removes the finished page control', async () => {
  const buttons = [], calls = [];
  let replacement;
  const context = vm.createContext({
    h: (tag, attrs, ...children) => {
      const node = {tag, ...attrs, children, isConnected:true,
        append(child) { children.push(child); },
        replaceWith(next) { replacement = next; }};
      if (tag === 'button' && children[0] === 'Load more keys') buttons.push(node);
      return node;
    },
    relTime: stamp => stamp,
    act: async req => {
      calls.push(JSON.parse(JSON.stringify(req)));
      return {entries:[{key:'second',bytes:4,updated_at:'2026-01-01'}],has_more:false};
    },
  });
  vm.runInContext(section('  function renderToolData(', '  function renderToolDetail('), context);
  const namespace = {namespace:'tool:test',entries:[{key:'first',bytes:1}],has_more:true};
  context.renderToolData({id:'test'}, [namespace]);
  assert.equal(buttons.length, 1);
  await buttons[0].onclick({currentTarget:buttons[0]});
  assert.deepEqual(calls, [{type:'list_tool_data_page',id:'test',namespace:'tool:test',after:'first'}]);
  assert.deepEqual(namespace.entries.map(e=>e.key), ['first','second']);
  assert.equal(replacement.tag, 'section');
  assert.equal(buttons.length, 1);
});
