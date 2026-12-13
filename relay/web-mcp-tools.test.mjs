import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';
import { setImmediate } from 'node:timers/promises';
import { localePolicy } from './test-web-render.mjs';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
function fn(name, prefix = '') {
  const start = source.indexOf('  ' + prefix + 'function ' + name + '(');
  assert.ok(start >= 0, name);
  return source.slice(start, source.indexOf('\n  }', start) + 4);
}

const context = vm.createContext({ uiLocaleTag: () => 'en' });
vm.runInContext(localePolicy, context);
vm.runInContext(
  ['uiLocale', 'uiFormat', 'mcpToolAccessLabel', 'mcpToolListingReported', 'mcpToolCostSummary', 'mcpToolCostBasis', 'mcpToolDisableMessages'].map((name) => fn(name)).join('\n'),
  context,
);

test('MCP tool view distinguishes the fresh prefix from find_tools reachability', () => {
  assert.equal(context.mcpToolAccessLabel({
    enabled: true,
    listed_in_new_session_prefix: true,
    reachable_via_find_tools: true,
  }), 'fresh Session');
  assert.equal(context.mcpToolAccessLabel({
    enabled: true,
    listed_in_new_session_prefix: false,
    reachable_via_find_tools: true,
  }), 'find_tools');
  assert.equal(context.mcpToolAccessLabel({ enabled: true }), 'unknown');
  assert.equal(context.mcpToolAccessLabel({ enabled: false, off_no_longer_offered: true }),
    'off, no longer offered (turn on to forget)');
  assert.equal(context.mcpToolAccessLabel({
    enabled: false,
    listed_in_new_session_prefix: true,
    reachable_via_find_tools: true,
  }), 'fresh Session', 'a saved off preference does not change access before sync');
  assert.equal(context.mcpToolCostSummary({
    enabled_tokens: 1234567,
    find_tools_tokens: 34,
    tools: [{
      enabled: true,
      listed_in_new_session_prefix: true,
      reachable_via_find_tools: true,
    }],
  }), 'Fresh Session MCP prefix: ~1,234,567 tokens; ~34 tokens are reachable via find_tools but not listed in that prefix.');
  assert.equal(context.mcpToolCostSummary({
    enabled_tokens: 21,
    find_tools_tokens: 34,
    tools: [{ enabled: true }],
  }),
    'MCP prefix and find_tools token totals: not reported by this daemon.');
  assert.equal(context.mcpToolListingReported({
    enabled_tokens: 21,
    find_tools_tokens: 34,
    tools: [{
      enabled: true,
      listed_in_new_session_prefix: true,
      reachable_via_find_tools: true,
    }],
  }), true);
  assert.equal(context.mcpToolCostBasis({ enabled_tokens: 21 }),
    'Cost source not reported by this daemon.');
});

test('MCP modal serializes toggles and refreshes in place without reopening after dismissal', async () => {
  const pending = [];
  const dialogs = [];
  const notes = [];
  let open = false;
  const client = vm.createContext({
    uiLocaleTag: () => 'en',
    document: { activeElement: {} },
    h(tag, props, ...children) {
      return {
        tag, props, children: children.flat(Infinity),
        get isConnected() { return open; },
        replaceChildren(...children) { this.children = children; },
      };
    },
    activeDialog() { return null; },
    act(request) {
      return new Promise((resolve) => pending.push({ request, resolve }));
    },
    descriptionReviewCard() {},
    modal(_title, body) { dialogs.push(body); open = true; },
    note(message) { notes.push(message); },
    refreshSettings() {},
  });
  vm.runInContext(localePolicy, client);
  vm.runInContext(
    ['uiLocale', 'uiFormat', 'mcpToolAccessLabel', 'mcpToolListingReported', 'mcpToolCostSummary', 'mcpToolCostBasis', 'mcpToolDisableMessages'].map((name) => fn(name)).join('\n')
      + '\n' + fn('showMcpTools', 'async '),
    client,
  );
  function boxes(node) {
    if (node?.tag === 'input') return [node];
    return node?.children?.flatMap(boxes) ?? [];
  }
  function respond(type, result) {
    const call = pending.shift();
    assert.equal(call?.request.type, type);
    call.resolve(result);
  }
  function listing(firstEnabled) {
    return {
      enabled_tokens: firstEnabled ? 21 : 10,
      find_tools_tokens: 0,
      tools: ['first', 'second'].map((name, i) => ({
        name, enabled: i !== 0 || firstEnabled,
        listed_in_new_session_prefix: i !== 0 || firstEnabled,
        reachable_via_find_tools: i !== 0 || firstEnabled,
        tokens: 10,
      })),
    };
  }
  const disableResult = { sync_pending: false, affected_sessions: [] };
  const setup = client.showMcpTools('inventory');
  respond('list_mcp_tools', listing(true));
  await setup;
  const [first, second] = boxes(dialogs[0]);
  first.checked = false;
  const toggle = first.onchange();
  assert.ok(second.disabled);
  second.checked = false;
  await second.onchange();
  assert.equal(second.checked, true);
  assert.equal(pending.length, 1);
  respond('set_mcp_tool_enabled', disableResult);
  await setImmediate();
  assert.ok(second.disabled, 'keep controls locked during the refresh');
  respond('list_mcp_tools', listing(false));
  await toggle;
  assert.equal(dialogs.length, 1, 'replace content, not the dialog');
  const [updatedFirst, updatedSecond] = boxes(dialogs[0]);
  assert.notEqual(updatedFirst, first);
  assert.equal(updatedFirst.checked, false);
  assert.equal(updatedSecond.checked, true);

  updatedFirst.checked = true;
  const pendingEnable = updatedFirst.onchange();
  respond('set_mcp_tool_enabled', { enabled: true, sync_pending: true });
  await setImmediate();
  assert.equal(notes.at(-1), 'Tool preference saved; server sync is pending.');
  respond('list_mcp_tools', listing(true));
  await pendingEnable;
  const [latestFirst, latestSecond] = boxes(dialogs[0]);
  assert.equal(latestFirst.checked, true);

  latestSecond.checked = false;
  const dismissedToggle = latestSecond.onchange();
  respond('set_mcp_tool_enabled', disableResult);
  await setImmediate();
  open = false;
  respond('list_mcp_tools', listing(true));
  await dismissedToggle;
  assert.equal(dialogs.length, 1);
  assert.equal(boxes(dialogs[0])[0], latestFirst, 'ignore a refresh result after dismissal');
});

test('disabling an MCP tool reports each pinned Session and compaction timing', () => {
  assert.deepEqual(Array.from(context.mcpToolDisableMessages({
    sync_pending: false,
    affected_sessions: [
      { id: 's1', name: 'Draft', tokens: 55 },
      { id: 's2', name: 'Review', tokens: 34 },
    ],
  })), [
    "Session 'Draft' (s1) retains ~55 tokens of this Tool's pinned definition until its next compaction. New Sessions reflect the availability change now; replacement filler may offset the prefix change.",
    "Session 'Review' (s2) retains ~34 tokens of this Tool's pinned definition until its next compaction. New Sessions reflect the availability change now; replacement filler may offset the prefix change.",
  ]);
  assert.deepEqual(Array.from(context.mcpToolDisableMessages({
    sync_pending: false,
    affected_sessions: [],
  })), [
    'No active Session has this Tool pinned; new Sessions reflect the availability change now.',
  ]);
  assert.deepEqual(Array.from(context.mcpToolDisableMessages({
    sync_pending: true,
    affected_sessions: [],
  })), [
    'No active Session has this Tool pinned; availability changes for new Sessions after a successful MCP server sync.',
  ]);
  assert.deepEqual(Array.from(context.mcpToolDisableMessages({ enabled: false })), [
    'MCP sync and affected-Session status not reported by this daemon.',
  ]);
});
