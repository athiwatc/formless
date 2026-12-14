// Presentation dependencies for the intent/data VM fixtures. The production
// scheduler runs unchanged; tests explicitly flush its deterministic RAF queue.
// Real layout/ResizeObserver/scroll anchoring use the browser regression suite.
import vm from 'node:vm';
import createClient from './web/app.js';
import './web/locale-policy.js';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

export const localePolicy = readFileSync(new URL('./web/locale-policy.js', import.meta.url), 'utf8');

export function installEventRenderFixture(context, fn) {
  Object.assign(context, { reduceMessage, reduceToolStart });
  context.announceChat ??= () => {};
  context.completedRunAnswer ??= () => '';
  context.announcedRun ??= null;
  context.lastAnnouncedFinishedRun ??= null;
  if (context.S) context.S.messages ??= [];
  // Event/session reducers use the production incremental live-text helpers.
  // Keep their state scoped to this VM, rather than stubbing cache resets.
  vm.runInContext('const liveText = { session: undefined, run: undefined, answer: {}, thinking: {}, answerSource: undefined, thinkingSource: undefined, expanded: false };\n'
    + ['currentLiveText', 'appendLiveText', 'clearLiveText', 'focusedLiveTools', 'updateRunControls'].map(fn).join('\n'), context);
  // Keep presentation dependencies real when reducers render localized values.
  context.navigator ??= { language: 'en-US' };
  vm.runInContext(localePolicy + ['uiLang', 'uiLocaleTag', 'uiLocale', 'uiFormat', 'uiFixed', 'uiMoney'].map(fn).join('\n'), context);
  const frames = new Map();
  let nextFrame = 0;
  context.requestAnimationFrame = callback => {
    const id = ++nextFrame;
    frames.set(id, callback);
    return id;
  };
  context.cancelAnimationFrame = id => frames.delete(id);
  context.sessionSeq ??= 0;
  // These fixtures isolate reducer/intent behavior rather than geometry.
  context.withTranscriptLayout ??= update => update();
  context.resetReadingSession ??= () => {};
  context.renderSessions ??= () => {};
  if (context.S && !context.S.drafts) context.S.drafts = {};
  context.saveDraft ??= () => true;
  context.autosize ??= () => {};
  context.reading ??= { session: null, anchor: null, saved: new Map() };
  vm.runInContext(['readingStreamMatches', 'remapReadingStream', 'commitReadingStream'].map(fn).join('\n'), context);
  context.flushEventRender = () => {
    for (let turn = 0; frames.size; turn++) {
      assert.ok(turn < 10, 'presentation RAF queue must settle');
      const pending = [...frames.keys()];
      for (const id of pending) {
        const callback = frames.get(id);
        frames.delete(id);
        if (callback) callback(0);
      }
    }
  };
  vm.runInContext('let eventPaint = null, eventPaintEpoch = 0;\n'
    + ['cancelEventRender', 'scheduleEventRender'].map(fn).join('\n'), context);
}

export function installHistoryFixture(context, fn) {
  // Intent fixtures omit diagram/layout DOM; real lifecycle runs in Chromium.
  context.refreshDiagrams ??= () => {};
  context.messageObserver = null;
  context.pendingBodies = new Set();
  context.bodyFrame = 0;
  vm.runInContext([fn('clearRenderedMessages'), fn('historyWindow')].join('\n'), context);
  context.tr ??= text => text;
  vm.runInContext('const historyRender = { session: undefined, turns: new Map(), live: null, welcome: null, banner: null };\n'
    + ['releaseAttachmentObjectUrls', 'reconcileChildren', 'updateText', 'sessionLoadNotice', 'turnTimestamp'].map(fn).join('\n'), context);
}

const { reduceMessage, reduceToolStart } = createClient();

// The minimal DOM implements the browser's append(string) -> Text conversion.
// It cannot parse HTML, and records attempts even if a renderer catches errors.
export function createRenderFixture() {
  const writes = [];
  class Node {
    constructor(tag) {
      this.nodeType = 1;
      this.tagName = tag.toUpperCase();
      this.childNodes = [];
      this.listeners = new Map();
      this.tag = tag;
      this.attrs = {};
      this.classList = {
        add: value => { this.className = [this.className, value].filter(Boolean).join(' '); },
        contains: value => (this.className ?? '').split(' ').includes(value),
      };
    }
    append(...nodes) {
      for (const node of nodes) {
        this.childNodes.push(node instanceof Node ? node : { nodeType: 3, textContent: String(node) });
      }
    }
    set textContent(text) { this.childNodes = []; this.append(text); }
    get textContent() { return this.childNodes.map(child => child.textContent).join(''); }
    set innerHTML(value) { writes.push(value); throw new Error('unexpected innerHTML'); }
    setAttribute(key, value) { this.attrs[key] = value; }
    getAttribute(key) { return this.attrs[key] ?? null; }
    hasAttribute(key) { return Object.hasOwn(this.attrs, key); }
    get className() { return this.attrs.class; }
    set className(value) { this.attrs.class = value; }
    // The shape fixtures represent text leaves as bare strings.
    get children() { return this.childNodes.map(node => node.nodeType === 3 ? node.textContent : node); }
    get childElementCount() { return this.childNodes.filter(node => node.nodeType === 1).length; }
    addEventListener(type, listener) { this.listeners.set(type, listener); }
    dispatchEvent({ type }) { this.listeners.get(type)?.({ type, currentTarget: this }); }
  }
  const client = createClient({ Node, document: { createElement: tag => new Node(tag) } });
  return { client, writes };
}
