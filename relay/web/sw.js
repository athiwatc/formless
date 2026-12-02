// Formless app shell (SPEC §12): network first, so updates arrive at once;
// the cached shell only when the network fails, so the page still opens
// offline and says the daemon is unreachable. Only the static shell is
// cached: never /auth, /ws or /relay/ (and URL fragments, which carry the
// key, never reach a service worker).
const CACHE = "formless-shell-v2";
const SHELL = ["/", "/app.js", "/transport.mjs", "/app.css", "/manifest.webmanifest", "/icon-192.png", "/icon-512.png", "/icon-maskable-192.png", "/icon-maskable-512.png"];

self.addEventListener("install", (e) => {
  e.waitUntil(caches.open(CACHE).then((c) => c.addAll(SHELL)).then(() => self.skipWaiting()));
});

self.addEventListener("activate", (e) => {
  e.waitUntil(
    caches.keys()
      .then((keys) => Promise.all(keys.filter((k) => k !== CACHE).map((k) => caches.delete(k))))
      .then(() => self.clients.claim()),
  );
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
  const path = url.pathname === "/index.html" ? "/" : url.pathname;
  if (e.request.method === "POST" && e.request.mode === "navigate" && url.origin === location.origin && url.pathname === "/share") {
    e.respondWith(receiveShare(e.request));
    return;
  }
  if (e.request.method !== "GET" || url.origin !== location.origin || !SHELL.includes(path)) return;
  e.respondWith(
    fetch(e.request)
      .then((res) => {
        if (res.ok) {
          const copy = res.clone();
          e.waitUntil(caches.open(CACHE).then((c) => c.put(path, copy)).catch(() => {}));
        }
        return res;
      })
      .catch(() => caches.match(path).then((hit) => hit || Response.error())),
  );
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

function rememberPushRotation(previousEndpoint, endpoint) {
  if (previousEndpoint && previousEndpoint === endpoint) return Promise.resolve();
  return withPushRotations("readwrite", (store) => {
    const request = store.get("pending");
    request.onsuccess = () => {
      const pending = request.result;
      const oldEndpoint = previousEndpoint
        ? pending?.newEndpoint === previousEndpoint ? pending.oldEndpoint : previousEndpoint
        : pending?.oldEndpoint;
      if (oldEndpoint) store.put({ oldEndpoint, newEndpoint: endpoint || null }, "pending");
    };
  });
}

function readPushRotation() {
  return withPushRotations("readonly", (store, result) => {
    const request = store.get("pending");
    request.onsuccess = () => result(request.result || null);
  });
}

function clearPushRotation(endpoint) {
  return withPushRotations("readwrite", store => {
    const request = store.get("pending");
    request.onsuccess = () => {
      if (request.result?.newEndpoint === endpoint) store.delete("pending");
    };
  });
}

async function pushApplicationServerKey() {
  const response = await fetch(new URL("push/key", self.registration.scope));
  if (!response.ok) return null;
  const { key } = await response.json();
  const decoded = atob(key.replace(/-/g, "+").replace(/_/g, "/") + "===".slice((key.length + 3) % 4));
  return Uint8Array.from(decoded, character => character.charCodeAt(0));
}

async function notifyPushSubscriptionChanged(previousEndpoint) {
  const clients = await self.clients.matchAll({ type: "window", includeUncontrolled: true });
  for (const client of clients) {
    if (client.type === "window" && new URL(client.url).origin === location.origin) {
      client.postMessage({
        type: "formless-push-subscription-changed",
        ...(previousEndpoint ? { previousEndpoint } : {}),
      });
    }
  }
}

async function restoreRotatedPushSubscription(event) {
  let previousEndpoint = event.oldSubscription?.endpoint || null;
  let subscription = event.newSubscription;
  if (!subscription) {
    const current = await self.registration.pushManager.getSubscription();
    if (current && (!event.oldSubscription || current.endpoint !== event.oldSubscription.endpoint)) {
      subscription = current;
    } else {
      if (current) previousEndpoint ||= current.endpoint;
      if (previousEndpoint) await rememberPushRotation(previousEndpoint, null);
      let applicationServerKey;
      try { applicationServerKey = await pushApplicationServerKey(); }
      catch (_) {
        await notifyPushSubscriptionChanged(previousEndpoint);
        return;
      }
      if (!applicationServerKey) {
        await notifyPushSubscriptionChanged(previousEndpoint);
        return;
      }
      if (current) await current.unsubscribe();
      subscription = await self.registration.pushManager.subscribe({
        userVisibleOnly: true,
        applicationServerKey,
      });
    }
  }
  if (!subscription) return;
  await rememberPushRotation(previousEndpoint, subscription.endpoint).catch(() => {});
  await notifyPushSubscriptionChanged(previousEndpoint);
}

async function resumePendingPushRotation() {
  const pending = await readPushRotation();
  if (!pending?.oldEndpoint) return pending;
  const current = await self.registration.pushManager.getSubscription();
  if (current && current.endpoint !== pending.oldEndpoint) {
    await rememberPushRotation(pending.oldEndpoint, current.endpoint);
    return readPushRotation();
  }
  const applicationServerKey = await pushApplicationServerKey();
  if (!applicationServerKey) return pending;
  if (current) await current.unsubscribe();
  const subscription = await self.registration.pushManager.subscribe({
    userVisibleOnly: true,
    applicationServerKey,
  });
  if (!subscription) return pending;
  await rememberPushRotation(pending.oldEndpoint, subscription.endpoint);
  return readPushRotation();
}
self.addEventListener("pushsubscriptionchange", event => {
  event.waitUntil(restoreRotatedPushSubscription(event).catch(() => {}));
});

self.addEventListener("push", (e) => {
  e.waitUntil(self.registration.showNotification("Formless", {
    body: "An approval or a question is waiting for you.",
    icon: "icon-192.png",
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
    e.waitUntil((async () => {
      let record;
      try { record = await resumePendingPushRotation(); }
      catch (_) { record = await readPushRotation().catch(() => null); }
      port.postMessage(record);
    })());
    return;
  }
  if (message?.type === "formless-push-rotation-ack") {
    if (typeof message.endpoint === "string") e.waitUntil(clearPushRotation(message.endpoint).catch(() => {}));
    return;
  }
  if (message?.type !== "formless-chat-notification") return;
  const { title, options } = message;
  if (typeof title !== "string" || typeof options?.tag !== "string") return;
  const session = options.data?.session;
  e.waitUntil(self.registration.showNotification(title, {
    body: options.body,
    icon: "icon-192.png",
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
