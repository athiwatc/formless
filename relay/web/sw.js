// Serve cached assets immediately and refresh them in the background. Shell
// URLs pin a build so tabs keep loading their original assets after activation.
// Never cache /auth, /ws or /relay/.
const BUILD_ID = "__FORMLESS_BUILD_ID__";
const CACHE_PREFIX = "formless-shell-";
const CACHE = CACHE_PREFIX + BUILD_ID;
const HISTORICAL_CACHES = new Set(["formless-shell-v1", "formless-shell-v2"]);
const VERSIONED_ASSETS = ["/app.js", "/locale-policy.js", "/transport.mjs", "/app.css", "/manifest.webmanifest", "/icon-192.png", "/icon-512.png", "/icon-maskable-192.png", "/icon-maskable-512.png", "/vendor/mermaid.min.js"];
const LEGACY_ASSETS = VERSIONED_ASSETS.filter((path) => path !== "/vendor/mermaid.min.js");
const MERMAID = "/vendor/mermaid.min.js?v=" + BUILD_ID;
const SHELL = ["/", ...VERSIONED_ASSETS.map((path) => path + "?v=" + BUILD_ID)];

async function cachedVersionedAsset(path, buildId) {
  const cacheName = CACHE_PREFIX + buildId;
  if (!(await caches.keys()).includes(cacheName)) return null;
  const cache = await caches.open(cacheName);
  const hit = await cache.match(path);
  if (hit?.headers.get("x-formless-build-id") === buildId) return hit;
  if (buildId !== BUILD_ID) {
    const legacy = await cache.match(path.slice(0, path.indexOf("?")));
    if (legacy?.headers.get("x-formless-build-id") === buildId) return legacy;
  }
  return null;
}

async function cachedLegacyAsset(path) {
  const names = (await caches.keys()).filter((name) => name.startsWith(CACHE_PREFIX) && name !== CACHE);
  const matches = [];
  for (const name of names) {
    const buildId = name.slice(CACHE_PREFIX.length);
    const response = await (await caches.open(name)).match(path);
    if (!response) continue;
    if (HISTORICAL_CACHES.has(name)) {
      if (!response.headers.has("x-formless-build-id")) matches.push({ buildId: name, response });
      continue;
    }
    if (response.headers.get("x-formless-build-id") === buildId) matches.push({ buildId, response });
  }
  if (!matches.length) return null;
  if (new Set(matches.map(({ buildId }) => buildId)).size !== 1) return Response.error();
  return matches[0].response;
}

async function installShell() {
  const cache = await caches.open(CACHE);
  try {
    const network = self.navigator?.connection;
    const limited = network?.saveData || ["slow-2g", "2g", "3g"].includes(network?.effectiveType);
    const assetsToPrecache = limited ? SHELL.filter(path => !path.startsWith("/vendor/mermaid.min.js?")) : SHELL;
    const assets = await Promise.all(assetsToPrecache.map(async (path) => {
      const response = await fetch(path, { cache: "reload" });
      if (!response.ok || response.headers.get("x-formless-build-id") !== BUILD_ID) {
        throw new Error("web asset build mismatch: " + path);
      }
      return [path, response];
    }));
    await Promise.all(assets.map(([path, response]) => cache.put(path, response)));
  } catch (error) {
    try { await caches.delete(CACHE); } catch (_) {}
    throw error;
  }
}

self.addEventListener("install", (e) => {
  e.waitUntil(installShell());
});

async function announceUpdateToOpenClients() {
  const keys = await caches.keys();
  if (!keys.some((key) => key.startsWith("formless-shell-") && key !== CACHE)) return;
  const clients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
  for (const client of clients) {
    try { client.postMessage({ type: "formless-update-activated", buildId: BUILD_ID }); } catch (_) {}
  }
}

self.addEventListener("activate", (e) => {
  e.waitUntil(self.clients.claim().then(announceUpdateToOpenClients));
});

self.addEventListener("message", (e) => {
  if (e.data?.type === "formless-activate-update") self.skipWaiting();
});

function storeIncomingShare(share) {
  return new Promise((resolve, reject) => {
    const open = indexedDB.open("formless-share-inbox", 1);
    open.onupgradeneeded = () => {
      if (!open.result.objectStoreNames.contains("shares")) open.result.createObjectStore("shares", { keyPath: "token" });
    };
    open.onerror = () => reject(open.error);
    open.onsuccess = () => {
      const db = open.result;
      try {
        const tx = db.transaction("shares", "readwrite");
        tx.objectStore("shares").put(share);
        tx.oncomplete = () => { db.close(); resolve(); };
        tx.onerror = () => { db.close(); reject(tx.error); };
        tx.onabort = () => { db.close(); reject(tx.error || new Error("share storage aborted")); };
      } catch (error) {
        db.close();
        reject(error);
      }
    };
  });
}

function shareRequestMetadata(request) {
  const origin = request.headers?.get?.("Origin") ?? null;
  const fetchSite = request.headers?.get?.("Sec-Fetch-Site") ?? null;
  if ((origin != null && origin !== location.origin && origin !== "null")
    || fetchSite === "cross-site" || fetchSite === "same-site") return null;
  return {
    requiresConfirmation: !(origin === location.origin || fetchSite === "none" || origin == null && fetchSite === "same-origin"),
  };
}

async function receiveShare(request) {
  const metadata = shareRequestMetadata(request);
  if (!metadata) return new Response("Untrusted share request", { status: 403 });
  try {
    const form = await request.formData();
    const text = form.get("text");
    const title = form.get("title");
    const url = form.get("url");
    const files = form.getAll("files").filter((value) => value && typeof value.arrayBuffer === "function" && typeof value.name === "string");
    const share = {
      token: crypto.randomUUID(),
      text: typeof text === "string" ? text : "",
      title: typeof title === "string" ? title : "",
      url: typeof url === "string" ? url : "",
      files,
      requiresConfirmation: metadata.requiresConfirmation,
      draftApplied: false,
    };
    if (!share.text && !share.title && !share.url && !files.length) {
      return Response.redirect(new URL("/", location.origin), 303);
    }
    await storeIncomingShare(share);
    return Response.redirect(new URL("/?share=" + encodeURIComponent(share.token), location.origin), 303);
  } catch (_) {
    return Response.redirect(new URL("/?share-error=1", location.origin), 303);
  }
}

self.addEventListener("fetch", (e) => {
  const url = new URL(e.request.url);
  if (e.request.method === "POST" && e.request.mode === "navigate" && url.origin === location.origin && url.pathname === "/share") {
    e.respondWith(receiveShare(e.request));
    return;
  }
  if (e.request.method !== "GET" || url.origin !== location.origin) return;
  const pinnedAsset = VERSIONED_ASSETS.includes(url.pathname) && url.searchParams.has("v");
  if (pinnedAsset) {
    const version = url.searchParams.get("v");
    const path = url.pathname + "?v=" + version;
    if (version !== BUILD_ID) {
      e.respondWith(cachedVersionedAsset(path, version).then((hit) => {
        if (hit) return hit;
        return fetch(e.request).then((response) => {
          if (!response.ok) return response;
          if (response.headers.get("x-formless-build-id") !== version) return Response.error();
          return response;
        }).catch(() => Response.error());
      }));
      return;
    }
  }
  if (LEGACY_ASSETS.includes(url.pathname) && !url.searchParams.has("v")) {
    e.respondWith(cachedLegacyAsset(url.pathname).then((hit) => hit || Response.error()));
    return;
  }
  const path = (url.pathname === "/index.html" ? "/" : url.pathname)
    + (VERSIONED_ASSETS.includes(url.pathname) && url.searchParams.has("v") ? "?v=" + url.searchParams.get("v") : "");
  if (!SHELL.includes(path)) return;
  const cached = caches.open(CACHE).then((cache) => cache.match(path));
  if (path === MERMAID) {
    e.respondWith(cached.catch(() => null).then((hit) => {
      if (hit) return hit;
      return fetch(e.request).then((res) => {
        if (!res.ok) return res;
        if (res.headers.get("x-formless-build-id") !== BUILD_ID) return Response.error();
        return caches.open(CACHE).then((cache) => cache.put(path, res.clone())).then(() => res).catch(() => res);
      }).catch(() => Response.error());
    }));
    return;
  }
  const refresh = fetch(e.request).then((res) => {
    if (!res.ok) return res;
    if (res.headers.get("x-formless-build-id") !== BUILD_ID) return null;
    return caches.open(CACHE).then((cache) => cache.put(path, res.clone())).then(() => res).catch(() => res);
  });
  e.waitUntil(refresh.then(() => {}, () => {}));
  e.respondWith(cached.catch(() => null).then((hit) => hit || refresh.catch(() => null).then((response) => response || Response.error())));
});

// Web Push (opt-in, SPEC §12): pushes carry no Session ID, so clicks can only
// focus a pending item already available in the app.
function withPushRotations(mode, action) {
  if (typeof indexedDB === "undefined") return Promise.resolve(null);
  return new Promise((resolve, reject) => {
    const request = indexedDB.open("formless-push-rotation", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("rotations");
    request.onerror = () => reject(request.error || new Error("push rotation storage failed"));
    request.onsuccess = () => {
      const db = request.result;
      const transaction = db.transaction("rotations", mode);
      let result = null;
      transaction.oncomplete = () => { db.close(); resolve(result); };
      transaction.onerror = transaction.onabort = () => {
        db.close();
        reject(transaction.error || new Error("push rotation storage failed"));
      };
      try { action(transaction.objectStore("rotations"), value => { result = value; }); }
      catch (error) { db.close(); reject(error); }
    };
  });
}

let pushRotationMutationTail = Promise.resolve();
function queuePushRotationMutation(action) {
  const operation = pushRotationMutationTail.then(action, action);
  pushRotationMutationTail = operation.catch(() => {});
  return operation;
}

function newPushRotationRevision() { return crypto.randomUUID(); }

function normalizePushRotation(record) {
  if (!record) return null;
  if (record.state && record.revision) return record;
  if (typeof record.oldEndpoint !== "string") return null;
  return {
    state: record.newEndpoint ? "ready" : "pending",
    relayEndpoint: record.oldEndpoint,
    sourceEndpoint: record.oldEndpoint,
    currentEndpoint: record.newEndpoint || null,
    revision: newPushRotationRevision(),
  };
}

function updatePushRotation(update) {
  return withPushRotations("readwrite", (store, result) => {
    const request = store.get("pending");
    request.onsuccess = () => {
      const current = normalizePushRotation(request.result);
      const next = update(current);
      if (next === undefined) { result(current); return; }
      if (next === null) { store.delete("pending"); result(null); return; }
      store.put(next, "pending");
      result(next);
    };
  });
}

function readPushRotation() {
  return withPushRotations("readwrite", (store, result) => {
    const request = store.get("pending");
    request.onsuccess = () => {
      const record = normalizePushRotation(request.result);
      if (record && !request.result?.state) store.put(record, "pending");
      result(record);
    };
  });
}

function beginPushRotation(sourceEndpoint) {
  if (typeof sourceEndpoint !== "string") return readPushRotation();
  return updatePushRotation(current => {
    if (current?.state === "disabled") return undefined;
    const relayEndpoint = current && (
      current.state === "acknowledged" || current.currentEndpoint === sourceEndpoint || current.sourceEndpoint === sourceEndpoint
    ) ? current.relayEndpoint : sourceEndpoint;
    return {
      state: "pending",
      relayEndpoint: relayEndpoint || sourceEndpoint,
      sourceEndpoint,
      currentEndpoint: null,
      revision: newPushRotationRevision(),
    };
  });
}

function finishPushRotation(revision, endpoint) {
  return updatePushRotation(current => {
    if (current?.state !== "pending" || current.revision !== revision) return undefined;
    return { ...current, state: "ready", currentEndpoint: endpoint };
  });
}

function cancelPushRotation(endpoint) {
  return updatePushRotation(current => ({
    state: "disabled",
    relayEndpoint: current?.relayEndpoint || endpoint || current?.sourceEndpoint || current?.currentEndpoint || null,
    sourceEndpoint: current?.sourceEndpoint || endpoint || null,
    currentEndpoint: current?.currentEndpoint || endpoint || null,
    revision: newPushRotationRevision(),
  }));
}

function completePushRotationCancellation() {
  return updatePushRotation(current => current?.state === "disabled" ? {
    state: "disabled",
    relayEndpoint: null,
    sourceEndpoint: null,
    currentEndpoint: null,
    revision: newPushRotationRevision(),
  } : undefined);
}

function enablePushRotation(exceptClientId) {
  return queuePushRotationMutation(async () => {
    const current = await readPushRotation();
    if (current?.state !== "disabled") return { enabled: true, record: current };
    await updatePushRotation(record => record?.state === "disabled" && record.revision === current.revision ? null : undefined);
    await notifyPushRotationEnabled(exceptClientId);
    return { enabled: true, record: null };
  });
}

function acknowledgePushSubscription(endpoint) {
  return queuePushRotationMutation(async () => {
    const subscription = await self.registration.pushManager.getSubscription();
    if (typeof endpoint !== "string" || subscription?.endpoint !== endpoint) return null;
    return updatePushRotation(current => {
      if (current?.state === "disabled" || current?.state === "pending") return undefined;
      return {
        state: "acknowledged",
        relayEndpoint: endpoint,
        sourceEndpoint: endpoint,
        currentEndpoint: endpoint,
        revision: newPushRotationRevision(),
      };
    });
  });
}

async function pushApplicationServerKey() {
  const response = await fetch(new URL("push/key", self.registration.scope));
  if (!response.ok) return null;
  const { key } = await response.json();
  const decoded = atob(key.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((key.length + 3) % 4));
  return Uint8Array.from(decoded, character => character.charCodeAt(0));
}

async function notifyPushSubscriptionChanged() {
  const clients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
  for (const client of clients) {
    if (client.type === "window" && new URL(client.url).origin === location.origin) {
      client.postMessage({ type: "formless-push-subscription-changed" });
    }
  }
}

async function notifyPushRotationDisabled() {
  const clients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
  for (const client of clients) {
    if (client.type === "window" && new URL(client.url).origin === location.origin) {
      client.postMessage({ type: "formless-push-subscription-disabled" });
    }
  }
}

async function notifyPushRotationEnabled(exceptClientId) {
  const clients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
  for (const client of clients) {
    if (client.type === "window" && client.id !== exceptClientId && new URL(client.url).origin === location.origin) {
      client.postMessage({ type: "formless-push-subscription-enabled" });
    }
  }
}

async function restoreRotatedPushSubscription(event) {
  const oldEndpoint = event.oldSubscription?.endpoint || null;
  let current = await self.registration.pushManager.getSubscription();
  const record = await readPushRotation();
  if (record?.state === "disabled") {
    const optedOut = event.newSubscription || current;
    if (optedOut) await optedOut.unsubscribe().catch(() => {});
    return;
  }
  let subscription = event.newSubscription;
  if (!subscription && current && (!oldEndpoint || current.endpoint !== oldEndpoint)) subscription = current;
  const recordedEndpoint = record?.state === "pending" ? record.sourceEndpoint : record?.currentEndpoint;
  const sourceEndpoint = oldEndpoint || (
    subscription && recordedEndpoint && recordedEndpoint !== subscription.endpoint ? recordedEndpoint : null
  ) || (subscription ? null : current?.endpoint) || null;
  let rotation;
  if (sourceEndpoint) {
    rotation = await beginPushRotation(sourceEndpoint);
    if (rotation?.state === "disabled") {
      if (subscription) await subscription.unsubscribe().catch(() => {});
      return;
    }
  }
  if (!subscription) {
    if (!sourceEndpoint) return;
    let applicationServerKey;
    try { applicationServerKey = await pushApplicationServerKey(); }
    catch (_) { return; }
    if (!applicationServerKey) return;
    if (rotation?.revision && !await pushRotationIsPending(rotation.revision)) return;
    if (current) await current.unsubscribe();
    if (rotation?.revision && !await pushRotationIsPending(rotation.revision)) return;
    subscription = await self.registration.pushManager.subscribe({
      userVisibleOnly: true,
      applicationServerKey,
    });
    if (!subscription) return;
  }
  if (!subscription) return;
  if (rotation?.revision) {
    const completed = await finishPushRotation(rotation.revision, subscription.endpoint);
    if (completed?.state !== "ready" || completed.currentEndpoint !== subscription.endpoint) {
      await subscription.unsubscribe().catch(() => {});
      return;
    }
  }
  await notifyPushSubscriptionChanged();
}

async function pushRotationIsPending(revision) {
  const record = await readPushRotation();
  return record?.state === "pending" && record.revision === revision;
}

async function resumePendingPushRotation() {
  const pending = await readPushRotation();
  if (pending?.state !== "pending") return pending;
  const current = await self.registration.pushManager.getSubscription();
  if (current && current.endpoint !== pending.sourceEndpoint) {
    const completed = await finishPushRotation(pending.revision, current.endpoint);
    if (completed?.state === "ready" && completed.currentEndpoint === current.endpoint) await notifyPushSubscriptionChanged();
    return readPushRotation();
  }
  let applicationServerKey;
  try { applicationServerKey = await pushApplicationServerKey(); }
  catch (_) { return readPushRotation(); }
  if (!applicationServerKey) return readPushRotation();
  if (!await pushRotationIsPending(pending.revision)) return readPushRotation();
  if (current) await current.unsubscribe();
  if (!await pushRotationIsPending(pending.revision)) return readPushRotation();
  const subscription = await self.registration.pushManager.subscribe({
    userVisibleOnly: true,
    applicationServerKey,
  });
  if (!subscription) return readPushRotation();
  const completed = await finishPushRotation(pending.revision, subscription.endpoint);
  if (completed?.state !== "ready" || completed.currentEndpoint !== subscription.endpoint) {
    await subscription.unsubscribe().catch(() => {});
    return readPushRotation();
  }
  await notifyPushSubscriptionChanged();
  return completed;
}
self.addEventListener("pushsubscriptionchange", event => {
  event.waitUntil(queuePushRotationMutation(() => restoreRotatedPushSubscription(event)).catch(() => {}));
});

self.addEventListener("push", (e) => {
  e.waitUntil(self.registration.showNotification("Formless", {
    body: "An approval or a question is waiting for you.",
    icon: "/icon-192.png?v=" + BUILD_ID,
    tag: "formless-waiting",
    renotify: true,
  }));
});

// Chat notices carry the same local data as the page notification and
// keep the tab ID so a click cannot accidentally switch a different tab.
self.addEventListener("message", (e) => {
  const message = e.data;
  const source = e.source;
  if (source?.type !== "window" || new URL(source.url).origin !== location.origin) return;
  if (message?.type === "formless-push-rotation-request") {
    const port = e.ports?.[0];
    if (!port) return;
    e.waitUntil(queuePushRotationMutation(async () => {
      try { return await resumePendingPushRotation(); }
      catch (_) { return readPushRotation().catch(() => null); }
    }).then(record => port.postMessage(record), () => port.postMessage(null)));
    return;
  }
  if (message?.type === "formless-push-rotation-cancel") {
    const port = e.ports?.[0];
    if (!port) return;
    e.waitUntil(cancelPushRotation(message.endpoint).then(
      async record => {
        await notifyPushRotationDisabled();
        port.postMessage(record);
      },
      () => port.postMessage(null),
    ));
    return;
  }
  if (message?.type === "formless-push-rotation-cancel-complete") {
    const port = e.ports?.[0];
    e.waitUntil(completePushRotationCancellation().then(
      record => port?.postMessage(record),
      () => port?.postMessage(null),
    ));
    return;
  }
  if (message?.type === "formless-push-rotation-enable") {
    const port = e.ports?.[0];
    if (!port) return;
    e.waitUntil(enablePushRotation(source.id).then(
      result => port.postMessage(result),
      () => port.postMessage({ enabled: false }),
    ));
    return;
  }
  if (message?.type === "formless-push-rotation-ack") {
    if (typeof message.endpoint === "string") e.waitUntil(acknowledgePushSubscription(message.endpoint).catch(() => {}));
    return;
  }
  if (message?.type !== "formless-chat-notification") return;
  const { title, options } = message;
  if (typeof title !== "string" || typeof options?.tag !== "string") return;
  const session = options.data?.session;
  e.waitUntil(self.registration.showNotification(title, {
    body: options.body,
    icon: "/icon-192.png?v=" + BUILD_ID,
    tag: options.tag,
    renotify: true,
    data: { session: typeof session === "string" ? session : null, client: source.id },
  }));
});

self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  e.waitUntil((async () => {
    const { session, client } = e.notification.data || {};
    if (client) {
      const win = await self.clients.get(client);
      if (win?.type === "window" && new URL(win.url).origin === location.origin) {
        await win.focus();
        if (session) win.postMessage({ type: "formless-open-notification-session", session });
        else win.postMessage({ type: "formless-focus-pending" });
        return;
      }
      return self.clients.openWindow(session ? "/#s=" + encodeURIComponent(session) : "/?action=focus-pending");
    }
    const wins = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
    const win = wins.find((w) => new URL(w.url).origin === location.origin);
    if (win) {
      await win.focus();
      if (session) win.postMessage({ type: "formless-open-notification-session", session });
      else win.postMessage({ type: "formless-focus-pending" });
      return;
    }
    return self.clients.openWindow(session ? "/#s=" + encodeURIComponent(session) : "/?action=focus-pending");
  })());
});
