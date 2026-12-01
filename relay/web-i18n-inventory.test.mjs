import { readFileSync, readdirSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import assert from 'node:assert/strict';

const root = fileURLToPath(new URL('../', import.meta.url));
const webSource = readFileSync(path.join(root, 'relay/web/app.js'), 'utf8');
const tuiI18n = readFileSync(path.join(root, 'crates/formless-tui/src/i18n.rs'), 'utf8');

function decodeRustString(literal) {
  const normalized = literal
    .replace(/\\u\{([0-9a-f]+)\}/gi, (_, value) => JSON.stringify(String.fromCodePoint(parseInt(value, 16))).slice(1, -1))
    .replace(/\\0/g, '\\u0000')
    .replace(/\\x([0-9a-f]{2})/gi, '\\u00$1');
  return JSON.parse(normalized);
}

function rustCatalog(name) {
  const match = tuiI18n.match(new RegExp(`const ${name}: &\\[\\(&str, &str\\)\\] = &\\[([\\s\\S]*?)\\n\\];`));
  assert.ok(match, `missing TUI catalog ${name}`);
  const entries = new Map();
  for (const [, english, thai] of match[1].matchAll(/\(\s*("(?:\\.|[^"\\])*")\s*,\s*("(?:\\.|[^"\\])*")\s*\)/g)) {
    entries.set(decodeRustString(english), decodeRustString(thai));
  }
  return entries;
}

function decodeJavaScriptString(literal) {
  return JSON.parse(literal);
}

function javascriptStrings(source) {
  const values = new Set();
  for (const [literal] of source.matchAll(/"(?:\\.|[^"\\])*"/g)) {
    try { values.add(decodeJavaScriptString(literal)); } catch {}
  }
  return values;
}

function rustStrings(source) {
  const values = new Set();
  for (const [literal] of source.matchAll(/"(?:\\.|[^"\\])*"/g)) {
    try { values.add(decodeRustString(literal)); } catch {}
  }
  return values;
}

function walk(directory) {
  return readdirSync(directory, { withFileTypes: true }).flatMap(entry => {
    const fullPath = path.join(directory, entry.name);
    return entry.isDirectory() ? walk(fullPath) : [fullPath];
  });
}

const onboardingCatalog = rustCatalog('ONBOARDING_TH');
const thCatalog = rustCatalog('TH');
const tuiCatalog = new Map([...thCatalog, ...onboardingCatalog]);
const catalogStart = webSource.indexOf('  const I18N =');
const catalogEnd = webSource.indexOf('  function uiLang()', catalogStart);
assert.ok(catalogStart >= 0 && catalogEnd > catalogStart, 'web catalog boundaries');
const webCatalogBlock = webSource.slice(catalogStart, catalogEnd);
const webCatalog = new Map([...webCatalogBlock.matchAll(/("(?:\\.|[^"\\])*")\s*:\s*("(?:\\.|[^"\\])*")/g)]
  .map(([, english, thai]) => [decodeJavaScriptString(english), decodeJavaScriptString(thai)]));
const webCode = webSource.slice(0, catalogStart) + webSource.slice(catalogEnd);
const webWrapped = new Set([...webCode.matchAll(/\btr(?:Format)?\s*\(\s*("(?:\\.|[^"\\])*")/g)]
  .map(([, literal]) => decodeJavaScriptString(literal)));
const tuiRustSources = walk(path.join(root, 'crates/formless-tui/src')).filter(file => file.endsWith('.rs'));
const coreRustSources = walk(path.join(root, 'crates/formless-core/src')).filter(file => file.endsWith('.rs'));
const rustSources = [...tuiRustSources, ...coreRustSources]
  .filter(file => file !== path.join(root, 'crates/formless-tui/src/i18n.rs'));
const rustCode = rustSources.map(file => readFileSync(file, 'utf8')).join('\n');
const tuiWrapperSource = walk(path.join(root, 'crates/formless-tui/src'))
  .filter(file => file.endsWith('.rs'))
  .map(file => readFileSync(file, 'utf8'))
  .join('\n');
const tuiWrapped = new Set([...tuiWrapperSource.matchAll(/\b(?:i18n::)?tr(?:_format|_str)?\s*\(\s*("(?:\\.|[^"\\])*")/g)]
  .map(([, literal]) => decodeRustString(literal)));
const sharedInventory = new Set([...tuiCatalog.keys(), ...webCatalog.keys()]);
const expectedEnglishFallbacks = new Set(['not in the catalog']);
const tuiReferences = new Set([...rustStrings(rustCode), ...tuiWrapped]);
const webDynamicActivityKeys = new Set(['rate limited']);
const webReferences = new Set([...javascriptStrings(webCode), ...webWrapped, ...webDynamicActivityKeys]);

test('shared translation inventory covers wrapped strings and has no dead rows', () => {
  assert.ok(sharedInventory.size > 0);
  for (const [key, value] of onboardingCatalog) {
    if (thCatalog.has(key)) assert.equal(thCatalog.get(key), value, `duplicate TUI translations differ: ${key}`);
  }
  for (const key of tuiWrapped) {
    if (expectedEnglishFallbacks.has(key)) {
      assert.equal(tuiCatalog.has(key), false, `expected English fallback was translated: ${key}`);
      continue;
    }
    assert.ok(sharedInventory.has(key) && tuiCatalog.has(key), `TUI wrapped key lacks a translation: ${key}`);
  }
  for (const key of webWrapped) {
    assert.ok(sharedInventory.has(key) && webCatalog.has(key), `web wrapped key lacks a translation: ${key}`);
  }
  for (const [key, value] of tuiCatalog) {
    const discoveryTemplate = key.replaceAll('OLLAMA_HOST', '{env}').replaceAll('Ollama', '{app}');
    assert.ok(
      tuiReferences.has(key) || (onboardingCatalog.has(key) && tuiReferences.has(discoveryTemplate)),
      `unused TUI translation row: ${key}`,
    );
    assert.equal([...key.matchAll(/\{\}/g)].length, [...value.matchAll(/\{\}/g)].length, `TUI placeholder count: ${key}`);
  }
  for (const [key, value] of webCatalog) {
    assert.ok(webReferences.has(key), `unused web translation row: ${key}`);
    assert.equal([...key.matchAll(/\{\}/g)].length, [...value.matchAll(/\{\}/g)].length, `web placeholder count: ${key}`);
  }
  for (const [key, value] of tuiCatalog) {
    if (webCatalog.has(key)) assert.equal(webCatalog.get(key), value, `client translations differ: ${key}`);
  }
  for (const key of [
    '{}m ago', '{}h ago', '{}d ago',
    '{} · retrying in {}s {} · {}', '{} · retrying {} · {}',
    'running {}', 'pulling {}: {}',
    'download progress unavailable for {}; /models checks installed models',
    'sub-agent step {}', 'sub-agent step {}: {}', 'answering', 'Esc to stop',
  ]) {
    assert.ok(tuiCatalog.has(key) && webCatalog.has(key), `formatted shared message missing: ${key}`);
  }
});
