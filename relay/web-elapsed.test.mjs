import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';
const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
function fn(name) {
  const start = source.indexOf('  function ' + name + '(');
  assert.ok(start >= 0, name);
  return source.slice(start, source.indexOf('\n  }', start) + 4);
}
function fixture(language) {
  const context = vm.createContext({ uiLang: () => language, tr: value => value });
  vm.runInContext('const RETRY_OUTCOME_GRACE_MS = 30000;\nDate.now = () => 2000000000000;\n' + ['uiLocale', 'uiFormat', 'elapsed', 'expireRetryActivity', 'activityText'].map(fn).join('\n'), context);
  return context;
}

test('elapsed preserves sub-hour strings and rolls long durations into hours', () => {
  for (const language of ['en', 'th']) {
    const c = fixture(language);
    for (const [seconds, expected] of [[0,'0s'],[59,'59s'],[60,'1m00s'],[65,'1m05s'],[3599,'59m59s'],[3600,'1h00m00s'],[3601,'1h00m01s'],[3661,'1h01m01s'],[5400,'1h30m00s'],[86399,'23h59m59s'],[86400,'24h00m00s'],[3600000,'1,000h00m00s']]) {
      const since = 2000000000000 - seconds * 1000;
      assert.equal(c.elapsed(since), expected, `${language}: ${seconds}`);
      assert.equal(c.activityText({label:'thinking', since}), 'thinking… ' + expected);
    }
    assert.equal(c.elapsed(2000000000000 - 3599999), '59m59s');
    assert.equal(c.elapsed(2000000000000 - 3600999), '1h00m00s');
  }
});

test('provider retry uses its deadline and clears expired activity without another event', () => {
  const c = fixture('en');
  c.S = { current: 's', running: new Set() };
  c.branchSummaryEvent = () => {};
  c.notifyFor = () => {};
  c.scheduleEventRender = () => {};
  c.scheduleForecast = () => {};
  c.setActivity = label => { c.S.activity = { label }; };
  c.note = () => {};
  c.truncate = value => value;
  c.forecastRevision = 0;
  c.commitReadingStream = () => {};
  c.clearLiveText = () => {};
  c.S.messages = [];
  vm.runInContext(fn('onEvent'), c);
  c.onEvent({ type: 'provider_retrying', session_id: 's', run_id: 'r', reason: 'rate limited', retry_at_ms: 2000000005000, wait_secs: 8, attempt: 2, max_attempts: 5, model: 'alternate-model' });
  assert.equal(c.S.activity.retryAt, 2000000005000, 'the client must use the daemon deadline, not receipt time plus wait_secs');
  c.onEvent({ type: 'provider_stalled', session_id: 's', run_id: 'r', idle_secs: 30 });
  assert.equal(c.S.activity.retryAt, 2000000005000, 'an advisory stall must not replace an active retry countdown');
  assert.equal(c.activityText(c.S.activity), 'rate limited · retrying in 5s (2/5) · failed model alternate-model · Esc to stop');
  vm.runInContext('Date.now = () => 2000000006000;', c);
  assert.equal(c.activityText(c.S.activity), 'rate limited · retrying… (2/5) · failed model alternate-model · Esc to stop');
  assert.equal(c.expireRetryActivity(2000000034999), false);
  assert.equal(c.expireRetryActivity(2000000035000), true);
  assert.equal(c.S.activity, null);

  c.onEvent({ type: 'provider_retrying', session_id: 's', run_id: 'r', reason: 'rate limited', retry_at_ms: 0, wait_secs: 8, attempt: 1, max_attempts: 5 });
  assert.equal(c.S.activity.retryAt, 2000000014000, 'legacy events must fall back to wait_secs');
  c.onEvent({ type: 'message_complete', session_id: 's', run_id: 'r', message: { id: 'm', seq: 1, role: 'assistant', content: 'complete without a delta' } });
  assert.equal(c.S.activity, null, 'a completed provider outcome clears retry activity without a delta');
});

test('session reload restores the snapshot retry unless a provider outcome arrives during the read', () => {
  const c = fixture('en');
  c.S = { current: 's', running: new Set(), messages: [] };
  c.branchSummaryEvent = () => {};
  c.notifyFor = () => {};
  c.scheduleEventRender = () => {};
  c.scheduleForecast = () => {};
  c.note = () => {};
  c.forecastRevision = 0;
  c.commitReadingStream = () => {};
  c.clearLiveText = () => {};
  vm.runInContext(fn('onEvent') + '\n' + fn('snapshotRetryActivity'), c);
  const serverRetry = { type: 'provider_retrying', session_id: 's', run_id: 'r', retry_at_ms: 2000000005000, wait_secs: 8, model: 'alternate-model' };
  const snapshot = { id: 's', events: [], retrying: undefined };
  snapshot.retrying = serverRetry;
  c.S.sessionSnapshot = snapshot;
  assert.equal(c.snapshotRetryActivity(snapshot, { provider_retrying: serverRetry }), serverRetry);
  c.S.activity = { label: 'rate limited', retryAt: 2000000005000 };
  c.onEvent({ type: 'provider_stalled', session_id: 's', run_id: 'r', idle_secs: 30 });
  assert.equal(snapshot.retrying, serverRetry, 'a stall event must not clear the server retry snapshot');
  assert.equal(c.S.activity.retryAt, 2000000005000);
  c.onEvent({ type: 'message_complete', session_id: 's', run_id: 'r', message: { id: 'm', seq: 1, role: 'assistant', content: 'done' } });
  assert.equal(c.snapshotRetryActivity(snapshot, { provider_retrying: serverRetry }), null);
  c.S.sessionSnapshot = null;
});

test('compaction clears only the retry activity from its run', () => {
  const c = fixture('en');
  c.S = { current: 's', running: new Set(), messages: [] };
  c.branchSummaryEvent = () => {};
  c.notifyFor = () => {};
  c.scheduleEventRender = () => {};
  c.scheduleForecast = () => {};
  c.setActivity = label => { c.S.activity = { label }; };
  c.note = () => {};
  c.truncate = value => value;
  c.forecastRevision = 0;
  c.commitReadingStream = () => {};
  c.clearLiveText = () => {};
  vm.runInContext(fn('onEvent'), c);
  const retry = { type: 'provider_retrying', session_id: 's', run_id: 'r', reason: 'rate limited', retry_at_ms: 2000000005000, wait_secs: 8, attempt: 2, max_attempts: 5, model: 'alternate-model' };
  const snapshot = { id: 's', events: [], retrying: undefined };
  c.S.sessionSnapshot = snapshot;
  c.onEvent(retry);
  assert.ok(c.S.activity.retryAt);
  c.onEvent({ type: 'compaction_notice', session_id: 's', summary_preview: 'summary' });
  assert.ok(c.S.activity.retryAt);
  assert.equal(snapshot.retrying, retry);
  c.onEvent({ type: 'compaction_notice', session_id: 's', run_id: 'other-run', summary_preview: 'summary' });
  assert.ok(c.S.activity.retryAt);
  assert.equal(snapshot.retrying, retry);
  c.onEvent({ type: 'compaction_notice', session_id: 's', run_id: 'r', summary_preview: 'summary' });
  assert.equal(c.S.activity, null);
  assert.equal(snapshot.retrying, null);
});

test('stream restart clears live retry activity after a manual resend', () => {
  const c = fixture('en');
  c.S = { current: 's', running: new Set(), messages: [] };
  c.branchSummaryEvent = () => {};
  c.notifyFor = () => {};
  c.scheduleEventRender = () => {};
  c.scheduleForecast = () => {};
  c.setActivity = label => { c.S.activity = { label }; };
  c.note = () => {};
  c.forecastRevision = 0;
  c.commitReadingStream = () => {};
  c.clearLiveText = () => {};
  vm.runInContext(fn('onEvent'), c);
  c.onEvent({ type: 'provider_retrying', session_id: 's', run_id: 'r', reason: 'rate limited', retry_at_ms: 2000000005000, wait_secs: 8, attempt: 2, max_attempts: 5, model: 'alternate-model' });
  c.onEvent({ type: 'stream_restarted', session_id: 's', run_id: 'r' });
  assert.equal(c.S.activity, null);
});
