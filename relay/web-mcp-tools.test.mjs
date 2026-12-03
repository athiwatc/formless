import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
function fn(name) {
  const start = source.indexOf('  function ' + name + '(');
  assert.ok(start >= 0, name);
  return source.slice(start, source.indexOf('\n  }', start) + 4);
}

const context = vm.createContext({});
vm.runInContext(
  ['mcpToolAccessLabel', 'mcpToolListingReported', 'mcpToolCostSummary', 'mcpToolDisableMessages'].map(fn).join('\n'),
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
  assert.equal(context.mcpToolCostSummary({
    enabled_tokens: 21,
    find_tools_tokens: 34,
    tools: [{
      enabled: true,
      listed_in_new_session_prefix: true,
      reachable_via_find_tools: true,
    }],
  }), 'Fresh Session MCP prefix: ~21 tokens; ~34 tokens are reachable via find_tools but not listed in that prefix.');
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
});

test('disabling an MCP tool reports each pinned Session and compaction timing', () => {
  assert.deepEqual(Array.from(context.mcpToolDisableMessages({
    sync_pending: false,
    affected_sessions: [
      { id: 's1', name: 'Draft', tokens: 55 },
      { id: 's2', name: 'Review', tokens: 34 },
    ],
  })), [
    "Session 'Draft' (s1) keeps ~55 tokens listed until its next compaction; the saving and de-listing take effect then. New Sessions reflect the change now.",
    "Session 'Review' (s2) keeps ~34 tokens listed until its next compaction; the saving and de-listing take effect then. New Sessions reflect the change now.",
  ]);
  assert.deepEqual(Array.from(context.mcpToolDisableMessages({ enabled: false })), [
    'MCP sync and affected-Session status not reported by this daemon.',
  ]);
});
