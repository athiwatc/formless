import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
const functions = source.slice(source.indexOf('  function sessionCatalog()'), source.indexOf('  async function refreshTools()'))
  + source.slice(source.indexOf('  function resolveSessionRef('), source.indexOf('  function sessionComparisonText('));
function fixture() {
  const S = { ws: {}, channel: {}, daemonOnline: true, sessions: [] }, calls = [], errors = [];
  const c = vm.createContext({ S, request: req => new Promise((resolve, reject) => calls.push({req, resolve, reject})),
    renderSessions() {}, renderStatus() {}, renderComposer() {}, note() {}, toast: message => errors.push(message) });
  const opened = [], focused = [];
  Object.assign(c, {
    sessionSeq: 0, forecastRevision: 0, document: {}, crypto: {subtle:{}}, prefs: {get: () => S.saved},
    notifyFor() {}, scheduleForecast() {}, scheduleEventRender() {}, runningPanelExposed: () => false,
    refreshTopics() {}, refreshTools() {}, refreshModules() {}, refreshProposals() {}, refreshModelStats() {},
    refreshSettings() {}, handleLaunchRoute() {}, sessionStorageKey() {}, renderAll() {},
    openSession(id, stay, ticket = null) { opened.push(id); S.current = id; S.messageFocusTicket = ticket; ++c.sessionSeq; },
    focusMessage(target) { focused.push(target); },
  });
  S.view = 'chat';
  const fromApp = name => {
    const start = source.search(new RegExp('  (?:async )?function ' + name + '\\('));
    assert.ok(start >= 0, name);
    return source.slice(start, source.indexOf('\n  }', start) + 4);
  };
  vm.runInContext(functions + ['onMessage', 'connectLocal', 'onEvent', 'branchSummaryEvent', 'openNotificationSession', 'loadAll',
    'invalidateBranchSummary', 'branchSummaryStampMatches', 'summariseBranchCommand', 'compareSessionsCommand',
    'moveSelection', 'openSwitcher', 'installAppHistory', 'newJob'].map(fromApp).join('\n'), c);
  return { c, S, calls, errors, opened, focused };
}
const page = (ids, cursor) => ({ sessions: ids.map(id => ({id})), next_cursor: cursor });
const ids = S => Array.from(S.sessions, s => s.id);
test('bounded pages preserve the active Session and apply events concurrent with a read', async () => {
  const { c, S, calls } = fixture();
  let read = c.refreshSessions();
  assert.equal(calls[0].req.limit, 50);
  calls[0].resolve(page(['a', 'b'], 'next')); await read;
  read = c.refreshSessions(true); await c.refreshSessions(true);
  assert.equal(calls.length, 2);
  assert.equal(calls[1].req.cursor, 'next');
  calls[1].resolve(page(['b', 'c'], null)); await read;
  assert.deepEqual(ids(S), ['a', 'b', 'c']);
  S.current = 'c';
  read = c.refreshSessions();
  S.marked = new Set(['b']);
  c.onEvent({type:'session_deleted', id:'a'});
  calls[2].resolve(page(['a'], 'next')); await read;
  assert.deepEqual(ids(S), ['b', 'c']);
});
test('unsupported daemons use legacy listing until the connection changes', async () => {
  const { c, S, calls, errors } = fixture();
  let read = c.refreshSessions();
  calls[0].reject(Object.assign(new Error('unknown command'), {daemonResponse:true, code:'unsupported'}));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls[1].req.type, 'list_sessions');
  calls[1].resolve([{id:'a'}]); await read;
  read = c.refreshSessions();
  assert.equal(calls[2].req.type, 'list_sessions');
  S.ws = {};
  const fresh = c.refreshSessions();
  calls[3].reject(new Error('offline'));
  await fresh;
  calls[2].resolve([{id:'stale'}]); await read;
  assert.equal(calls.length, 4);
  assert.deepEqual(errors, ['offline']);
  assert.ok(!ids(S).includes('stale'));
});
test('off-page links use a filtered bounded lookup independent of the sidebar cursor', async () => {
  const { c, S, calls } = fixture();
  c.sessionCatalog().cursor = 'sidebar';
  const read = c.catalogSession('target');
  assert.equal(calls[0].req.query, 'target');
  calls[0].resolve(page(['same-name'], 'search-next'));
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(calls[1].req.cursor, 'search-next');
  calls[1].resolve(page(['target'], null)); assert.equal((await read).id, 'target');
  assert.deepEqual(ids(S), ['target']);
  assert.equal(S.catalog.cursor, 'sidebar');
});

const tick = () => new Promise(resolve => setImmediate(resolve));
const unsupported = () => Object.assign(new Error('unknown command'), {daemonResponse:true, code:'unsupported'});

test('a stale, local or unrelated error never triggers a bulk legacy read', async () => {
  for (const change of ['ws', 'channel', 'scope', 'offline', 'newer', 'local', 'bad_request', 'invalid']) {
    const { c, S, calls } = fixture();
    const read = c.refreshSessions();
    const error = unsupported();
    if (change === 'local') delete error.daemonResponse;
    if (change === 'bad_request') error.code = 'bad_request';
    if (change === 'invalid') calls[0].resolve({sessions: null});
    else calls[0].reject(error);
    if (change === 'ws' || change === 'channel') S[change] = {};
    if (change === 'scope') S.storageScope = 'other';
    if (change === 'offline') S.daemonOnline = false;
    if (change === 'newer') {
      const fresh = c.refreshSessions();
      calls[1].resolve(page(['new'], null)); await fresh;
    }
    await tick();
    assert.ok(calls.every(x => x.req.type === 'list_sessions_page'), change);
    await read;
    if (change === 'newer') assert.deepEqual(ids(S), ['new']);
  }
});

test('lookups overlay edits and deletions received between filtered pages', async () => {
  const { c, S, calls } = fixture();
  const first = c.catalogSession('x'), second = c.catalogSession('y');
  calls[0].resolve(page(['collision'], 'next')); await tick();
  c.onEvent({type:'session_deleted', id:'x'});
  c.onEvent({type:'session_updated', session:{id:'y', name:'fresh'}});
  calls[2].resolve(page(['x'], null)); calls[1].resolve(page(['y'], null));
  assert.equal(await first, null);
  assert.equal((await second).name, 'fresh');
  assert.deepEqual(ids(S), ['y']);
  assert.equal(S.catalog.reads.size, 0);
});

test('broad lookups fail closed rather than walking the full catalog or guessing', async () => {
  const { c, calls } = fixture();
  const read = assert.rejects(c.resolveCatalogRef('a'), /Too many/);
  for (let i = 0; i < 4; ++i) {
    calls[i].resolve(page(['a' + i], 'p' + i)); await tick();
  }
  assert.equal(calls.length, 4);
  await read;
  const bad = assert.rejects(c.catalogSession('id'), /Invalid Session catalog/);
  calls[4].resolve(page([], 'repeat')); await tick();
  calls[5].resolve(page([], 'repeat')); await bad;
});

test('startup prioritizes an off-page message link, or falls back to a saved Session', async () => {
  for (const linked of [true, false]) {
    const { c, S, calls, opened, focused } = fixture();
    S.saved = 'saved';
    const destination = {session:'target', seq:42, id:'msg'};
    if (linked) { S.linkedSession = 'target'; S.linkedMessage = destination; }
    const read = c.loadAll();
    calls[0].resolve(page(['first'], 'sidebar')); await tick();
    const expected = linked ? 'target' : 'saved';
    assert.equal(calls[1].req.query, expected);
    calls[1].resolve(page([expected], null)); await read;
    assert.deepEqual(opened, [expected]);
    assert.deepEqual(focused, linked ? [destination] : []);
    assert.equal(S.catalog.cursor, 'sidebar');
  }
});

test('new navigation wins over pending startup and notification lookups', async () => {
  for (const startup of [true, false]) {
    const { c, S, calls, opened, focused } = fixture();
    const target = {session:'old', seq:1, id:'one'};
    if (startup) { S.linkedSession = 'old'; S.linkedMessage = target; }
    const read = startup ? c.loadAll() : c.openNotificationSession('old', target);
    if (startup) { calls[0].resolve(page(['first'], 'next')); await tick(); }
    c.openSession('new');
    calls.at(-1).resolve(page(['old'], null)); await read;
    assert.deepEqual(opened, ['new']);
    assert.ok(!S.linkedSession);
    assert.ok(!ids(S).includes('old'));
    assert.deepEqual(focused, []);
  }
});

test('off-page command lookups cannot retarget a summary or cross connections', async () => {
  for (const summary of [true, false]) {
    const { c, S, calls } = fixture();
    S.current = 'initial'; S.sessions = [{id:'initial'}]; c.sessionCatalog().cursor = 'next';
    const actions = [];
    c.act = request => actions.push(request);
    const read = summary ? c.summariseBranchCommand('other') : c.compareSessionsCommand('initial other');
    if (summary) c.openSession('different');
    else S.conn = 'replacement';
    calls[0].resolve(page(['other'], null)); await read;
    assert.deepEqual(actions, []);
    assert.ok(!S.branchSummaryIntent);
  }
});

test('paged keyboard movement respects rendered order and ignores superseded navigation', async () => {
  for (const change of [true, false]) {
    const { c, S, calls, opened } = fixture();
    S.current = 'bar'; S.sessions = [{id:'bar'}, {id:'foo'}];
    c.sessionCatalog().cursor = 'next'; S.sessionSortByName = true;
    c.$ = () => ({querySelectorAll: () => ids(S).sort((a, b) => b.localeCompare(a))
      .map(sessionId => ({dataset:{sessionId}}))});
    c.moveSelection(1);
    if (change) c.openSession('new');
    calls[0].resolve(page(['zzz','a'], null)); await tick();
    assert.deepEqual(opened, [change ? 'new' : 'a']);
  }
});

test('off-page notifications preserve the exact message, including its identity', async () => {
  const { c, S, calls, focused } = fixture();
  c.sessionCatalog().cursor = 'more';
  const target = {session:'outside', seq:3, id:'original'};
  const read = c.openNotificationSession('outside', target);
  const latest = c.openNotificationSession('other');
  calls[1].resolve(page(['other'], null)); await latest;
  calls[0].resolve(page(['outside'], null)); await read;
  assert.deepEqual(focused, []);
  assert.equal(S.current, 'other');
  assert.ok(!ids(S).includes('outside'));
  const retry = c.openNotificationSession('outside', target);
  calls[2].resolve(page(['outside'], null)); await retry;
  assert.deepEqual(focused, [target]);
});

test('switcher ignores out-of-order repeated queries and live deletion wins over search', async () => {
  const { c, S, calls, opened } = fixture();
  c.sessionCatalog().cursor = 'sidebar';
  let input, list, search;
  Object.assign(c, {
    relTime: () => '', fuzzyMatch: () => null,
    document: {querySelector: () => null},
    setTimeout(fn) { search = fn; }, clearTimeout() {},
    openDialog(node) { node.isConnected = true; }, closeDialog(node) { node.isConnected = false; },
    h(tag, attrs, ...children) {
      const element = {children, value:'', addEventListener() {}, scrollIntoView() {},
        replaceChildren(...items) { this.children = items; }};
      if (tag === 'input') input = element;
      if (tag === 'ul') list = element;
      return element;
    },
  });
  c.openSwitcher();
  input.value = 'aa'; input.oninput(); const old = search();
  input.value = 'ab'; input.oninput();
  input.value = 'aa'; input.oninput(); const latest = search();
  c.onEvent({type:'session_deleted', id:'aa-removed'});
  calls[1].resolve({sessions:[{id:'aa-removed',name:'Removed'}, {id:'aa-kept',name:'Kept'}]});
  await latest;
  calls[0].resolve({sessions:[{id:'aa-stale',name:'Stale'}]}); await old;
  assert.equal(list.children.length, 1);
  list.children[0].onclick();
  assert.deepEqual(opened, ['aa-kept']);
  assert.equal(S.catalog.cursor, 'sidebar');
});

test('200 earlier preview collisions never redirect a full ID link or trigger an unbounded read', async () => {
  const { c, calls, opened, S } = fixture();
  const id = '00000000-0000-4000-8000-000000000001';
  const notices = [];
  c.note = text => notices.push(text);
  const read = c.openNotificationSession(id);
  for (let n = 0; n < 4; ++n) {
    assert.equal(calls[n].req.query, id);
    const sessions = Array.from({length:50}, (_, i) => ({id:'other-' + (n * 50 + i), preview:id}));
    calls[n].resolve({sessions, next_cursor:'page-' + (n + 1)}); await tick();
  }
  await read;
  assert.equal(calls.length, 4);
  assert.deepEqual(opened, []);
  assert.match(notices[0], /Too many/);
  assert.deepEqual(ids(S), []);
});

test('a newer same-Session selection cancels pending startup message focus', async () => {
  const { c, S, calls, focused } = fixture();
  S.linkedSession = 'target'; S.linkedMessage = {session:'target', seq:3, id:'first'};
  let done;
  const select = c.openSession;
  c.openSession = (...args) => { select(...args); return new Promise(resolve => { done = resolve; }); };
  const read = c.loadAll();
  calls[0].resolve(page(['target'], null)); await tick();
  select('target');
  done(); await read;
  assert.deepEqual(focused, []);
});

async function historyFixture(routes = [['a'], ['b']], reconnect = false) {
  const fixtureState = fixture();
  const {c, S, calls} = fixtureState;
  const states = [], steps = [], notices = [];
  let pop;
  Object.assign(c, {
    window: {addEventListener(name, fn) { if (name === 'popstate') pop = fn; }},
    history: {pushState: state => states.push(state), replaceState: state => states[0] = state,
      go: delta => steps.push(delta)},
    crypto: {getRandomValues: view => view}, queueMicrotask, location: {pathname:'/', search:''},
    getComputedStyle: () => ({position:'static'}), $: () => ({classList:{contains:()=>false}}),
    dialogStack: [], setSidebar() {}, setView: view => S.view = view, note: msg => notices.push(msg),
  });
  S.storageScope = 'fixture';
  S.sessions = page(routes.map(r => r[0])).sessions;
  c.sessionCatalog();
  S.navigation = c.installAppHistory();
  for (const [id, view = 'chat'] of routes) {
    S.current = id; S.view = view; S.navigation.changed(); await tick();
  }
  if (reconnect) S.channel = {};
  const read = c.refreshSessions();
  calls[0].resolve(page(['first'], 'next')); await read;
  return {...fixtureState, steps, notices, visit: i => pop({state:states[i]})};
}

test('Back and Forward restore exact off-page Sessions after refresh and reconnect', async () => {
  for (const reconnect of [false, true]) {
    const {S, c, calls, opened, visit, steps} = await historyFixture(undefined, reconnect);
    const back = visit(0);
    assert.equal(calls[1].req.query, 'a');
    calls[1].resolve(page(['a'], null)); await back;
    const read = c.refreshSessions();
    calls[2].resolve(page(['first'], 'next')); await read;
    const forward = visit(1);
    assert.equal(calls[3].req.query, 'b');
    calls[3].resolve(page(['b'], null)); await forward;
    assert.deepEqual(opened, ['a', 'b']);
    assert.deepEqual(steps, []);
    assert.equal(S.catalog.cursor, 'next');
  }
});

test('history skips a confirmed deletion, not an unknown next row or an ambiguous ID', async () => {
  const {calls, opened, visit, steps, notices} = await historyFixture([['a'], ['gone'], ['c']]);
  const back = visit(1);
  calls[1].resolve(page([], null)); await back;
  assert.deepEqual(steps, [-1]);
  const previous = visit(0);
  for (let i = 2; i < 6; ++i) {
    assert.equal(calls[i].req.query, 'a');
    calls[i].resolve(page(['other'], 'more-' + i)); await tick();
  }
  await previous;
  assert.match(notices[0], /Too many/);
  assert.deepEqual(steps, [-1, 1]);
  assert.deepEqual(opened, []);
});

test('explicit deletes skip existing history entries until Undo, not merely evicted Sessions', async () => {
  const {S, c, calls, opened, visit, steps} = await historyFixture([['a'], ['b'], ['c']]);
  const stale = c.refreshSessions(true);
  c.onEvent({type:'session_deleted', id:'b'});
  calls[1].resolve(page(['b'], 'more')); await stale;
  assert.ok(!ids(S).includes('b'));
  const skipped = visit(1);
  assert.equal(calls.length, 2);
  await skipped;
  assert.deepEqual(steps, [-1]);
  const back = visit(0);
  assert.equal(calls[2].req.query, 'a');
  calls[2].resolve(page(['a'], null)); await back;
  await visit(1); await visit(2);
  assert.deepEqual(steps, [-1, 1]);
  assert.deepEqual(opened, ['a', 'c']);

  // RestoreSession broadcasts session_updated. A later eviction isn't a new deletion.
  c.onEvent({type:'session_updated', session:{id:'b', name:'Restored'}});
  const refresh = c.refreshSessions();
  calls[3].resolve(page(['first'], 'next')); await refresh;
  const undo = visit(1);
  assert.equal(calls[4].req.query, 'b');
  calls[4].resolve(page(['b'], null)); await undo;
  assert.deepEqual(opened, ['a', 'c', 'b']);
});

test('a reconnect can discover a Session restored while disconnected', async () => {
  const {S, c, calls, opened, visit, steps} = await historyFixture([['a'], ['b']]);
  c.onEvent({type:'session_deleted', id:'a'});
  S.channel = {};
  const refresh = c.refreshSessions();
  calls[1].resolve(page(['first'], 'next')); await refresh;
  const back = visit(0);
  assert.equal(calls[2].req.query, 'a');
  calls[2].resolve(page(['a'], null)); await back;
  assert.deepEqual(opened, ['a']);
  assert.deepEqual(steps, []);
});

test('an explicit deletion during a history lookup wins over stale data or failure', async () => {
  for (const failed of [false, true]) {
    const {c, S, calls, opened, visit, steps, notices} = await historyFixture([['a'], ['b'], ['c']]);
    const back = visit(1);
    assert.equal(calls[1].req.query, 'b');
    c.onEvent({type:'session_deleted', id:'b'});
    if (failed) calls[1].reject(new Error('offline')); else calls[1].resolve(page(['b'], null));
    await back;
    assert.ok(!ids(S).includes('b'));
    assert.deepEqual(steps, [-1]);
    assert.deepEqual(opened, []);
    assert.deepEqual(notices, []);
  }
});

test('a visible late update after deletion needs exact catalog proof, even on a complete page', async () => {
  const {c, S, calls, opened, visit, steps} = await historyFixture([['a'], ['b'], ['c']]);
  const complete = c.refreshSessions();
  calls[1].resolve(page(['a', 'b', 'c'], null)); await complete;
  c.onEvent({type:'session_deleted', id:'b'});
  c.onEvent({type:'session_updated', session:{id:'b', name:'Late rename'}});
  assert.ok(ids(S).includes('b'));
  const back = visit(1);
  assert.equal(calls[2].req.query, 'b');
  calls[2].resolve({sessions:[{id:'other', name:'b'}], next_cursor:null}); await back;
  await visit(0); await visit(1); await visit(2);
  assert.deepEqual(steps, [-1, 1]);
  assert.deepEqual(opened, ['a', 'c']);
  assert.equal(calls.length, 3);

  c.onEvent({type:'session_updated', session:{id:'b', name:'Restored'}});
  const undo = visit(1);
  assert.equal(calls[3].req.query, 'b');
  calls[3].resolve(page(['b'], null)); await undo;
  await visit(2); await visit(1);
  assert.deepEqual(opened, ['a', 'c', 'b', 'c', 'b']);
  assert.equal(calls.length, 4);
});

test('a later deletion and update invalidate an outstanding restoration lookup', async () => {
  const {c, calls, opened, visit, steps} = await historyFixture([['a'], ['b']]);
  const update = () => {
    c.onEvent({type:'session_deleted', id:'a'});
    c.onEvent({type:'session_updated', session:{id:'a'}});
  };
  update();
  const back = visit(0);
  assert.equal(calls[1].req.query, 'a');
  update();
  calls[1].resolve(page(['a'], null)); await back;
  assert.deepEqual(steps, [1]);
  assert.deepEqual(opened, []);
  await visit(1);
  const retry = visit(0);
  assert.equal(calls[2].req.query, 'a');
  calls[2].resolve(page(['a'], null)); await retry;
  assert.deepEqual(opened, ['a']);
});

test('legacy Undo requires an already-requested fresh list, never a bulk read from Back', async () => {
  const {c, S, calls, opened, visit, steps} = await historyFixture([['a'], ['b']]);
  S.catalog.legacy = true;
  S.catalog.cursor = null;
  const stale = c.refreshSessions();
  c.onEvent({type:'session_deleted', id:'a'});
  c.onEvent({type:'session_updated', session:{id:'a'}});
  calls[1].resolve(page(['a', 'b']).sessions); await stale;
  await visit(0); await visit(1);
  assert.deepEqual(steps, [1]);
  assert.deepEqual(opened, []);
  assert.equal(calls.length, 2);
  const fresh = c.refreshSessions();
  assert.equal(calls[2].req.type, 'list_sessions');
  calls[2].resolve(page(['a', 'b']).sessions); await fresh;
  await visit(0);
  assert.deepEqual(opened, ['a']);
  assert.equal(calls.length, 3);
});

test('a superseded local socket cannot delete a restored route on its replacement', async () => {
  const {c, S, calls, visit, opened} = await historyFixture();
  Object.assign(c, {
    URL, location: {origin:'http://127.0.0.1:4040', protocol:'http:'}, WebSocket: class {},
    LOCAL_PROTOCOL:'fixture', localSession: () => 'inert-fixture', validLocalSession: () => true,
    clearPullTracking() {}, activateStorageScope() {},
  });
  await c.connectLocal(null);
  const old = S.ws;
  await c.connectLocal(null);
  S.channel = {local:true};
  const ready = c.refreshSessions();
  calls[1].resolve(page(['a', 'b'], null)); await ready;
  const deletion = id => ({data:JSON.stringify({kind:'event',type:'session_deleted',id})});
  old.onmessage(deletion('a'));
  await visit(0);
  assert.deepEqual(opened, ['a']);
  S.ws.onmessage(deletion('b'));
  assert.deepEqual(ids(S), ['a']);
});

test('a newer navigation or reconnect wins while an off-page history read is pending', async () => {
  for (const newer of ['forward', 'reconnect', 'selection']) {
    const {S, c, calls, opened, visit, steps} = await historyFixture();
    const back = visit(0);
    if (newer === 'forward') await visit(1);
    if (newer === 'reconnect') S.channel = {};
    if (newer === 'selection') c.openSession('first');
    calls[1].resolve(page(['a'], null)); await back;
    assert.deepEqual(opened, newer === 'selection' ? ['first'] : []);
    assert.deepEqual(steps, []);
    assert.ok(!ids(S).includes('a'));
  }
  const {c, S, calls, visit, opened} = await historyFixture([['b'], ['b','tools']]);
  const link = c.openNotificationSession('late');
  await visit(0);
  calls[1].resolve(page(['late'], null)); await link;
  assert.deepEqual(opened, []);
  assert.equal(S.view, 'chat');
});

test('New job loads another page without submitting, changing the target, or accepting stale rows', async () => {
  const {c, S, calls} = fixture();
  const read = c.refreshSessions();
  calls[0].resolve(page(['a', 'b'], 'next')); await read;
  let picker, more, form;
  Object.assign(c, {
    DAYS: ['Monday'], describeCron: () => '', field: (_, node) => node,
    ask: opts => { form = opts; }, recordValue: node => node.value, showAskError: () => {},
    h(tag, attrs, ...kids) {
      const options = kids.flat();
      const el = {value: attrs?.value ?? options[0]?.value ?? '', options, isConnected:true,
        append: child => options.push(child), remove() { this.isConnected = false; },
        classList:{toggle() {}}, setAttribute() {}, addEventListener() {}};
      if (tag === 'select' && options[0]?.value === '') picker = el;
      if (tag === 'button') more = Object.assign(el, attrs);
      return el;
    },
  });
  await c.newJob();
  assert.equal(more.type, 'button');
  picker.value = 'b';
  const loading = more.onclick(); await more.onclick();
  assert.equal(calls.length, 2);
  assert.equal(calls[1].req.cursor, 'next');
  calls[1].resolve({sessions:[{id:'a'}, {id:'c'}, {id:'hidden', archived:true}], next_cursor:'last'});
  await loading;
  assert.equal(picker.value, 'b');
  assert.deepEqual(Array.from(picker.options, x=>x.value), ['', 'a', 'b', 'c']);
  picker.value = 'c';
  const late = more.onclick();
  S.channel = {};
  calls[2].resolve(page(['stale'], null)); await late;
  assert.equal(picker.value, 'c');
  assert.deepEqual(Array.from(picker.options, x=>x.value), ['', 'a', 'b', 'c']);
  assert.throws(() => form.saveRequest(), /connection changed/);
  assert.ok(calls.every(call => call.req.type === 'list_sessions_page'));
});
