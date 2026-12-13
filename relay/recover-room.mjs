// Offline recovery for an operator-identified backup of one Formless room.
// Never let SQLite open, modify or unlink the original database or journal.
import { DatabaseSync } from "node:sqlite";
import {
  chmodSync, closeSync, constants, copyFileSync, lstatSync, mkdirSync, mkdtempSync,
  openSync, readSync, rmSync,
} from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { checkRoomHeader, PersistentStorage } from "./persistent-storage.mjs";
import { RoomBudget } from "./room-budget.mjs";

async function recover(source, output) {
  const name = basename(source);
  const exists = path => lstatSync(path, { throwIfNoEntry: false });
  if (!/-[a-f0-9]{64}\.[^.]+$/.test(name) || exists(output) || exists(source + "-wal") || exists(source + "-shm")) {
    throw new Error("expected a single backed-up relay room, no WAL/SHM and a new output directory");
  }
  checkRoomHeader(source);
  const sidecar = source + "-journal";
  const journal = exists(sidecar);
  if (!journal?.isFile() || journal.nlink !== 1 || journal.size <= 512) {
    throw new Error("expected a rollback journal from the same interrupted room");
  }
  const scratch = mkdtempSync(join(dirname(output), ".formless-recovery-"));
  try {
    const work = join(scratch, name);
    for (const suffix of ["", "-journal"]) {
      copyFileSync(source + suffix, work + suffix, constants.COPYFILE_EXCL);
      chmodSync(work + suffix, 0o600);
    }
    const fd = openSync(work + "-journal", "r");
    try {
      const magic = Buffer.alloc(8);
      if (readSync(fd, magic) !== 8 || magic.toString("hex") !== "d9d505f920a163d7") {
        throw new Error("no recognizable hot rollback journal");
      }
    } finally { closeSync(fd); }

    // Let SQLite roll back the private copy. Do not move any journals into
    // the result. Validate the standalone snapshot before publishing it.
    const clean = join(scratch, "clean");
    mkdirSync(clean, { mode: 0o700 });
    const candidate = join(clean, name);
    const db = new DatabaseSync(work);
    try {
      if (db.prepare("PRAGMA integrity_check(1)").get()?.integrity_check !== "ok") {
        throw new Error("SQLite integrity check failed");
      }
      db.prepare("VACUUM INTO ?").run(candidate);
    } finally { db.close(); }
    checkRoomHeader(candidate);
    const storage = new PersistentStorage(() => {}, candidate);
    try { new RoomBudget(storage.sql); }
    finally { await storage.close(); }
    mkdirSync(output, { mode: 0o700 });
    copyFileSync(candidate, join(output, name), constants.COPYFILE_EXCL);
    chmodSync(join(output, name), 0o600);
  } finally { rmSync(scratch, { recursive: true, force: true }); }
}

if (process.argv.length !== 4) {
  console.error("Usage: node relay/recover-room.mjs BACKUP_ROOM_FILE NEW_OUTPUT_DIRECTORY");
  process.exitCode = 2;
} else {
  try {
    await recover(resolve(process.argv[2]), resolve(process.argv[3]));
    console.log("Recovered a separate room copy. Verify it before using the replacement volume.");
  } catch {
    console.error("Room recovery refused or failed. Keep the original backup and its sidecars intact.");
    process.exitCode = 1;
  }
}
