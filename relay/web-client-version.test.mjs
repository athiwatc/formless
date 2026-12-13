import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const source = readFileSync(new URL("./web/app.js", import.meta.url), "utf8");
const styles = readFileSync(new URL("./web/app.css", import.meta.url), "utf8");
const page = readFileSync(new URL("./web/index.html", import.meta.url), "utf8");
function fn(name) {
  const start = source.search(new RegExp("  (?:async )?function " + name + "\\("));
  assert.ok(start >= 0, name);
  return source.slice(start, source.indexOf("\n  }", start) + 4);
}
function localConnectionHarness(fetch) {
  let socket, shown = 0;
  const pairError = { textContent: "" };
  const context = vm.createContext({
    S: { relayLink: null, pending: new Map(), channel: null, localConnected: false, userClosed: false },
    AbortController, URL,
    LOCAL_PROTOCOL: "formless-local-v1",
    LOCAL_SIGN_IN_REQUIRED: "Not signed in to the local daemon: run formless web for a new link.",
    validLocalSession: session => typeof session === "string" && session.length === 64,
    localSession: () => "a".repeat(64),
    setLocalSession: () => {},
    location: { origin: "http://localhost", protocol: "http:", host: "localhost", pathname: "/" },
    history: { replaceState() {} },
    navigator: { onLine: true },
    WebSocket: class { constructor() { socket = this; } },
    clearTimeout() {}, activateStorageScope() {}, clearLiveState() {},
    showPair() { shown++; },
    $(id) { assert.equal(id, "pair-error"); return pairError; },
    fetch,
  });
  vm.runInContext(["pullTracking", "clearPullTracking", "connectLocal"].map(fn).join("\n"), context);
  return { context, pairError, get socket() { return socket; }, get shown() { return shown; } };
}

test("lazy frontend imports are pinned to the page build", () => {
  assert.match(source, /import\("\.\/transport\.mjs\?v="\s*\+\s*BUILD_ID\)/);
  assert.match(source, /const MERMAID_SRC = "\/vendor\/mermaid\.min\.js\?v=" \+ BUILD_ID/);
});

test("notices occupy a safe, scrollable row above the app and pairing views", () => {
  const body = styles.match(/^body\s*\{([^}]*)\}/m)?.[1];
  const stack = styles.match(/\.notice-stack\s*\{([^}]*)\}/)?.[1];
  const app = styles.match(/^\.app\s*\{([^}]*)\}/m)?.[1];
  const pair = styles.match(/\.pair\s*\{([^}]*)\}/)?.[1];
  const viewRow = styles.match(/\.pair,\s*\.app\s*\{([^}]*)\}/)?.[1];
  assert.match(body, /display:\s*grid/);
  assert.match(body, /grid-template-rows:\s*auto\s+minmax\(0,\s*1fr\)/);
  assert.match(stack, /width:\s*min\([^;]*var\(--app-viewport-width,\s*100dvw\)[^;]*var\(--safe-left\)[^;]*var\(--safe-right\)/);
  assert.match(stack, /max-height:\s*min\(calc\(var\(--app-viewport-height,\s*100dvh\)\s*\*\s*\.35\),\s*calc\(var\(--app-viewport-height,/);
  assert.match(stack, /overflow-y:\s*auto/);
  assert.doesNotMatch(stack, /position:\s*(?:fixed|absolute)/);
  assert.doesNotMatch(styles, /\.notice-stack\s*>\s*\*\s*\{[^}]*pointer-events/s);
  assert.match(viewRow, /grid-row:\s*2/);
  assert.match(pair, /height:\s*100%/);
  assert.match(pair, /overflow:\s*auto/);
  assert.match(pair, /place-items:\s*safe center/);
  assert.match(app, /height:\s*100%/);
  assert.match(styles, /:root\[data-visual-viewport\]\s+body\s*\{[^}]*position:\s*fixed/s);
  assert.match(source, /viewportVariable\("--app-viewport-height",\s*zoomed \? viewport\.bottom : viewport\.height\)/);
  assert.doesNotMatch(styles, /:root\[data-visual-viewport\]\s+\.app\s*\{/);
  assert.match(styles, /body:has\(\.notice-stack > :not\(\.hidden\)\) \.topbar\s*\{[^}]*padding-top:\s*\.5rem/s);
  assert.match(styles, /body:has\(\.notice-stack > :not\(\.hidden\)\) \.pair\s*\{[^}]*padding-top:\s*1rem/s);
});

test("local connection reports network failures separately from authentication failures", async () => {
  let probe;
  const offline = localConnectionHarness(async (url, options) => {
    probe = { url, options };
    throw new TypeError("network unavailable");
  });
  await offline.context.connectLocal(null);
  await offline.socket.onclose({ code: 1006 });
  assert.equal(probe.url.href, "http://localhost/auth");
  assert.equal(probe.options.method, "GET");
  assert.equal(offline.pairError.textContent, "Could not reach the local daemon.");
  assert.equal(offline.shown, 1);

  const reachable = localConnectionHarness(async () => ({ status: 405, ok: false }));
  await reachable.context.connectLocal(null);
  await reachable.socket.onclose({ code: 1006 });
  assert.equal(reachable.pairError.textContent, "Not signed in to the local daemon: run formless web for a new link.");

  const invalidToken = localConnectionHarness(async (_url, options) => ({
    ok: false, status: 401,
    text: async () => options.method === "POST" ? "this link was already used or is invalid" : "",
  }));
  await invalidToken.context.connectLocal("invalid-token");
  assert.equal(invalidToken.pairError.textContent, "This link was already used or is invalid; run formless web again.");
  assert.equal(invalidToken.socket, undefined);
});

test("Settings exposes the current web client build and protocol", () => {
  const context = vm.createContext({
    BUILD_ID: "0123456789abcdef",
    PROTOCOL: 1,
    h: (tag, attrs, ...kids) => ({ tag, attrs, kids }),
  });
  vm.runInContext(fn("clientVersionInfo"), context);
  const output = JSON.stringify(context.clientVersionInfo());
  assert.match(output, /Web client/);
  assert.match(output, /0123456789ab/);
  assert.match(output, /protocol/);
  assert.match(output, /1/);
  assert.match(source, /grid\.append\(clientVersionInfo\(\)\)/);
});

test("protocol mismatch response makes a reload/update error visible", () => {
  const banner = { textContent: "", classList: { removed: false, remove() { this.removed = true; } } };
  let rejected;
  const context = vm.createContext({
    PROTOCOL: 1,
    $: id => { assert.equal(id, "protocol-mismatch"); return banner; },
    S: { pending: new Map([[7, { resolve() {}, reject(error) { rejected = error; } }]]) },
  });
  vm.runInContext(["protocolMismatchMessage", "showProtocolMismatch", "onMessage"].map(fn).join("\n"), context);
  context.onMessage({
    kind: "response",
    id: 7,
    ok: false,
    error: "protocol mismatch: client 1 daemon 2..=2",
    result: { code: "protocol_mismatch" },
  });
  assert.equal(banner.classList.removed, true);
  assert.match(banner.textContent, /web client uses protocol 1/);
  assert.match(banner.textContent, /daemon 2\.\.=2/);
  assert.match(banner.textContent, /Reload the page/);
  assert.equal(rejected.code, "protocol_mismatch");
});

test("mismatched relay protocol frames show reload guidance before handshake", () => {
  const banner = { textContent: "", classList: { removed: false, remove() { this.removed = true; } } };
  const context = vm.createContext({
    PROTOCOL: 1,
    $: id => { assert.equal(id, "protocol-mismatch"); return banner; },
  });
  vm.runInContext(["protocolMismatchMessage", "showProtocolMismatch", "reportVersionMismatchFrame"].map(fn).join("\n"), context);
  assert.equal(context.reportVersionMismatchFrame({ v: 3, hello: "daemon-hello" }, 2, "Relay handshake"), true);
  assert.equal(banner.classList.removed, true);
  assert.match(banner.textContent, /Relay handshake frame version 3 is incompatible/);
  assert.match(banner.textContent, /requires version 2/);
  assert.equal(context.reportVersionMismatchFrame({ v: 2, hello: "daemon-hello" }, 2, "Relay handshake"), false);
  assert.equal(context.reportVersionMismatchFrame({ v: 2 }, 1, "Relay transport"), true);
  assert.match(banner.textContent, /Relay transport frame version 2 is incompatible/);
});

test("a waiting service worker prompts before activation and reloads after control changes", () => {
  let updateFound, stateChanged, reloads = 0, activated;
  const banner = { classList: { hidden: true, remove() { this.hidden = false; } } };
  const button = { onclick: null };
  let installingState = "installing";
  const installing = { addEventListener: (name, listener) => { assert.equal(name, "statechange"); stateChanged = listener; } };
  const waiting = {
    state: "installed",
    addEventListener: (name, listener) => { assert.equal(name, "statechange"); stateChanged = listener; },
    removeEventListener: (name, listener) => { assert.equal(name, "statechange"); assert.equal(listener, stateChanged); },
    postMessage: message => { activated = message; },
  };
  const registration = {
    installing,
    waiting: null,
    addEventListener: (name, listener) => { assert.equal(name, "updatefound"); updateFound = listener; },
  };
  const context = vm.createContext({
    navigator: { serviceWorker: { controller: {} } },
    window: { location: { reload: () => { reloads++; } } },
    $: id => id === "update-banner" ? banner : button,
  });
  vm.runInContext("let activatedServiceWorkerBuild = null;\nlet reloadForServiceWorkerUpdate = false;\n" + ["showServiceWorkerUpdate", "watchServiceWorkerUpdates", "reloadAfterServiceWorkerUpdate"].map(fn).join("\n"), context);
  context.watchServiceWorkerUpdates(registration);
  assert.equal(banner.classList.hidden, true);
  updateFound();
  installing.state = "installed";
  registration.waiting = waiting;
  stateChanged();
  assert.equal(banner.classList.hidden, false);
  button.onclick();
  assert.deepEqual(JSON.parse(JSON.stringify(activated)), { type: "formless-activate-update" });
  waiting.state = "activated";
  stateChanged();
  assert.equal(reloads, 1);
});

test("an activated update stays visible in other tabs until they reload", () => {
  let reloads = 0;
  const banner = { classList: { hidden: true, remove() { this.hidden = false; } } };
  const button = { onclick: null };
  const registration = { waiting: null };
  const context = vm.createContext({
    BUILD_ID: "old-build",
    registration,
    navigator: { serviceWorker: { controller: {} } },
    window: { location: { reload: () => { reloads++; } } },
    $: id => id === "update-banner" ? banner : button,
  });
  vm.runInContext("let serviceWorkerRegistration = registration;\nlet activatedServiceWorkerBuild = null;\nlet reloadForServiceWorkerUpdate = false;\n" + ["showServiceWorkerUpdate", "handleServiceWorkerMessage"].map(fn).join("\n"), context);
  context.handleServiceWorkerMessage({ data: { type: "formless-update-activated", buildId: "new-build" } });
  assert.equal(banner.classList.hidden, false);
  assert.equal(reloads, 0);
  button.onclick();
  assert.equal(reloads, 1);
});

test("update and protocol notices are outside the hidden app and pairing views", () => {
  const notices = page.indexOf('<div class="notice-stack">');
  assert.ok(notices >= 0);
  assert.ok(notices < page.indexOf('id="pair"'));
  assert.ok(notices < page.indexOf('id="app"'));
});
