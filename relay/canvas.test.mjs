import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
const styles = readFileSync(new URL('./web/app.css', import.meta.url), 'utf8');
const fn = name => {
  const start = source.search(new RegExp('  (?:async )?function ' + name + '\\('));
  assert.ok(start >= 0, name);
  const end = source.indexOf('\n  }', start) + 4;
  assert.ok(end > start, name + ' terminator');
  return source.slice(start, end);
};

const node = (tag, props, ...children) => ({
  tag,
  props: props || {},
  children: children.filter(child => child != null && child !== false),
  append(...kids) { for (const kid of kids) this.children.push(kid); },
  replaceChildren(...kids) { this.children = kids.filter(child => child != null && child !== false); },
});
const context = vm.createContext({ h: node });
vm.runInContext([
  fn('canvasRef'),
  fn('canvasDiff'),
  fn('canvasPreview'),
  fn('canvasReadWhileUnchanged'),
  fn('canvasHistoryNotice'),
  'this.canvasRef = canvasRef; this.canvasDiff = canvasDiff; this.canvasPreview = canvasPreview; this.canvasReadWhileUnchanged = canvasReadWhileUnchanged; this.canvasHistoryNotice = canvasHistoryNotice;',
].join('\n'), context);

test('Canvas tool results identify a versioned Canvas without accepting malformed output', () => {
  const version = { canvas_id: 'canvas-id', version_id: 'version-id', name: 'Plan' };
  assert.deepEqual(JSON.parse(JSON.stringify(context.canvasRef(JSON.stringify({ canvas: version })))), version);
  assert.equal(context.canvasRef('{"canvas":{"canvas_id":"only-id"}}'), null);
  assert.equal(context.canvasRef('not json'), null);
});

test('Canvas history diff marks harmless line changes', () => {
  const result = context.canvasDiff('intro\nold text\noutro', 'intro\nnew text\noutro');
  const flatten = value => typeof value === 'string'
    ? value
    : value.children.map(flatten).join('');
  assert.equal(flatten(result), ' intro\n-old text\n+new text\n outro');
});

test('Diff to head uses the newer remote head instead of the base or unsaved draft', async () => {
  const state = {
    sessionId: 'session',
    canvasId: 'canvas',
    headVersionId: 'base-version',
    remoteHead: { version_id: 'remote-head' },
    content: 'unsaved draft',
    reviewed: { version: { version_id: 'historical-version' }, content: 'historical saved text' },
  };
  const reads = [];
  let rendered = 0;
  context.S = { canvas: state };
  context.act = async request => {
    reads.push(request.version_id);
    return { content: 'newer remote saved head' };
  };
  context.renderCanvasReview = () => { rendered++; };
  vm.runInContext(fn('showCanvasDiff') + '\nthis.showCanvasDiff = showCanvasDiff;', context);
  await context.showCanvasDiff('historical-version');

  const flatten = value => typeof value === 'string'
    ? value
    : value.children.map(flatten).join('');
  assert.deepEqual(reads, ['remote-head']);
  assert.equal(flatten(state.diff), '-historical saved text\n+newer remote saved head');
  assert.equal(flatten(state.diff).includes('unsaved draft'), false);
  assert.equal(flatten(state.diff).includes('base-version'), false);
  assert.equal(rendered, 1);
});

test('Diff to head discards a response for a remote head that changed while reading', async () => {
  const state = {
    sessionId: 'session',
    canvasId: 'canvas',
    headVersionId: 'base-version',
    remoteHead: { version_id: 'remote-head-1' },
    content: 'unsaved draft',
    reviewed: { version: { version_id: 'historical-version' }, content: 'historical saved text' },
    diff: null,
  };
  let finishRead;
  let rendered = 0;
  context.S = { canvas: state };
  context.act = request => {
    assert.equal(request.version_id, 'remote-head-1');
    return new Promise(resolve => { finishRead = resolve; });
  };
  context.renderCanvasReview = () => { rendered++; };
  vm.runInContext(fn('showCanvasDiff') + '\nthis.showCanvasDiff = showCanvasDiff;', context);
  const pending = context.showCanvasDiff('historical-version');
  state.remoteHead = { version_id: 'remote-head-2' };
  finishRead({ content: 'stale remote head' });
  await pending;

  assert.equal(state.diff, null);
  assert.equal(rendered, 0);
});

test('Canvas history diff handles large valid CSV documents without a huge argument spread', () => {
  const count = 40000;
  const before = Array.from({ length: count }, (_, i) => i + ',old').join('\n');
  const after = Array.from({ length: count }, (_, i) => i + ',new').join('\n');
  const result = context.canvasDiff(before, after);
  assert.equal(result.children.length, count * 4 - 1);
  assert.equal(result.children[0].children[0], '-0,old');
  assert.equal(result.children.at(-1).children[0], '+' + (count - 1) + ',new');
});

test('Open Canvas pane can switch documents through the session picker', async () => {
  const state = {
    sessionId: 'session',
    canvasId: 'first',
    name: 'First',
    kind: 'code',
    language: '',
    headVersionId: 'first-version',
    versions: [{ version_id: 'first-version', version: 1, author: 'user', created_at: '2025-01-01T00:00:00Z' }],
    content: 'first document',
    dirty: false,
    remoteHead: null,
    reviewed: null,
    diff: null,
    saving: null,
    historyTruncated: false,
    expired: false,
  };
  const findClass = (root, className) => {
    if (root?.props?.class === className) return root;
    for (const child of root?.children || []) {
      if (child && typeof child === 'object') {
        const match = findClass(child, className);
        if (match) return match;
      }
    }
    return null;
  };
  const pane = {
    children: [],
    hidden: true,
    classList: {
      remove() { pane.hidden = false; },
      add() { pane.hidden = true; },
    },
    replaceChildren(...children) { this.children = children; },
    append(child) { this.children.push(child); },
    querySelector(selector) { return findClass(this, selector.slice(1)); },
  };
  const documents = [
    { canvas_id: 'first', name: 'First', version: 1, author: 'user' },
    { canvas_id: 'second', name: 'Second', version: 3, author: 'agent' },
  ];
  let dialog;
  let closedDialog;
  let openedCanvas;
  let closeCalls = 0;
  const pickerContext = vm.createContext({
    S: { current: 'session', canvas: state },
    $: () => pane,
    h: node,
    uiFormat: value => String(value),
    canvasHistoryNotice: () => '',
    canvasPreview() {},
    closeCanvas: async () => { closeCalls++; },
    openCanvas: canvasId => { openedCanvas = canvasId; },
    act: async request => {
      assert.equal(request.type, 'list_canvases');
      assert.equal(request.session_id, 'session');
      return { canvases: documents };
    },
    document: { activeElement: null },
    openDialog: opened => { dialog = opened; },
    closeDialog: closed => { closedDialog = closed; },
  });
  vm.runInContext([
    fn('renderCanvasHistory'),
    fn('renderCanvasReview'),
    fn('renderCanvasPane'),
    fn('openCanvasPicker'),
    'this.renderCanvasPane = renderCanvasPane;',
  ].join('\n'), pickerContext);

  pickerContext.renderCanvasPane();
  const findButton = (root, label) => {
    if (root?.tag === 'button' && root.children.includes(label)) return root;
    for (const child of root?.children || []) {
      if (child && typeof child === 'object') {
        const match = findButton(child, label);
        if (match) return match;
      }
    }
    return null;
  };
  const switchButton = findButton(pane, 'Switch document');
  assert.ok(switchButton);
  assert.equal(pane.hidden, false);
  pickerContext.document.activeElement = switchButton;
  await switchButton.props.onclick();
  assert.ok(dialog);
  assert.equal(closeCalls, 0);
  assert.equal(pane.hidden, false);

  const pickButtons = [];
  const collectPicks = root => {
    if (root?.props?.class === 'btn ghost canvas-pick') pickButtons.push(root);
    for (const child of root?.children || []) {
      if (child && typeof child === 'object') collectPicks(child);
    }
  };
  collectPicks(dialog);
  assert.equal(pickButtons.length, 2);
  pickButtons[1].props.onclick();
  assert.equal(closedDialog, dialog);
  assert.equal(openedCanvas, 'second');
});

test('Canvas pane leaves the wide chat toolbar row accessible and stays full-screen when narrow', () => {
  const paneRule = styles.match(/\.canvas-pane\s*\{([^}]*)\}/)?.[1] || '';
  assert.match(paneRule, /grid-row:\s*2\s*\/\s*5/);
  const narrowRule = styles.match(/@media\s*\(max-width:\s*55rem\)\s*\{([\s\S]*?)\n\}/)?.[1] || '';
  assert.match(narrowRule, /\.chat-view\.canvas-open\s*>\s*\.canvas-pane\s*\{[^}]*grid-row:\s*1\s*\/\s*3/);
});

test('Canvas reload preserves edits made while its read is pending', async () => {
  const state = { content: 'before reload' };
  let finishRead;
  const pending = context.canvasReadWhileUnchanged(state, () => new Promise(resolve => { finishRead = resolve; }));
  state.content = 'new unsaved edit';
  finishRead({ content: 'agent version' });
  assert.equal(await pending, null);
  assert.equal(state.content, 'new unsaved edit');
});

test('Canvas reload applies the remote head when the draft stayed unchanged', async () => {
  const state = {
    content: 'draft', remoteHead: { version_id: 'version-2' },
    sessionId: 'session', canvasId: 'canvas',
  };
  let rendered = 0;
  const reloadContext = vm.createContext({
    S: { canvas: state },
    act: async request => {
      assert.equal(request.version_id, 'version-2');
      return { content: 'agent version' };
    },
    canvasReadWhileUnchanged: context.canvasReadWhileUnchanged,
    renderCanvasPane: () => { rendered++; },
  });
  vm.runInContext(fn('reloadCanvasHead') + '\nthis.reloadCanvasHead = reloadCanvasHead;', reloadContext);
  await reloadContext.reloadCanvasHead();
  assert.equal(state.headVersionId, 'version-2');
  assert.equal(state.content, 'agent version');
  assert.equal(state.dirty, false);
  assert.equal(state.remoteHead, null);
  assert.equal(rendered, 1);
});

test('A remote Canvas conflict keeps the editor active, editable, and out of blur-save loops', async () => {
  const base = { version_id: 'base-version', version: 12, author: 'user', created_at: '2025-01-01T00:00:00Z' };
  const remote = { version_id: 'agent-v13', version: 13, author: 'agent', created_at: '2025-01-02T00:00:00Z' };
  const latest = { version_id: 'agent-v14', version: 14, author: 'agent', created_at: '2025-01-03T00:00:00Z' };
  const histories = [
    { head_version_id: remote.version_id, history_truncated: false, versions: [base, remote] },
    { head_version_id: latest.version_id, history_truncated: false, versions: [base, remote, latest] },
  ];
  let historyReads = 0;
  const state = {
    sessionId: 'session',
    canvasId: 'canvas',
    name: 'Plan',
    kind: 'code',
    headVersionId: base.version_id,
    versions: [base],
    content: 'draft before agent update',
    dirty: true,
    remoteHead: null,
    reviewed: null,
    diff: null,
    saving: null,
    pollTimer: null,
    historyTruncated: false,
    expired: false,
  };
  const findClass = (node, className) => {
    if (node?.props?.class === className) return node;
    for (const child of node?.children || []) {
      if (child && typeof child === 'object') {
        const found = findClass(child, className);
        if (found) return found;
      }
    }
    return null;
  };
  const pane = {
    children: [],
    replacements: 0,
    activeElement: null,
    classList: { remove() {} },
    replaceChildren() { this.replacements++; this.children = []; },
    append(child) { this.children.push(child); },
    querySelector(selector) { return findClass(this, selector.slice(1)); },
  };
  let saveRequests = 0;
  const conflictContext = vm.createContext({
    S: { current: 'session', canvas: state },
    $: () => pane,
    h: node,
    uiFormat: value => String(value),
    closeCanvas() {},
    canvasPreview() {},
    request: async () => histories[Math.min(historyReads++, histories.length - 1)],
    act: async request => {
      if (request.type === 'read_canvas_version') {
        const version = request.version_id === latest.version_id ? latest : remote;
        return { version, content: 'saved version ' + version.version };
      }
      saveRequests++;
      return { conflict: true, current_head: latest };
    },
  });
  vm.runInContext([
    fn('canvasHistoryNotice'),
    fn('showCanvasConflict'),
    fn('renderCanvasHistory'),
    fn('renderCanvasReview'),
    fn('renderCanvasPane'),
    fn('refreshCanvasHead'),
    fn('reviewCanvasVersion'),
    fn('saveCanvas'),
  ].join('\n') + '\nthis.renderCanvasPane = renderCanvasPane; this.refreshCanvasHead = refreshCanvasHead; this.saveCanvas = saveCanvas;', conflictContext);

  conflictContext.renderCanvasPane();
  const findTag = (node, tag) => {
    if (node?.tag === tag) return node;
    for (const child of node?.children || []) {
      if (child && typeof child === 'object') {
        const found = findTag(child, tag);
        if (found) return found;
      }
    }
    return null;
  };
  const editor = findTag(pane, 'textarea');
  const prompt = pane.querySelector('.canvas-conflict');
  editor.selectionStart = 7;
  editor.selectionEnd = 12;
  pane.activeElement = editor;
  const initialReplacements = pane.replacements;

  await conflictContext.refreshCanvasHead();
  await conflictContext.refreshCanvasHead();
  assert.equal(state.remoteHead.version_id, 'agent-v14');
  assert.equal(prompt.hidden, false);
  assert.equal(pane.replacements, initialReplacements);
  assert.equal(findTag(pane, 'textarea'), editor);
  assert.equal(pane.activeElement, editor);
  assert.equal(editor.selectionStart, 7);
  assert.equal(editor.selectionEnd, 12);

  const findVersionButton = (node, label) => {
    if (node?.tag === 'button' && node.children.includes(label)) return node;
    for (const child of node?.children || []) {
      if (child && typeof child === 'object') {
        const found = findVersionButton(child, label);
        if (found) return found;
      }
    }
    return null;
  };
  const remoteVersionButton = findVersionButton(pane.querySelector('.canvas-history'), 'v14');
  assert.ok(remoteVersionButton);
  await remoteVersionButton.props.onclick();
  assert.equal(state.reviewed.version.version_id, latest.version_id);
  assert.equal(findTag(pane, 'textarea'), editor);
  assert.equal(pane.activeElement, editor);
  assert.equal(editor.selectionStart, 7);
  assert.equal(editor.selectionEnd, 12);

  editor.props.oninput({ target: { value: 'draft edited during conflict' } });
  assert.equal(state.content, 'draft edited during conflict');
  editor.props.onblur();
  assert.equal(saveRequests, 0);
  assert.equal(pane.replacements, initialReplacements);

  assert.equal(await conflictContext.saveCanvas(), false);
  assert.equal(saveRequests, 1);
  assert.equal(pane.replacements, initialReplacements);
  assert.equal(findTag(pane, 'textarea'), editor);
  assert.equal(pane.activeElement, editor);
  assert.equal(editor.selectionStart, 7);
  assert.equal(editor.selectionEnd, 12);
  assert.equal(state.content, 'draft edited during conflict');
});

test('Closing an expired dirty Canvas requires explicit discard and preserves edits on cancel', async () => {
  const createCloseContext = answer => {
    const state = { expired: true, dirty: true, content: 'harmless unsaved draft' };
    const pane = { classList: { add() {} }, replaceChildren() {} };
    const view = { classList: { remove() {} } };
    const prompts = [];
    let saves = 0;
    const closeContext = vm.createContext({
      S: { canvas: state },
      ask: async options => { prompts.push(options); return answer; },
      saveCanvas: async () => { saves++; return false; },
      clearInterval() {},
      $: id => id === 'view-chat' ? view : pane,
    });
    vm.runInContext(fn('closeCanvas') + '\nthis.closeCanvas = closeCanvas;', closeContext);
    return { closeContext, state, prompts, get saves() { return saves; } };
  };

  const cancelled = createCloseContext(false);
  assert.equal(await cancelled.closeContext.closeCanvas(), false);
  assert.equal(cancelled.closeContext.S.canvas, cancelled.state);
  assert.equal(cancelled.state.content, 'harmless unsaved draft');
  assert.equal(cancelled.state.dirty, true);
  assert.equal(cancelled.saves, 0);
  assert.equal(cancelled.prompts[0].ok, 'Discard edits');
  assert.equal(cancelled.prompts[0].cancelLabel, 'Keep editing');

  const discarded = createCloseContext(true);
  assert.equal(await discarded.closeContext.closeCanvas(), true);
  assert.equal(discarded.closeContext.S.canvas, null);
  assert.equal(discarded.state.dirty, false);
  assert.equal(discarded.saves, 0);
});

test('Canvas history explains retention gaps and fully expired heads', () => {
  assert.equal(context.canvasHistoryNotice({ historyTruncated: true }), 'Older versions expired under artifact retention.');
  assert.equal(context.canvasHistoryNotice({ expired: true, historyTruncated: true }), 'Canvas history expired under artifact retention. Unsaved edits remain in this pane.');
  assert.equal(context.canvasHistoryNotice({}), null);
});

test('Canvas pane does not append absent optional children as literal null text', () => {
  const pane = {
    children: [],
    classList: { remove() {} },
    replaceChildren() { this.children = []; },
    append(...children) {
      for (const child of children) this.children.push(child == null ? String(child) : child);
    },
  };
  const state = {
    name: 'Plan',
    kind: 'code',
    content: 'harmless content',
    dirty: false,
    versions: [{ version_id: 'head', version: 1, author: 'agent', created_at: '2024-01-01T00:00:00Z' }],
    headVersionId: 'head',
    remoteHead: null,
    reviewed: null,
    diff: null,
    historyTruncated: false,
    expired: false,
  };
  const renderContext = vm.createContext({
    S: { canvas: state },
    $: () => pane,
    h: node,
    uiFormat: value => String(value),
    closeCanvas() {},
    canvasHistoryNotice: context.canvasHistoryNotice,
    canvasPreview() {},
  });
  vm.runInContext([
    fn('renderCanvasHistory'),
    fn('renderCanvasReview'),
    fn('renderCanvasPane'),
    'this.renderCanvasPane = renderCanvasPane;',
  ].join('\n'), renderContext);
  renderContext.renderCanvasPane();
  assert.equal(pane.children.includes('null'), false);
  assert.ok(pane.children.length > 0);
});

test('HTML Canvas preview is sandboxed and uses a restrictive document policy', () => {
  let preview;
  const htmlContext = vm.createContext({
    h: node,
    markdown: text => ({ kind: 'markdown', text }),
    codeBlock: (text, language) => ({ kind: 'code', text, language }),
  });
  vm.runInContext(fn('canvasPreview') + '\nthis.canvasPreview = canvasPreview;', htmlContext);
  preview = { children: [], replaceChildren() { this.children = []; }, append(child) { this.children.push(child); } };
  htmlContext.canvasPreview({ querySelector: () => preview }, { kind: 'html' }, '<p>harmless preview</p>');
  const frame = preview.children[0];
  assert.equal(frame.tag, 'iframe');
  assert.equal(frame.props.sandbox, '');
  assert.equal(frame.props.title, 'Sandboxed HTML canvas preview');
  assert.match(frame.srcdoc, /default-src 'none'/);
  assert.match(frame.srcdoc, /<p>harmless preview<\/p>/);
  assert.doesNotMatch(frame.srcdoc, /allow-scripts/);
});

test('Markdown and code Canvas previews use the existing renderers', () => {
  const preview = { children: [], replaceChildren() { this.children = []; }, append(child) { this.children.push(child); } };
  const calls = [];
  context.markdown = text => { calls.push(['markdown', text]); return { kind: 'markdown' }; };
  context.codeBlock = (text, language) => { calls.push(['code', text, language]); return { kind: 'code' }; };
  context.canvasPreview({ querySelector: () => preview }, { kind: 'markdown' }, '# harmless');
  context.canvasPreview({ querySelector: () => preview }, { kind: 'code', language: 'rust' }, 'fn main() {}');
  assert.deepEqual(calls, [['markdown', '# harmless'], ['code', 'fn main() {}', 'rust']]);
});
