import assert from "node:assert/strict";
import test from "node:test";
import { DevStorage } from "./dev-storage.mjs";

function fixture(t) {
  const storage = new DevStorage();
  t.after(() => storage.close());
  return storage;
}

test("an expired-subscription deletion survives a concurrent transaction commit", async t => {
  const storage = fixture(t);
  await storage.put("push:expired", "expired");
  await storage.put("push:current", "before");

  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  const transaction = storage.transaction(async snapshot => {
    const current = await snapshot.get("push:current");
    entered.resolve();
    await release.promise;
    await snapshot.put("push:current", current + "-renewed");
  });
  await entered.promise;
  const deletion = storage.delete("push:expired");
  release.resolve();
  await Promise.all([transaction, deletion]);

  assert.equal(await storage.get("push:expired"), undefined);
  assert.equal(await storage.get("push:current"), "before-renewed");
});

test("an ordinary put waits through transaction rollback and survives it", async t => {
  const storage = fixture(t);
  await storage.put("push:existing", "kept");

  const entered = Promise.withResolvers();
  const release = Promise.withResolvers();
  const failure = new Error("synthetic transaction rollback");
  const transaction = storage.transaction(async snapshot => {
    await snapshot.put("push:tentative", "discarded");
    entered.resolve();
    await release.promise;
    throw failure;
  });
  await entered.promise;
  const put = storage.put("push:concurrent", "survives");
  const valueDuringTransaction = await storage.get("push:concurrent");
  release.resolve();
  await assert.rejects(transaction, error => error === failure);
  await put;

  assert.equal(valueDuringTransaction, undefined);
  assert.equal(await storage.get("push:tentative"), undefined);
  assert.equal(await storage.get("push:concurrent"), "survives");
  assert.equal(await storage.get("push:existing"), "kept");
});
