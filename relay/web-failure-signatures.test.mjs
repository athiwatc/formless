import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('./web/index.html', import.meta.url), 'utf8');
const fn = name => {
  const start = source.search(new RegExp('  (?:async )?function ' + name + '\\('));
  assert.ok(start >= 0, name);
  return source.slice(start, source.indexOf('\n  }', start) + 4);
};

class Element {
  constructor(tag) {
    this.tagName = tag.toUpperCase();
    this.children = [];
    this.attributes = new Map();
    this.listeners = new Map();
    this.className = '';
    this.type = '';
    this.classList = { contains: value => this.className.split(/\s+/).includes(value) };
  }
  append(...children) { this.children.push(...children); }
  replaceChildren(...children) { this.children = [...children]; }
  setAttribute(name, value) { this.attributes.set(name, value); }
  getAttribute(name) { return this.attributes.get(name) || null; }
  hasAttribute(name) { return this.attributes.has(name); }
  addEventListener(name, callback) { this.listeners.set(name, callback); }
  text() { return this.children.map(child => child instanceof Element ? child.text() : String(child)).join(''); }
  descendants() { return this.children.flatMap(child => child instanceof Element ? [child, ...child.descendants()] : []); }
}

function fixture() {
  const root = new Element('section');
  const signature = {
    id: 'sig-403', error_class: 'host-403', target: 'api.example.test', failures: 2,
    status: 'active', affected_tools: [{ tool_name: 'catalog', failures: 2, status: 'active' }],
    affected_sessions: ['session-a', 'session-b'], first_seen: '2025-01-01T00:00:00Z',
    last_seen: '2025-01-02T00:00:00Z', example: 'HTTP 403 from https://api.example.test',
  };
  const S = {
    failureSignatures: [signature], selectedFailureSignature: signature.id,
    failureSignatureInvocations: [{ invocation_id: 'invocation-a', tool_name: 'catalog',
      session_id: 'session-a', outcome: 'failure', created_at: '2025-01-02T00:00:00Z',
      error: 'HTTP 403 from https://api.example.test' }],
    failureSignatureNextOffset: null,
  };
  const context = vm.createContext({
    S,
    Node: Element,
    document: { createElement: tag => new Element(tag) },
    $: () => root,
    uiFormat: value => String(value),
  });
  vm.runInContext([fn('configureTextInput'), fn('h'), fn('renderFailureSignatures'),
    fn('loadMoreFailureSignatureInvocations')].join('\n'), context);
  return { context, root, S, signature };
}

test('Metrics renders selectable signatures and their redacted Invocation history', () => {
  const { context, root, signature } = fixture();
  let selected;
  context.selectFailureSignature = id => { selected = id; };
  context.renderFailureSignatures();
  const text = root.text();
  for (const value of ['Failures · 1 active signatures', 'host-403', 'catalog (2, active)', 'session-a, session-b',
    'Redacted example: HTTP 403', 'invocation-a', 'Underlying Invocations', 'failure']) {
    assert.ok(text.includes(value), `missing ${value}: ${text}`);
  }
  root.descendants().find(node => node.tagName === 'BUTTON').listeners.get('click')();
  assert.equal(selected, signature.id);
  assert.match(html, /id="failure-signatures"/);
  assert.match(source, /renderFailureSignatures\(\);\s*\n  }/);
});

test('Metrics shows the empty state when no failure signatures exist', () => {
  const { context, root, S } = fixture();
  S.failureSignatures = [];
  context.renderFailureSignatures();
  assert.match(root.text(), /No failure signatures recorded\./);
});

test('Metrics loads the accessible next page of Invocation history', async () => {
  const { context, root, S } = fixture();
  S.failureSignatureNextOffset = 100;
  const next = { invocation_id: 'invocation-b', tool_name: 'catalog', session_id: 'session-b',
    outcome: 'failure', created_at: '2025-01-03T00:00:00Z', error: 'HTTP 403' };
  context.act = async request => {
    assert.deepEqual(JSON.parse(JSON.stringify(request)), {
      type: 'list_failure_signature_invocations', signature_id: 'sig-403', offset: 100,
    });
    return { invocations: [next], next_offset: null };
  };
  context.renderFailureSignatures();
  const more = root.descendants().find(node => node.tagName === 'BUTTON' && node.text().includes('Load more'));
  assert.ok(more);
  await more.listeners.get('click')();
  assert.equal(S.failureSignatureInvocations.length, 2);
  assert.equal(S.failureSignatureNextOffset, null);
  assert.ok(root.text().includes('invocation-b'));
  assert.ok(!root.text().includes('Load more Invocations'));
});
