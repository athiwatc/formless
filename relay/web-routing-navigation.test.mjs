import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
function fn(name) {
  const match = new RegExp('  (?:async )?function ' + name + '\\(').exec(source);
  return match ? source.slice(match.index, source.indexOf('\n  }', match.index) + 4) : '';
}

test('routing Session navigation closes its modal before opening the Session', async () => {
  const calls = [];
  const context = vm.createContext({
    openSession: async id => { calls.push(`open:${id}`); },
  });
  vm.runInContext(fn('openRoutingSession'), context);
  await context.openRoutingSession('session-id', () => calls.push('close'));
  assert.deepEqual(calls, ['close', 'open:session-id']);
  assert.match(source, /onclick: \(\) => openRoutingSession\(d\.session_id, closeRouting\)/);
});

test('routing Run navigation dismisses the routing modal before opening Run details', () => {
  assert.match(source, /showRoutingRun\(sessionId, runId, closeRouting\)[\s\S]*?closeRouting\(\);[\s\S]*?await openSession\(sessionId, true\)/);
  assert.match(source, /showRoutingRun\(d\.session_id, d\.run_id, closeRouting\)/);
});
