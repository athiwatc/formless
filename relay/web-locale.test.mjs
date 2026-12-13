import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';
import { localePolicy } from './test-web-render.mjs';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
const shared = JSON.parse(readFileSync(new URL('./locale-fixture.json', import.meta.url), 'utf8'));
function fn(name) {
  const start = source.search(new RegExp('  (?:async )?function ' + name + '\\('));
  assert.ok(start >= 0, name);
  return source.slice(start, source.indexOf('\n  }', start) + 4);
}
function fixture(language = 'en', browser = 'en-US') {
  const c = vm.createContext({
    S: { settings: { tui: { language } } }, navigator: { language: browser }, Date,
    document: { documentElement: { lang: 'en' } },
  });
  const catalog = source.slice(source.indexOf('  const I18N ='), source.indexOf('  function uiLang()'));
  vm.runInContext(localePolicy + catalog, c);
  vm.runInContext(['uiLang', 'tr', 'trFormat', 'uiLocaleTag', 'uiLocale', 'uiFormat', 'uiFixed', 'uiMoney', 'compareListNames', 'compareSessions', 'visibleTools', 'applyLanguage', 'clock', 'relTime', 'humanBytes', 'usageText'].map(fn).join('\n'), c);
  return c;
}

test('UI locale and HTML language follow explicit, Auto and fallback choices', () => {
  for (const [language, browser, effective] of [
    ['en', 'th-TH', 'en'], ['th', 'en-US', 'th'],
    ['auto', 'th-TH', 'th'], ['auto', 'de-DE', 'en'], ['unknown', 'th-TH', 'en'],
  ]) {
    const c = fixture(language, browser);
    assert.equal(c.uiLang(), effective);
    const tag = language === 'auto' && browser === 'de-DE' ? 'de-DE' : effective === 'th' ? 'th-TH' : 'en-US';
    assert.equal(c.uiLocale(), `${tag}-u-ca-gregory-nu-latn`);
    c.applyLanguage();
    assert.equal(c.document.documentElement.lang, effective);
    assert.equal(c.applyLanguage(), false, 'unchanged language does not trigger another full render');
    c.S.settings.tui.language = effective === 'th' ? 'en' : 'th';
    assert.equal(c.applyLanguage(), true);
    assert.equal(c.document.documentElement.lang, c.uiLang());
  }
  const c = fixture('en', 'de-DE');
  assert.equal(c.applyLanguage(), true);
  c.S.settings.tui.language = 'auto';
  assert.equal(c.applyLanguage(), true, 'formatting changes even when the catalog stays English');
  assert.equal(c.document.documentElement.lang, 'en');
});

test('first approval renders Thai guidance from the catalog and keeps command names literal', () => {
  const render = fn('renderApproval');
  const explainer = render.match(/tr\(("First approval\?[^"]+")\)/)?.[1];
  assert.ok(explainer, 'approval help must render through tr');
  const english = JSON.parse(explainer);
  const thai = fixture('th').tr(english);
  assert.match(thai, /^อนุมัติครั้งแรก/);
  for (const label of ['Always', 'Allow once', 'This Session', 'Deny']) {
    const translated = fixture('th').tr(label);
    assert.notEqual(translated, label);
    assert.ok(thai.includes(translated), translated);
  }
  for (const command of ['/approvals', '/revoke']) assert.ok(thai.includes(command));
  assert.equal(fixture('en').tr(english), english);
});

test('English and Thai dates use Gregorian years and Latin digits', () => {
  for (const language of ['en', 'th']) {
    const c = fixture(language);
    const locale = language === 'th' ? 'th-TH-u-ca-gregory-nu-latn' : 'en-US-u-ca-gregory-nu-latn';
    const options = { year: 'numeric', month: 'long', day: 'numeric', timeZone: 'UTC' };
    for (const iso of ['1970-01-01T12:00:00Z', '2024-02-29T12:00:00Z', '2026-12-31T20:00:00Z']) {
      const date = new Date(iso);
      const text = c.uiFormat(date, options);
      assert.equal(text, new Intl.DateTimeFormat(locale, options).format(date));
      assert.ok(text.includes(String(date.getUTCFullYear())), text);
      assert.equal(text.includes(String(date.getUTCFullYear() + 543)), false, text);
    }
    assert.equal(new Intl.DateTimeFormat(c.uiLocale()).resolvedOptions().calendar, 'gregory');
    assert.equal(new Intl.NumberFormat(c.uiLocale()).resolvedOptions().numberingSystem, 'latn');
    assert.equal(c.clock('2026-01-02T03:04:05Z'), new Date('2026-01-02T03:04:05Z').toLocaleString(locale, { hour: '2-digit', minute: '2-digit' }));
    assert.equal(c.clock(0), new Date(0).toLocaleString(locale, { hour: '2-digit', minute: '2-digit' }));
    assert.equal(c.clock(Date.parse('2026-01-02T03:04:05Z')), c.clock('2026-01-02T03:04:05Z'));
    assert.equal(c.uiFormat(new Date('invalid')), '—');
    assert.equal(c.clock('invalid'), '');
  }
  const c = fixture('th');
  const previous = Date.now() - 3 * 86_400_000;
  assert.equal(c.relTime(new Date(previous).toISOString()), '3 วันที่แล้ว');
});

test('numbers, fixed decimals, USD and small published prices share the UI formatter', () => {
  for (const [tag, expected] of Object.entries(shared.locales)) {
    const c = fixture('auto', tag);
    const locale = c.uiLocale();
    assert.equal(c.uiFormat(shared.tokens), expected.number);
    assert.equal(c.uiFixed(1234.5, 2), new Intl.NumberFormat(locale, { minimumFractionDigits: 2, maximumFractionDigits: 2, useGrouping: false }).format(1234.5));
    assert.deepEqual(shared.amounts.map(([context, value]) => c.uiMoney(value, context)), expected.money, tag);
    assert.ok(c.uiMoney(0.000001, 'price').includes(c.uiFormat(0.000001, { maximumFractionDigits: 6 })));
    assert.equal(c.uiMoney(Infinity), '—');
    assert.equal(c.uiFormat(Infinity), '—');
    assert.equal(c.uiFormat(null), '—', 'unknown is never displayed as zero');
    assert.equal(c.humanBytes(1), '1 B');
    assert.ok(c.usageText({ steps: 2, prompt_tokens: 1200, completion_tokens: 3, cached_tokens: 0, cost: 0.25 }).includes(c.uiMoney(0.25)));
  }
});

test('the shared locale policy controls grouping without overriding explicit options', () => {
  const c = fixture('auto', 'de-DE');
  const tokens = shared.tokens;
  assert.equal(c.uiFormat(tokens), '1.234.567');
  assert.equal(c.uiFormat(tokens, { useGrouping: false }), '1234567');
  c.formlessLocale.groupDigits = false;
  assert.equal(c.uiFormat(tokens), '1234567');
  assert.equal(c.uiFormat(tokens, { useGrouping: 'auto' }), '1.234.567');
});

test('full context and branch token counts group without localizing raw values', async () => {
  const c = fixture('auto', 'de-DE');
  const notes = [];
  c.S.current = 'local';
  c.note = text => notes.push(text);
  c.act = async () => ({ used_tokens: 1234567, context_tokens: 2000000, measured: true, model: 'test',
    breakdown: { system_prompt: 1234, tool_schemas: 2222, history: 1231111, attachments: 1 } });
  c.renderStatus = () => {};
  c.approvalText = text => text;
  vm.runInContext(['showContext', 'sessionComparisonText', 'branchSummaryReviewText'].map(fn).join('\n'), c);
  await c.showContext();
  assert.ok(notes[0].includes('context: 1.234.567 of 2.000.000 tokens'));
  assert.ok(notes[1].includes('system prompt 1.234 · Tool schemas 2.222 · history 1.231.111 tokens'));
  assert.equal(c.S.contextFill.local.used, 1234567);
  const side = { session: { id: '1234567', name: 'test' }, usage: {
    recorded_prompt_tokens: 1234567, recorded_completion_tokens: 8, unallocated_prompt_tokens: 9,
    unallocated_completion_tokens: 2345, cost: 0.0000005 } };
  const comparison = c.sessionComparisonText({ left: side, right: side, messages: [] });
  assert.ok(comparison.includes('1.234.567 input / 8 output tokens'));
  assert.ok(comparison.includes('9 input / 2.345 output'));
  assert.ok(comparison.includes('test (1234567)'));
  const review = c.branchSummaryReviewText({}, { usage: { reported_prompt_tokens: 1234567,
    reported_completion_tokens: 3, cost: 0 }, projection: {}, candidate: 'Keep 1234567 unchanged' });
  assert.ok(review.includes('1.234.567 input / 3 output tokens'));
  assert.ok(review.includes('Keep 1234567 unchanged'));
});

test('Tools and Sessions use the shared fixture name order and deterministic ties', () => {
  for (const [tag, expected] of Object.entries(shared.locales)) {
    const c = fixture('auto', tag);
    const sessions = shared.names.map((name, id) => ({ name, id }));
    c.S.tools = sessions;
    c.$ = () => ({ value: '' });
    for (const key of ['name', 'used']) {
      c.S.toolSort = { key, reverse: false };
      assert.deepEqual(c.visibleTools().map(row => row.id), expected.order, tag + ': Tools, ' + key);
    }
    c.S.sessionSortByName = true;
    const byName = (a, b) => c.compareSessions(a, b, true);
    assert.deepEqual(sessions.slice().sort(byName).map(row => row.id), expected.order, tag + ': Sessions');
    const pinned = { name: 'zzz', id: 'pin', pinned: true };
    const archived = { name: 'aaa', id: 'archive', archived: true };
    assert.deepEqual([archived, pinned, ...sessions].sort(byName).map(row => row.id), ['pin', ...expected.order, 'archive']);
  }
});

test('code fonts provide CJK and Thai fallbacks before the generic monospace family', () => {
  const css = readFileSync(new URL('./web/app.css', import.meta.url), 'utf8');
  const stack = css.match(/--mono: ([^;]+)/)?.[1];
  assert.match(stack, /"Noto Sans Mono CJK [^"]+".*"Noto Sans Thai".*monospace$/);
  assert.match(css, /\.chip \.targs\s*\{\s*font-family: var\(--mono\)/);
});

test('numeric DOM labels localize while machine attributes and source text stay unchanged', () => {
  class Node {
    constructor(tag) { this.tagName = tag.toUpperCase(); this.attrs = {}; this.children = []; }
    setAttribute(key, value) { this.attrs[key] = value; }
    append(value) { this.children.push(value); }
  }
  const c = fixture('th');
  c.Node = Node;
  c.document.createElement = tag => new Node(tag);
  c.configureTextInput = () => {};
  vm.runInContext([fn('h'), fn('updateText')].join('\n'), c);
  const option = c.h('option', { value: 12345 }, 12345);
  assert.equal(option.attrs.value, '12345');
  assert.deepEqual(option.children, ['12,345']);
  assert.equal(c.h('td', { text: 12345 }).textContent, '12,345');
  const raw = '{"n":12345.67}';
  assert.equal(c.h('pre', { text: raw }).textContent, raw);
  const text = { data: '' };
  c.updateText(text, 12345);
  assert.equal(text.data, '12,345');
  c.updateText(text, raw);
  assert.equal(text.data, raw);
});

function bareLocaleCalls(text) {
  return [...text.matchAll(/\.toLocale\w+\s*\(/g)]
    .filter(match => !text.slice(match.index + match[0].length).trimStart().startsWith('uiLocale()'))
    .map(match => match[0]);
}
test('locale drift gate rejects bare calls and formatted numeric bypasses', () => {
  assert.deepEqual(bareLocaleCalls(source), []);
  assert.equal([...source.matchAll(/\.toLocaleString\s*\(/g)].length, 1, 'date/number formatting has one central entry');
  assert.ok(fn('uiFormat').includes('.toLocaleString(uiLocale(), options)'));
  assert.equal(/\.to(?:Fixed|Precision|Exponential)\s*\(/.test(source.replace(fn('viewportVariable'), '')), false, 'only machine CSS coordinates use ASCII fixed serialization');
  for (const stale of ['n.toLocaleString()', 'date.toLocaleDateString(undefined)', 'date.toLocaleTimeString([])', 'text.toLocaleLowerCase()']) {
    assert.equal(bareLocaleCalls(stale).length, 1, stale);
  }
  assert.deepEqual(bareLocaleCalls('n.toLocaleString(uiLocale(), {})'), []);
  assert.doesNotMatch(source, /\.name\.localeCompare\(/);
});
