// web/thumb.js: when a preview is made and its size.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const src = readFileSync(new URL("../web/thumb.js", import.meta.url), "utf8");
const ctx = { window: {} };
vm.runInNewContext(src, ctx);
const { fit, wanted, make, MAX } = ctx.window.Thumb;

test("scaled down to fit 640×480, keeping the shape, never up", () => {
  assert.deepEqual([...fit(4000, 3000)], [640, 480]);
  assert.deepEqual([...fit(3000, 4000)], [360, 480]);
  assert.deepEqual([...fit(1920, 1080)], [640, 360]);
  assert.deepEqual([...fit(10000, 10)], [640, 1]);
  assert.deepEqual([...fit(300, 200)], [300, 200]);
});

test("only large PNG, JPEG and WebP pictures get one", () => {
  assert.equal(wanted("image/jpeg", 2_000_000, 4000, 3000), true);
  assert.equal(wanted("image/png", MAX + 1, 400, 300), true, "small but heavy");
  assert.equal(wanted("image/webp", 50_000, 641, 100), true);
  assert.equal(wanted("image/jpeg", 50_000, 640, 480), false, "already small");
  assert.equal(wanted("image/gif", 5_000_000, 4000, 3000), false, "animation kept");
  assert.equal(wanted("image/svg+xml", 5_000_000, 4000, 3000), false);
});

test("nothing for other types, even without a canvas", async () => {
  assert.equal(await make({ type: "text/plain", size: 9 }), null);
  assert.equal(await make({ type: "image/jpeg", size: 9 }), null, "no createImageBitmap");
});
