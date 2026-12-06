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
    .replace(/\\\r?\n[ \t]*/g, '')
    .replace(/\\u\{([0-9a-f]+)\}/gi, (_, value) => JSON.stringify(String.fromCodePoint(parseInt(value, 16))).slice(1, -1))
    .replace(/\\0/g, '\\u0000')
    .replace(/\\'/g, "'")
    .replace(/\\x([0-9a-f]{2})/gi, '\\u00$1');
  return JSON.parse(normalized);
}

function rustCatalog(name) {
  const match = tuiI18n.match(new RegExp(`const ${name}: &\\[\\(&str, &str\\)\\] = &\\[([\\s\\S]*?)\\n\\];`));
  assert.ok(match, `missing TUI catalog ${name}`);
  const entries = new Map();
  for (const [, english, thai] of match[1].matchAll(/\(\s*("(?:\\[\s\S]|[^"\\])*")\s*,\s*("(?:\\[\s\S]|[^"\\])*")\s*,?\s*\)/g)) {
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
  for (const [start, end] of rustLex(source).strings) {
    try { values.add(decodeRustString(source.slice(start, end))); } catch {}
  }
  return values;
}

function rustWrappedStrings(source) {
  const { code, strings } = rustLex(source);
  const stringsByStart = new Map(strings);
  const keys = new Set();
  for (const match of code.matchAll(/\b(?:i18n::)?tr(?:_format|_str)?\s*\(/g)) {
    let start = match.index + match[0].length;
    while (/\s/.test(source[start] || '')) start++;
    const end = stringsByStart.get(start);
    if (end !== undefined) {
      try { keys.add(decodeRustString(source.slice(start, end))); } catch {}
    }
  }
  return keys;
}

function rustLex(source) {
  const code = source.split('');
  const comments = [];
  const rawStrings = [];
  const strings = [];
  const blank = (start, end) => {
    for (let index = start; index < end; index++) {
      if (code[index] !== '\n' && code[index] !== '\r') code[index] = ' ';
    }
  };
  let index = 0;
  while (index < source.length) {
    if (source.startsWith('//', index)) {
      const start = index;
      index = source.indexOf('\n', index + 2);
      if (index < 0) index = source.length;
      comments.push([start, index]);
      blank(start, index);
      continue;
    }
    if (source.startsWith('/*', index)) {
      const start = index;
      let depth = 1;
      index += 2;
      while (index < source.length && depth) {
        if (source.startsWith('/*', index)) { depth++; index += 2; }
        else if (source.startsWith('*/', index)) { depth--; index += 2; }
        else index++;
      }
      comments.push([start, index]);
      blank(start, index);
      continue;
    }
    let rawStart = index;
    if (source.startsWith('br', index)) rawStart += 2;
    else if (source[index] === 'r') rawStart++;
    else rawStart = -1;
    if (rawStart >= 0) {
      let hashes = 0;
      while (source[rawStart + hashes] === '#') hashes++;
      const quote = rawStart + hashes;
      if (source[quote] === '"') {
        const closing = '"' + '#'.repeat(hashes);
        const end = source.indexOf(closing, quote + 1);
        const finish = end < 0 ? source.length : end + closing.length;
        rawStrings.push([index, finish]);
        blank(index, finish);
        index = finish;
        continue;
      }
    }
    const quoteIndex = source[index] === 'b' && source[index + 1] === '"' ? index + 1 : index;
    if (source[quoteIndex] === '"') {
      let end = quoteIndex + 1;
      while (end < source.length) {
        if (source[end] === '\\') end += 2;
        else if (source[end++] === '"') break;
      }
      if (quoteIndex === index) strings.push([quoteIndex, end]);
      blank(index, end);
      index = end;
      continue;
    }
    if (source[index] === "'") {
      let end = index + 1;
      if (source[end] === '\\') {
        end += 2;
        if (source[end - 1] === 'u' && source[end] === '{') {
          end++;
          while (end < source.length && source[end] !== '}') end++;
          if (source[end] === '}') end++;
        } else if (source[end - 1] === 'x') end += 2;
      } else if (end < source.length) {
        end += source.codePointAt(end) > 0xffff ? 2 : 1;
      }
      if (source[end] === "'") {
        end++;
        blank(index, end);
        index = end;
        continue;
      }
    }
    index++;
  }
  return { code: code.join(''), comments, rawStrings, strings };
}

function blankRanges(source, ranges) {
  const chars = source.split('');
  for (const [start, end] of ranges) {
    for (let index = start; index < end; index++) {
      if (chars[index] !== '\n' && chars[index] !== '\r') chars[index] = ' ';
    }
  }
  return chars.join('');
}

function productionRust(source) {
  const { code, comments, rawStrings } = rustLex(source);
  const tests = [];
  const cfgItem = /#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]\s*(?:#\s*\[[^\]]*\]\s*)*(?:(?:pub(?:\s*\([^)]*\))?)\s+)?(?:async\s+)?(mod|fn)\s+[A-Za-z_][A-Za-z0-9_]*\b/g;
  for (const match of code.matchAll(cfgItem)) {
    const opening = code.indexOf('{', match.index + match[0].length);
    const semicolon = code.indexOf(';', match.index + match[0].length);
    if (opening < 0 || (semicolon >= 0 && semicolon < opening)) {
      tests.push([match.index, semicolon >= 0 ? semicolon + 1 : match.index + match[0].length]);
      continue;
    }
    let depth = 0;
    for (let index = opening; index < code.length; index++) {
      if (code[index] === '{') depth++;
      else if (code[index] === '}' && --depth === 0) {
        tests.push([match.index, index + 1]);
        break;
      }
    }
  }
  return blankRanges(source, [...comments, ...rawStrings, ...tests]);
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
const webCommandStart = webSource.indexOf('  const COMMANDS = [');
const webCommandEnd = webSource.indexOf('\n  ];', webCommandStart);
assert.ok(webCommandStart >= 0 && webCommandEnd > webCommandStart, 'web command table boundaries');
// Web COMMANDS desc/group fields are dynamic translation inputs in the palette/help.
const webCommandKeys = new Set([...webSource.slice(webCommandStart, webCommandEnd)
  .matchAll(/\b(?:desc|group)\s*:\s*("(?:\\.|[^"\\])*")/g)]
  .map(([, literal]) => decodeJavaScriptString(literal)));
const tuiRustSources = walk(path.join(root, 'crates/formless-tui/src')).filter(file => file.endsWith('.rs'));
const coreRustSources = walk(path.join(root, 'crates/formless-core/src')).filter(file => file.endsWith('.rs'));
const productionRustByFile = new Map([...tuiRustSources, ...coreRustSources]
  .map(file => [file, productionRust(readFileSync(file, 'utf8'))]));
const rustSources = [...tuiRustSources, ...coreRustSources].filter(file =>
  file !== path.join(root, 'crates/formless-tui/src/i18n.rs') && !/(?:^|[\\/])(?:tests|[^\\/]+_tests)\.rs$/.test(file));
const tuiWrapped = new Set(tuiRustSources
  .filter(file => !/(?:^|[\\/])(?:tests|[^\\/]+_tests)\.rs$/.test(file))
  .flatMap(file => [...rustWrappedStrings(productionRustByFile.get(file))]));
const sharedInventory = new Set([...tuiCatalog.keys(), ...webCatalog.keys()]);
// Dynamic production references include TUI command strings and ProviderRetrying.reason.
const tuiDynamicActivityKeys = new Set(['rate limited']);
const rustReferences = new Set(rustSources.flatMap(file => [...rustStrings(productionRustByFile.get(file))]));
const tuiReferences = new Set([...rustReferences, ...tuiWrapped, ...tuiDynamicActivityKeys]);
// Activity labels are stored first and translated after event dispatch.
const webActivityKeys = new Set([...webCode.matchAll(/\bsetActivity\s*\(\s*("(?:\\.|[^"\\])*")/g)]
  .map(([, literal]) => decodeJavaScriptString(literal)));
const webDynamicActivityKeys = new Set(['rate limited']);
const webActivityTemplatePrefixes = new Set(['download progress unavailable for ', 'pulling ', 'running ']);
const webActivityCatalogKeys = new Set([...webActivityKeys, ...webDynamicActivityKeys]
  .filter(key => !webActivityTemplatePrefixes.has(key)));
const webReferences = new Set([...javascriptStrings(webCode), ...webWrapped, ...webCommandKeys, ...webActivityKeys, ...webDynamicActivityKeys]);

function assertInventory(inventory) {
  const { onboardingCatalog, thCatalog, tuiCatalog, webCatalog, tuiWrapped, webWrapped, tuiReferences, webReferences, webActivityCatalogKeys } = inventory;
  const sharedInventory = new Set([...tuiCatalog.keys(), ...webCatalog.keys()]);
  assert.ok(sharedInventory.size > 0);
  for (const [key, value] of onboardingCatalog) {
    if (thCatalog.has(key)) assert.equal(thCatalog.get(key), value, `duplicate TUI translations differ: ${key}`);
  }
  for (const key of tuiWrapped) {
    assert.ok(sharedInventory.has(key) && tuiCatalog.has(key), `TUI wrapped key lacks a translation: ${key}`);
  }
  for (const key of webWrapped) {
    assert.ok(sharedInventory.has(key) && webCatalog.has(key), `web wrapped key lacks a translation: ${key}`);
  }
  for (const key of webActivityCatalogKeys) {
    assert.ok(webCatalog.has(key), `web activity key lacks a translation: ${key}`);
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
    'just now', '{}m ago', '{}h ago', '{}d ago',
    '{} · retrying in {}s {} · {}', '{} · retrying… {} · {}', '{} · failed model {}',
    'running {}', 'pulling {}: {}',
    'download progress unavailable for {}; /models checks installed models',
    'sub-agent step {}', 'sub-agent step {}: {}', 'answering', 'Esc to stop',
  ]) {
    assert.ok(tuiCatalog.has(key) && webCatalog.has(key), `formatted shared message missing: ${key}`);
  }
}

const inventory = { onboardingCatalog, thCatalog, tuiCatalog, webCatalog, tuiWrapped, webWrapped, tuiReferences, webReferences, webActivityCatalogKeys };
test('shared translation inventory covers production wrappers and has no dead rows', () => assertInventory(inventory));
test('production inventory excludes test-only translation literals', () => {
  const production = productionRust('#[cfg(test)] mod tests { fn test_only() { tr("test-only row"); } } #[cfg(test)] #[test] fn test_only_item() { tr("another test-only row"); }');
  assert.doesNotMatch(production, /test-only row/);
});
test('production inventory ignores source-looking text inside Rust raw strings', () => {
  const production = productionRust('const DOC: &str = r#"tr("raw-string row")"#;');
  assert.doesNotMatch(production, /raw-string row/);
});
test('production Rust references survive quote-valued character literals', () => {
  const source = `let quote = '"'; i18n::tr("wrapped after quote");`;
  const production = productionRust(source);
  assert.ok(rustStrings(production).has('wrapped after quote'));
  assert.ok(rustWrappedStrings(production).has('wrapped after quote'));
});
test('inventory rejects missing production wrappers and dead rows', () => {
  const missingWrapped = new Set([...inventory.tuiWrapped, 'untranslated production wrapper']);
  assert.throws(() => assertInventory({ ...inventory, tuiWrapped: missingWrapped }), /TUI wrapped key lacks a translation/);
  const deadRow = new Map([...inventory.tuiCatalog, ['unused translation row', 'orphan']]);
  assert.throws(() => assertInventory({ ...inventory, tuiCatalog: deadRow }), /unused TUI translation row/);
});
test('web references cannot mask a dead TUI catalog row', () => {
  const key = 'list and switch Sessions';
  assert.ok(inventory.webReferences.has(key));
  const tuiCatalog = new Map([...inventory.tuiCatalog, [key, inventory.webCatalog.get(key)]]);
  const tuiReferences = new Set([...inventory.tuiReferences].filter(reference => reference !== key));
  assert.throws(() => assertInventory({ ...inventory, tuiCatalog, tuiReferences }), /unused TUI translation row/);
});
test('web activity sources require catalog translations', () => {
  const webCatalog = new Map(inventory.webCatalog);
  webCatalog.delete('provider stalled');
  assert.throws(() => assertInventory({ ...inventory, webCatalog }), /web activity key lacks a translation: provider stalled/);
});
