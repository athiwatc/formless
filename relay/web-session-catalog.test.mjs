import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
const functions = source.slice(source.indexOf('  function sessionCatalog()'), source.indexOf('  async function refreshTools()'));
function fixture() {
  const S = { ws: {}, channel: {}, sessions: [] }, calls = [], errors = [];
  const c = vm.createContext({ S, request: req => new Promise((resolve, reject) => calls.push({req, resolve, reject})),
    renderSessions() {}, renderStatus() {}, renderComposer() {}, note() {}, toast: message => errors.push(message) });
  vm.runInContext(functions, c);
  return { c, S, calls, errors };
}
const page = (ids, cursor) => ({ sessions: ids.map(id => ({id})), next_cursor: cursor });
const ids = S => Array.from(S.sessions, s => s.id);
test('bounded pages preserve the active Session and apply events concurrent with a read', async () => {
  const { c, S, calls } = fixture();
  let read = c.refreshSessions();
  assert.equal(calls[0].req.limit, 50);
  calls[0].resolve(page(['a', 'b'], 'next')); await read;
  read = c.refreshSessions(true); await c.refreshSessions(true);
  assert.equal(calls.length, 2);
  assert.equal(calls[1].req.cursor, 'next');
  calls[1].resolve(page(['b', 'c'], null)); await read;
  assert.deepEqual(ids(S), ['a', 'b', 'c']);
  S.current = 'c';
  read = c.refreshSessions();
  S.catalog.request.set('a', null);
  calls[2].resolve(page(['a', 'b'], 'next')); await read;
  assert.deepEqual(ids(S), ['c', 'b']);
});
test('unsupported daemons use legacy listing until the connection changes', async () => {
  const { c, S, calls, errors } = fixture();
  let read = c.refreshSessions();
  calls[0].reject(Object.assign(new Error('unknown command'), {code:'unsupported'}));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls[1].req.type, 'list_sessions');
  calls[1].resolve([{id:'a'}]); await read;
  read = c.refreshSessions();
  assert.equal(calls[2].req.type, 'list_sessions');
  S.ws = {};
  const fresh = c.refreshSessions();
  calls[3].reject(new Error('offline'));
  await fresh;
  calls[2].resolve([{id:'stale'}]); await read;
  assert.equal(calls.length, 4);
  assert.deepEqual(errors, ['offline']);
  assert.ok(!ids(S).includes('stale'));
});
test('off-page links use a filtered bounded lookup independent of the sidebar cursor', async () => {
  const { c, S, calls } = fixture();
  c.sessionCatalog().cursor = 'sidebar';
  const read = c.catalogSession('target');
  assert.equal(calls[0].req.query, 'target');
  calls[0].resolve(page(['same-name'], 'search-next'));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls[1].req.cursor, 'search-next');
  calls[1].resolve(page(['target'], null)); assert.equal((await read).id, 'target');
  assert.deepEqual(ids(S), ['target']);
  assert.equal(S.catalog.cursor, 'sidebar');
});
