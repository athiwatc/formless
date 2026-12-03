import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');

function fn(name, asynchronous = false) {
  const prefix = asynchronous ? '  async function ' : '  function ';
  const start = source.indexOf(prefix + name + '(');
  assert.ok(start >= 0, name);
  return source.slice(start, source.indexOf('\n  }', start) + 4);
}

function impact() {
  return {
    dependents: [{
      id: 'consumer',
      name: 'consumer',
      versions: [1, 3],
      paths: [['consumer', 'middle', 'target']],
      path_provenance: [[['code_reference'], ['recorded_invocation']]],
      derived_from: ['code_reference', 'recorded_invocation'],
    }],
    sessions: [],
    recent_invocations: [],
    store_namespaces: [],
  };
}

function fixture({ acknowledge }) {
  const events = [];
  let resolvePreview;
  const context = vm.createContext({
    registryImpact: async () => {
      events.push('preview:start');
      const result = await new Promise(resolve => { resolvePreview = resolve; });
      events.push('preview:ready');
      return result;
    },
    ask: async options => {
      events.push('acknowledgment');
      assert.match(options.text, /1 Tools call this/);
      assert.match(options.text, /v1, v3/);
      assert.match(options.text, /consumer→middle: code_reference/);
      assert.match(options.text, /middle→target: recorded_invocation/);
      return acknowledge;
    },
    toast: () => events.push('toast'),
    act: () => events.push('mutation'),
  });
  vm.runInContext(fn('impactText') + '\n' + fn('retireTool', true), context);
  return { context, events, resolvePreview: result => resolvePreview(result) };
}

test('impact text shows versions and provenance along each dependency edge', () => {
  const context = vm.createContext({});
  vm.runInContext(fn('impactText'), context);
  const text = context.impactText(impact());
  assert.match(text, /consumer \(v1, v3\)/);
  assert.match(text, /consumer → middle → target/);
  assert.match(text, /consumer→middle: code_reference/);
  assert.match(text, /middle→target: recorded_invocation/);
});

test('retirement waits for the preview and acknowledgment before mutation', async () => {
  const f = fixture({ acknowledge: true });
  const operation = f.context.retireTool({ id: 'target', name: 'target', retired: false });
  assert.deepEqual(f.events, ['preview:start']);
  f.resolvePreview(impact());
  await operation;
  assert.deepEqual(f.events, ['preview:start', 'preview:ready', 'acknowledgment', 'mutation']);
});

test('cancelling the impact acknowledgment leaves the Tool unchanged', async () => {
  const f = fixture({ acknowledge: false });
  const operation = f.context.retireTool({ id: 'target', name: 'target', retired: false });
  f.resolvePreview(impact());
  await operation;
  assert.deepEqual(f.events, ['preview:start', 'preview:ready', 'acknowledgment']);
});
