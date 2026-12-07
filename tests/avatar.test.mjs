// web/avatar.js: reading the face landmarker's result into what is sent.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const src = readFileSync(new URL("../web/avatar.js", import.meta.url), "utf8");
const ctx = { window: {}, S: {}, performance, console };
vm.runInNewContext(src, ctx);
const { readFace } = ctx.window.Avatar;

/// A face mesh with the few points avatar.js reads, the rest at the middle.
function mesh({ tilt = 0, nose = 0.5 } = {}) {
  const p = Array.from({ length: 478 }, () => ({ x: 0.5, y: 0.5, z: 0 }));
  const at = (i, x, y) => { p[i] = { x, y, z: 0 }; };
  // Eyes level, or the right one (picture's right) lower by `tilt`.
  at(33, 0.4, 0.4);
  at(263, 0.6, 0.4 + tilt);
  at(234, 0.3, 0.5);
  at(454, 0.7, 0.5);
  at(10, 0.5, 0.2);
  at(152, 0.5, 0.8);
  at(1, 0.3 + 0.4 * nose, 0.56);
  return p;
}
const result = (p, shapes = {}) => ({
  faceLandmarks: [p],
  faceBlendshapes: [{ categories: Object.entries(shapes).map(([categoryName, score]) => ({ categoryName, score })) }],
});

test("a level face looking ahead", () => {
  const f = readFace(result(mesh()), 640, 480);
  assert.equal(f.t, true);
  assert.equal(f.m, 0);
  assert.ok(Math.abs(f.r) < 1e-9);
  assert.ok(Math.abs(f.y) < 1e-9);
  assert.ok(Math.abs(f.p) < 1e-9);
});

test("tilt, turn, blink, open mouth and smile", () => {
  const f = readFace(result(mesh({ tilt: 0.1, nose: 0.75 }), {
    jawOpen: 0.5, eyeBlinkLeft: 0.9, eyeBlinkRight: 0.1, mouthSmileLeft: 0.6, mouthSmileRight: 0.8,
  }), 640, 480);
  // 0.1 of 480 down over 0.2 of 640 across.
  assert.ok(Math.abs(f.r - Math.atan2(48, 128)) < 1e-9);
  assert.ok(Math.abs(f.y - 0.5) < 1e-9, "nose toward the picture's right");
  assert.ok(Math.abs(f.m - 0.8) < 1e-9);
  // The person's left eye is on the picture's right.
  assert.equal(f.br, 0.9);
  assert.equal(f.bl, 0.1);
  assert.ok(Math.abs(f.s - 0.7) < 1e-9);
});

test("out of range and missing values are bounded", () => {
  const f = readFace(result(mesh({ tilt: 5, nose: 9 }), { jawOpen: 4 }), 640, 480);
  assert.equal(f.r, 0.6);
  assert.equal(f.y, 1);
  assert.equal(f.m, 1);
  assert.equal(readFace({ faceLandmarks: [] }, 640, 480), null);
  assert.equal(readFace(result(mesh()), 0, 0), null);
  assert.equal(readFace(null, 640, 480), null);
});

test("the chosen look: known looks and whole hues only", () => {
  const { clean, LOOKS } = ctx.window.Avatar;
  assert.equal(LOOKS[2], "Bear");
  const f = clean({ m: 0.2, k: 2, h: 210 });
  assert.equal(f.k, 2);
  assert.equal(f.h, 210);
  // An older client sends no look: the first look, the colour from the id.
  assert.deepEqual([clean({ m: 0 }).k, clean({ m: 0 }).h], [0, null]);
  for (const bad of [{ k: 9, h: 360 }, { k: -1, h: -5 }, { k: 1.5, h: 2.5 }, { k: "1", h: "20" }]) {
    const g = clean({ m: 0, ...bad });
    assert.deepEqual([g.k, g.h], [0, null], JSON.stringify(bad));
  }
});
