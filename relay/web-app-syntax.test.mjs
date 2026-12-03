import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const appUrl = new URL("./web/app.js", import.meta.url);

test("the complete browser app parses as a script", () => {
  const source = readFileSync(appUrl, "utf8");
  assert.doesNotThrow(() => new vm.Script(source, { filename: appUrl.pathname }));
});
