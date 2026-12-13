import test from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { createHash } from "node:crypto";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { once } from "node:events";
import { copyFileSync, existsSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, extname, join } from "node:path";
import { b64u } from "./push.mjs";
import { RoomBudget } from "./room-budget.mjs";
import { PersistentStorage, reclaimRoomDatabase } from "./persistent-storage.mjs";
import { deadline, deferred, endpoints, EndpointPeer, server } from "./test-bounded-wire.mjs";
import { LIMITS } from "./web/transport.mjs";

const delay = milliseconds => new Promise(resolve => setTimeout(resolve, milliseconds));
const roomDatabase = (database, room) => {
  const extension = extname(database);
  const stem = database.slice(0, database.length - extension.length);
  return `${stem}-${createHash("sha256").update(room).digest("hex")}${extension || ".sqlite"}`;
};
async function waitForMissing(path) {
  await deadline((async () => {
    while (existsSync(path) || existsSync(`${path}-wal`) || existsSync(`${path}-shm`)) await delay(10);
  })(), "empty room database cleanup", 5000);
}
async function createOrphanRoomDatabase(path, deadlineAt) {
  const storage = new PersistentStorage(() => {}, path);
  try {
    const budget = new RoomBudget(storage.sql);
    const now = deadlineAt - LIMITS.handshakeMs;
    const sid = "1".repeat(32);
    const generation = "2".repeat(32);
    budget.addNative({ sid, g: generation, role: "client" }, now);
    budget.addPeer(sid, null, { cid: "00000000-0000-4000-8000-000000000001", g: generation }, now);
  } finally {
    await storage.close();
  }
}

test("preserves valid subscriptions across Node restarts and room-cap cleanup", { timeout: 30000 }, async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-process-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const database = join(directory, "relay.sqlite");
  const pair = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"]);
  const publicKey = b64u(await crypto.subtle.exportKey("raw", pair.publicKey));
  const env = {
    VAPID_PUBLIC_KEY: publicKey,
    VAPID_PRIVATE_JWK: JSON.stringify(await crypto.subtle.exportKey("jwk", pair.privateKey)),
    VAPID_SUBJECT: "mailto:private-fixture@example.invalid",
    NO_PROXY: "127.0.0.1",
    no_proxy: "127.0.0.1",
  };
  const deliveries = [];
  const waiters = [];
  const service = createServer((request, response) => {
    assert.equal(request.socket.remoteAddress, "127.0.0.1");
    request.on("data", () => {});
    request.on("end", () => {
      deliveries.push(request.url);
      waiters.shift()?.resolve(request.url);
      response.writeHead(201);
      response.end();
    });
  });
  service.listen(0, "127.0.0.1");
  await once(service, "listening");
  t.after(() => new Promise(resolve => service.close(resolve)));
  const endpoint = path => "http://127.0.0.1:" + service.address().port + path;
  const subscribe = async (relay, subscription) => {
    const { browser } = await endpoints(relay);
    const room = new URL(relay.base).pathname.split("/").pop();
    assert.ok(existsSync(roomDatabase(database, room)));
    const previous = browser.controls.length;
    browser.peer.send(JSON.stringify({ relay: "push_subscribe", sub: subscription }));
    await browser.waitFor(() => browser.controls.slice(previous).some(packet => packet.relay === "push_subscribed"));
  };
  const pushOnce = async (relay, expectedPath) => {
    const received = [];
    const { daemon, browser } = await endpoints(relay, message => received.push(message));
    await deadline(browser.channels.get("browser").start("rejoined"), "rejoined room request");
    assert.deepEqual(received, ["rejoined"]);
    const before = deliveries.length;
    const delivery = deferred();
    waiters.push(delivery);
    daemon.peer.send(JSON.stringify({ relay: "push", kind: "approval" }));
    assert.equal(await deadline(delivery.promise, "synthetic push delivery", 5000), expectedPath);
    await delay(200);
    assert.deepEqual(deliveries.slice(before), [expectedPath]);
  };
  const one = Uint8Array.from({ length: 32 }, (_, i) => i);
  const two = Uint8Array.from({ length: 32 }, (_, i) => i + 1);

  // Production defaults do not opt in to fixture-only HTTP endpoints, even
  // when the surrounding process has a development variable set.
  const production = await server({ startupPhase: "production defaults", env: { ...env, NODE_ENV: "production", ALLOW_LOCAL_PUSH: "1" } });
  try {
    const { browser } = await endpoints(production);
    browser.peer.send(JSON.stringify({ relay: "push_subscribe", sub: {
      endpoint: endpoint("/push/no-opt-in"),
      keys: { p256dh: publicKey, auth: b64u(crypto.getRandomValues(new Uint8Array(16))) },
    } }));
    await browser.waitFor(() => browser.controls.some(packet =>
      packet.relay === "push_refused" && packet.reason === "invalid"));
    assert.deepEqual(deliveries, []);
  } finally { await production.close(); }

  let relay = await server({ startupPhase: "register first", env, allowLocalPush: true, database, roomKey: one, maxPersistentRooms: 2 });
  try {
    await subscribe(relay, {
      endpoint: endpoint("/push/one"),
      keys: { p256dh: publicKey, auth: b64u(crypto.getRandomValues(new Uint8Array(16))) },
    });
  } finally {
    await relay.close();
  }

  const priorRoom = roomDatabase(database, new URL(relay.base).pathname.split("/").pop());
  assert.ok(existsSync(priorRoom));
  assert.ok(!existsSync(priorRoom + "-journal"), "orderly shutdown left a rollback journal");
  relay = await server({ startupPhase: "register second", env, allowLocalPush: true, database, roomKey: two, maxPersistentRooms: 2 });
  try {
    await subscribe(relay, {
      endpoint: endpoint("/push/two"),
      keys: { p256dh: publicKey, auth: b64u(crypto.getRandomValues(new Uint8Array(16))) },
    });
    await assert.rejects(relay.openRoom("e".repeat(32), "client"), /upgrade status 429/);
  } finally {
    await relay.close();
  }

  relay = await server({ startupPhase: "restore first", env, allowLocalPush: true, database, roomKey: one, maxPersistentRooms: 2 });
  try {
    await pushOnce(relay, "/push/one");
  } finally {
    await relay.close();
  }

  relay = await server({ startupPhase: "restore second", env, allowLocalPush: true, database, roomKey: two, maxPersistentRooms: 2 });
  try {
    await pushOnce(relay, "/push/two");
  } finally {
    await relay.close();
  }
});

test("bounds persistent room admission and removes empty room databases", { timeout: 15000 }, async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-room-cap-"));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const database = join(directory, "relay.sqlite");
  const relay = await server({ database, maxPersistentRooms: 1 });
  t.after(() => relay.close());
  const firstRoom = "a".repeat(32);
  const secondRoom = "b".repeat(32);
  const firstDatabase = roomDatabase(database, firstRoom);
  const secondDatabase = roomDatabase(database, secondRoom);
  const firstPeer = await relay.openRoom(firstRoom, "client");
  const firstBrowser = new EndpointPeer(firstPeer, "client");
  await firstBrowser.waitFor(() => firstBrowser.cid);
  await firstBrowser.settled();
  assert.ok(existsSync(firstDatabase));
  await assert.rejects(relay.openRoom(secondRoom, "client"), /upgrade status 429/);

  firstPeer.terminate();
  await waitForMissing(firstDatabase);
  const secondPeer = await relay.openRoom(secondRoom, "client");
  const secondBrowser = new EndpointPeer(secondPeer, "client");
  await secondBrowser.waitFor(() => secondBrowser.cid);
  await secondBrowser.settled();
  assert.ok(existsSync(secondDatabase));
  secondPeer.terminate();
  await waitForMissing(secondDatabase);
});

test("bounds orphan database sweeps during repeated rejections at a subscribed-room cap", { timeout: 30000 }, async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-room-sweep-cap-"));
  let relay;
  t.after(async () => {
    try {
      await relay?.close();
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });
  const database = join(directory, "relay.sqlite");
  const scans = join(directory, "directory-scans.txt");
  const preload = join(directory, "count-directory-scans.cjs");
  writeFileSync(preload, [
    'const fs = require("node:fs");',
    'const { syncBuiltinESMExports } = require("node:module");',
    'const readdirSync = fs.readdirSync;',
    'fs.readdirSync = function (path, ...args) {',
    '  if (path === process.env.FORMLESS_RELAY_TEST_DATABASE_DIRECTORY) {',
    '    fs.appendFileSync(process.env.FORMLESS_RELAY_TEST_SCAN_LOG, "scan\\n");',
    '  }',
    '  return Reflect.apply(readdirSync, this, [path, ...args]);',
    '};',
    'syncBuiltinESMExports();',
  ].join("\n"));
  const pair = await crypto.subtle.generateKey({ name: "ECDSA", namedCurve: "P-256" }, true, ["sign", "verify"]);
  const publicKey = b64u(await crypto.subtle.exportKey("raw", pair.publicKey));
  const env = {
    VAPID_PUBLIC_KEY: publicKey,
    VAPID_PRIVATE_JWK: JSON.stringify(await crypto.subtle.exportKey("jwk", pair.privateKey)),
    VAPID_SUBJECT: "mailto:private-fixture@example.invalid",
    // The relay resolves the storage parent before scanning. The OS temp
    // directory may be an alias (for example, /var on macOS).
    FORMLESS_RELAY_TEST_DATABASE_DIRECTORY: realpathSync(directory),
    FORMLESS_RELAY_TEST_SCAN_LOG: scans,
  };
  relay = await server({
    env,
    allowLocalPush: true,
    database,
    maxPersistentRooms: 1,
    nodeArgs: ["--require", preload],
  });
  const { browser } = await endpoints(relay);
  const previous = browser.controls.length;
  browser.peer.send(JSON.stringify({
    relay: "push_subscribe",
    sub: {
      endpoint: "http://127.0.0.1:1/push",
      keys: { p256dh: publicKey, auth: b64u(crypto.getRandomValues(new Uint8Array(16))) },
    },
  }));
  await browser.waitFor(() => browser.controls.slice(previous).some(packet => packet.relay === "push_subscribed"));
  writeFileSync(scans, "");

  const rejections = 5;
  for (let index = 1; index <= rejections; index++) {
    await assert.rejects(relay.openRoom(index.toString(16).repeat(32), "client"), /upgrade status 429/);
  }

  const scanCount = readFileSync(scans, "utf8").split(/\r?\n/).filter(Boolean).length;
  assert.equal(scanCount, rejections * 2 + 1, "only the first rejected admission should sweep the room databases");
});

test("reclaims an expired orphan room at capacity after a Node restart", { timeout: 20000 }, async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-orphan-room-"));
  let relay;
  t.after(async () => {
    try {
      await relay?.close();
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });
  const database = join(directory, "relay.sqlite");
  const orphanRoom = "c".repeat(32);
  const freshRoom = "d".repeat(32);
  const orphanDatabase = roomDatabase(database, orphanRoom);
  const firstRelay = await server({ database, maxPersistentRooms: 1 });
  const expiresAt = Date.now() + 5000;
  try {
    await createOrphanRoomDatabase(orphanDatabase, expiresAt);
  } finally {
    await firstRelay.close();
  }
  assert.ok(existsSync(orphanDatabase));

  relay = await server({ database, maxPersistentRooms: 1 });
  assert.ok(existsSync(orphanDatabase));
  await assert.rejects(relay.openRoom(freshRoom, "client"), /upgrade status 429/);
  assert.ok(existsSync(orphanDatabase), "unexpired transport state keeps its room database");

  await delay(Math.max(0, expiresAt - Date.now() + 50));
  const freshPeer = await relay.openRoom(freshRoom, "client");
  const freshBrowser = new EndpointPeer(freshPeer, "client");
  await freshBrowser.waitFor(() => freshBrowser.cid);
  await freshBrowser.settled();
  assert.equal(existsSync(orphanDatabase), false);
  assert.ok(existsSync(roomDatabase(database, freshRoom)));
});

test("a killed SQLite transaction is isolated online and recoverable from an offline copy", { timeout: 20000 }, async t => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-hot-"));
  let relay;
  t.after(async () => {
    try { await relay?.close(); }
    finally { rmSync(directory, { recursive: true, force: true }); }
  });
  const database = join(directory, "relay.sqlite");
  const room = "d".repeat(32);
  const path = roomDatabase(database, room);
  const key = "push:sentinel";
  const sub = { endpoint: "https://fixture.invalid/before", keys: { auth: "fixture" } };
  const storage = new PersistentStorage(() => {}, path);
  await storage.put(key, sub);
  await storage.close();
  const before = readFileSync(path);

  // Force dirty pages to spill, then interrupt an actual uncommitted write.
  // This child owns only the throwaway room above. No shutdown handler runs.
  const interrupted = spawnSync(process.execPath, ["--input-type=module", "-e", [
    'import { DatabaseSync } from "node:sqlite";',
    'const db = new DatabaseSync(process.argv[1]);',
    'db.exec("PRAGMA synchronous=FULL; PRAGMA cache_size=3; BEGIN IMMEDIATE; DELETE FROM relay_persistent_kv");',
    'const insert = db.prepare("INSERT INTO relay_persistent_kv VALUES (?, ?)");',
    'for (let i = 0; i < 20; i++) insert.run("uncommitted:" + i, JSON.stringify("x".repeat(16384)));',
    'process.kill(process.pid, "SIGKILL");',
  ].join("\n"), path], { timeout: 5000 });
  assert.ifError(interrupted.error);
  assert.notEqual(interrupted.status, 0);
  const journalPath = path + "-journal";
  const dirty = readFileSync(path);
  const journal = readFileSync(journalPath);
  assert.ok(!dirty.equals(before));
  assert.equal(journal.subarray(0, 8).toString("hex"), "d9d505f920a163d7");
  assert.equal(reclaimRoomDatabase(path, Date.now()), false);
  relay = await server({ database });
  await assert.rejects(relay.openRoom(room, "client"), /upgrade status 503/);
  await relay.close();
  relay = undefined;
  assert.ok(readFileSync(path).equals(dirty));
  assert.ok(readFileSync(journalPath).equals(journal));

  const recovered = join(directory, "recovered");
  const tool = fileURLToPath(new URL("./recover-room.mjs", import.meta.url));
  const restore = source => spawnSync(process.execPath, [tool, source, recovered], { encoding: "utf8", timeout: 5000 });
  const other = roomDatabase(database, "f".repeat(32));
  copyFileSync(path, other);
  copyFileSync(journalPath, other + "-journal");
  assert.notEqual(restore(other).status, 0, "the recovered owner must match the exact filename");
  assert.equal(existsSync(recovered), false);
  assert.ok(readFileSync(other).equals(dirty));
  assert.ok(readFileSync(other + "-journal").equals(journal));

  // A possible multi-database trailer is refused before SQLite gets to
  // consult a super-journal. Even a coincidental final magic must fail closed.
  const ambiguous = Buffer.concat([journal, journal.subarray(0, 8)]);
  writeFileSync(journalPath, ambiguous);
  assert.equal(restore(path).status, 1);
  assert.equal(existsSync(recovered), false);
  assert.ok(readFileSync(path).equals(dirty));
  assert.ok(readFileSync(journalPath).equals(ambiguous));
  writeFileSync(journalPath, journal);

  const restored = restore(path);
  assert.equal(restored.status, 0, restored.stderr);
  assert.notEqual(restore(path).status, 0, "an existing output directory must never be overwritten");
  assert.ok(readFileSync(path).equals(dirty));
  assert.ok(readFileSync(journalPath).equals(journal));
  const clean = new PersistentStorage(() => {}, join(recovered, basename(path)));
  try { assert.deepEqual(await clean.list({ prefix: "" }), new Map([[key, sub]])); }
  finally { await clean.close(); }
  relay = await server({ database: join(recovered, "relay.sqlite") });
  const peer = new EndpointPeer(await relay.openRoom(room, "client"), "client");
  await peer.waitFor(() => peer.cid);
});
