import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import test from 'node:test';
import assert from 'node:assert/strict';

const source = readFileSync(new URL('./web/app.js', import.meta.url), 'utf8');
const html = readFileSync(new URL('./web/index.html', import.meta.url), 'utf8');
function fn(name) {
  const start = source.search(new RegExp('  (?:async )?function ' + name + '\\('));
  assert.ok(start >= 0, name);
  const end = source.indexOf('\n  }', start);
  assert.ok(end >= 0, name);
  return source.slice(start, end + 4);
}
function tree(tag, props, ...children) {
  return { tag, props: props || {}, children: children.flat(Infinity).filter(child => child != null) };
}
function find(node, tag) {
  if (!node || typeof node !== 'object') return null;
  if (node.tag === tag) return node;
  for (const child of node.children || []) {
    const result = find(child, tag);
    if (result) return result;
  }
  return null;
}
function textContent(node) {
  if (typeof node === 'string') return node;
  return (node?.children || []).map(textContent).join(' ');
}
function deferred() {
  let resolve, reject;
  const promise = new Promise((accept, fail) => { resolve = accept; reject = fail; });
  return { promise, resolve, reject };
}

test('the web file picker advertises images and common chat documents', () => {
  const input = html.match(/<input\b[^>]*\bid="attach-input"[^>]*>/)?.[0];
  assert.ok(input);
  assert.match(input, /accept="image\/\*,\.heic,\.heif,\.pdf,\.txt,\.md,\.json,\.csv,audio\/wav,audio\/x-wav,audio\/mpeg,\.wav,\.mp3"/);
});

test('phone images are flattened to JPEG and capped at 1568 px without changing aspect ratio', async () => {
  let drawn;
  let closed = false;
  const c = vm.createContext({
    ATTACHMENT_IMAGE_MAX_DIMENSION: 1568,
    URL,
    File,
    Date,
    createImageBitmap: async () => ({ width: 4032, height: 3024, close() { closed = true; } }),
    document: { createElement: () => ({
      getContext: () => ({ fillRect() {}, drawImage(_image, _x, _y, width, height) { drawn = { width, height }; } }),
      toBlob(callback, type) { callback(new Blob(['jpeg'], { type })); },
    }) },
  });
  vm.runInContext([fn('attachmentImageFormat'), fn('decodeAttachmentImage'), fn('prepareImageAttachment')].join('\n'), c);
  const prepared = await c.prepareImageAttachment(new File(['original'], 'phone.heic', { type: 'image/heic' }));
  assert.equal(prepared.name, 'phone.jpg');
  assert.equal(prepared.type, 'image/jpeg');
  assert.deepEqual(drawn, { width: 1568, height: 1176 });
  assert.equal(closed, true);
});

test('an undecodable HEIC error names its format and allows only an explicit original choice', async () => {
  const c = vm.createContext({
    ATTACHMENT_IMAGE_MAX_DIMENSION: 1568,
    URL,
    File,
    Date,
    queueMicrotask,
    createImageBitmap: async () => { throw new Error('unsupported'); },
    Image: class { set src(_url) { queueMicrotask(() => this.onerror()); } },
  });
  vm.runInContext([fn('attachmentImageFormat'), fn('decodeAttachmentImage'), fn('prepareImageAttachment')].join('\n'), c);
  await assert.rejects(c.prepareImageAttachment(new File(['source'], 'photo.heic', { type: 'image/heic' })), /HEIC.*Keep original/);
});

test('pasted filenames follow the clipboard MIME extension', () => {
  const c = vm.createContext({ File, Date });
  vm.runInContext(fn('namePastedAttachment'), c);
  assert.equal(c.namePastedAttachment(new File(['jpeg'], 'Screenshot.PNG', { type: 'image/jpeg' }), 0).name, 'Screenshot.jpg');
  assert.equal(c.namePastedAttachment(new File(['heic'], '', { type: 'image/heic' }), 0).name, 'pasted-image-1.heic');
  assert.equal(c.namePastedAttachment(new File(['mp3'], 'voice.wav', { type: 'audio/mpeg' }), 0).name, 'voice.mp3');
  assert.equal(c.namePastedAttachment(new File(['wav'], '', { type: 'audio/x-wav' }), 1).name, 'pasted-file-2.wav');
});

test('large-image review shows the size and explicit original choice before upload', async () => {
  const ok = { textContent: '' };
  let options;
  const c = vm.createContext({
    ATTACHMENT_LARGE_FILE_BYTES: 10 * 1024 * 1024,
    h: tree,
    $: id => id === 'ask-ok' ? ok : null,
    ask: async value => {
      options = value;
      find(value.body, 'input').props.onchange({ target: { checked: true } });
      return true;
    },
  });
  vm.runInContext([fn('isImageAttachment'), fn('attachmentSize'), fn('chooseAttachmentOptions')].join('\n'), c);
  const result = await c.chooseAttachmentOptions([new File([new Uint8Array(12 * 1024 * 1024)], 'camera.jpg', { type: 'image/jpeg' })]);
  assert.match(textContent(options.body), /camera\.jpg.*12\.0 MiB/);
  assert.match(textContent(options.body), /strips photo metadata.*original format/);
  assert.equal(options.cancelLabel, 'Cancel');
  assert.equal(options.ok, 'Attach optimized image');
  const checkbox = find(options.body, 'input');
  assert.ok(checkbox);
  checkbox.props.onchange({ target: { checked: true } });
  assert.equal(ok.textContent, 'Keep original');
  assert.deepEqual(JSON.parse(JSON.stringify(result)), { preserveOriginal: true });
});

test('chunked upload reports acknowledged progress for each file', async () => {
  const calls = [];
  const c = vm.createContext({
    Uint8Array,
    btoa,
    request: async request => {
      calls.push(request);
      if (request.type === 'attach_begin') return { upload_id: 'upload-1', chunk_bytes: 2 };
      if (request.type === 'attach_finish') return { id: 'att-1', name: 'small.txt' };
      return {};
    },
  });
  vm.runInContext(fn('uploadFile'), c);
  const progress = [];
  const result = await c.uploadFile('session-1', new File(['abcde'], 'small.txt', { type: 'text/plain' }), value => progress.push(value));
  assert.equal(result.id, 'att-1');
  assert.deepEqual(progress, [0, 40, 80, 100, 100]);
  assert.equal(calls.filter(call => call.type === 'attach_chunk').length, 3);
});

test('pending image chips show thumbnails and per-file progress or failure', () => {
  const children = [];
  const box = {
    classList: { toggle() {} },
    querySelectorAll: () => [],
    replaceChildren(...nodes) { children.splice(0, children.length, ...nodes); },
  };
  const c = vm.createContext({
    S: { current: 'session-1', chips: { 'session-1': [{ id: 'sent-later', name: 'phone.jpg', mime: 'image/jpeg', bytes: 1200, metadata_notice: 'photo metadata stripped' }] } },
    attachmentTransfers: new Map([['session-1', [
      { id: 'upload-1', name: 'next.jpg', mime: 'image/jpeg', bytes: 800, progress: 40, error: '', uploading: true, previewUrl: 'blob:progress' },
      { id: 'upload-2', name: 'broken.heic', mime: 'image/heic', bytes: 900, progress: 0, error: 'Could not convert HEIC', uploading: true, previewUrl: null },
    ]]]),
    attachmentPreviewUrls: new Map([['session-1\0sent-later', 'blob:stored']]),
    attachmentPreviewKey: (sid, item) => sid + '\0' + (item.id || item.name),
    document: { activeElement: null },
    $: id => id === 'attach-chips' ? box : null,
    h: tree,
  });
  vm.runInContext([fn('attachmentReadWarning'), fn('renderChips')].join('\n'), c);
  c.renderChips();
  assert.equal(children.length, 3);
  assert.equal(find(children[0], 'img').props.src, 'blob:stored');
  assert.match(textContent(children[0]), /photo metadata stripped/);
  assert.doesNotMatch(textContent(children[1]), /photo metadata stripped/);
  assert.equal(find(children[1], 'img').props.src, 'blob:progress');
  assert.match(textContent(children[1]), /Uploading 40%/);
  assert.equal(find(children[1], 'button').props.disabled, true);
  assert.match(textContent(children[2]), /Failed: Could not convert HEIC/);
  assert.equal(find(children[2], 'button').props.disabled, false);
  assert.match(textContent(children[2]), /name and size only/);
});

test('failed image previews fall back to icons and revoke their object URLs', () => {
  const children = [];
  const box = {
    classList: { toggle() {} },
    querySelectorAll: () => [],
    replaceChildren(...nodes) { children.splice(0, children.length, ...nodes); },
  };
  const storedPreviewKey = 'session-1\0kept-original';
  const previews = new Map([[storedPreviewKey, 'blob:kept-original']]);
  const pending = { id: 'pending-original', name: 'pending.heic', mime: 'image/heic', bytes: 800, uploading: true, previewUrl: 'blob:pending-original' };
  const revoked = [];
  const c = vm.createContext({
    S: { current: 'session-1', chips: { 'session-1': [{ id: 'kept-original', name: 'camera.heic', mime: 'image/heic', bytes: 1200 }] } },
    attachmentTransfers: new Map([['session-1', [pending]]]),
    attachmentPreviewUrls: previews,
    attachmentPreviewKey: (sid, item) => sid + '\0' + (item.id || item.name),
    URL: { revokeObjectURL: url => revoked.push(url) },
    document: { activeElement: null },
    $: id => id === 'attach-chips' ? box : null,
    h: tree,
  });
  vm.runInContext([fn('attachmentReadWarning'), fn('clearAttachmentPreview'), fn('renderChips')].join('\n'), c);
  c.renderChips();
  const storedImage = find(children[0], 'img');
  const pendingImage = find(children[1], 'img');
  assert.equal(storedImage.props.src, 'blob:kept-original');
  assert.equal(pendingImage.props.src, 'blob:pending-original');

  c.S.current = 'another-session';
  storedImage.props.onerror();
  c.S.current = 'session-1';
  c.renderChips();
  pendingImage.props.onerror();

  assert.equal(find(children[0], 'img'), null);
  assert.equal(children[0].children[0].props.class, 'attach-icon');
  assert.equal(find(children[1], 'img'), null);
  assert.equal(children[1].children[0].props.class, 'attach-icon');
  assert.equal(previews.has(storedPreviewKey), false);
  assert.equal(pending.previewUrl, null);
  assert.deepEqual(revoked, ['blob:kept-original', 'blob:pending-original']);

  storedImage.props.onerror();
  pendingImage.props.onerror();
  assert.deepEqual(revoked, ['blob:kept-original', 'blob:pending-original']);
});

test('a preview that fails during upload is not restored after the upload completes', async () => {
  const transfers = new Map(), previews = new Map(), revoked = [];
  let c;
  c = vm.createContext({
    S: { current: 'session-1', chips: { 'session-1': [] } },
    request: async () => ({ attachments: [], attachment_limits: { max_count: 2, max_total_bytes: 16, max_file_bytes: 8 } }),
    attachmentTransfers: transfers,
    attachmentPreviewUrls: previews,
    attachmentTransferSequence: 0,
    URL: {
      createObjectURL: file => 'blob:' + file.name,
      revokeObjectURL: url => revoked.push(url),
    },
    chooseAttachmentOptions: async () => ({ preserveOriginal: true }),
    uploadFile: async (sid, file) => {
      c.clearAttachmentPreview(sid, transfers.get(sid)[0], 'blob:' + file.name);
      return { id: 'uploaded', name: file.name, mime: file.type, bytes: file.size };
    },
    refreshAttachmentInventory: async () => [],
    renderChips() {},
    currentTopicAttempt: () => false,
    note() {},
  });
  vm.runInContext([
    fn('attachmentPreviewKey'), fn('addAttachmentTransfer'), fn('removeAttachmentTransfer'),
    fn('isImageAttachment'), fn('clearAttachmentPreview'), fn('attachFiles'),
  ].join('\n'), c);

  const failed = await c.attachFiles([new File(['original'], 'camera.heic', { type: 'image/heic' })], 'session-1', 'scope');

  assert.equal(failed.length, 0);
  assert.equal(previews.size, 0);
  assert.equal(transfers.size, 0);
  assert.equal(c.S.chips['session-1'][0].id, 'uploaded');
  assert.deepEqual(revoked, ['blob:camera.heic']);
});

test('every batch file blocks Send before decoding and between sequential photos', async () => {
  const choiceGate = deferred(), firstDecode = deferred(), secondDecode = deferred();
  let choiceStarted, firstStarted, secondStarted;
  const choiceReady = new Promise(resolve => { choiceStarted = resolve; });
  const firstReady = new Promise(resolve => { firstStarted = resolve; });
  const secondReady = new Promise(resolve => { secondStarted = resolve; });
  const transfers = new Map(), previews = new Map(), notes = [], revoked = [];
  let chooseOptions = async () => { choiceStarted(); await choiceGate.promise; return { preserveOriginal: false }; };
  const c = vm.createContext({
    S: { current: 'session-1', storageScope: 'scope', chips: { 'session-1': [] } },
    request: async () => ({ attachments: [], attachment_limits: { max_count: 2, max_total_bytes: 16, max_file_bytes: 8 } }),
    attachmentTransfers: transfers,
    attachmentPreviewUrls: previews,
    attachmentTransferSequence: 0,
    URL: {
      createObjectURL: file => 'blob:' + file.name,
      revokeObjectURL: url => revoked.push(url),
    },
    chooseAttachmentOptions: files => chooseOptions(files),
    prepareImageAttachment: file => {
      if (file.name === 'first.png') { firstStarted(); return firstDecode.promise; }
      secondStarted(); return secondDecode.promise;
    },
    uploadFile: async (_sid, file, onProgress) => {
      onProgress(100);
      return { id: 'uploaded-' + file.name, name: file.name, mime: file.type, bytes: file.size };
    },
    refreshAttachmentInventory: async () => [],
    renderChips() {},
    currentTopicAttempt: () => false,
    note: message => notes.push(message),
  });
  vm.runInContext([
    fn('attachmentPreviewKey'), fn('addAttachmentTransfer'), fn('removeAttachmentTransfer'),
    fn('isImageAttachment'), fn('hasPendingAttachmentTransfers'), fn('attachFiles'), fn('submit'),
  ].join('\n'), c);

  const files = [
    new File(['first'], 'first.png', { type: 'image/png' }),
    new File(['second'], 'second.png', { type: 'image/png' }),
  ];
  const pending = c.attachFiles(files, 'session-1', 'scope');
  await choiceReady;
  assert.equal(transfers.get('session-1').length, 2);
  await c.submit(false);

  choiceGate.resolve();
  await firstReady;
  assert.equal(transfers.get('session-1').filter(transfer => !transfer.error).length, 2);
  firstDecode.reject(new Error('decoder failed'));
  await secondReady;
  assert.equal(transfers.get('session-1').length, 2);
  assert.equal(c.hasPendingAttachmentTransfers('session-1'), true);
  await c.submit(false);

  secondDecode.resolve(new File(['jpeg'], 'second.jpg', { type: 'image/jpeg' }));
  const failed = await pending;
  assert.deepEqual(Array.from(failed, file => file.name), ['first.png']);
  assert.equal(transfers.get('session-1').length, 1);
  assert.match(transfers.get('session-1')[0].error, /decoder failed/);
  assert.equal(c.hasPendingAttachmentTransfers('session-1'), false);
  assert.equal(previews.size, 1);
  assert.equal(notes.filter(message => /Wait for attachments/.test(message)).length, 2);

  c.removeAttachmentTransfer('session-1', transfers.get('session-1')[0].id);
  chooseOptions = async () => null;
  const cancelled = await c.attachFiles([new File(['cancel'], 'cancel.txt', { type: 'text/plain' })], 'session-1', 'scope');
  assert.equal(cancelled.length, 1);
  assert.equal(transfers.has('session-1'), false);
  assert.deepEqual(revoked, []);
});

test('sending waits for active attachment uploads but not failed files', async () => {
  const notes = [];
  const c = vm.createContext({
    S: { current: 'session-1' },
    attachmentTransfers: new Map([
      ['session-1', [{ uploading: true, error: '' }]],
      ['session-2', [{ uploading: true, error: 'upload failed' }]],
    ]),
    currentTopicAttempt: () => false,
    note: message => notes.push(message),
  });
  vm.runInContext([fn('hasPendingAttachmentTransfers'), fn('submit')].join('\n'), c);
  assert.equal(c.hasPendingAttachmentTransfers('session-1'), true);
  assert.equal(c.hasPendingAttachmentTransfers('session-2'), false);
  await c.submit(false);
  assert.deepEqual(notes, ['Wait for attachments to finish uploading before sending.']);
});

test('attachment inventory removal revokes the corresponding preview URL', () => {
  const revoked = [];
  const previews = new Map([['session-1\0att-1', 'blob:preview']]);
  const c = vm.createContext({
    attachmentPreviewUrls: previews,
    URL: { revokeObjectURL: url => revoked.push(url) },
    S: { attachmentInventories: {}, chips: {} },
    attachmentStorageKey: (scope, sid) => scope + ':' + sid,
    prefs: { set: () => true },
  });
  vm.runInContext([fn('attachmentPreviewKey'), fn('revokeAttachmentPreview'), fn('cleanupAttachmentPreviews'), fn('saveAttachmentInventory')].join('\n'), c);
  assert.equal(c.saveAttachmentInventory('scope', 'session-1', []), true);
  assert.deepEqual(revoked, ['blob:preview']);
  assert.equal(previews.size, 0);
});
