import assert from 'node:assert/strict';
import test from 'node:test';
import createClient from './web/app.js';
import { createRenderFixture } from './test-web-render.mjs';

const walk = node => [node, ...(node.childNodes ?? []).flatMap(walk)];

test('message, tool name, arguments and fenced code keep literal markup in text nodes', () => {
  const { client, writes } = createRenderFixture();
  const message = '<b>literal message</b>';
  const tool = '<i>literal tool</i>';
  const argument = '<em>literal argument</em>';
  const code = '<mark>literal code</mark>';
  const args = JSON.stringify({ label: argument });
  const prose = client.markdown('**Response:** ' + message);
  const chip = client.toolCallChip({ function: { name: tool, arguments: args } });
  chip.open = true;
  chip.dispatchEvent({ type: 'toggle' });
  const block = client.markdown('```html\n' + code + '\n```');
  for (const [root, tag, expected] of [
    [prose, 'P', 'Response: ' + message], [chip, 'SPAN', '⚙ ' + tool],
    [chip, 'PRE', args], [block, 'CODE', code],
  ]) {
    const target = walk(root).find(node => node.tagName === tag && node.textContent === expected);
    assert.ok(target, tag + ': ' + expected);
    const nodes = walk(target);
    assert.equal(nodes.filter(node => node.nodeType === 3).map(node => node.textContent).join(''), expected);
    assert.ok(nodes.every(node => !['B', 'I', 'EM', 'MARK'].includes(node.tagName)));
  }
  assert.equal(walk(prose).find(node => node.tagName === 'STRONG').textContent, 'Response:');
  assert.deepEqual(writes, []);
});

test('client request encoding preserves Unicode and the protocol envelope without a browser', () => {
  const { encodeRequest } = createClient();
  const request = { type: 'rename_session', id: 's', name: 'คำถาม: "one"\nสอง' };
  assert.deepEqual(JSON.parse(encodeRequest(42, request)), { id: 42, protocol: 1, request });
});

test('message and tool event reducers reconcile duplicates without reverting a completed entry', () => {
  const { reduceMessage, reduceToolStart } = createClient();
  const messages = [], tools = [];
  const append = { type: 'message_appended', message: { id: 'm', content: 'draft' } };
  const complete = { type: 'message_complete', message: { id: 'm', content: 'answer' } };
  assert.equal(reduceMessage(messages, append), true);
  assert.equal(reduceMessage(messages, complete), true);
  assert.equal(reduceMessage(messages, append), false);
  assert.deepEqual(messages, [complete.message]);
  const start = { type: 'tool_call_started', invocation_id: 'i', tool_name: 'lookup', version: 1 };
  reduceToolStart(tools, start, 10);
  reduceToolStart(tools, start, 20);
  assert.equal(tools.length, 1);
  assert.equal(tools[0].started, 10);
  tools[0].status = 'ok';
  reduceToolStart(tools, start, 30);
  assert.equal(tools.length, 1);
  assert.equal(tools[0].status, 'ok');
  const pending = { invocationId: 'i', started: 5, metadataPending: true, status: 'running' };
  reduceToolStart([pending], start, 40);
  assert.equal(pending.metadataPending, false);
  assert.equal(pending.name, 'lookup');
  assert.equal(pending.started, 5);
});
