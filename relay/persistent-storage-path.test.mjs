import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { chmodSync, copyFileSync, existsSync, linkSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { tmpdir } from "node:os";
import { extname, join, sep } from "node:path";
import { PersistentStorage, reclaimRoomDatabase } from "./persistent-storage.mjs";
import { RoomBudget } from "./room-budget.mjs";
import { EndpointPeer, server } from "./test-bounded-wire.mjs";
import { LIMITS } from "./web/transport.mjs";

const roomDatabase = (database, room) => {
  const extension = extname(database);
  const stem = database.slice(0, database.length - extension.length);
  return stem + "-" + createHash("sha256").update(room).digest("hex") + (extension || ".sqlite");
};

async function createExpiredOrphanDatabase(path) {
  const storage = new PersistentStorage(() => {}, path);
  try {
    const budget = new RoomBudget(storage.sql);
    const now = Date.now() - LIMITS.handshakeMs - 1000;
    const sid = "1".repeat(32);
    const generation = "2".repeat(32);
    budget.addNative({ sid, g: generation, role: "client" }, now);
    budget.addPeer(sid, null, { cid: "00000000-0000-4000-8000-000000000001", g: generation }, now);
  } finally {
    await storage.close();
  }
}

test("reclaims room databases under the real parent of a symlinked database path", { timeout: 20000 }, async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-symlink-database-"));
  let relay;
  t.after(async () => {
    try {
      await relay?.close();
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });
  const realParent = join(directory, "real");
  mkdirSync(join(realParent, "child"), { recursive: true });
  const alias = join(directory, "alias");
  try {
    symlinkSync(join(realParent, "child"), alias, "dir");
  } catch (error) {
    if (["EPERM", "EACCES", "ENOTSUP", "EINVAL"].includes(error.code)) {
      t.skip("directory symlinks are not supported in this environment");
      return;
    }
    throw error;
  }

  const database = alias + sep + ".." + sep + "relay.sqlite";
  const orphanRoom = "e".repeat(32);
  const freshRoom = "f".repeat(32);
  const orphanDatabase = roomDatabase(join(realParent, "relay.sqlite"), orphanRoom);
  await createExpiredOrphanDatabase(orphanDatabase);
  assert.ok(existsSync(orphanDatabase));

  relay = await server({ database, maxPersistentRooms: 1 });
  const freshPeer = await relay.openRoom(freshRoom, "client");
  const freshBrowser = new EndpointPeer(freshPeer, "client");
  await freshBrowser.waitFor(() => freshBrowser.cid);
  await freshBrowser.settled();
  assert.equal(existsSync(orphanDatabase), false);
  assert.ok(existsSync(roomDatabase(join(realParent, "relay.sqlite"), freshRoom)));
});

test("capacity cleanup and direct joins preserve unrelated and ambiguous files", { timeout: 20000 }, async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-safe-sweep-"));
  let relay;
  t.after(async () => {
    try { await relay?.close(); }
    finally { rmSync(directory, { recursive: true, force: true }); }
  });
  const database = join(directory, "relay.sqlite");
  const room = n => n.toString(16).padStart(32, "0");
  const file = n => roomDatabase(database, room(n));
  const retained = new Map();
  const remember = path => retained.set(path, readFileSync(path));
  const seeded = async n => {
    const storage = new PersistentStorage(() => {}, file(n));
    new RoomBudget(storage.sql);
    await storage.close();
  };

  // A hash-shaped filename is not proof of ownership. A previous, unmarked
  // development layout must not be treated as a newly created empty room.
  const other = new DatabaseSync(file(1));
  other.exec("CREATE TABLE notes (value TEXT); INSERT INTO notes VALUES ('keep me')");
  other.close();
  const previous = new DatabaseSync(file(2));
  previous.exec("CREATE TABLE relay_persistent_kv (key TEXT PRIMARY KEY, value TEXT NOT NULL)");
  previous.close();
  writeFileSync(file(3), "not SQLite");
  writeFileSync(file(4), "");

  await seeded(5);
  const extended = new DatabaseSync(file(5));
  extended.exec("CREATE TABLE new_data (value TEXT); INSERT INTO new_data VALUES ('keep me too')");
  extended.close();
  await seeded(6);
  copyFileSync(file(6), file(7)); // Another room's marker does not match.
  linkSync(file(6), join(directory, "other-copy.sqlite"));
  for (const [i, suffix] of ["-wal", "-shm", "-journal"].entries()) {
    const path = file(8 + i);
    await seeded(8 + i);
    writeFileSync(path + suffix, "do not touch");
    remember(path + suffix);
  }
  const populated = new PersistentStorage(() => {}, file(11));
  await populated.put("push:fixture", { endpoint: "https://fixture.invalid" });
  await populated.close();
  const pending = new PersistentStorage(() => {}, file(12));
  await pending.setAlarm(Date.now() + 60000);
  await pending.close();
  await seeded(13);
  for (let i = 1; i <= 13; i++) remember(file(i));
  if (process.platform !== "win32") chmodSync(file(13), 0o000);

  const expendable = file(14);
  await createExpiredOrphanDatabase(expendable);
  relay = await server({ database, maxPersistentRooms: 14 });
  const joining = new EndpointPeer(await relay.openRoom(room(15), "client"), "client");
  await joining.waitFor(() => joining.cid);
  assert.equal(existsSync(expendable), false);
  for (let i = 1; i <= 10; i++) {
    await assert.rejects(relay.openRoom(room(i), "client"), /upgrade status 503/);
  }
  if (process.platform !== "win32") {
    await assert.rejects(relay.openRoom(room(13), "client"), /upgrade status 503/);
    chmodSync(file(13), 0o600);
  }
  for (const [path, bytes] of retained) {
    assert.ok(existsSync(path), path);
    assert.equal(readFileSync(path).equals(bytes), true, path);
  }
  await assert.rejects(relay.openRoom(room(16), "client"), /upgrade status 429/);
});

test("never creates a database next to orphan sidecars or follows a file symlink", async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-sidecars-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  for (const suffix of ["-wal", "-shm", "-journal"]) {
    const database = join(directory, "absent-" + suffix.slice(1) + ".sqlite");
    writeFileSync(database + suffix, "fixture");
    assert.throws(() => new PersistentStorage(() => {}, database));
    assert.equal(existsSync(database), false);
    assert.equal(readFileSync(database + suffix, "utf8"), "fixture");
  }
  if (process.platform !== "win32") {
    const target = join(directory, "target.sqlite");
    const alias = join(directory, "alias.sqlite");
    writeFileSync(target, "untouched");
    symlinkSync(target, alias, "file");
    assert.throws(() => new PersistentStorage(() => {}, alias));
    assert.equal(readFileSync(target, "utf8"), "untouched");
    const dangling = join(directory, "dangling.sqlite");
    symlinkSync(dangling, join(directory, "missing.sqlite"), "file");
    assert.throws(() => new PersistentStorage(() => {}, join(directory, "missing.sqlite")));
    assert.equal(existsSync(dangling), false);
  }
});

test("unsupported versions, WAL mode, and invalid ledgers are not reclaimed", async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-format-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  for (const [name, change] of [
    ["newer", "PRAGMA user_version=2"],
    ["unmarked", "PRAGMA application_id=0"],
    ["wal", "PRAGMA journal_mode=WAL"],
    ["invalid", "INSERT INTO relay_transport_state VALUES(1, 'malformed')"],
  ]) {
    const path = join(directory, name + ".sqlite");
    const storage = new PersistentStorage(() => {}, path);
    await storage.close();
    const db = new DatabaseSync(path);
    db.exec(change);
    db.close();
    const original = readFileSync(path);
    assert.equal(reclaimRoomDatabase(path, Date.now()), false, name);
    assert.ok(readFileSync(path).equals(original), name);
    assert.ok(!existsSync(path + "-wal") && !existsSync(path + "-shm"), name);
  }
});

test("malformed room data returns 503 and releases SQLite and alarm handles", { timeout: 15000 }, async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-failed-open-"));
  let relay;
  t.after(async () => {
    try { await relay?.close(); }
    finally { rmSync(directory, { recursive: true, force: true }); }
  });
  const database = join(directory, "relay.sqlite");
  const trace = join(directory, "handles.txt");
  const preload = join(directory, "count-handles.cjs");
  writeFileSync(preload, [
    'const sqlite = require("node:sqlite");',
    'const { basename } = require("node:path");',
    'const log = value => require("node:fs").appendFileSync(process.env.ROOM_TRACE, value);',
    'sqlite.DatabaseSync = class extends sqlite.DatabaseSync {',
    '  constructor(path, ...args) {',
    '    super(path, ...args);',
    '    this.tracked = /^relay-[a-f0-9]{64}[.]sqlite$/.test(basename(path));',
    '    if (this.tracked) log("+");',
    '  }',
    '  close() { super.close(); if (this.tracked) log("-"); }',
    '};',
    'require("node:module").syncBuiltinESMExports();',
  ].join("\n"));
  const retained = new Map();
  for (const [id, insert] of [
    ["a".repeat(32), "INSERT INTO relay_persistent_kv VALUES('push:fixture','{')"],
    ["b".repeat(32), "INSERT INTO relay_transport_state VALUES(1, 'malformed')"],
  ]) {
    const path = roomDatabase(database, id);
    const storage = new PersistentStorage(() => {}, path);
    storage.database.exec(insert);
    storage.database.exec("INSERT INTO relay_persistent_alarm VALUES(1,1)");
    await storage.close();
    retained.set(id, readFileSync(path));
  }
  relay = await server({ database, nodeArgs: ["--require", preload], env: { ROOM_TRACE: trace } });
  for (let attempt = 0; attempt < 4; attempt++) {
    for (const id of retained.keys()) {
      await assert.rejects(relay.openRoom(id, "client"), /upgrade status 503/);
    }
  }
  // The socket can deliver its 503 before the child's pending close()
  // microtask runs. A subsequent HTTP round trip is a deterministic barrier.
  const health = await fetch(new URL("/health", relay.base.replace("ws:", "http:")));
  assert.equal(health.status, 200);
  assert.equal((await health.json()).service, "formless-relay");
  const handles = readFileSync(trace, "utf8");
  assert.ok(handles.includes("+"));
  assert.equal(handles.replaceAll("-", "").length, handles.replaceAll("+", "").length, "every failed open closed its database");
  const peer = new EndpointPeer(await relay.openRoom("c".repeat(32), "client"), "client");
  await peer.waitFor(() => peer.cid);
  for (const [id, bytes] of retained) {
    assert.ok(readFileSync(roomDatabase(database, id)).equals(bytes), "failed open must not fire an inherited alarm");
  }
});
