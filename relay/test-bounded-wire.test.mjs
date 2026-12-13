import test from 'node:test';
import assert from 'node:assert/strict';
import {EventEmitter} from 'node:events';
import {PassThrough} from 'node:stream';
import {EndpointPeer,deferred,waitForRelayListener} from './test-bounded-wire.mjs';

function peer({writeFailure=null}={}) {
 const listeners=new Set();
 return {got:[],closed:null,attempts:0,sent:[],
  subscribe(fn){listeners.add(fn);return()=>listeners.delete(fn);},
  send(text){this.attempts++;if(this.closed!==null)throw Error('fixture socket closed');if(writeFailure)throw writeFailure;this.sent.push(JSON.parse(text));},
  deliver(value){this.got.push(JSON.stringify(value));for(const listener of listeners)listener();},
  finish(code){this.closed=code;for(const listener of listeners)listener();},
 };
}
const generation='a'.repeat(32);
function control(body,receipt='A'.repeat(22)) {
 return {relay:'control',g:generation,receipt,f:JSON.stringify(body)};
}

test('queued lifecycle controls sharing a native close never ACK the retired socket',async()=>{
 const raw=peer(),endpoint=new EndpointPeer(raw,'client'),release=deferred();
 endpoint.chain=release.promise;
 raw.deliver(control({relay:'transport',v:1,g:generation,cid:'private-client'}));
 raw.deliver(control({relay:'daemon_offline'},'B'.repeat(22)));
 // Deterministically hold the callback microtasks until the same native read
 // has ended with a preemption close. Old code writes ACKs after this point.
 raw.finish(4002);release.resolve();await endpoint.chain;await endpoint.settled();
 assert.equal(raw.attempts,0,'no write was even attempted after observed close');
 assert.deepEqual(endpoint.controls.map(value=>value.relay),['transport','daemon_offline']);
 assert.equal(endpoint.channels.size,0,'queued welcome cannot allocate a fresh channel after close');
 assert.equal(endpoint.memory.used,0);
});

test('explicit fixture disposal cancels queued control ACKs before terminating an open peer',async()=>{
 const raw=peer(),endpoint=new EndpointPeer(raw,'client'),release=deferred();
 endpoint.chain=release.promise;
 raw.deliver(control({relay:'transport',v:1,g:generation,cid:'private-client'}));
 endpoint.dispose();release.resolve();await endpoint.settled();
 assert.equal(raw.closed,null,'this is explicit cleanup, not an observed native close');
 assert.equal(raw.attempts,0);assert.equal(endpoint.channels.size,0);
});

test('an unexpected active control write failure remains a fixture failure',async()=>{
 const error=Error('unexpected active fixture write failure'),raw=peer({writeFailure:error});
 const endpoint=new EndpointPeer(raw,'client');
 raw.deliver(control({relay:'transport',v:1,g:generation,cid:'private-client'}));
 await assert.rejects(endpoint.settled(),failure=>failure===error);
 assert.equal(raw.closed,null,'failure occurred on an active socket');
 assert.equal(raw.attempts,1,'the active failure cannot be skipped as teardown');
 endpoint.dispose();
});

function listenerChild() {
  const child = Object.assign(new EventEmitter(), {
    stdout: new PassThrough(), stderr: new PassThrough(),
    pid: 43210, exitCode: null, signalCode: null, kills: [],
    kill(signal) { this.kills.push(signal); },
  });
  return child;
}
const listenerPrefix = 'formless dev relay on http://127.0.0.1:';
const turn = () => new Promise(resolve => setImmediate(resolve));

test('relay listener waits for the entire split port line, then drains both pipes until close', async () => {
  const child = listenerChild();
  let settled = false;
  const ready = waitForRelayListener(child).finally(() => { settled = true; });
  child.stdout.emit('data', Buffer.from('starting\n' + listenerPrefix + '12'));
  await turn();
  assert.equal(settled, false);
  child.stdout.emit('data', Buffer.from('345\r'));
  await turn();
  assert.equal(settled, false);
  child.stdout.emit('data', Buffer.from('\n'));
  const { port, closeChild } = await ready;
  assert.equal(port, 12345);
  assert.deepEqual(child.kills, []);
  for (const pipe of [child.stdout, child.stderr]) {
    pipe.write(Buffer.alloc(128 * 1024));
    assert.equal(pipe.readableLength, 0);
  }
  const closing = closeChild();
  assert.deepEqual(child.kills, [undefined]);
  child.emit('close', 0);
  assert.equal(await closing, 0);
  assert.equal(child.stdout.listenerCount('error'), 0);
  assert.equal(child.stderr.listenerCount('error'), 0);
  assert.equal(child.stdout.listenerCount('data'), 0);
  assert.equal(child.stderr.listenerCount('data'), 0);
  assert.equal(child.listenerCount('error'), 0);
  assert.equal(child.listenerCount('close'), 0);
});

test('a malformed listener line fails with its phase and waits for owned child cleanup', async () => {
  const child = listenerChild();
  let settled = false;
  const ready = waitForRelayListener(child, 'restore first').finally(() => { settled = true; });
  child.stderr.emit('data', Buffer.from('diagnostic'));
  child.stdout.emit('data', Buffer.from(listenerPrefix + '12bad\n'));
  await turn();
  assert.deepEqual(child.kills, ['SIGKILL']);
  assert.equal(settled, false);
  child.emit('close');
  await assert.rejects(ready, { message: 'owned relay invalid listener announcement (restore first; 10 stderr bytes)' });
});

test('an incomplete listener line times out at 3s and waits for close, without a retry', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const child = listenerChild();
  let settled = false;
  const ready = waitForRelayListener(child, 'register second').finally(() => { settled = true; });
  child.stdout.emit('data', Buffer.from(listenerPrefix + '12345'));
  t.mock.timers.tick(2999);
  await turn();
  assert.deepEqual(child.kills, []);
  t.mock.timers.tick(1);
  await turn();
  assert.deepEqual(child.kills, ['SIGKILL']);
  assert.equal(settled, false);
  child.emit('close');
  await assert.rejects(ready, /owned relay listener deadline \(register second;/);
});

test('a spawn error waits for close without attempting to signal an absent process', async () => {
  const child = listenerChild();
  child.pid = undefined;
  const ready = waitForRelayListener(child);
  child.emit('error', Error('fixture'));
  await turn();
  assert.deepEqual(child.kills, []);
  child.emit('close');
  await assert.rejects(ready, /owned relay startup error/);
});

test('owned relay reports post-ready child and pipe errors on close without copying output', async () => {
  for (const source of ['stdout', 'stderr', 'child']) {
    const child = listenerChild();
    const ready = waitForRelayListener(child, 'restore second');
    child.stdout.write(listenerPrefix + '54321 (mock provider at /mock/v1)\n');
    const { port, closeChild } = await ready;
    assert.equal(port, 54321);
    child.stderr.write('diagnostic');
    const emitter = source === 'child' ? child : child[source];
    emitter.emit('error', Error('fixture content'));
    emitter.emit('error', Error('follow-up'));
    const closing = closeChild();
    child.emit('close', 0);
    await assert.rejects(closing, { message: 'owned relay child or pipe error (restore second; 10 stderr bytes)' });
    assert.equal(emitter.listenerCount('error'), 0);
  }
});

test('a cleanup deadline retains the original startup phase and cause, and still drains until close', async t => {
  t.mock.timers.enable({ apis: ['setTimeout'] });
  const child = listenerChild();
  const ready = waitForRelayListener(child, 'register first');
  t.mock.timers.tick(3000);
  await turn();
  assert.deepEqual(child.kills, ['SIGKILL']);
  t.mock.timers.tick(3000);
  await assert.rejects(ready, error => {
    assert.equal(error.message, 'owned relay startup cleanup (register first) deadline');
    assert.equal(error.cause.message, 'owned relay listener deadline (register first; 0 stderr bytes)');
    return true;
  });
  child.stderr.emit('error', Error('late pipe failure'));
  child.emit('close', null, 'SIGKILL');
  assert.equal(child.stderr.listenerCount('error'), 0);
  assert.deepEqual(child.kills, ['SIGKILL']);
});
