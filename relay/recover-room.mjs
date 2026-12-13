// Offline recovery for an operator-identified backup of one Formless room.
// Never let SQLite open, modify or unlink the original database or journal.
import { DatabaseSync } from "node:sqlite";
import {
  chmodSync, closeSync, constants, copyFileSync, fstatSync, lstatSync, mkdirSync, mkdtempSync,
  openSync, readSync, renameSync, rmSync,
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
      const size = fstatSync(fd).size;
      const magic = Buffer.from("d9d505f920a163d7", "hex");
      const tag = Buffer.alloc(magic.length);
      if (!Number.isSafeInteger(size) || size <= 512 ||
          readSync(fd, tag, 0, tag.length, 0) !== tag.length || !tag.equals(magic)) {
        throw new Error("no recognizable hot rollback journal");
      }
      // SQLite src/pager.c readSuperJournal() requires the journal magic
      // at EOF before it follows a super-journal filename. Refuse *any*
      // such trailer before opening SQLite, even if it could be coincidental.
      if (readSync(fd, tag, 0, tag.length, size - tag.length) !== tag.length || tag.equals(magic)) {
        throw new Error("only standalone single-database transactions can be recovered");
      }
    } finally { closeSync(fd); }

    // Let SQLite roll back the private copy. Do not move any journals into
    // the result. Validate the standalone snapshot before publishing it.
    const clean = join(scratch, "clean");
    mkdirSync(clean, { mode: 0o700 });
    const candidate = join(clean, name);
    const db = new DatabaseSync(work);
    try {
      db.exec("PRAGMA temp_store=MEMORY; PRAGMA trusted_schema=OFF");
      if (db.prepare("PRAGMA integrity_check(1)").get()?.integrity_check !== "ok") {
        throw new Error("SQLite integrity check failed");
      }
      db.prepare("VACUUM INTO ?").run(candidate);
    } finally { db.close(); }
    checkRoomHeader(candidate);
    const storage = new PersistentStorage(() => {}, candidate);
    try { new RoomBudget(storage.sql); }
    finally { await storage.close(); }
    // Scratch is next to output on the same volume. Publish the complete
    // validated directory in one rename, never a partially copied file.
    chmodSync(candidate, 0o600);
    if (exists(output)) throw new Error("output already exists");
    renameSync(clean, output);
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
