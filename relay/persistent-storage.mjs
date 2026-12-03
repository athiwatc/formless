import { DatabaseSync } from "node:sqlite";
import { mkdirSync, mkdtempSync, realpathSync, rmSync } from "node:fs";
import { basename, dirname, isAbsolute, join, parse, sep } from "node:path";
import { DevStorage } from "./dev-storage.mjs";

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

function prepareDatabase(database) {
  if (database !== ":memory:") mkdirSync(dirname(database), { recursive: true });
  return database;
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
    super(onAlarm, prepareDatabase(database));
    this.database.exec("CREATE TABLE IF NOT EXISTS relay_persistent_kv (key TEXT PRIMARY KEY, value TEXT NOT NULL)");
    this.database.exec("CREATE TABLE IF NOT EXISTS relay_persistent_alarm (id INTEGER PRIMARY KEY CHECK(id=1), alarm_at INTEGER NOT NULL)");
    this.onMutation = () => {};
    this.insert = this.database.prepare("INSERT INTO relay_persistent_kv (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value=excluded.value");
    for (const row of this.database.prepare("SELECT key, value FROM relay_persistent_kv ORDER BY key").all()) {
      this.data.set(row.key, JSON.parse(row.value));
    }
    this.mutationTail = Promise.resolve();
    this.closing = false;
    this.closePromise = null;
    const alarm = this.database.prepare("SELECT alarm_at FROM relay_persistent_alarm WHERE id=1").get();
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
