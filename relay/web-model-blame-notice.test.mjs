import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";
import test from "node:test";

const app = readFileSync(new URL("./web/app.js", import.meta.url), "utf8");
const html = readFileSync(new URL("./web/index.html", import.meta.url), "utf8");
const css = readFileSync(new URL("./web/app.css", import.meta.url), "utf8");
const appFunction = name => {
  const start = app.indexOf("  function " + name + "(");
  assert.ok(start >= 0, name);
  return app.slice(start, app.indexOf("\n  }", start) + 4);
};

class Element {
  constructor(tag) {
    this.tagName = tag.toUpperCase();
    this.attrs = {};
    this.nodes = [];
    this.classes = new Set();
  }
  set className(value) { this.classes = new Set(String(value).split(/\s+/).filter(Boolean)); }
  get className() { return [...this.classes].join(" "); }
  get classList() {
    return {
      add: value => this.classes.add(value),
      remove: value => this.classes.delete(value),
      contains: value => this.classes.has(value),
    };
  }
  get children() { return this.nodes.filter(node => node instanceof Element); }
  get firstChild() { return this.nodes[0] || null; }
  get textContent() { return this.nodes.map(node => node instanceof Element ? node.textContent : node).join(""); }
  append(...nodes) { this.nodes.push(...nodes); }
  replaceChildren(...nodes) { this.nodes = nodes; }
  setAttribute(name, value) { this.attrs[name] = String(value); }
  getAttribute(name) { return this.attrs[name] ?? null; }
}

const h = (tag, props, ...children) => {
  const node = new Element(tag);
  for (const [key, value] of Object.entries(props || {})) {
    if (value == null) continue;
    if (key === "class") node.className = value;
    else if (key.startsWith("on")) node[key] = value;
    else node.setAttribute(key, value);
  }
  node.append(...children.flat(Infinity).filter(child => child != null && child !== false));
  return node;
};

test("the notice is normal-flow chat chrome outside the independently scrolling transcript", () => {
  const view = html.indexOf('<section id="view-chat"');
  const header = html.indexOf('<div class="chat-head">', view);
  const topic = html.indexOf('id="topic-context"', view);
  const notice = html.indexOf('id="model-blame-notice"', view);
  const transcript = html.indexOf('id="transcript"', view);
  const composer = html.indexOf('id="composer"', view);
  assert.ok(view >= 0 && header < topic && topic < notice && notice < transcript && transcript < composer);
  assert.ok(composer < html.indexOf("</section>", view));

  const noticeRule = css.match(/\.model-blame-notice\s*\{([^}]*)\}/)?.[1];
  assert.ok(noticeRule);
  assert.match(noticeRule, /flex:\s*0\s+0\s+auto/);
  assert.doesNotMatch(noticeRule, /position:\s*(?:absolute|fixed)/);
  assert.match(css, /\.transcript\s*\{[^}]*overflow:\s*auto/);
  assert.match(css, /\.transcript,\s*\.chat-head,\s*\.model-blame-notice,\s*\.composer\s*\{\s*padding-left:\s*1rem;/);

  const history = appFunction("renderHistory");
  assert.match(history, /renderLive\(\);\s*renderModelBlameNotice\(\);/);
  assert.doesNotMatch(history, /wanted\.push\(modelNotice\)/);
  assert.doesNotMatch(appFunction("renderModelBlameNotice"), /transcript|scrollTo|scrollIntoView/);
});

test("the selected Session gets one stable notice; stale and dismissed signals clear", () => {
  const signal = (session, id) => ({
    signal_id: id,
    session_id: session,
    previous: { model: "model-a" },
    current: { model: "model-b" },
    affected_tools: [{ name: "Search" }],
  });
  const S = { current: "session-a", modelBlameSignal: signal("session-a", "signal-a") };
  const container = new Element("div");
  container.className = "model-blame-notice hidden";
  const calls = [];
  const context = vm.createContext({
    S,
    $: id => { assert.equal(id, "model-blame-notice"); return container; },
    h,
    act: (request, message) => calls.push([JSON.parse(JSON.stringify(request)), message]),
  });
  vm.runInContext([
    "const modelBlameRender = { key: null, node: null };",
    appFunction("modelBlameNotice"),
    appFunction("renderModelBlameNotice"),
  ].join("\n"), context);

  context.renderModelBlameNotice();
  const first = container.firstChild;
  assert.equal(container.children.length, 1);
  assert.equal(container.classList.contains("hidden"), false);
  assert.equal(first.getAttribute("role"), "alert");
  assert.match(first.textContent, /model-a → model-b: Search/);
  const buttons = first.children.filter(child => child.tagName === "BUTTON");
  assert.deepEqual(buttons.map(button => button.textContent), ["Revert to model-a", "Dismiss"]);
  buttons[0].onclick();
  assert.deepEqual(calls, [[{
    type: "revert_model_blame_signal", session_id: "session-a", signal_id: "signal-a",
  }, "Reverted Session model"]]);

  context.renderModelBlameNotice();
  assert.strictEqual(container.firstChild, first, "repeated renders preserve the alert and its focused controls");
  assert.equal(container.children.length, 1);

  S.current = "session-b";
  context.renderModelBlameNotice();
  assert.equal(container.children.length, 0, "a previous Session's signal is not shown");
  assert.equal(container.classList.contains("hidden"), true);

  S.modelBlameSignal = signal("session-b", "signal-b");
  context.renderModelBlameNotice();
  assert.equal(container.children.length, 1);
  assert.match(container.textContent, /model-a → model-b: Search/);
  assert.notStrictEqual(container.firstChild, first);

  S.modelBlameSignal = null;
  context.renderModelBlameNotice();
  assert.equal(container.children.length, 0);
  assert.equal(container.classList.contains("hidden"), true);
});
