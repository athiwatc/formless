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

function fixture(exportAsText = true) {
  const confirmations = [], requests = [], downloads = [], dialogs = [], toasts = [];
  let accepted = true, input, listener;
  const bundle = {format:'formless.tool-data',version:2,tool:'fixture',namespace:'store:team',values:{wide:'9007199254740993'}};
  const context = vm.createContext({
    window: {},
    act: async request => { requests.push(request); return request.type === 'export_tool_data' ? (exportAsText ? JSON.stringify(bundle) : bundle) : {value:'masked',masked:true}; },
    ask: async dialog => { confirmations.push(dialog); dialogs.push(dialog); return accepted; },
    selectTool: async () => {}, slug: value => value,
    download: (name, content) => downloads.push({name,content}),
    toast: (...args) => toasts.push(args),
    document: {createElement: () => (input = {addEventListener: (_name, callback) => { listener = callback; }, click: () => {}})},
  });
  const names = ['showToolData','removeToolData','clearToolData','exportToolData','importToolData'];
  const ends = ['  async function removeToolData','  async function clearToolData','  async function exportToolData','  function importToolData','  function renderToolData'];
  vm.runInContext(names.map((name, i) => fn(name, ends[i])).join('\n'), context);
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
  await f.context.exportToolData(tool, 'store:team');
  const raw = f.downloads[0].content;
  const downloaded = JSON.parse(raw);
  assert.equal(typeof downloaded, 'object');
  assert.equal(downloaded.values.wide, '9007199254740993');
  assert.match(f.confirmations.at(-1).text, /may include secrets/);
  const file = {name:'fixture.json',size:raw.length,text:async () => raw};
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
  const bundle = JSON.parse(f.downloads[0].content);
  assert.equal(bundle.format, 'formless.tool-data');
  assert.equal(bundle.values.wide, '9007199254740993');
});
