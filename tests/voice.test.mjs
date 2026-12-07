// web/voice.js: which recorder type is asked for and how a clip is named.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const src = readFileSync(new URL("../web/voice.js", import.meta.url), "utf8");

function load(extra = {}) {
  const ctx = { window: {}, navigator: {}, console, ...extra };
  vm.runInNewContext(src, ctx);
  return ctx.window.Voice;
}

test("Opus in WebM first, then Safari's MP4, else the browser default", () => {
  const { pickType } = load();
  assert.equal(pickType(() => true), "audio/webm;codecs=opus");
  assert.equal(pickType((t) => t === "audio/mp4"), "audio/mp4");
  assert.equal(pickType((t) => t.startsWith("audio/ogg")), "audio/ogg;codecs=opus");
  assert.equal(pickType(() => false), "");
  assert.equal(pickType(() => { throw new Error("x"); }), "");
});

test("files are labelled with a type the server plays in place", () => {
  const { baseType } = load();
  const inline = ["audio/webm", "audio/mp4", "audio/ogg"];
  for (const t of ["audio/webm;codecs=opus", "AUDIO/WEBM", "audio/mp4; codecs=mp4a.40.2", "audio/ogg;codecs=opus"]) {
    assert.ok(inline.includes(baseType(t)), t);
  }
  assert.equal(baseType(""), "audio/webm");
  assert.equal(baseType("video/webm"), "audio/webm");
  assert.equal(baseType(undefined), "audio/webm");
});

test("a clip is named by when it was recorded, with the right extension", () => {
  const { fileName } = load();
  const d = new Date(2026, 11, 8, 9, 3, 7);
  assert.equal(fileName(d, "audio/webm;codecs=opus"), "Voice 2026-12-08 09.03.07.webm");
  assert.equal(fileName(d, "audio/mp4"), "Voice 2026-12-08 09.03.07.m4a");
  assert.equal(fileName(d, "audio/ogg"), "Voice 2026-12-08 09.03.07.ogg");
  assert.equal(fileName(d, "audio/x-unknown"), "Voice 2026-12-08 09.03.07.audio");
});

test("the timer reads minutes and seconds", () => {
  const { clock, MAX_MS } = load();
  assert.equal(clock(0), "0:00");
  assert.equal(clock(65_400), "1:05");
  assert.equal(clock(MAX_MS), "5:00");
});

test("no record button where the browser cannot record", () => {
  assert.deepEqual([...load().controls(() => {})], []);
  const v = load({ MediaRecorder: function () {}, navigator: {} });
  assert.deepEqual([...v.controls(() => {})], []);
});
