import { readFileSync } from "node:fs";
import vm from "node:vm";
import test from "node:test";
import assert from "node:assert/strict";

const source = readFileSync(new URL("./web/app.js", import.meta.url), "utf8");
const start = source.indexOf("  const resourceSnapshotTypes = {");
const end = source.indexOf("\n  async function refreshTools()", start);
assert.ok(start >= 0 && end > start, "resource snapshot helper block");
const helper = source.slice(start, end) + "\nglobalThis.fetchResourceSnapshot = fetchResourceSnapshot;";

function resourceHarness(request) {
  const context = vm.createContext({
    S: { channel: {}, ws: {}, local: false, room: "relay-room", storageScope: "relay:relay-room" },
    request,
    resourceSnapshots: {
      tools: { version: null, supported: null, scope: null, scopeLocal: null, scopeRoom: null, supportChannel: null, requestId: 0 },
      settings: { version: null, supported: null, scope: null, scopeLocal: null, scopeRoom: null, supportChannel: null, requestId: 0 },
      proposals: { version: null, supported: null, scope: null, scopeLocal: null, scopeRoom: null, supportChannel: null, requestId: 0 },
    },
    toast() {},
    note() {},
  });
  vm.runInContext(helper, context);
  return context;
}

test("unchanged Tools, Settings, and Proposals snapshots omit their payloads", async () => {
  const calls = [];
  const h = resourceHarness(async request => {
    calls.push(request);
    if (request.known_version) return { version: request.known_version, unchanged: true };
    return { version: `${request.type}-v1`, unchanged: false, value: [{ id: request.type }] };
  });

  for (const [name, type, legacy] of [
    ["tools", "get_tools_snapshot", "list_tools"],
    ["settings", "get_settings_snapshot", "get_settings"],
    ["proposals", "get_proposals_snapshot", "list_proposals"],
  ]) {
    const initial = await h.fetchResourceSnapshot(name, legacy);
    assert.equal(initial.unchanged, false);
    assert.equal(initial.value[0].id, type);
    const reconnect = await h.fetchResourceSnapshot(name, legacy);
    assert.equal(reconnect.unchanged, true);
  }

  assert.deepEqual(calls.map(call => call.type), [
    "get_tools_snapshot", "get_tools_snapshot",
    "get_settings_snapshot", "get_settings_snapshot",
    "get_proposals_snapshot", "get_proposals_snapshot",
  ]);
  assert.deepEqual(calls.map(call => call.known_version), [
    null, "get_tools_snapshot-v1", null, "get_settings_snapshot-v1", null, "get_proposals_snapshot-v1",
  ]);
});

test("older daemons use legacy resource reads after one unsupported snapshot request", async () => {
  const calls = [];
  const h = resourceHarness(async request => {
    calls.push(request.type);
    if (request.type === "get_tools_snapshot") {
      throw Object.assign(new Error("unsupported"), { daemonResponse: true, code: "unsupported" });
    }
    return [{ id: "legacy-tool" }];
  });

  assert.equal((await h.fetchResourceSnapshot("tools", "list_tools")).value[0].id, "legacy-tool");
  assert.equal((await h.fetchResourceSnapshot("tools", "list_tools")).value[0].id, "legacy-tool");
  assert.deepEqual(calls, ["get_tools_snapshot", "list_tools", "list_tools"]);
});

test("resource versions survive a brief reconnect but not a daemon-scope change", async () => {
  const calls = [];
  const h = resourceHarness(async request => {
    calls.push(request);
    if (request.known_version) return { version: request.known_version, unchanged: true };
    return { version: `version-${calls.length}`, unchanged: false, value: [] };
  });

  await h.fetchResourceSnapshot("tools", "list_tools");
  h.S.channel = {};
  h.S.ws = {};
  await h.fetchResourceSnapshot("tools", "list_tools");
  assert.equal(calls[1].known_version, "version-1");

  h.S.storageScope = "relay:another-room";
  h.S.room = "another-room";
  await h.fetchResourceSnapshot("tools", "list_tools");
  assert.equal(calls[2].known_version, null);
});

test("stale asynchronous snapshots cannot overwrite the newest resource version", async () => {
  const pending = [];
  const h = resourceHarness(request => new Promise(resolve => pending.push({ request, resolve })));
  const stale = h.fetchResourceSnapshot("settings", "get_settings");
  const newest = h.fetchResourceSnapshot("settings", "get_settings");

  pending[1].resolve({ version: "new", unchanged: false, value: [{ id: "new" }] });
  assert.deepEqual(JSON.parse(JSON.stringify(await newest)), { unchanged: false, value: [{ id: "new" }] });
  pending[0].resolve({ version: "old", unchanged: false, value: [{ id: "old" }] });
  assert.equal(await stale, null);
  assert.equal(h.resourceSnapshots.settings.version, "new");
});
