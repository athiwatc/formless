import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const app = readFileSync(new URL("./web/app.js", import.meta.url), "utf8");
const worker = readFileSync(new URL("./web/sw.js", import.meta.url), "utf8");
const origin = "https://formless.example";
const plain = value => JSON.parse(JSON.stringify(value));

function appFunction(name) {
  const start = app.search(new RegExp("  (?:async )?function " + name + "\\("));
  assert.ok(start >= 0, name);
  return app.slice(start, app.indexOf("\n  }", start) + 4);
}

test("browser notification permission is requested only from its explicit settings action", async () => {
  let requests = 0, renders = 0;
  const Notification = {
    permission: "default",
    async requestPermission() { requests++; this.permission = "granted"; return this.permission; },
  };
  const c = {
    Notification, window: { Notification },
    h: (tag, attrs, ...children) => ({ tag, attrs, children }),
    note: () => assert.fail("a permission result should not require an error notice"),
    renderView: () => renders++,
  };
  runInNewContext(appFunction("browserNotificationControl"), c);
  const control = c.browserNotificationControl();
  assert.equal(control.children[0], "Allow browser notifications");
  assert.equal(control.attrs["data-setting-control"], "browser-notifications");
  assert.equal(requests, 0);
  const focusCalls = [];
  await control.attrs.onclick({ currentTarget: { focus: options => focusCalls.push(options) } });
  assert.equal(focusCalls.length, 1);
  assert.equal(focusCalls[0].preventScroll, true);
  assert.equal(requests, 1);
  assert.equal(renders, 1);
  const allowed = c.browserNotificationControl();
  assert.equal(allowed.children[0], "allowed by this browser");
  assert.equal(allowed.attrs["data-setting-control"], "browser-notifications");
  assert.equal(allowed.attrs.tabindex, -1);

  Notification.permission = "denied";
  const denied = c.browserNotificationControl();
  assert.equal(denied.children[0], "blocked; change this site's browser permissions");
  assert.equal(denied.attrs["data-setting-control"], "browser-notifications");
  assert.equal(denied.attrs.tabindex, -1);
  assert.equal(requests, 1);
});

test("explicit Web Push opt-in requests browser permission before fetching the relay key", async () => {
  const calls = [];
  const subscription = { toJSON: () => ({ endpoint: "test" }) };
  const c = {
    S: { forgetting: false, pushRemoval: false, pushEnabling: false },
    Notification: { requestPermission: async () => { calls.push("permission"); return "granted"; } },
    fetch: async path => { calls.push(path); return { ok: true, json: async () => ({ key: "test" }) }; },
    navigator: { serviceWorker: { ready: Promise.resolve({ pushManager: {
      subscribe: async () => { calls.push("subscribe"); return subscription; },
    } }) } },
    b64uToBytes: () => new Uint8Array(),
    enablePushRotation: async () => ({ enabled: true }),
    registerRelayPush: (_ws, _sub, interactive) => calls.push(["register", interactive]),
    renderView: () => calls.push("render"), toast: message => calls.push(["toast", message]),
  };
  runInNewContext(appFunction("pushOn"), c);
  await c.pushOn();
  assert.deepEqual(calls, ["permission", "push/key", "subscribe", ["register", true], "render"]);
});

test("page chooses a worker first and keeps Session and event tags distinct", async () => {
  const messages = [];
  const c = { navigator: { serviceWorker: { getRegistration: async () => ({
    active: { postMessage: data => messages.push(plain(data)) },
  }) } }, Notification: () => assert.fail("the worker should handle the notification") };
  runInNewContext(appFunction("showChatNotification"), c);
  for (const [session, kind] of [["a", "approval_requested"], ["b", "approval_requested"], ["a", "user_question"]]) {
    await c.showChatNotification("Test", "synthetic body", kind, session);
  }
  assert.deepEqual(messages.map(m => m.options.tag), [
    "formless:a:approval_requested", "formless:b:approval_requested", "formless:a:user_question",
  ]);
  assert.ok(messages.every(m => m.type === "formless-chat-notification" && m.options.renotify));
  assert.deepEqual(messages.map(m => m.options.data.session), ["a", "b", "a"]);
});

test("page fallback focuses and opens a known Session", async () => {
  const events = [];
  let notification;
  class Notification {
    constructor(title, options) { notification = this; this.title = title; this.options = plain(options); }
    close() { events.push("close"); }
  }
  const S = { daemonOnline: true, local: true, sessions: [{ id: "known" }] };
  const c = {
    S, navigator: {}, Notification, window: { focus: () => events.push("focus") },
    openSession: async id => events.push(id), refreshSessions: async () => {},
    note: () => assert.fail("the target exists"),
  };
  runInNewContext(appFunction("showChatNotification") + appFunction("openNotificationSession"), c);
  await c.showChatNotification("Question", "synthetic body", "user_question", "known");
  assert.equal(notification.options.tag, "formless:known:user_question");
  notification.onclick();
  assert.deepEqual(events, ["close", "focus", "known"]);
  S.daemonOnline = false;
  await c.openNotificationSession("deferred");
  assert.equal(S.linkedSession, "deferred");
});

test("worker notification opens the sending tab or a Session link if it was closed", async () => {
  const handlers = {};
  const calls = [];
  const win = {
    id: "source-client", type: "window", url: origin + "/",
    focus: async () => calls.push("focus"),
    postMessage: data => calls.push(plain(data)),
  };
  let isOpen = true;
  runInNewContext(worker, {
    self: {
      addEventListener: (type, fn) => { handlers[type] = fn; },
      registration: { showNotification: async (title, options) => calls.push([title, plain(options)]) },
      clients: {
        get: async id => isOpen && id === win.id ? win : null,
        matchAll: async () => [win],
        openWindow: async path => calls.push(path),
      },
    },
    URL, location: { origin },
  });
  let pending;
  handlers.message({
    source: win,
    data: { type: "formless-chat-notification", title: "Approval", options: {
      body: "synthetic body", tag: "formless:test:approval", data: { session: "test session" },
    } },
    waitUntil: promise => { pending = promise; },
  });
  await pending;
  const [[title, notice]] = calls;
  assert.equal(title, "Approval");
  assert.equal(notice.tag, "formless:test:approval");
  assert.deepEqual(notice.data, { session: "test session", client: win.id });
  const click = async data => {
    handlers.notificationclick({
      notification: { data, close: () => calls.push("close") },
      waitUntil: promise => { pending = promise; },
    });
    await pending;
  };
  await click(notice.data);
  assert.deepEqual(calls.slice(-3), ["close", "focus", {
    type: "formless-open-notification-session", session: "test session",
  }]);
  isOpen = false;
  await click(notice.data);
  assert.deepEqual(calls.slice(-2), ["close", "/#s=test%20session"]);
  await click(undefined);
  assert.deepEqual(calls.slice(-3), ["close", "focus", { type: "formless-focus-pending" }]);
});
