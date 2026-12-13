import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
const start = source.indexOf('  async function newJob()');
const end = source.indexOf('\n  /** A labelled form field', start);
assert.notEqual(start, -1);
assert.notEqual(end, -1);
const ownerStart = source.indexOf('  function catalogCurrent(');
const ownerEnd = source.indexOf('\n  }', ownerStart);
assert.ok(ownerStart >= 0 && ownerEnd > ownerStart);
const implementation = source.slice(ownerStart, ownerEnd + 4) + '\n' + source.slice(start, end);

async function openCustomJobDialog(response, confirm = true, changeAt = '') {
  const S = { sessions: [{id: 'chosen', name: 'Selected Session'}], ws: {}, channel: {} };
  S.catalog = { ws: S.ws, channel: S.channel };
  const change = stage => { if (changeAt === stage) S.channel = {}; };
  const notes = [];
  const nodes = [];
  const requests = [];
  const submissions = [];
  const timers = new Map();
  let confirmation;
  let timerId = 0;
  const h = (tag, attrs, ...children) => {
    attrs ||= {};
    children = children.flat(Infinity);
    const selected = children.find(child => child.attrs?.selected);
    const node = {
      tag, attrs, children, className: attrs.class || '', textContent: '', listeners: {},
      value: attrs.value ?? (tag === 'select' ? selected?.attrs.value ?? children[0]?.attrs.value ?? '' : tag === 'textarea' ? 'fixture task' : ''),
      addEventListener(name, listener) { this.listeners[name] = listener; },
      setAttribute(name, value) { this.attrs[name] = value; },
    };
    node.classList = {
      toggle(name, enabled) {
        const classes = new Set(node.className.split(/\s+/).filter(Boolean));
        if (enabled) classes.add(name);
        else classes.delete(name);
        node.className = [...classes].join(' ');
      },
    };
    nodes.push(node);
    return node;
  };
  const context = vm.createContext({
    h,
    field: (label, input) => h('label', {}, h('span', {}, label), input),
    S, note: text => notes.push(text),
    DAYS: ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'],
    describeCron: cron => 'human:' + cron,
    uiFormat: date => date.toISOString(),
    request: async req => {
      requests.push(req);
      change('inline reply');
      if (response instanceof Error) throw response;
      return response;
    },
    ask: async options => {
      if (options.title === 'Confirm job schedule') {
        confirmation = options.text;
        change('confirm');
        if (confirm) submissions.push(await options.saveRequest());
        return null;
      }
      const when = nodes.find(node => node.tag === 'select' && node.children.some(child => child.attrs.value === 'daily'));
      const cron = nodes.find(node => node.tag === 'input' && node.attrs.placeholder === 'every weekday at 9am, or 0 9 * * 1-5');
      const preview = nodes.find(node => node.tag === 'div' && node.attrs['aria-live'] === 'polite');
      const picker = nodes.find(node => node.tag === 'select' && node.children.some(child => child.attrs.value === 'chosen'));
      picker.value = 'chosen';
      when.value = 'cron';
      when.listeners.change();
      cron.value = 'whenever';
      cron.listeners.input();
      const pending = [...timers.values()];
      change('timer');
      await pending[pending.length - 1]();
      if (changeAt === 'timer' || changeAt === 'inline reply') return null;
      submissions.push(await options.saveRequest());
      change('submitted preview');
      return response instanceof Error ? null : response;
    },
    recordValue: (input, message) => {
      if (!input.value.trim()) throw new Error(message);
      return input.value;
    },
    setTimeout: callback => {
      const id = ++timerId;
      timers.set(id, callback);
      return id;
    },
    clearTimeout: id => timers.delete(id),
  });
  vm.runInContext(implementation, context);
  await context.newJob();
  return {
    requests: requests.map(({ type, schedule }) => ({ type, schedule })),
    submissions, confirmation, notes,
    preview: nodes.find(node => node.tag === 'div' && node.attrs['aria-live'] === 'polite'),
  };
}

test('custom job schedule preview shows the daemon cron and projected times', async () => {
  const result = await openCustomJobDialog({
    cron: '0 9 * * 1-5',
    next: ['2026-11-01T01:30:00-04:00', '2026-11-01T01:30:00-05:00'],
  });
  assert.deepEqual(result.requests, [{ type: 'preview_schedule', schedule: 'whenever' }]);
  assert.deepEqual(result.submissions.map(req => req.type), ['preview_schedule', 'add_job']);
  assert.equal(result.submissions[1].cron, 'whenever');
  assert.equal(result.submissions[1].session_id, 'chosen');
  assert.match(result.confirmation, /Original schedule: whenever/);
  assert.match(result.confirmation, /Resolved cron: 0 9 \* \* 1-5/);
  assert.match(result.preview.textContent, /human:0 9 \* \* 1-5 \(0 9 \* \* 1-5\)/);
  assert.match(result.preview.textContent, /2026-11-01T01:30:00-04:00, 2026-11-01T01:30:00-05:00/);
  assert.equal(result.preview.className, 'muted');
});

test('canceling confirmation leaves the recurring job unscheduled', async () => {
  const result = await openCustomJobDialog({ cron: '0 9 * * 1-5', next: [] }, false);
  assert.deepEqual(result.submissions.map(req => req.type), ['preview_schedule']);
});

test('custom job schedule preview displays daemon errors inline', async () => {
  const result = await openCustomJobDialog(new Error('cron never matches'));
  assert.deepEqual(result.requests, [{ type: 'preview_schedule', schedule: 'whenever' }]);
  assert.equal(result.preview.textContent, 'Schedule preview failed: cron never matches');
  assert.equal(result.preview.className, 'error');
  assert.equal(result.preview.attrs.role, 'alert');
});

test('queued and in-flight previews cannot use or repaint a different Session catalog', async () => {
  for (const stage of ['timer', 'inline reply']) {
    const result = await openCustomJobDialog({ cron: '0 9 * * 1-5', next: [] }, true, stage);
    assert.equal(result.requests.length, stage === 'timer' ? 0 : 1);
    assert.equal(result.preview.textContent, 'Previewing schedule…');
    assert.deepEqual(result.submissions, []);
  }
});

test('a reconnect during preview or confirmation cannot submit the old job target', async () => {
  const reply = { cron: '0 9 * * 1-5', next: [] };
  const result = await openCustomJobDialog(reply, true, 'submitted preview');
  assert.deepEqual(result.submissions.map(req => req.type), ['preview_schedule']);
  assert.equal(result.confirmation, undefined);
  assert.match(result.notes[0], /connection changed/);
  await assert.rejects(openCustomJobDialog(reply, true, 'confirm'), /connection changed/);
});
