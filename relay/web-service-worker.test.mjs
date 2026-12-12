import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { webcrypto } from "node:crypto";

const source = readFileSync(new URL("./web/sw.js", import.meta.url), "utf8");
const manifest = JSON.parse(readFileSync(new URL("./web/manifest.webmanifest", import.meta.url), "utf8"));
function workerListeners({ self: worker = {}, ...globals } = {}) {
  const listeners = {};
  runInNewContext(source, {
    self: { ...worker, addEventListener: (type, handler) => { listeners[type] = handler; } },
    location: { origin: "https://formless.example" }, URL, Response, crypto: webcrypto, ...globals,
  });
  return listeners;
}
function fetchEvent({ fetch, caches, path = "/app.js", method = "GET", request, globals = {} }) {
  const listeners = {};
  runInNewContext(source, {
    self: { addEventListener: (type, handler) => { listeners[type] = handler; } },
    location: { origin: "https://formless.example" }, URL, Response, fetch, caches,
    ...globals,
  });
  const pending = [];
  const event = {
    request: request || new Request(new URL(path, "https://formless.example"), { method }),
    respondWith(response) { this.response = response; },
    waitUntil(work) { pending.push(work); },
  };
  listeners.fetch(event);
  return { event, pending };
}

function pushRotationDatabase(records) {
  let initialized = false;
  const store = {
    get(key) {
      const request = {};
      queueMicrotask(() => { request.result = records.get(key); request.onsuccess?.(); });
      return request;
    },
    put(value, key) { records.set(key, structuredClone(value)); },
    delete(key) { records.delete(key); },
  };
  const database = {
    objectStoreNames: { contains: name => initialized && name === "rotations" },
    createObjectStore() { initialized = true; return store; },
    transaction() {
      const transaction = { objectStore: () => store };
      setTimeout(() => transaction.oncomplete?.(), 0);
      return transaction;
    },
    close() {},
  };
  return {
    open() {
      const request = {};
      queueMicrotask(() => {
        request.result = database;
        if (!initialized) request.onupgradeneeded?.();
        request.onsuccess?.();
      });
      return request;
    },
  };
}

function shareDatabase(records) {
  const store = {
    put(share) {
      records.set(share.token, share);
      queueMicrotask(() => transaction.oncomplete?.());
    },
  };
  let transaction;
  const db = {
    objectStoreNames: { contains: () => true },
    createObjectStore() {},
    transaction() {
      transaction = { objectStore: () => store };
      return transaction;
    },
    close() {},
  };
  return {
    open() {
      const request = {};
      queueMicrotask(() => {
        request.result = db;
        request.onsuccess?.();
      });
      return request;
    },
  };
}

test("network response is immediate while waitUntil retains the shell cache write", async () => {
  let completeWrite, storedPath, storedResponse, finished = false;
  const write = new Promise(resolve => { completeWrite = resolve; });
  const response = new Response("updated shell");
  const { event, pending } = fetchEvent({
    fetch: async () => response,
    caches: { open: async () => ({ put: (path, copy) => {
      storedPath = path; storedResponse = copy; return write;
    } }) },
  });
  assert.equal(await event.response, response);
  assert.equal(pending.length, 1);
  const lifetime = pending[0].then(() => { finished = true; });
  await Promise.resolve();
  assert.equal(finished, false);
  assert.equal(storedPath, "/app.js");
  assert.equal(await storedResponse.text(), "updated shell");
  assert.equal(await response.text(), "updated shell");
  completeWrite();
  await lifetime;
  assert.equal(finished, true);
});

test("cache open/write failures do not reject the event lifetime or replace the network response", async () => {
  for (const step of ["open", "put"]) {
    const response = new Response("online");
    const fail = async () => { throw new Error("quota exceeded"); };
    const { event, pending } = fetchEvent({
      fetch: async () => response,
      caches: { open: step === "open" ? fail : async () => ({ put: fail }) },
    });
    assert.equal(await event.response, response);
    assert.equal(pending.length, 1);
    await Promise.all(pending);
  }
});

test("offline index alias still falls back to the cached root", async () => {
  const cached = new Response("offline shell");
  const { event, pending } = fetchEvent({
    path: "/index.html",
    fetch: async () => { throw new Error("offline"); },
    caches: { match: async path => { assert.equal(path, "/"); return cached; } },
  });
  assert.equal(await event.response, cached);
  assert.equal(pending.length, 0);
});

test("unsuccessful responses and non-shell requests do not write to the cache", async () => {
  const response = new Response("not found", { status: 404 });
  for (const path of ["/app.js", "/auth", "https://other.example/app.js"]) {
    const { event, pending } = fetchEvent({ path, fetch: async () => response, caches: {} });
    assert.equal(await event.response, path === "/app.js" ? response : undefined);
    assert.equal(pending.length, 0);
  }
});

test("installed app shortcuts route to Main Chat and approvals", () => {
  assert.deepEqual(manifest.shortcuts.map(shortcut => [shortcut.name, shortcut.url, shortcut.description]), [
    ["New Session", "/?action=new-session", "Create a blank or templated Session in Formless."],
    ["Main Chat", "/?action=main-chat", "Open Main Chat in Formless."],
    ["Approvals", "/?view=approvals", "Manage tool grants in Formless."],
  ]);
});

test("subscription rotation restores the relay subscription and notifies open app tabs", async () => {
  const messages = [], subscribed = [];
  const old = { endpoint: "https://fcm.googleapis.com/old-token", unsubscribe: async () => true };
  const registration = {
    scope: "https://formless.example/",
    pushManager: {
      getSubscription: async () => old,
      subscribe: async options => { subscribed.push(options); return { endpoint: "https://fcm.googleapis.com/new-token" }; },
    },
  };
  const local = { type: "window", url: "https://formless.example/", postMessage: message => messages.push(message) };
  const foreign = { type: "window", url: "https://other.example/", postMessage: () => assert.fail("foreign tabs must not receive relay state") };
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [local, foreign] } },
    fetch: async url => {
      assert.equal(String(url), "https://formless.example/push/key");
      return { ok: true, json: async () => ({ key: "AQID" }) };
    },
    atob,
  });
  let lifetime;
  listeners.pushsubscriptionchange({
    oldSubscription: old,
    newSubscription: null,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(subscribed.length, 1);
  assert.equal(subscribed[0].userVisibleOnly, true);
  assert.deepEqual([...subscribed[0].applicationServerKey], [1, 2, 3]);
  assert.equal(messages.length, 1);
  assert.equal(messages[0].type, "formless-push-subscription-changed");
  assert.equal("previousEndpoint" in messages[0], false);
});

test("rotation survives without an open app window until the relay acknowledges replacement", async () => {
  const records = new Map(), subscribed = [];
  const old = { endpoint: "https://fcm.googleapis.com/old-token", unsubscribe: async () => true };
  let current = old;
  const registration = {
    scope: "https://formless.example/",
    pushManager: {
      getSubscription: async () => current,
      subscribe: async () => { const next = { endpoint: "https://fcm.googleapis.com/new-token" }; current = next; subscribed.push(next); return next; },
    },
  };
  const indexedDB = pushRotationDatabase(records);
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [] } },
    fetch: async () => ({ ok: true, json: async () => ({ key: "AQID" }) }),
    atob,
    indexedDB,
  });
  let lifetime;
  listeners.pushsubscriptionchange({
    oldSubscription: old,
    newSubscription: null,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.deepEqual(
    Object.fromEntries(Object.entries(records.get("pending")).filter(([key]) => key !== "revision")),
    { state: "ready", relayEndpoint: old.endpoint, sourceEndpoint: old.endpoint, currentEndpoint: subscribed[0].endpoint },
  );

  const source = { type: "window", url: "https://formless.example/" };
  let pending;
  listeners.message({
    data: { type: "formless-push-rotation-request" },
    source,
    ports: [{ postMessage: value => { pending = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(pending.relayEndpoint, old.endpoint);
  assert.equal(pending.currentEndpoint, subscribed[0].endpoint);

  listeners.message({
    data: { type: "formless-push-rotation-ack", endpoint: subscribed[0].endpoint },
    source,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.deepEqual(
    Object.fromEntries(Object.entries(records.get("pending")).filter(([key]) => key !== "revision")),
    { state: "acknowledged", relayEndpoint: subscribed[0].endpoint, sourceEndpoint: subscribed[0].endpoint, currentEndpoint: subscribed[0].endpoint },
  );
});

test("a null old subscription uses the last relay-acknowledged same-device endpoint", async () => {
  const records = new Map();
  const old = { endpoint: "https://fcm.googleapis.com/acknowledged-token" };
  const next = { endpoint: "https://fcm.googleapis.com/rotated-token" };
  let current = old, lifetime, pending;
  const registration = { pushManager: { getSubscription: async () => current } };
  const source = { type: "window", url: "https://formless.example/" };
  const indexedDB = pushRotationDatabase(records);
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [] } },
    indexedDB,
  });

  listeners.message({
    data: { type: "formless-push-rotation-ack", endpoint: old.endpoint },
    source,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(records.get("pending").state, "acknowledged");

  current = next;
  listeners.pushsubscriptionchange({
    oldSubscription: null,
    newSubscription: next,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.deepEqual(
    Object.fromEntries(Object.entries(records.get("pending")).filter(([key]) => key !== "revision")),
    { state: "ready", relayEndpoint: old.endpoint, sourceEndpoint: old.endpoint, currentEndpoint: next.endpoint },
  );

  listeners.message({
    data: { type: "formless-push-rotation-request" }, source,
    ports: [{ postMessage: value => { pending = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(pending.relayEndpoint, old.endpoint);
  assert.equal(pending.currentEndpoint, next.endpoint);

  listeners.message({
    data: { type: "formless-push-rotation-ack", endpoint: next.endpoint },
    source,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.deepEqual(
    Object.fromEntries(Object.entries(records.get("pending")).filter(([key]) => key !== "revision")),
    { state: "acknowledged", relayEndpoint: next.endpoint, sourceEndpoint: next.endpoint, currentEndpoint: next.endpoint },
  );

  const noLineageRecords = new Map();
  const noLineageListeners = workerListeners({
    self: { registration: { pushManager: { getSubscription: async () => next } }, clients: { matchAll: async () => [] } },
    indexedDB: pushRotationDatabase(noLineageRecords),
  });
  noLineageListeners.message({
    data: { type: "formless-push-rotation-ack", endpoint: old.endpoint },
    source,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(noLineageRecords.has("pending"), false, "an acknowledgement for a non-current subscription is ignored");
  noLineageListeners.pushsubscriptionchange({
    oldSubscription: null,
    newSubscription: next,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(noLineageRecords.has("pending"), false, "without acknowledged lineage, the worker must not guess an endpoint");
});

test("an unobserved first rotation keeps the acknowledged endpoint for the next change", async () => {
  const records = new Map();
  const a = { endpoint: "https://fcm.googleapis.com/silent-a" };
  const b = { endpoint: "https://fcm.googleapis.com/silent-b" };
  const c = { endpoint: "https://fcm.googleapis.com/silent-c" };
  let current = a, lifetime, pending;
  const registration = { pushManager: { getSubscription: async () => current } };
  const source = { type: "window", url: "https://formless.example/" };
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [] } },
    indexedDB: pushRotationDatabase(records),
  });

  listeners.message({
    data: { type: "formless-push-rotation-ack", endpoint: a.endpoint }, source,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(records.get("pending").state, "acknowledged");

  current = b;
  current = c;
  listeners.pushsubscriptionchange({
    oldSubscription: b,
    newSubscription: c,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(records.get("pending").state, "ready");
  assert.equal(records.get("pending").relayEndpoint, a.endpoint);
  assert.equal(records.get("pending").currentEndpoint, c.endpoint);

  listeners.message({
    data: { type: "formless-push-rotation-request" }, source,
    ports: [{ postMessage: value => { pending = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(pending.relayEndpoint, a.endpoint);
  assert.equal(pending.currentEndpoint, c.endpoint);
});

test("opt-out remains authoritative over a late relay acknowledgement", async () => {
  const records = new Map();
  const current = { endpoint: "https://fcm.googleapis.com/opted-out-token" };
  const registration = { pushManager: { getSubscription: async () => current } };
  const source = { type: "window", url: "https://formless.example/" };
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [] } },
    indexedDB: pushRotationDatabase(records),
  });
  let lifetime;
  const send = (type, endpoint) => {
    let response;
    listeners.message({
      data: { type, ...(endpoint ? { endpoint } : {}) }, source,
      ports: [{ postMessage: value => { response = value; } }],
      waitUntil: promise => { lifetime = promise; },
    });
    return Promise.resolve().then(() => lifetime).then(() => response);
  };

  await send("formless-push-rotation-ack", current.endpoint);
  await send("formless-push-rotation-cancel", current.endpoint);
  await send("formless-push-rotation-cancel-complete");
  const optedOut = records.get("pending");
  assert.equal(optedOut.state, "disabled");
  assert.equal(optedOut.currentEndpoint, null);
  await send("formless-push-rotation-ack", current.endpoint);
  assert.deepEqual(records.get("pending"), optedOut);
});

test("offline VAPID lookup keeps rotation pending and retries after the app reconnects", async () => {
  const records = new Map();
  let current, online = false, unsubscribeCount = 0, notices = 0;
  const old = {
    endpoint: "https://fcm.googleapis.com/old-token",
    unsubscribe: async () => { unsubscribeCount++; current = null; return true; },
  };
  current = old;
  const registration = {
    scope: "https://formless.example/",
    pushManager: {
      getSubscription: async () => current,
      subscribe: async () => {
        current = { endpoint: "https://fcm.googleapis.com/new-token" };
        return current;
      },
    },
  };
  const indexedDB = pushRotationDatabase(records);
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [{
      type: "window", url: "https://formless.example/", postMessage: () => { notices++; },
    }] } },
    fetch: async () => {
      if (!online) throw new TypeError("offline");
      return { ok: true, json: async () => ({ key: "AQID" }) };
    },
    atob,
    indexedDB,
  });
  let lifetime;
  listeners.pushsubscriptionchange({
    oldSubscription: old,
    newSubscription: null,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(current, old);
  assert.equal(unsubscribeCount, 0);
  assert.equal(records.get("pending").state, "pending");
  assert.equal(records.get("pending").relayEndpoint, old.endpoint);
  assert.equal(records.get("pending").sourceEndpoint, old.endpoint);
  assert.equal(records.get("pending").currentEndpoint, null);
  assert.equal(notices, 0, "a failed key lookup must not trigger another client retry");

  online = true;
  const source = { type: "window", url: "https://formless.example/" };
  let pending;
  listeners.message({
    data: { type: "formless-push-rotation-request" },
    source,
    ports: [{ postMessage: value => { pending = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(current.endpoint, "https://fcm.googleapis.com/new-token");
  assert.equal(unsubscribeCount, 1);
  assert.equal(pending.state, "ready");
  assert.equal(pending.relayEndpoint, old.endpoint);
  assert.equal(pending.currentEndpoint, current.endpoint);
  assert.equal(notices, 1, "clients are notified only after recovery completes");
});

test("an unacknowledged A-to-B-to-C rotation keeps A as the relay endpoint", async () => {
  const records = new Map();
  const a = { endpoint: "https://fcm.googleapis.com/a", unsubscribe: async () => true };
  const b = { endpoint: "https://fcm.googleapis.com/b", unsubscribe: async () => true };
  const c = { endpoint: "https://fcm.googleapis.com/c", unsubscribe: async () => true };
  let current = a, lifetime, pending;
  const registration = { pushManager: { getSubscription: async () => current } };
  const source = { type: "window", url: "https://formless.example/" };
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [] } },
    indexedDB: pushRotationDatabase(records),
  });
  current = b;
  listeners.pushsubscriptionchange({ oldSubscription: a, newSubscription: b, waitUntil: promise => { lifetime = promise; } });
  await lifetime;
  current = c;
  listeners.pushsubscriptionchange({ oldSubscription: b, newSubscription: c, waitUntil: promise => { lifetime = promise; } });
  await lifetime;
  assert.deepEqual(
    Object.fromEntries(Object.entries(records.get("pending")).filter(([key]) => key !== "revision")),
    { state: "ready", relayEndpoint: a.endpoint, sourceEndpoint: b.endpoint, currentEndpoint: c.endpoint },
  );

  listeners.message({
    data: { type: "formless-push-rotation-request" }, source, ports: [{ postMessage: value => { pending = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(pending.relayEndpoint, a.endpoint);
  assert.equal(pending.currentEndpoint, c.endpoint);
  listeners.message({
    data: { type: "formless-push-rotation-ack", endpoint: b.endpoint }, source,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(records.get("pending").currentEndpoint, c.endpoint);
  listeners.message({
    data: { type: "formless-push-rotation-ack", endpoint: c.endpoint }, source,
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(records.get("pending").state, "acknowledged");
  assert.equal(records.get("pending").currentEndpoint, c.endpoint);
});

test("an accepted current subscription supersedes a stale ready rotation record", async () => {
  const records = new Map([[
    "pending",
    {
      state: "ready",
      relayEndpoint: "https://fcm.googleapis.com/ready-a",
      sourceEndpoint: "https://fcm.googleapis.com/ready-b",
      currentEndpoint: "https://fcm.googleapis.com/ready-b",
      revision: "ready-rotation",
    },
  ]]);
  const current = { endpoint: "https://fcm.googleapis.com/ready-c" };
  const listeners = workerListeners({
    self: { registration: { pushManager: { getSubscription: async () => current } }, clients: { matchAll: async () => [] } },
    indexedDB: pushRotationDatabase(records),
  });
  const source = { type: "window", url: "https://formless.example/" };
  let lifetime;
  const acknowledge = async endpoint => {
    listeners.message({
      data: { type: "formless-push-rotation-ack", endpoint },
      source,
      waitUntil: promise => { lifetime = promise; },
    });
    await lifetime;
  };

  const beforeStaleAck = { ...records.get("pending") };
  await acknowledge("https://fcm.googleapis.com/ready-b");
  assert.deepEqual(records.get("pending"), beforeStaleAck, "a non-current subscription acknowledgement stays rejected");

  await acknowledge(current.endpoint);
  assert.deepEqual(
    Object.fromEntries(Object.entries(records.get("pending")).filter(([key]) => key !== "revision")),
    {
      state: "acknowledged",
      relayEndpoint: current.endpoint,
      sourceEndpoint: current.endpoint,
      currentEndpoint: current.endpoint,
    },
  );
});

test("turning off cancels pending recovery and prevents reconnect from restoring the subscription", async () => {
  const records = new Map();
  let current, online = false, subscribeCount = 0, lifetime, response;
  const old = {
    endpoint: "https://fcm.googleapis.com/old-token",
    unsubscribe: async () => { current = null; return true; },
  };
  current = old;
  const registration = {
    scope: "https://formless.example/",
    pushManager: {
      getSubscription: async () => current,
      subscribe: async () => { subscribeCount++; current = { endpoint: "https://fcm.googleapis.com/new-token" }; return current; },
    },
  };
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [] } },
    indexedDB: pushRotationDatabase(records),
    fetch: async () => {
      if (!online) throw new TypeError("offline");
      return { ok: true, json: async () => ({ key: "AQID" }) };
    },
    atob,
  });
  listeners.pushsubscriptionchange({ oldSubscription: old, newSubscription: null, waitUntil: promise => { lifetime = promise; } });
  await lifetime;

  const source = { type: "window", url: "https://formless.example/" };
  listeners.message({
    data: { type: "formless-push-rotation-cancel", endpoint: old.endpoint }, source,
    ports: [{ postMessage: value => { response = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(response.state, "disabled");
  assert.equal(response.relayEndpoint, old.endpoint);
  await old.unsubscribe();
  online = true;
  listeners.message({
    data: { type: "formless-push-rotation-request" }, source,
    ports: [{ postMessage: value => { response = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(response.state, "disabled");
  assert.equal(current, null);
  assert.equal(subscribeCount, 0);
  listeners.message({
    data: { type: "formless-push-rotation-cancel-complete" }, source,
    ports: [{ postMessage: value => { response = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(response.state, "disabled");
  assert.equal(response.relayEndpoint, null);
  assert.equal(records.get("pending").state, "disabled");
  listeners.message({
    data: { type: "formless-push-rotation-enable" }, source,
    ports: [{ postMessage: value => { response = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(response.enabled, true);
  assert.equal(records.has("pending"), false);
});

test("opt-out during a VAPID fetch cancels in-flight recovery before it can subscribe", async () => {
  const records = new Map();
  let current, online = false, subscribeCount = 0, lifetime, response;
  let releaseKey;
  const keyWait = new Promise(resolve => { releaseKey = resolve; });
  let keyStartedResolve;
  const keyStarted = new Promise(resolve => { keyStartedResolve = resolve; });
  const old = {
    endpoint: "https://fcm.googleapis.com/old-token",
    unsubscribe: async () => { current = null; return true; },
  };
  current = old;
  const registration = {
    scope: "https://formless.example/",
    pushManager: {
      getSubscription: async () => current,
      subscribe: async () => { subscribeCount++; current = { endpoint: "https://fcm.googleapis.com/new-token" }; return current; },
    },
  };
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => [] } },
    indexedDB: pushRotationDatabase(records),
    fetch: async () => {
      if (!online) throw new TypeError("offline");
      keyStartedResolve();
      return keyWait;
    },
    atob,
  });
  listeners.pushsubscriptionchange({ oldSubscription: old, newSubscription: null, waitUntil: promise => { lifetime = promise; } });
  await lifetime;
  online = true;
  const source = { type: "window", url: "https://formless.example/" };
  const secondSource = { type: "window", url: "https://formless.example/" };
  let recoveryLifetime, secondLifetime, secondResponse, cancelResponse;
  listeners.message({
    data: { type: "formless-push-rotation-request" }, source,
    ports: [{ postMessage: value => { response = value; } }],
    waitUntil: promise => { recoveryLifetime = promise; },
  });
  await keyStarted;
  listeners.message({
    data: { type: "formless-push-rotation-request" }, source: secondSource,
    ports: [{ postMessage: value => { secondResponse = value; } }],
    waitUntil: promise => { secondLifetime = promise; },
  });

  listeners.message({
    data: { type: "formless-push-rotation-cancel", endpoint: old.endpoint }, source,
    ports: [{ postMessage: value => { cancelResponse = value; } }],
    waitUntil: promise => { lifetime = promise; },
  });
  await lifetime;
  assert.equal(cancelResponse.state, "disabled");
  releaseKey({ ok: true, json: async () => ({ key: "AQID" }) });
  await Promise.all([recoveryLifetime, secondLifetime]);
  assert.equal(response.state, "disabled");
  assert.equal(secondResponse.state, "disabled");
  assert.equal(subscribeCount, 0);
  assert.equal(current, old);
});

test("concurrent reconnects share one recovery and receive a completion notice after the request can time out", async () => {
  const records = new Map();
  let current, online = false, subscribeCount = 0, fetchCount = 0;
  let releaseKey;
  const keyWait = new Promise(resolve => { releaseKey = resolve; });
  let keyStartedResolve;
  const keyStarted = new Promise(resolve => { keyStartedResolve = resolve; });
  const notices = [0, 0];
  let clients = [];
  const old = {
    endpoint: "https://fcm.googleapis.com/old-token",
    unsubscribe: async () => { current = null; return true; },
  };
  current = old;
  const registration = {
    scope: "https://formless.example/",
    pushManager: {
      getSubscription: async () => current,
      subscribe: async () => {
        subscribeCount++;
        current = { endpoint: "https://fcm.googleapis.com/new-token", unsubscribe: async () => { current = null; return true; } };
        return current;
      },
    },
  };
  const listeners = workerListeners({
    self: { registration, clients: { matchAll: async () => clients } },
    indexedDB: pushRotationDatabase(records),
    fetch: async () => {
      fetchCount++;
      if (!online) throw new TypeError("offline");
      keyStartedResolve();
      return keyWait;
    },
    atob,
  });
  let initialLifetime;
  listeners.pushsubscriptionchange({ oldSubscription: old, newSubscription: null, waitUntil: promise => { initialLifetime = promise; } });
  await initialLifetime;
  online = true;
  clients = [0, 1].map(index => ({
    type: "window", url: "https://formless.example/",
    postMessage: message => { assert.equal(message.type, "formless-push-subscription-changed"); notices[index]++; },
  }));
  const source = { type: "window", url: "https://formless.example/" };
  const secondSource = { type: "window", url: "https://formless.example/" };
  const results = [];
  let firstLifetime, secondLifetime;
  listeners.message({
    data: { type: "formless-push-rotation-request" }, source: secondSource,
    ports: [{ postMessage: value => { results[0] = value; } }],
    waitUntil: promise => { firstLifetime = promise; },
  });
  await keyStarted;
  listeners.message({
    data: { type: "formless-push-rotation-request" }, source,
    ports: [{ postMessage: value => { results[1] = value; } }],
    waitUntil: promise => { secondLifetime = promise; },
  });
  assert.equal(fetchCount, 2, "only the initial failed lookup and one reconnect retry run");
  releaseKey({ ok: true, json: async () => ({ key: "AQID" }) });
  await Promise.all([firstLifetime, secondLifetime]);
  assert.equal(subscribeCount, 1);
  assert.equal(results[0].relayEndpoint, old.endpoint);
  assert.equal(results[1].relayEndpoint, old.endpoint);
  assert.deepEqual(notices, [1, 1]);

  listeners.message({
    data: { type: "formless-push-rotation-request" }, source,
    ports: [{ postMessage: value => { results[2] = value; } }],
    waitUntil: promise => { firstLifetime = promise; },
  });
  await firstLifetime;
  assert.equal(fetchCount, 2);
  assert.deepEqual(notices, [1, 1], "reading a completed record does not recursively notify clients");
});

test("generic waiting notifications focus the pending item or launch its focus route", async () => {
  const messages = [];
  let focused = 0, opened;
  const win = {
    type: "window",
    url: "https://formless.example/",
    async focus() { focused++; },
    postMessage(message) { messages.push(message); },
  };
  const click = (listeners, data) => {
    let lifetime;
    listeners.notificationclick({
      notification: { data, close() {} },
      waitUntil(promise) { lifetime = promise; },
    });
    return lifetime;
  };
  const listeners = workerListeners({ self: { clients: {
    get: async () => null,
    matchAll: async () => [win],
    openWindow: async url => { opened = url; },
  } } });
  await click(listeners, null);
  assert.equal(focused, 1);
  assert.equal(JSON.stringify(messages), JSON.stringify([{ type: "formless-focus-pending" }]));
  assert.equal(opened, undefined);

  const closedListeners = workerListeners({ self: { clients: {
    get: async () => null,
    matchAll: async () => [],
    openWindow: async url => { opened = url; },
  } } });
  await click(closedListeners, null);
  assert.equal(opened, "/?action=focus-pending");
});

test("Session-specific notification clicks still open their Session", async () => {
  const messages = [];
  let focused = 0;
  const win = {
    type: "window",
    url: "https://formless.example/",
    async focus() { focused++; },
    postMessage(message) { messages.push(message); },
  };
  const listeners = workerListeners({ self: { clients: {
    get: async () => win,
    matchAll: async () => [],
    openWindow: async () => assert.fail("existing client should be used"),
  } } });
  let lifetime;
  listeners.notificationclick({
    notification: { data: { client: "client-1", session: "topic-chat" }, close() {} },
    waitUntil(promise) { lifetime = promise; },
  });
  await lifetime;
  assert.equal(focused, 1);
  assert.equal(JSON.stringify(messages), JSON.stringify([{ type: "formless-open-notification-session", session: "topic-chat" }]));
});

test("share target rejects explicit cross-site request metadata before reading or storing the body", async () => {
  for (const headers of [
    new Headers({ Origin: "https://attacker.example" }),
    new Headers({ Origin: "https://attacker.example", "Sec-Fetch-Site": "none" }),
    new Headers({ Origin: "null", "Sec-Fetch-Site": "cross-site" }),
    new Headers({ Origin: "null", "Sec-Fetch-Site": "same-site" }),
    new Headers({ "Sec-Fetch-Site": "cross-site" }),
    new Headers({ "Sec-Fetch-Site": "same-site" }),
  ]) {
    const records = new Map();
    let formReads = 0;
    const request = {
      url: "https://formless.example/share",
      method: "POST",
      mode: "navigate",
      headers,
      formData: async () => { formReads++; return new FormData(); },
    };
    const { event } = fetchEvent({
      request,
      fetch: async () => new Response("unexpected"),
      caches: {},
      globals: { indexedDB: shareDatabase(records), crypto: webcrypto },
    });
    assert.equal((await event.response).status, 403);
    assert.equal(formReads, 0);
    assert.equal(records.size, 0);
  }
});

test("ambiguous or missing share metadata is stored for explicit confirmation", async () => {
  const cases = [
    {},
    { headers: null },
    { headers: { get: () => null } },
    { headers: new Headers({ Origin: "null" }) },
  ];
  for (const requestMetadata of cases) {
    const records = new Map();
    const form = new FormData();
    form.set("text", "shared text");
    const request = {
      url: "https://formless.example/share",
      method: "POST",
      mode: "navigate",
      formData: async () => form,
      ...requestMetadata,
    };
    const { event } = fetchEvent({
      request,
      fetch: async () => new Response("unexpected"),
      caches: {},
      globals: { indexedDB: shareDatabase(records), crypto: webcrypto },
    });
    const response = await event.response;
    assert.equal(response.status, 303);
    const token = new URL(response.headers.get("location")).searchParams.get("share");
    assert.equal(records.get(token).requiresConfirmation, true);
  }
});

test("share target accepts native opaque Origin:null with Sec-Fetch-Site:none", async () => {
  const records = new Map();
  const file = new File(["photo"], "photo.png", { type: "image/png" });
  const form = new FormData();
  form.set("title", "Useful page");
  form.set("text", "Look at this");
  form.set("url", "https://example.test/page");
  form.set("files", file, file.name);
  const request = {
    url: "https://formless.example/share",
    method: "POST",
    mode: "navigate",
    headers: new Headers({ Origin: "null", "Sec-Fetch-Site": "none" }),
    formData: async () => form,
  };
  const { event } = fetchEvent({
    request,
    fetch: async () => new Response("unexpected"),
    caches: {},
    globals: { indexedDB: shareDatabase(records), crypto: webcrypto },
  });
  const response = await event.response;
  assert.equal(response.status, 303);
  const destination = new URL(response.headers.get("location"));
  assert.equal(destination.pathname, "/");
  const token = destination.searchParams.get("share");
  assert.ok(token);
  assert.equal(records.get(token).title, "Useful page");
  assert.equal(records.get(token).text, "Look at this");
  assert.equal(records.get(token).url, "https://example.test/page");
  assert.equal(records.get(token).files[0].name, "photo.png");
  assert.equal(records.get(token).requiresConfirmation, false);
  assert.equal(records.get(token).draftApplied, false);
});
