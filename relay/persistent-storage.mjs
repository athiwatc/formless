import { closeSync, constants, fstatSync, lstatSync, mkdirSync, mkdtempSync, openSync, readSync, realpathSync, rmSync, unlinkSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { basename, dirname, isAbsolute, join, parse, sep } from "node:path";
import { DevStorage } from "./dev-storage.mjs";
import { RoomBudget } from "./room-budget.mjs";

function canonicalDirectory(directory) {
  const absolute = isAbsolute(directory) ? directory : process.cwd() + sep + directory;
  const { root } = parse(absolute);
  const components = absolute.slice(root.length).split(sep === "\\" ? /[\\/]+/ : /\/+/);
  let canonical = root;
  for (const component of components) {
    if (!component || component === ".") continue;
    canonical = component === ".."
      ? dirname(canonical)
      : realpathSync(join(canonical, component));
  }
  return canonical;
}

export function checkPersistentDatabase(database) {
  if (database === ":memory:") return database;
  const parent = dirname(database);
  mkdirSync(parent, { recursive: true });
  const canonicalParent = canonicalDirectory(parent);
  const canonicalDatabase = join(canonicalParent, basename(database));
  const probeDirectory = mkdtempSync(join(canonicalParent, ".formless-relay-storage-"));
  let probe;
  try {
    probe = new DatabaseSync(join(probeDirectory, "probe.sqlite"));
    probe.exec("CREATE TABLE relay_storage_probe (id INTEGER PRIMARY KEY)");
    probe.prepare("INSERT INTO relay_storage_probe DEFAULT VALUES").run();
  } finally {
    try {
      probe?.close();
    } finally {
      rmSync(probeDirectory, { recursive: true, force: true });
    }
  }
  return canonicalDatabase;
}

// Names are only candidates, not ownership. The v1 format is explicitly
// marked, bound to its room filename and limited to this adapter's schema.
// All inspection is read-only, on a dedicated volume with one writer.
const APPLICATION_ID = 0x46524c59; // FRLY
const FORMAT = 1;
const statOptions = { bigint: true, throwIfNoEntry: false };
const ambiguous = () => { throw new Error("unrecognized or ambiguous relay room database"); };
function checkFile(path) {
  for (const suffix of ["-wal", "-shm", "-journal"]) {
    if (lstatSync(path + suffix, statOptions)) ambiguous();
  }
  const file = lstatSync(path, statOptions);
  if (file && (!file.isFile() || file.nlink !== 1n || !(file.mode & 0o444n) || !(file.mode & 0o222n))) ambiguous();
  return file;
}
function sameFile(a, b) {
  return a && b && a.dev === b.dev && a.ino === b.ino;
}
function budgetFor(db) {
  return new RoomBudget({ exec: (query, ...args) => db.prepare(query).all(...args) });
}
function initialize(db, path) {
  db.exec("BEGIN IMMEDIATE");
  try {
    db.exec("PRAGMA application_id=" + APPLICATION_ID + "; PRAGMA user_version=" + FORMAT);
    db.exec("CREATE TABLE relay_room_owner (id INTEGER PRIMARY KEY CHECK(id=1), filename TEXT NOT NULL)");
    db.prepare("INSERT INTO relay_room_owner VALUES(1, ?)").run(basename(path));
    db.exec("CREATE TABLE relay_persistent_kv (key TEXT PRIMARY KEY, value TEXT NOT NULL)");
    db.exec("CREATE TABLE relay_persistent_alarm (id INTEGER PRIMARY KEY CHECK(id=1), alarm_at INTEGER NOT NULL)");
    budgetFor(db);
    db.exec("COMMIT");
  } catch (error) {
    db.exec("ROLLBACK");
    throw error;
  }
}
function schema(db) {
  return JSON.stringify(db.prepare("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name").all());
}
let knownSchema;
function expectedSchema() {
  if (!knownSchema) {
    const template = new DatabaseSync(":memory:");
    try {
      initialize(template, ":memory:");
      knownSchema = schema(template);
    } finally { template.close(); }
  }
  return knownSchema;
}
export function checkRoomHeader(path, file = lstatSync(path, statOptions)) {
  if (!file?.isFile() || file.nlink !== 1n) ambiguous();
  // Even a read-only SQLite open can create WAL sidecars. Reject WAL mode,
  // unmarked files and unknown versions first, without opening SQLite.
  const fd = openSync(path, constants.O_RDONLY | (constants.O_NOFOLLOW ?? 0));
  try {
    const header = Buffer.alloc(72);
    if (!sameFile(file, fstatSync(fd, statOptions)) || readSync(fd, header) !== header.length ||
        header.toString("latin1", 0, 16) !== "SQLite format 3\0" ||
        header[18] !== 1 || header[19] !== 1 ||
        header.readUInt32BE(60) !== FORMAT || header.readUInt32BE(68) !== APPLICATION_ID) ambiguous();
  } finally { closeSync(fd); }
}
function inspectRoom(path, inspect) {
  const file = checkFile(path);
  if (!file) return undefined;
  checkRoomHeader(path, file);
  const db = new DatabaseSync(path, { readOnly: true });
  try {
    if (schema(db) !== expectedSchema() ||
        db.prepare("SELECT filename FROM relay_room_owner WHERE id=1").get()?.filename !== basename(path) ||
        db.prepare("PRAGMA quick_check(1)").get()?.quick_check !== "ok") ambiguous();
    return inspect(db, file);
  } finally { db.close(); }
}
function prepareDatabase(database) {
  if (database === ":memory:") return true;
  mkdirSync(dirname(database), { recursive: true });
  if (inspectRoom(database, () => true)) return false;
  // Claim only a brand-new regular file; never initialize an existing file.
  closeSync(openSync(database, "wx", 0o600));
  return true;
}

function expiredAndEmpty(db, now) {
  if (db.prepare("SELECT 1 FROM relay_persistent_kv LIMIT 1").get()) return false;
  const alarm = db.prepare("SELECT alarm_at FROM relay_persistent_alarm WHERE id=1").get();
  if (alarm && (!Number.isSafeInteger(alarm.alarm_at) || alarm.alarm_at < 0 || alarm.alarm_at > now)) return false;
  const row = db.prepare("SELECT state FROM relay_transport_state WHERE id=1").get();
  if (!row) return true;
  // RoomBudget both initializes schema and persists reconciliation. Run it
  // on a private copy so inspection never writes through to the candidate.
  const copy = new DatabaseSync(":memory:");
  try {
    budgetFor(copy);
    copy.prepare("INSERT INTO relay_transport_state VALUES(1, ?)").run(row.state);
    const budget = budgetFor(copy);
    if (budget.deadlines(now).next !== null) return false;
    budget.reconcile(new Set(), now);
    const ledger = budget.describe(now);
    return !ledger.natives.length && !ledger.peers.length;
  } finally { copy.close(); }
}

export function reclaimRoomDatabase(path, now, original) {
  try {
    const file = inspectRoom(path, (db, stat) => expiredAndEmpty(db, now) && stat);
    if (!file || (original && !sameFile(file, original))) return false;
    const current = checkFile(path);
    if (!sameFile(file, current) || current.mtimeNs !== file.mtimeNs ||
        current.ctimeNs !== file.ctimeNs || current.size !== file.size) return false;
    unlinkSync(path); // SQLite manages its own sidecars; never unlink them.
    return true;
  } catch { return false; }
}

function copy(value) {
  if (value === undefined) return undefined;
  return JSON.parse(JSON.stringify(value));
}

function entries(data, prefix, limit) {
  return new Map([...data]
    .filter(([key]) => key.startsWith(prefix))
    .sort(([a], [b]) => a < b ? -1 : a > b ? 1 : 0)
    .slice(0, limit)
    .map(([key, value]) => [key, copy(value)]));
}

export class PersistentStorage extends DevStorage {
  constructor(onAlarm = () => {}, database = ":memory:") {
    const fresh = prepareDatabase(database);
    super(onAlarm, database);
    try {
      this.#restore(database, fresh);
    } catch (error) {
      // No storage instance reaches the caller on constructor failure.
      super.close();
      throw error;
    }
  }

  #restore(database, fresh) {
    if (fresh) initialize(this.database, database);
    this.file = database === ":memory:" ? undefined : checkFile(database);
    this.onMutation = () => {};
    this.insert = this.database.prepare("INSERT INTO relay_persistent_kv (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value=excluded.value");
    for (const row of this.database.prepare("SELECT key, value FROM relay_persistent_kv ORDER BY key").all()) {
      this.data.set(row.key, JSON.parse(row.value));
    }
    this.mutationTail = Promise.resolve();
    this.closing = false;
    this.closePromise = null;
    const alarm = this.database.prepare("SELECT alarm_at FROM relay_persistent_alarm WHERE id=1").get();
    if (alarm && (!Number.isSafeInteger(alarm.alarm_at) || alarm.alarm_at < 0)) ambiguous();
    const alarmCallback = this.onAlarm;
    this.onAlarm = async () => {
      await this.deleteAlarm();
      return alarmCallback();
    };
    if (alarm) super.setAlarm(alarm.alarm_at);
  }

  serializeMutation(callback) {
    if (this.closing) return Promise.reject(new Error("relay storage is closed"));
    const pending = this.mutationTail.then(callback);
    this.mutationTail = pending.catch(() => {});
    return pending;
  }

  async get(key) {
    return copy(this.data.get(key));
  }

  async list({ prefix, limit = Infinity }) {
    return entries(this.data, prefix, limit);
  }

  async put(key, value) {
    const serialized = JSON.stringify(value);
    if (serialized === undefined) throw new TypeError("relay storage values must be JSON serializable");
    const stored = JSON.parse(serialized);
    return this.serializeMutation(() => {
      this.insert.run(key, serialized);
      this.data.set(key, stored);
      this.onMutation();
    });
  }

  async delete(key) {
    return this.serializeMutation(() => {
      this.database.prepare("DELETE FROM relay_persistent_kv WHERE key=?").run(key);
      this.data.delete(key);
      this.onMutation();
    });
  }

  transaction(callback) {
    return this.serializeMutation(async () => {
      const snapshot = new Map([...this.data].map(([key, value]) => [key, copy(value)]));
      const transaction = {
        get: async key => copy(snapshot.get(key)),
        list: async ({ prefix, limit = Infinity }) => entries(snapshot, prefix, limit),
        put: async (key, value) => {
          const stored = copy(value);
          if (stored === undefined) throw new TypeError("relay storage values must be JSON serializable");
          snapshot.set(key, stored);
        },
        delete: async key => snapshot.delete(key),
      };
      const result = await callback(transaction);
      this.database.exec("BEGIN IMMEDIATE");
      try {
        this.database.exec("DELETE FROM relay_persistent_kv");
        for (const [key, value] of snapshot) {
          this.insert.run(key, JSON.stringify(value));
        }
        this.database.exec("COMMIT");
      } catch (error) {
        this.database.exec("ROLLBACK");
        throw error;
      }
      this.data.clear();
      for (const [key, value] of snapshot) this.data.set(key, value);
      this.onMutation();
      return result;
    });
  }

  setAlarm(at) {
    return this.serializeMutation(async () => {
      this.database.prepare("INSERT INTO relay_persistent_alarm (id, alarm_at) VALUES (1, ?) ON CONFLICT(id) DO UPDATE SET alarm_at=excluded.alarm_at").run(at);
      await super.setAlarm(at);
    });
  }

  deleteAlarm() {
    return this.serializeMutation(async () => {
      this.database.prepare("DELETE FROM relay_persistent_alarm WHERE id=1").run();
      await super.deleteAlarm();
    });
  }

  close() {
    if (this.closePromise) return this.closePromise;
    this.closing = true;
    super.deleteAlarm();
    this.closePromise = this.mutationTail.then(() => super.close());
    return this.closePromise;
  }
}
