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
  const FixedDate = class extends Date { static now() { return 2000000000000; } };
  const context = vm.createContext({
    S: { settings: { tui: { language } } },
    navigator: { language: 'en-US' },
    Date: FixedDate,
  });
  const catalog = source.slice(source.indexOf('  const I18N ='), source.indexOf('  function uiLang()'));
  vm.runInContext(catalog, context);
  vm.runInContext(['uiLang', 'tr', 'trFormat', 'uiLocale', 'uiFormat', 'elapsed', 'relTime', 'activityLabel', 'activityText', 'subagentStepText'].map(fn).join('\n'), context);
  return context;
}

function languageFixture(language, browserLanguage) {
  const context = vm.createContext({
    S: { settings: { tui: { language } } },
    navigator: { language: browserLanguage },
  });
  vm.runInContext(fn('uiLang'), context);
  return context;
}

test('elapsed preserves sub-hour strings and rolls long durations into hours', () => {
  for (const language of ['en', 'th']) {
    const c = fixture(language);
    for (const [seconds, expected] of [[0,'0s'],[59,'59s'],[60,'1m00s'],[65,'1m05s'],[3599,'59m59s'],[3600,'1h00m00s'],[3601,'1h00m01s'],[3661,'1h01m01s'],[5400,'1h30m00s'],[86399,'23h59m59s'],[86400,'24h00m00s'],[3600000,'1,000h00m00s']]) {
      const since = 2000000000000 - seconds * 1000;
      assert.equal(c.elapsed(since), expected, `${language}: ${seconds}`);
      assert.equal(c.activityText({label:'thinking', since}), (language === 'th' ? 'กำลังคิด' : 'thinking') + '… ' + expected);
    }
    assert.equal(c.elapsed(2000000000000 - 3599999), '59m59s');
    assert.equal(c.elapsed(2000000000000 - 3600999), '1h00m00s');
  }
});

test('formatted relative times and activity labels translate in both clients', () => {
  for (const [language, expectedMinutes, expectedRetry] of [
    ['en', '2m ago', 'rate limited · retrying in 8s (2/5) · Esc to stop'],
    ['th', '2 นาทีที่แล้ว', 'ถูกจำกัดอัตราการเรียกใช้ · ลองใหม่ใน 8 วินาที (2/5) · Esc เพื่อหยุด'],
  ]) {
    const c = fixture(language);
    const twoMinutesAgo = new Date(2000000000000 - 120000).toISOString();
    assert.equal(c.relTime(twoMinutesAgo), expectedMinutes);
    assert.equal(c.activityText({ label: 'rate limited', retryAt: 2000000000000 + 8000, count: '(2/5)' }), expectedRetry);
    assert.equal(c.activityText({ label: 'rate limited', retryAt: 2000000000000 - 1000, count: '(2/5)' }),
      language === 'th' ? 'ถูกจำกัดอัตราการเรียกใช้ · ลองใหม่ (2/5) · Esc เพื่อหยุด' : 'rate limited · retrying (2/5) · Esc to stop');
    assert.equal(c.activityLabel('running build'), language === 'th' ? 'กำลังทำงาน build' : 'running build');
  }
  const thai = fixture('th');
  assert.equal(thai.activityLabel('pulling ollama: downloading 42%'), 'กำลังดึง ollama: downloading 42%');
  assert.equal(thai.activityLabel('sub-agent worker-1'), 'ตัวแทนย่อย worker-1');
  assert.equal(thai.activityLabel('sub-agent step 2: answering', true), 'ตัวแทนย่อย ขั้นที่ 2: กำลังตอบ');
  assert.equal(thai.activityLabel('sub-agent step 2: run_tool'), 'ตัวแทนย่อย ขั้นที่ 2: run_tool');
  assert.equal(thai.activityLabel('sub-agent step 2: answering'), 'ตัวแทนย่อย ขั้นที่ 2: answering');
  const since = 2000000000000 - 12000;
  assert.equal(thai.activityText({ label: 'sub-agent step 2: answering', since, isAnswering: true }), 'ตัวแทนย่อย ขั้นที่ 2: กำลังตอบ… 12s');
  assert.equal(thai.activityText({ label: 'sub-agent step 2: answering', since, isAnswering: false }), 'ตัวแทนย่อย ขั้นที่ 2: answering… 12s');
});

test('web language selection honors explicit regional settings before browser language', () => {
  for (const [language, browserLanguage, expected] of [
    ['th-TH', 'en-US', 'th'],
    ['th_TH.UTF-8', 'en-US', 'th'],
    [' th-TH ', 'en-US', 'th'],
    ['en-US', 'th-TH', 'en'],
    ['auto', 'th-TH', 'th'],
  ]) {
    assert.equal(languageFixture(language, browserLanguage).uiLang(), expected, `${language} / ${browserLanguage}`);
  }
});

test('subagent status translation follows the current language without translating tool names', () => {
  const c = fixture('th');
  const answering = { number: 2, toolCalls: [], answering: true };
  const since = 2000000000000 - 12000;
  const activity = { label: 'sub-agent step 2: answering', since, isAnswering: true };
  assert.equal(c.subagentStepText(answering), 'step 2: กำลังตอบ');
  assert.equal(c.activityText(activity), 'ตัวแทนย่อย ขั้นที่ 2: กำลังตอบ… 12s');
  c.S.settings.tui.language = 'en';
  assert.equal(c.subagentStepText(answering), 'step 2: answering');
  assert.equal(c.activityText(activity), 'sub-agent step 2: answering… 12s');
  c.S.settings.tui.language = 'th';
  assert.equal(c.subagentStepText({ number: 2, toolCalls: ['answering'], answering: false }), 'step 2: answering');
  assert.equal(c.activityText({ ...activity, isAnswering: false }), 'ตัวแทนย่อย ขั้นที่ 2: answering… 12s');
});
