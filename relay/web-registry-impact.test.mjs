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

test('incomplete coverage warns rather than treating zero known callers as none', async () => {
  const events = [];
  const context = vm.createContext({
    act: async request => {
      events.push(request.type);
      return { ...impact(), dependents: [], module_sources_incomplete: true };
    },
    toast: (text, error) => {
      assert.equal(error, true);
      assert.match(text, /Impact preview incomplete/);
      events.push('warning');
    },
  });
  vm.runInContext([fn('registryImpact', true), fn('retireTool', true)].join('\n'), context);
  await context.retireTool({ id: 'target', name: 'target', retired: false });
  assert.deepEqual(events, ['preview_registry_impact', 'warning']);
});

test('projected module history reviews the selected version before rollback', async () => {
  const detail = {
    module: { id: 'target', name: 'target', current_version: 3 },
    versions: [{ version: 3, code: 'current body' }],
    version_summaries: [1, 2, 3].map(version => ({ version })),
    used_by: [],
  };
  const events = [];
  let rollback;
  let acknowledged = false;
  const context = vm.createContext({
    S: { moduleEditing: false },
    h: () => ({ append() {} }),
    descriptionReviewCard: () => null,
    registryHistory: (kind, projection, onRollback) => {
      assert.equal(kind, 'module');
      assert.equal(projection, detail);
      rollback = onRollback;
    },
    registryImpact: async (id, kind, action) => {
      events.push([id, kind, action]);
      return impact();
    },
    ask: async options => {
      events.push(options.title);
      assert.match(options.text, /1 Tools call this/);
      assert.match(options.text, /consumer \(v1, v3\)/);
      return acknowledged;
    },
    act: async request => {
      events.push([request.type, request.id, request.version]);
      return true;
    },
    openModule: id => events.push(['reload', id]),
  });
  vm.runInContext([fn('impactText'), fn('rollbackModule', true), fn('moduleDetail')].join('\n'), context);
  context.moduleDetail(detail);
  const review = [['target', 'module', 'rollback'], 'Roll back target to v1?'];
  await rollback(1);
  assert.deepEqual(events, review);
  acknowledged = true;
  await rollback(1);
  assert.deepEqual(events, [...review, ...review, ['rollback_module', 'target', 1], ['reload', 'target']]);
});
