import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { webcrypto } from "node:crypto";

const BUILD_ID = "fixture-build";
const source = readFileSync(new URL("./web/sw.js", import.meta.url), "utf8").replaceAll("__FORMLESS_BUILD_ID__", BUILD_ID);
const manifest = JSON.parse(readFileSync(new URL("./web/manifest.webmanifest", import.meta.url), "utf8"));
function workerListeners({ self: worker = {}, ...globals } = {}) {
  const listeners = {};
  runInNewContext(source, {
    self: { ...worker, addEventListener: (type, handler) => {
      if (listeners[type]) {
        const previous = listeners[type];
        listeners[type] = event => { previous(event); handler(event); };
      } else listeners[type] = handler;
    } },
    location: { origin: "https://formless.example" }, URL, Response, ...globals,
  });
  return listeners;
}
function fetchEvent({ fetch, caches, path = "/app.js?v=" + BUILD_ID, method = "GET", request, globals = {} }) {
  const listeners = {};
  runInNewContext(source, {
    self: { addEventListener: (type, handler) => { listeners[type] = handler; } },
    location: { origin: "https://formless.example" }, URL, Response, fetch,
    caches: caches || { open: async () => ({ match: async () => null, put: async () => {} }) },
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

test("cached shell returns immediately while waitUntil retains a same-build refresh", async () => {
  let completeWrite, storedPath, storedResponse, finished = false, releasePut;
  const write = new Promise(resolve => { completeWrite = resolve; });
  const cachedResponse = new Response("cached shell");
  const response = new Response("updated shell", { headers: { "x-formless-build-id": BUILD_ID } });
  const putStarted = new Promise(resolve => { releasePut = resolve; });
  const { event, pending } = fetchEvent({
    fetch: async () => response,
    caches: { open: async (name) => {
      assert.equal(name, "formless-shell-" + BUILD_ID);
      return { match: async path => { assert.equal(path, "/app.js?v=" + BUILD_ID); return cachedResponse; }, put: (path, copy) => {
        storedPath = path; storedResponse = copy; releasePut(); return write;
      } };
    } },
  });
  assert.equal(await event.response, cachedResponse);
  assert.equal(pending.length, 1);
  const lifetime = pending[0].then(() => { finished = true; });
  await putStarted;
  assert.equal(finished, false);
  assert.equal(storedPath, "/app.js?v=" + BUILD_ID);
  assert.equal(await storedResponse.text(), "updated shell");
  assert.equal(await cachedResponse.text(), "cached shell");
  completeWrite();
  await lifetime;
  assert.equal(finished, true);
});

test("cache open/write failures do not reject the event lifetime or replace the stale shell", async () => {
  for (const step of ["open", "put"]) {
    const response = new Response("online", { headers: { "x-formless-build-id": BUILD_ID } });
    const stale = new Response("stale");
    const fail = async () => { throw new Error("quota exceeded"); };
    const { event, pending } = fetchEvent({
      fetch: async () => response,
      caches: { open: step === "open" ? fail : async () => ({ match: async () => stale, put: fail }) },
    });
    assert.equal(await event.response, step === "open" ? response : stale);
    assert.equal(pending.length, 1);
    await Promise.all(pending);
  }
});

test("offline index alias still falls back to the cached root", async () => {
  const cached = new Response("offline shell");
  const { event, pending } = fetchEvent({
    path: "/index.html?share=test",
    fetch: async () => { throw new Error("offline"); },
    caches: { open: async name => {
      assert.equal(name, "formless-shell-" + BUILD_ID);
      return { match: async path => { assert.equal(path, "/"); return cached; } };
    } },
  });
  assert.equal(await event.response, cached);
  assert.equal(pending.length, 1);
  await Promise.all(pending);
});

test("unsuccessful responses and non-shell requests do not write to the cache", async () => {
  const response = new Response("not found", { status: 404 });
  let writes = 0;
  const caches = { open: async () => ({ match: async () => null, put: async () => { writes++; } }) };
  const shellAsset = "/app.js?v=" + BUILD_ID;
  for (const path of [shellAsset, "/auth", "https://other.example/app.js"]) {
    const { event, pending } = fetchEvent({ path, fetch: async () => response, caches });
    assert.equal(await event.response, path === shellAsset ? response : undefined);
    assert.equal(pending.length, path === shellAsset ? 1 : 0);
    await Promise.all(pending);
  }
  assert.equal(writes, 0);
});

test("install caches only assets whose build header matches the worker", async () => {
  const files = [];
  let cacheName, skipped = 0, lifetime;
  const listeners = workerListeners({
    self: { skipWaiting: () => { skipped++; } },
    fetch: async path => new Response(path, { headers: { "x-formless-build-id": BUILD_ID } }),
    caches: { open: async name => {
      cacheName = name;
      return { put: async (path, response) => { files.push([path, response]); } };
    }, delete: async () => {} },
  });
  listeners.install({ waitUntil: promise => { lifetime = promise; } });
  await lifetime;
  assert.equal(cacheName, "formless-shell-" + BUILD_ID);
  assert.ok(files.some(([path]) => path === "/app.js?v=" + BUILD_ID));
  assert.ok(files.some(([path]) => path === "/transport.mjs?v=" + BUILD_ID));
  assert.ok(files.some(([path]) => path === "/vendor/mermaid.min.js?v=" + BUILD_ID));
  assert.equal(skipped, 0);

  listeners.message({ data: { type: "formless-activate-update" }, waitUntil() {} });
  assert.equal(skipped, 1);
});

test("activation claims clients, preserves previous caches and offers reload", async () => {
  const messages = [];
  let claimed = 0, lifetime;
  const listeners = workerListeners({
    self: { clients: {
      claim: async () => { claimed++; },
      matchAll: async options => {
        assert.equal(claimed, 1);
        assert.deepEqual(JSON.parse(JSON.stringify(options)), { type: "window", includeUncontrolled: true });
        return [{ postMessage: message => { messages.push(message); } }];
      },
    } },
    caches: {
      keys: async () => ["formless-shell-old-build", "formless-shell-" + BUILD_ID],
      delete: async () => { throw new Error("old caches must remain available"); },
    },
  });
  listeners.activate({ waitUntil: promise => { lifetime = promise; } });
  await lifetime;
  assert.equal(claimed, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(messages)), [{ type: "formless-update-activated", buildId: BUILD_ID }]);
});

test("first activation claims its registering page only after the pinned shell is complete", async () => {
  const files = [];
  let installed = false, claimed = false, installLifetime, activateLifetime;
  const listeners = workerListeners({
    self: { clients: {
      claim: async () => {
        assert.equal(installed, true);
        assert.ok(files.includes("/app.js?v=" + BUILD_ID));
        assert.ok(files.includes("/transport.mjs?v=" + BUILD_ID));
        claimed = true;
      },
      matchAll: async () => assert.fail("first install has no prior build to announce"),
    } },
    fetch: async path => new Response(path, { headers: { "x-formless-build-id": BUILD_ID } }),
    caches: {
      open: async () => ({ put: async path => { files.push(path); } }),
      keys: async () => ["formless-shell-" + BUILD_ID],
    },
  });
  listeners.install({ waitUntil: promise => { installLifetime = promise; } });
  await installLifetime;
  installed = true;
  listeners.activate({ waitUntil: promise => { activateLifetime = promise; } });
  await activateLifetime;
  assert.equal(claimed, true);
});

test("install discards the cache when deployment changes during precache", async () => {
  let writes = 0, deleted = false, lifetime;
  const listeners = workerListeners({
    fetch: async path => new Response(path, {
      headers: { "x-formless-build-id": path.startsWith("/app.css?") ? "new-build" : BUILD_ID },
    }),
    caches: {
      open: async () => ({ put: async () => { writes++; } }),
      delete: async name => { assert.equal(name, "formless-shell-" + BUILD_ID); deleted = true; },
    },
  });
  listeners.install({ waitUntil: promise => { lifetime = promise; } });
  await assert.rejects(lifetime, /web asset build mismatch: \/app.css\?v=fixture-build/);
  assert.equal(writes, 0);
  assert.equal(deleted, true);
});

test("cached Mermaid is reused without a revalidation request", async () => {
  const cached = new Response("cached Mermaid");
  let fetches = 0;
  const path = "/vendor/mermaid.min.js?v=" + BUILD_ID;
  const { event, pending } = fetchEvent({
    path,
    fetch: async () => { fetches++; return new Response("network Mermaid"); },
    caches: { open: async () => ({ match: async key => { assert.equal(key, path); return cached; } }) },
  });
  assert.equal(await event.response, cached);
  assert.equal(fetches, 0);
  assert.equal(pending.length, 0);
});

test("a newer shell response never overwrites the active build cache", async () => {
  const cached = new Response("active shell");
  let writes = 0;
  const { event, pending } = fetchEvent({
    fetch: async () => new Response("new shell", { headers: { "x-formless-build-id": "new-build" } }),
    caches: { open: async () => ({
      match: async () => cached,
      put: async () => { writes++; },
    }) },
  });
  assert.equal(await event.response, cached);
  await Promise.all(pending);
  assert.equal(writes, 0);
});

test("a shell cache miss rejects a successful response from another build", async () => {
  let writes = 0;
  const { event, pending } = fetchEvent({
    fetch: async () => new Response("new shell", { headers: { "x-formless-build-id": "new-build" } }),
    caches: { open: async () => ({ match: async () => null, put: async () => { writes++; } }) },
  });
  assert.equal((await event.response).type, "error");
  await Promise.all(pending);
  assert.equal(writes, 0);
});

test("a versioned Mermaid cache miss rejects bytes from another build", async () => {
  let writes = 0;
  const { event, pending } = fetchEvent({
    path: "/vendor/mermaid.min.js?v=" + BUILD_ID,
    fetch: async () => new Response("wrong Mermaid", { headers: { "x-formless-build-id": "new-build" } }),
    caches: { open: async () => ({ match: async () => null, put: async () => { writes++; } }) },
  });
  assert.equal((await event.response).type, "error");
  assert.equal(pending.length, 0);
  assert.equal(writes, 0);
});

test("an activated worker serves old pinned assets from their retained build cache", async () => {
  const oldMermaid = new Response("old Mermaid", { headers: { "x-formless-build-id": "older-build" } });
  const oldTransport = new Response("old transport", { headers: { "x-formless-build-id": "older-build" } });
  let fetches = 0;
  const caches = {
    keys: async () => ["formless-shell-older-build", "formless-shell-" + BUILD_ID],
    open: async name => {
      assert.equal(name, "formless-shell-older-build");
      return {
        match: async path => {
          if (path === "/vendor/mermaid.min.js?v=older-build") return oldMermaid;
          if (path === "/transport.mjs?v=older-build") return null;
          if (path === "/transport.mjs") return oldTransport;
          return null;
        },
      };
    },
  };
  for (const [path, expected] of [
    ["/vendor/mermaid.min.js?v=older-build", oldMermaid],
    ["/transport.mjs?v=older-build", oldTransport],
  ]) {
    const { event } = fetchEvent({ path, caches, fetch: async () => { fetches++; throw new Error("offline"); } });
    assert.equal(await event.response, expected);
  }
  assert.equal(fetches, 0);
});

test("legacy unversioned shell requests use the unique retained cache and fail closed when ambiguous", async () => {
  const oldTransport = new Response("old transport", { headers: { "x-formless-build-id": "older-build" } });
  const uniqueCaches = {
    keys: async () => ["formless-shell-older-build", "formless-shell-" + BUILD_ID],
    open: async name => ({ match: async path => name === "formless-shell-older-build" && path === "/transport.mjs" ? oldTransport : null }),
  };
  const unique = fetchEvent({ path: "/transport.mjs", caches: uniqueCaches, fetch: async () => { throw new Error("offline"); } });
  assert.equal(await unique.event.response, oldTransport);

  const ambiguousCaches = {
    keys: async () => ["formless-shell-older-build", "formless-shell-previous-build", "formless-shell-" + BUILD_ID],
    open: async name => ({ match: async path => path === "/transport.mjs" && name.startsWith("formless-shell-") && name !== "formless-shell-" + BUILD_ID
      ? new Response(name, { headers: { "x-formless-build-id": name.slice("formless-shell-".length) } })
      : null }),
  };
  const ambiguous = fetchEvent({ path: "/transport.mjs", caches: ambiguousCaches, fetch: async () => { throw new Error("offline"); } });
  assert.equal((await ambiguous.event.response).type, "error");
});

test("known fixed legacy caches serve untagged assets without trusting unknown cache names", async () => {
  const oldTransport = new Response("legacy v2 transport");
  assert.equal(oldTransport.headers.has("x-formless-build-id"), false);
  const caches = {
    keys: async () => ["formless-shell-v2", "formless-shell-untrusted", "formless-shell-" + BUILD_ID],
    open: async name => ({ match: async path => {
      assert.equal(path, "/transport.mjs");
      if (name === "formless-shell-v2") return oldTransport;
      if (name === "formless-shell-untrusted") return new Response("untrusted cache");
      return null;
    } }),
  };
  const known = fetchEvent({ path: "/transport.mjs", caches, fetch: async () => { throw new Error("offline"); } });
  assert.equal(await known.event.response, oldTransport);

  const unknown = fetchEvent({ path: "/transport.mjs", caches: {
    keys: async () => ["formless-shell-untrusted", "formless-shell-" + BUILD_ID],
    open: async name => ({ match: async () => name === "formless-shell-untrusted" ? new Response("untrusted cache") : null }),
  }, fetch: async () => { throw new Error("offline"); } });
  assert.equal((await unknown.event.response).type, "error");
});

test("multiple fixed historical caches are ambiguous and fail closed", async () => {
  const caches = {
    keys: async () => ["formless-shell-v1", "formless-shell-v2", "formless-shell-" + BUILD_ID],
    open: async name => ({ match: async path => path === "/app.js" && name !== "formless-shell-" + BUILD_ID
      ? new Response(name)
      : null }),
  };
  const { event } = fetchEvent({ path: "/app.js", caches, fetch: async () => { throw new Error("offline"); } });
  assert.equal((await event.response).type, "error");
});

test("installed app shortcuts route to Main Chat and approvals", () => {
  assert.deepEqual(manifest.shortcuts.map(shortcut => [shortcut.name, shortcut.url, shortcut.description]), [
    ["Main Chat", "/?action=main-chat", "Open Main Chat in Formless."],
    ["Approvals", "/?view=approvals", "Manage tool grants in Formless."],
  ]);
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
