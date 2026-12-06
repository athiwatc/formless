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
