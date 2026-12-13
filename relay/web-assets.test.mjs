import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { mkdtemp, mkdir, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import worker, { WEB_ASSETS } from "./worker.js";
import { webAssetsRevision } from "./dev.mjs";

const sourceAssets = new Map([
  ["/", readFileSync(new URL("./web/index.html", import.meta.url))],
  ["/app.js", readFileSync(new URL("./web/app.js", import.meta.url))],
  ["/locale-policy.js", readFileSync(new URL("./web/locale-policy.js", import.meta.url))],
  ["/transport.mjs", readFileSync(new URL("./web/transport.mjs", import.meta.url))],
  ["/app.css", readFileSync(new URL("./web/app.css", import.meta.url))],
  ["/vendor/mermaid.min.js", readFileSync(new URL("./web/vendor/mermaid.min.js", import.meta.url))],
  ["/sw.js", readFileSync(new URL("./web/sw.js", import.meta.url))],
  ["/manifest.webmanifest", readFileSync(new URL("./web/manifest.webmanifest", import.meta.url))],
  ["/icon-192.png", readFileSync(new URL("./web/icon-192.png", import.meta.url))],
  ["/icon-512.png", readFileSync(new URL("./web/icon-512.png", import.meta.url))],
  ["/icon-maskable-192.png", readFileSync(new URL("./web/icon-maskable-192.png", import.meta.url))],
  ["/icon-maskable-512.png", readFileSync(new URL("./web/icon-maskable-512.png", import.meta.url))],
]);

function assets(overrides = {}) {
  const files = new Map(sourceAssets);
  for (const [path, body] of Object.entries(overrides)) files.set(path, body);
  let fetchCount = 0;
  return {
    files,
    get fetchCount() { return fetchCount; },
    async fetch(request) {
      fetchCount++;
      const path = new URL(request.url).pathname;
      const body = files.get(path);
      if (body == null) return new Response("not found", { status: 404 });
      return new Response(body, { headers: { "content-type": "application/octet-stream" } });
    },
  };
}

const request = (path) => new Request("https://formless.example" + path);

test("relay stamps the page and worker from a content-derived frontend build id", async () => {
  const binding = assets();
  const env = { ASSETS: binding };
  const page = await worker.fetch(request("/"), env);
  const buildId = page.headers.get("x-formless-build-id");
  assert.match(buildId, /^[a-f0-9]{64}$/);
  const html = await page.text();
  assert.match(html, new RegExp(`name="formless-build" content="${buildId}"`));
  for (const asset of ["manifest.webmanifest", "icon-192.png", "app.css", "locale-policy.js", "app.js"]) {
    assert.ok(html.includes(`${asset}?v=${buildId}`), `${asset} is pinned to the page build`);
  }
  const policy = html.indexOf('<script src="locale-policy.js?v=' + buildId + '" defer></script>');
  const app = html.indexOf('<script src="app.js?v=' + buildId + '" defer></script>');
  assert.ok(policy >= 0 && policy < app, "the money policy loads before the app");
  assert.equal(page.headers.get("cache-control"), "no-cache");

  const serviceWorker = await worker.fetch(request("/sw.js"), env);
  const serviceWorkerText = await serviceWorker.text();
  assert.match(serviceWorkerText, new RegExp(`const BUILD_ID = "${buildId}"`));
  assert.match(serviceWorkerText, /const CACHE_PREFIX = "formless-shell-"/);
  assert.match(serviceWorkerText, /const CACHE = CACHE_PREFIX \+ BUILD_ID/);
  assert.equal(serviceWorker.headers.get("x-formless-build-id"), buildId);
  assert.equal(serviceWorker.headers.get("cache-control"), "no-cache");

  for (const path of ["/app.js", "/locale-policy.js", "/transport.mjs", "/app.css", "/manifest.webmanifest", "/icon-192.png"]) {
    const asset = await worker.fetch(request(`${path}?v=${buildId}`), env);
    assert.equal(asset.status, 200, path);
    assert.equal(asset.headers.get("x-formless-build-id"), buildId);
    assert.equal(asset.headers.get("cache-control"), "public, max-age=31536000, immutable", path);
  }

  const legacyApp = await worker.fetch(request("/app.js"), env);
  assert.equal(legacyApp.status, 200);
  assert.equal(legacyApp.headers.get("cache-control"), "no-cache");
  const manifestResponse = await worker.fetch(request(`/manifest.webmanifest?v=${buildId}`), env);
  const manifest = JSON.parse(await manifestResponse.text());
  assert.equal(manifest.icons[0].src, `icon-192.png?v=${buildId}`);
  for (const shortcut of manifest.shortcuts) {
    for (const icon of shortcut.icons) {
      assert.equal(icon.src, `icon-192.png?v=${buildId}`, shortcut.name);
    }
  }

  const legacyMermaid = await worker.fetch(request("/vendor/mermaid.min.js"), env);
  assert.equal(legacyMermaid.status, 200);
  assert.equal(legacyMermaid.headers.get("cache-control"), "no-cache");

  const mermaid = await worker.fetch(request(`/vendor/mermaid.min.js?v=${buildId}`), env);
  assert.equal(mermaid.status, 200);
  assert.equal(mermaid.headers.get("cache-control"), "public, max-age=31536000, immutable");
  assert.equal(mermaid.headers.get("x-formless-build-id"), buildId);
  for (const path of ["/app.js?v=stale", "/locale-policy.js?v=stale", "/vendor/mermaid.min.js?v=stale"]) {
    const stale = await worker.fetch(request(path), env);
    assert.equal(stale.status, 404, path);
    assert.equal(stale.headers.get("cache-control"), "no-cache", path);
  }
});

test("frontend build identity changes when deployed asset contents change", async () => {
  const first = await worker.fetch(request("/"), { ASSETS: assets() });
  const firstBuild = first.headers.get("x-formless-build-id");
  const next = await worker.fetch(request("/"), { ASSETS: assets({ "/app.js": "new local fixture build" }) });
  assert.notEqual(next.headers.get("x-formless-build-id"), firstBuild);
  const policyOnly = await worker.fetch(request("/"), { ASSETS: assets({ "/locale-policy.js": "new policy" }) });
  assert.notEqual(policyOnly.headers.get("x-formless-build-id"), firstBuild);
  assert.match(await next.text(), new RegExp(`content="${next.headers.get("x-formless-build-id")}"`));
});

test("production bindings reuse their content hash between requests", async () => {
  const binding = assets();
  const env = { ASSETS: binding };
  const first = await worker.fetch(request("/"), env);
  const firstBuild = first.headers.get("x-formless-build-id");
  const afterFirst = binding.fetchCount;
  const next = await worker.fetch(request("/"), env);
  assert.equal(next.headers.get("x-formless-build-id"), firstBuild);
  assert.equal(binding.fetchCount, afterFirst + 1);
});

test("development revisions detect live file edits and reuse a hash for unchanged assets", async () => {
  const root = await mkdtemp(join(tmpdir(), "formless-web-assets-"));
  try {
    for (const path of WEB_ASSETS) {
      const file = join(root, path === "/" ? "index.html" : path.slice(1));
      await mkdir(dirname(file), { recursive: true });
      await writeFile(file, "fixture asset");
    }
    const initialRevision = await webAssetsRevision(root);
    assert.equal(await webAssetsRevision(root), initialRevision);
    await writeFile(join(root, "app.js"), "edited live asset with a new size");
    assert.notEqual(await webAssetsRevision(root), initialRevision);
  } finally {
    await rm(root, { recursive: true, force: true });
  }

  const binding = assets();
  let revision = 1;
  const env = { ASSETS: binding, WEB_ASSETS_REVISION: () => revision };
  const first = await worker.fetch(request("/"), env);
  const firstBuild = first.headers.get("x-formless-build-id");
  const afterFirst = binding.fetchCount;
  const unchanged = await worker.fetch(request("/"), env);
  assert.equal(unchanged.headers.get("x-formless-build-id"), firstBuild);
  assert.equal(binding.fetchCount, afterFirst + 1);

  binding.files.set("/app.js", Buffer.from("edited live asset"));
  revision++;
  const edited = await worker.fetch(request("/"), env);
  assert.notEqual(edited.headers.get("x-formless-build-id"), firstBuild);
  assert.equal(binding.fetchCount, afterFirst + 1 + WEB_ASSETS.length + 1);
});
