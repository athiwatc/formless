import assert from "node:assert/strict";
import test from "node:test";
import { ackControls, controls, roomFixture } from "./test-room-state.mjs";

test("test push explains when relay delivery is not configured", async t => {
  const fixture = roomFixture();
  t.after(() => fixture.close());
  const { room, socket, storage } = fixture;
  const daemon = socket(), browser = socket();
  room.admit(daemon, "daemon", true, "", true);
  await ackControls(room, daemon);
  room.admit(browser, "client", true, "fixture");
  await ackControls(room, daemon);
  await ackControls(room, browser);
  await room.webSocketMessage(daemon, JSON.stringify({ relay: "ready", cid: browser.att.cid, g: browser.att.g }));
  await ackControls(room, daemon);
  await ackControls(room, browser);

  await room.webSocketMessage(browser, JSON.stringify({
    relay: "push_subscribe",
    errorAck: "push_error",
    sub: { endpoint: "https://fcm.googleapis.com/synthetic-token", keys: {} },
  }));
  assert.deepEqual(controls(browser).at(-1), {
    relay: "push_error",
    reason: "unconfigured",
    detail: "Push notifications are not configured on this relay.",
    operation: "subscribe",
  });
  await ackControls(room, browser);
  assert.equal((await storage.list({ prefix: "push:" })).size, 0);

  const id = "00000000-0000-4000-8000-000000000000";
  await room.webSocketMessage(browser, JSON.stringify({ relay: "push_test", id }));
  assert.deepEqual(controls(browser).at(-1), {
    relay: "push_test_result",
    id,
    state: "off",
    reason: "Push notifications are not configured on this relay.",
  });
});
