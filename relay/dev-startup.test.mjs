import test from "node:test";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { once } from "node:events";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { server } from "./test-bounded-wire.mjs";
import worker from "./worker.js";

const script = fileURLToPath(new URL("./dev.mjs", import.meta.url));
function run(args) {
  const result = spawnSync(process.execPath, [script, ...args], { encoding: "utf8", timeout: 5000 });
  assert.ifError(result.error);
  assert.equal(result.signal, null, result.stderr);
  assert.doesNotMatch(result.stderr, /\n\s+at |Unhandled|node:events/);
  return result;
}

test("bad dev relay arguments exit 2 with usage and no stack trace", () => {
  for (const args of [
    ["--host"], ["--host="], ["--database"], ["--database="],
    ["--max-persistent-rooms"], ["--max-persistent-rooms=0"], ["--max-persistent-rooms=oops"],
    ["--allow-local-push", "--host=0.0.0.0"],
    ["--port"], ["--port=oops"], ["--port=-1"], ["--port=65536"],
    ["--port="], ["--port=1.5"], ["--port=0x10"], ["--port= "],
    ["--mock"], ["--mock-providers"], ["unexpected"],
  ]) {
    const result = run(args);
    assert.equal(result.status, 2, JSON.stringify(args));
    assert.match(result.stderr, /Usage: node relay\/dev\.mjs \[--host 127\.0\.0\.1\] \[--port 8787\] \[--database :memory:\] \[--max-persistent-rooms 1024\] \[--mock-provider\] \[--allow-local-push\]/);
    assert.equal(result.stdout, "");
  }
});

test("both port syntaxes start on an ephemeral port with the optional mock provider", { timeout: 15000 }, async t => {
  for (const args of [["--port=0"], ["--port", "0", "--mock-provider"]]) {
    const child = spawn(process.execPath, [script, ...args], { stdio: ["ignore", "pipe", "pipe"] });
    let errors = "";
    child.stderr.on("data", chunk => { errors = (errors + chunk).slice(-8192); });
    const exited = once(child, "exit");
    const cleanup = async () => {
      if (child.exitCode !== null || child.signalCode !== null) return;
      child.kill("SIGKILL");
      await exited;
    };
    t.after(cleanup);
    try {
      const output = await new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error("relay startup deadline")), 4000);
        let text = "";
        child.stdout.on("data", chunk => {
          text = (text + chunk).slice(-8192);
          if (/relay on http:\/\/127\.0\.0\.1:\d+/.test(text)) { clearTimeout(timer); resolve(text); }
        });
        child.once("error", error => { clearTimeout(timer); reject(error); });
        child.once("exit", () => { clearTimeout(timer); reject(new Error("relay exited before listening: " + errors)); });
      });
      const port = Number(output.match(/127\.0\.0\.1:(\d+)/)[1]);
      assert.ok(port > 0 && port <= 65535, output);
      assert.equal(output.includes("mock provider at /mock/v1"), args.includes("--mock-provider"));
      assert.equal(errors, "");
    } finally { await cleanup(); }
  }
});

test("an occupied port exits 1 with an actionable message and no stack trace", async t => {
  const blocker = createServer();
  t.after(() => new Promise(resolve => blocker.close(resolve)));
  blocker.listen(0, "127.0.0.1");
  await once(blocker, "listening");
  const port = blocker.address().port;
  const result = run([`--port=${port}`]);
  assert.equal(result.status, 1);
  assert.match(result.stderr, new RegExp(`port ${port} is already in use; pass --port <other>`));
});

test("unavailable persistent storage fails before the relay can report healthy", () => {
  const directory = mkdtempSync(join(tmpdir(), "formless-relay-storage-unavailable-"));
  try {
    const blockedParent = join(directory, "not-a-directory");
    writeFileSync(blockedParent, "fixture");
    const result = run(["--port=0", "--database", join(blockedParent, "relay.sqlite")]);
    assert.equal(result.status, 1);
    assert.equal(result.stdout, "");
    assert.match(result.stderr, /persistent storage unavailable:/);
    assert.doesNotMatch(result.stderr, /\n\s+at |Unhandled|node:events/);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test("production Node relay keeps the Worker health contract and page policy", async t => {
  const relay = await server({ env: {
    NODE_ENV: "production", VAPID_PUBLIC_KEY: "", VAPID_PRIVATE_JWK: "",
  } });
  t.after(() => relay.close());
  const origin = new URL(relay.base.replace(/^ws:/, "http:")).origin;
  const health = await fetch(origin + "/health");
  const workerHealth = await worker.fetch(new Request("https://relay.example.invalid/health"), {});
  assert.equal(health.status, 200);
  const report = await health.json();
  assert.equal(report.push, "off");
  assert.deepEqual(report, await workerHealth.json());
  assert.equal((await fetch(origin + "/push/key")).status, 404);
  const page = await fetch(origin + "/");
  assert.equal(page.status, 200);
  assert.equal(page.headers.get("content-security-policy"), workerHealth.headers.get("content-security-policy"));
  assert.match(page.headers.get("content-security-policy"), /connect-src 'self';/);
  const build = page.headers.get("x-formless-build-id");
  assert.match(build, /^[a-f0-9]{64}$/);
  assert.ok((await page.text()).includes("app.js?v=" + build));
});
