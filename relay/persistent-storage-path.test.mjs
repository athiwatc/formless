import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { extname, join, sep } from "node:path";
import { PersistentStorage } from "./persistent-storage.mjs";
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
