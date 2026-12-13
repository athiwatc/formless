import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
const start = source.indexOf('  window.addEventListener("hashchange", () => {');
const listener = source.slice(start, source.indexOf('\n  });', start) + 6);

test('a local Session destination survives sign-in in the same tab', () => {
  const S = { channel: null, linkedSession: null };
  let fragment, hashchange, signIns = 0;
  vm.runInNewContext(listener, {
    S, window: { addEventListener: (_, callback) => { hashchange = callback; } },
    hashParams: () => fragment,
    document: { querySelector: () => ({}) },
    history: { replaceState() {} }, location: { pathname: '/' },
    cancelReconnect() {}, connectLocal() { signIns++; },
  });

  fragment = { s: 'linked-session' };
  hashchange();
  assert.equal(S.linkedSession, 'linked-session');
  fragment = { local: 'inert-fixture-marker' };
  hashchange();
  assert.equal(signIns, 1);
  assert.equal(S.linkedSession, 'linked-session');
});

test('a local listener shutdown leaves the offline workspace open and schedules a retry', async () => {
  const start = source.indexOf('  async function connectLocal(');
  const connectLocal = source.slice(start, source.indexOf('\n  }', start) + 4);
  const S = { channel: { local: true }, localConnected: true, daemonOnline: true, pending: new Map() };
  let workspaceUpdates = 0, signInPrompts = 0, retries = 0;
  const context = vm.createContext({
    S, URL, location: { origin: 'http://127.0.0.1:4040', protocol: 'http:' }, WebSocket: class {},
    LOCAL_PROTOCOL: 'formless-local-v1',
    localSession: () => 'inert-fixture-marker', validLocalSession: () => true,
    clearTimeout() {}, clearPullTracking() {}, clearLiveState() {}, activateStorageScope() {},
    renderAll() { workspaceUpdates++; },
    showPair() { signInPrompts++; },
    scheduleReconnect() { retries++; },
  });

  vm.runInContext(connectLocal, context);
  await context.connectLocal(null);
  S.ws.onclose({ code: 1001 });
  assert.equal(S.daemonOnline, false);
  assert.equal(workspaceUpdates, 1);
  assert.equal(retries, 1);
  assert.equal(signInPrompts, 0);
});
