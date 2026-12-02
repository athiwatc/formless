// Serve cached assets immediately and refresh them in the background. A
// worker caches only its own build, so deployment updates wait for approval;
// the cached shell stays available offline. Never cache /auth, /ws or /relay/.
const BUILD_ID = "__FORMLESS_BUILD_ID__";
const CACHE = "formless-shell-" + BUILD_ID;
const MERMAID = "/vendor/mermaid.min.js?v=" + BUILD_ID;
const SHELL = ["/", "/app.js", "/transport.mjs", "/app.css", "/manifest.webmanifest", "/icon-192.png", "/icon-512.png", "/icon-maskable-192.png", "/icon-maskable-512.png", MERMAID];

async function installShell() {
  const cache = await caches.open(CACHE);
  try {
    const assets = await Promise.all(SHELL.map(async (path) => {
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
  e.waitUntil(announceUpdateToOpenClients());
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
  const path = (url.pathname === "/index.html" ? "/" : url.pathname)
    + (url.pathname === "/vendor/mermaid.min.js" ? url.search : "");
  if (e.request.method === "POST" && e.request.mode === "navigate" && url.origin === location.origin && url.pathname === "/share") {
    e.respondWith(receiveShare(e.request));
    return;
  }
  if (e.request.method !== "GET" || url.origin !== location.origin || !SHELL.includes(path)) return;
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
  if (message?.type !== "formless-chat-notification" || source?.type !== "window"
    || new URL(source.url).origin !== location.origin) return;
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
