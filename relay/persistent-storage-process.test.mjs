import test from "node:test";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { b64u } from "./push.mjs";
import { deadline, deferred, endpoints, server } from "./test-bounded-wire.mjs";

const delay = milliseconds => new Promise(resolve => setTimeout(resolve, milliseconds));

test("persists valid subscriptions across Node restarts without sharing rooms", { timeout: 30000 }, async t => {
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
    const previous = browser.controls.length;
    browser.peer.send(JSON.stringify({ relay: "push_subscribe", sub: subscription }));
    await browser.waitFor(() => browser.controls.slice(previous).some(packet => packet.relay === "push_subscribed"));
  };
  const pushOnce = async (relay, expectedPath) => {
    const { daemon } = await endpoints(relay);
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

  let relay = await server({ env, allowLocalPush: true, database, roomKey: one });
  try {
    await subscribe(relay, {
      endpoint: endpoint("/push/one"),
      keys: { p256dh: publicKey, auth: b64u(crypto.getRandomValues(new Uint8Array(16))) },
    });
  } finally {
    await relay.close();
  }

  relay = await server({ env, allowLocalPush: true, database, roomKey: two });
  try {
    await subscribe(relay, {
      endpoint: endpoint("/push/two"),
      keys: { p256dh: publicKey, auth: b64u(crypto.getRandomValues(new Uint8Array(16))) },
    });
  } finally {
    await relay.close();
  }

  relay = await server({ env, allowLocalPush: true, database, roomKey: one });
  try {
    await pushOnce(relay, "/push/one");
  } finally {
    await relay.close();
  }

  relay = await server({ env, allowLocalPush: true, database, roomKey: two });
  try {
    await pushOnce(relay, "/push/two");
  } finally {
    await relay.close();
  }
});
