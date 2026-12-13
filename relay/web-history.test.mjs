import { readFileSync } from "node:fs";
import vm from "node:vm";
import test from "node:test";
import assert from "node:assert/strict";

const source = readFileSync(new URL("./web/app.js", import.meta.url), "utf8");
function extract(name, prefix = "function") {
  const start = source.indexOf(`  ${prefix} ${name}(`);
  assert.ok(start >= 0, name);
  const end = source.indexOf("\n  }", start) + 4;
  assert.ok(end > start, name + " end");
  return source.slice(start, end);
}

function historyHarness(request) {
  const context = vm.createContext({
    TRANSCRIPT_PAGE_SIZE: 100,
    request,
    toast() {},
    note() {},
  });
  vm.runInContext([
    extract("sessionPageOptions"),
    extract("olderSessionPageOptions"),
    extract("mergeMessagePage"),
    extract("mergeSessionPage"),
    extract("loadSessionPage", "async function"),
  ].join("\n"), context);
  return context;
}

function historyPaginationHarness(requestFn, connection = {}) {
  const calls = [], toasts = [], notes = [];
  const context = vm.createContext({
    S: {
      historyHasOlder: true,
      historyLoadingOlder: false,
      current: "session",
      sessionLoad: { status: "loaded" },
      messages: [{ id: "m101", seq: 101 }],
      historyRevision: 0,
      channel: {},
      ws: { readyState: 1 },
      local: true,
      ...connection,
    },
    request: request => { calls.push(request); return requestFn(request); },
    toast: message => toasts.push(message),
    note: message => notes.push(message),
    renderHistory() {},
    TRANSCRIPT_PAGE_SIZE: 100,
  });
  vm.runInContext("let sessionSeq = 1;", context);
  vm.runInContext([
    extract("olderSessionPageOptions"),
    extract("mergeMessagePage"),
    extract("loadSessionPage", "async function"),
    extract("loadOlderMessages", "async function"),
  ].join("\n"), context);
  return { context, calls, toasts, notes };
}

test("a 5,000-message reconnect sends only the last seen sequence", () => {
  const h = historyHarness(async () => null);
  const loaded = Array.from({ length: 5000 }, (_, index) => ({ id: `m${index}`, seq: index + 1 }));
  assert.deepEqual(JSON.parse(JSON.stringify(h.sessionPageOptions("session", true, loaded, 12))), {
    id: "session", after_seq: 5000, known_revision: 12,
  });
  assert.deepEqual(JSON.parse(JSON.stringify(h.sessionPageOptions("session", false, []))), {
    id: "session", limit: 100,
  });
  assert.deepEqual(JSON.parse(JSON.stringify(h.olderSessionPageOptions("session", 4901))), {
    id: "session", before_seq: 4901, limit: 100,
  });
});

test("older message pages merge in transcript order", () => {
  const h = historyHarness(async () => null);
  const current = Array.from({ length: 3 }, (_, index) => ({ id: `m${index + 2}`, seq: index + 3 }));
  const merged = h.mergeMessagePage(current, [
    { id: "m1", seq: 2 },
    { id: "m2", seq: 3, content: "edited" },
  ]);
  assert.deepEqual(JSON.parse(JSON.stringify(merged)), [
    { id: "m1", seq: 2 },
    { id: "m2", seq: 3, content: "edited" },
    { id: "m3", seq: 4 },
    { id: "m4", seq: 5 },
  ]);
});

test("an older message link pages back without a full snapshot or retargeting a replaced row", async () => {
  const calls = [], notes = [];
  const tail = Array.from({ length: 100 }, (_, i) => ({ id: `m${i + 201}`, seq: i + 201 }));
  const context = vm.createContext({
    S: { current: "session", messages: tail, historyRevision: 7, historyHasOlder: true, view: "chat" },
    TRANSCRIPT_PAGE_SIZE: 100,
    request: async req => {
      calls.push(req);
      const end = req.before_seq - 1;
      const messages = Array.from({ length: req.limit }, (_, i) => {
        const seq = end - req.limit + 1 + i;
        return { id: `m${seq}`, seq };
      });
      return { messages, history_revision: 7, history_has_older: end > req.limit };
    },
    $: () => ({ classList: { contains: () => false } }),
    historyRender: {},
    reading: {},
    renderHistory() {},
    rendered: new Map(),
    clearMessageHighlight() {},
    note: message => notes.push(message),
  });
  vm.runInContext([
    extract("focusMessage", "async function"),
    extract("sessionPageContainsAnchor"),
    extract("loadBookmarkedSessionPage", "async function"),
    extract("mergeMessagePage"),
    extract("olderSessionPageOptions"),
    extract("loadSessionPage", "async function"),
  ].join("\n"), context);

  await context.focusMessage({ session: "session", seq: 50, id: "m50" });
  assert.deepEqual(calls.map(({ type, before_seq, limit, known_revision }) =>
    [type, before_seq, limit, known_revision]), [
    ["get_session_page", 201, 100, 7],
    ["get_session_page", 101, 100, 7],
  ]);
  assert.equal(context.S.messages.find(message => message.seq === 50).id, "m50");
  assert.equal(context.S.messages.at(-1).seq, 300);
  assert.equal(context.S.historyHasOlder, false);
  assert.deepEqual(notes, []);

  await context.focusMessage({ session: "session", seq: 50, id: "obsolete" });
  assert.deepEqual(notes, ["This message is unavailable in the Session."]);
  assert.equal(calls.length, 2);
});

test("a mutation reset replaces stale cached history with only the new tail", () => {
  const h = historyHarness(async () => null);
  const cached = Array.from({ length: 5000 }, (_, index) => ({ id: `m${index + 1}`, seq: index + 1 }));
  const page = Array.from({ length: 100 }, (_, index) => ({ id: `new${index}`, seq: index + 4901 }));
  const merged = h.mergeSessionPage(cached, page, [{ id: "live", seq: 5001 }], true, true);
  assert.equal(merged.length, 101);
  assert.equal(merged.some(message => message.id === "m1"), false);
  assert.equal(merged.some(message => message.id === "m5000"), false);
  assert.equal(merged.at(-1).id, "live");
});

test("metadata-only transcript edits still fetch full rows and update existing messages", async () => {
  const calls = [];
  let renders = 0;
  const message = { id: "m", seq: 9, content: "unchanged", meta: "old" };
  const context = vm.createContext({
    S: { current: "session", messages: [message], view: "chat", historyRevision: 3 },
    act: async request => {
      calls.push(request);
      return { history_revision: 4, messages: [{ ...message, meta: "updated" }] };
    },
    renderHistory: () => { renders++; },
  });
  vm.runInContext("let sessionSeq=1; let metadataRefreshSeq=0;", context);
  vm.runInContext(extract("refreshEditedMessages", "async function"), context);

  await context.refreshEditedMessages("session");
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [{ type: "get_session", id: "session" }]);
  assert.equal(message.meta, "updated");
  assert.equal(context.S.historyRevision, 4);
  assert.equal(renders, 1);
});

test("older-page rendering leaves viewport restoration to transcript anchoring", async () => {
  const calls = [];
  const box = { scrollTop: 72 };
  const context = vm.createContext({
    S: {
      historyHasOlder: true,
      historyLoadingOlder: false,
      current: "session",
      sessionLoad: { status: "loaded" },
      messages: [{ id: "m3", seq: 3 }],
      channel: {},
      ws: { readyState: 1 },
      local: true,
    },
    $: () => box,
    request: async request => {
      calls.push(request);
      return { messages: [{ id: "m2", seq: 2 }], history_has_older: false };
    },
    TRANSCRIPT_PAGE_SIZE: 100,
    renderHistory: () => { box.scrollTop = 172; },
    toast() {},
    note() {},
  });
  vm.runInContext("let sessionSeq = 1;", context);
  vm.runInContext([
    extract("olderSessionPageOptions"),
    extract("mergeMessagePage"),
    extract("loadSessionPage", "async function"),
    extract("loadOlderMessages", "async function"),
  ].join("\n"), context);

  await context.loadOlderMessages();
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [{ type: "get_session_page", id: "session", before_seq: 3, limit: 100 }]);
  assert.deepEqual(Array.from(context.S.messages, message => message.seq), [2, 3]);
  assert.equal(box.scrollTop, 172);
  assert.equal(context.S.historyHasOlder, false);
});

test("automatic older paging waits for transport readiness and suppresses disconnect races only", async () => {
  const disconnected = historyPaginationHarness(() => {
    throw new Error("request should not start while disconnected");
  }, { channel: null, ws: { readyState: 3 } });
  await disconnected.context.loadOlderMessages({ automatic: true });
  assert.equal(disconnected.calls.length, 0);
  assert.equal(disconnected.context.S.historyLoadingOlder, false);
  assert.deepEqual(disconnected.toasts, []);

  let rejectPending;
  const race = historyPaginationHarness(() => new Promise((_, reject) => { rejectPending = reject; }));
  const loading = race.context.loadOlderMessages({ automatic: true });
  assert.equal(race.calls.length, 1);
  race.context.S.ws.readyState = 3;
  race.context.S.channel = null;
  rejectPending(new Error("not connected to the relay"));
  await loading;
  assert.deepEqual(race.toasts, []);
  assert.equal(race.context.S.historyLoadingOlder, false);

  const serverError = historyPaginationHarness(() => Promise.reject(new Error("history read failed")));
  await serverError.context.loadOlderMessages({ automatic: true });
  assert.deepEqual(serverError.toasts, ["history read failed"]);
});

test("older daemons fall back to the unchanged full-snapshot request", async () => {
  const calls = [];
  const h = historyHarness(async request => {
    calls.push(request);
    if (request.type === "get_session_page") {
      throw Object.assign(new Error("unsupported"), { daemonResponse: true, code: "unsupported" });
    }
    return { messages: [{ id: "legacy", seq: 1 }] };
  });
  const result = await h.loadSessionPage({ id: "session", limit: 100 });
  assert.deepEqual(calls.map(call => call.type), ["get_session_page", "get_session"]);
  assert.equal(result.messages[0].id, "legacy");
});

test("topic-attempt refreshes request only messages after the loaded tail", async () => {
  const calls = [];
  const context = vm.createContext({
    S: {
      current: "session",
      channel: "channel",
      sessionLoad: { id: "session", status: "loaded" },
      messages: [{ id: "last", seq: 5000, content: "tail", meta: "{}" }],
    },
    request: async request => {
      calls.push(request);
      return { messages: [{ id: "new", seq: 5001, content: "next", meta: "{}" }] };
    },
    currentTopicAttempt: () => ({}),
    renderHistory() {},
    renderTopicContext() {},
    toast() {},
    note() {},
    TRANSCRIPT_PAGE_SIZE: 100,
  });
  vm.runInContext("let sessionSeq = 1; let attemptRefresh = null;", context);
  vm.runInContext([
    extract("sessionPageOptions"),
    extract("mergeMessagePage"),
    extract("loadSessionPage", "async function"),
    extract("refreshAttemptTranscript", "async function"),
  ].join("\n"), context);

  await context.refreshAttemptTranscript();
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [{ type: "get_session_page", id: "session", after_seq: 5000 }]);
  assert.deepEqual(Array.from(context.S.messages, message => message.seq), [5000, 5001]);
});

test("explicit transcript edits retain the full-snapshot path", async () => {
  const calls = [];
  const h = historyHarness(async request => {
    calls.push(request);
    return { messages: [] };
  });
  await h.loadSessionPage({ id: "session" }, { full: true });
  assert.deepEqual(calls.map(call => call.type), ["get_session"]);
});
