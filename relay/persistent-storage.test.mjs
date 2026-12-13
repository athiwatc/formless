import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { PersistentStorage } from "./persistent-storage.mjs";

function temporaryDatabase(t) {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-storage-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  return join(directory, "room.sqlite");
}

const subscription = name => ({
  endpoint: `https://fcm.googleapis.com/fixture/${name}`,
  keys: { p256dh: "synthetic-public-key", auth: "synthetic-auth-key" },
});

test("persists synthetic subscriptions across a local storage restart", async t => {
  const database = temporaryDatabase(t);
  const expected = subscription("device-one");
  let storage = new PersistentStorage(() => {}, database);
  await storage.put("push:device-one", expected);
  storage.close();

  storage = new PersistentStorage(() => {}, database);
  t.after(() => storage.close());
  assert.deepEqual(await storage.get("push:device-one"), expected);
  assert.deepEqual(await storage.list({ prefix: "push:" }), new Map([["push:device-one", expected]]));
});

test("serializes persistent transactions with ordinary writes and rolls back failed work", async t => {
  const storage = new PersistentStorage(() => {}, temporaryDatabase(t));
  t.after(() => storage.close());
  await storage.put("push:old", subscription("old"));

  let release;
  const gate = new Promise(resolve => { release = resolve; });
  const transaction = storage.transaction(async tx => {
    await tx.put("push:new", subscription("new"));
    await gate;
    await tx.delete("push:old");
  });
  const concurrentDelete = storage.delete("push:old");
  release();
  await Promise.all([transaction, concurrentDelete]);
  assert.equal((await storage.list({ prefix: "push:" })).has("push:old"), false);
  assert.equal((await storage.list({ prefix: "push:" })).has("push:new"), true);

  await assert.rejects(storage.transaction(async tx => {
    await tx.put("push:rolled-back", subscription("rolled-back"));
    throw new Error("fixture rollback");
  }), /fixture rollback/);
  await storage.put("push:ordinary", subscription("ordinary"));
  assert.equal((await storage.list({ prefix: "push:" })).has("push:rolled-back"), false);
  assert.equal((await storage.list({ prefix: "push:" })).has("push:ordinary"), true);
});

test("restores and clears an inherited alarm across a storage restart", async t => {
  const database = temporaryDatabase(t);
  let fired = 0;
  let storage = new PersistentStorage(() => { fired++; }, database);
  const alarmAt = Date.now() + 80;
  await storage.setAlarm(alarmAt);
  await storage.close();

  storage = new PersistentStorage(() => { fired++; }, database);
  t.after(async () => storage.close());
  assert.equal(storage.getAlarm(), alarmAt);
  await new Promise(resolve => setTimeout(resolve, 160));
  assert.equal(fired, 1);
  await storage.close();

  storage = new PersistentStorage(() => { fired++; }, database);
  assert.equal(storage.getAlarm(), null);
  await storage.close();
});

test("waits for queued storage mutations before closing SQLite", async t => {
  const database = temporaryDatabase(t);
  const expected = subscription("closing");
  const storage = new PersistentStorage(() => {}, database);
  let release;
  let started;
  const gate = new Promise(resolve => { release = resolve; });
  const entered = new Promise(resolve => { started = resolve; });
  const write = storage.transaction(async tx => {
    await tx.put("push:closing", expected);
    started();
    await gate;
  });
  await entered;
  const closing = storage.close();
  release();
  await write;
  await closing;

  const reopened = new PersistentStorage(() => {}, database);
  t.after(async () => reopened.close());
  assert.deepEqual(await reopened.get("push:closing"), expected);
});
