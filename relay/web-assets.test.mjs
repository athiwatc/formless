import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import worker from "./worker.js";

const sourceAssets = new Map([
  ["/", readFileSync(new URL("./web/index.html", import.meta.url))],
  ["/app.js", readFileSync(new URL("./web/app.js", import.meta.url))],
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
  return {
    async fetch(request) {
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
  for (const asset of ["manifest.webmanifest", "icon-192.png", "app.css", "app.js"]) {
    assert.ok(html.includes(`${asset}?v=${buildId}`), `${asset} is pinned to the page build`);
  }
  assert.equal(page.headers.get("cache-control"), "no-cache");

  const serviceWorker = await worker.fetch(request("/sw.js"), env);
  const serviceWorkerText = await serviceWorker.text();
  assert.match(serviceWorkerText, new RegExp(`const BUILD_ID = "${buildId}"`));
  assert.match(serviceWorkerText, /const CACHE_PREFIX = "formless-shell-"/);
  assert.match(serviceWorkerText, /const CACHE = CACHE_PREFIX \+ BUILD_ID/);
  assert.equal(serviceWorker.headers.get("x-formless-build-id"), buildId);
  assert.equal(serviceWorker.headers.get("cache-control"), "no-cache");

  for (const path of ["/app.js", "/transport.mjs", "/app.css", "/manifest.webmanifest", "/icon-192.png"]) {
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

  const legacyMermaid = await worker.fetch(request("/vendor/mermaid.min.js"), env);
  assert.equal(legacyMermaid.status, 200);
  assert.equal(legacyMermaid.headers.get("cache-control"), "no-cache");

  const mermaid = await worker.fetch(request(`/vendor/mermaid.min.js?v=${buildId}`), env);
  assert.equal(mermaid.status, 200);
  assert.equal(mermaid.headers.get("cache-control"), "public, max-age=31536000, immutable");
  assert.equal(mermaid.headers.get("x-formless-build-id"), buildId);
  for (const path of ["/app.js?v=stale", "/vendor/mermaid.min.js?v=stale"]) {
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
  assert.match(await next.text(), new RegExp(`content="${next.headers.get("x-formless-build-id")}"`));
});
