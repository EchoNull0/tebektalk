// web/captions.js: what is taken from a peer, and when captions are offered.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const src = readFileSync(new URL("../web/captions.js", import.meta.url), "utf8");

function load(window = {}) {
  const ctx = { window, console, setTimeout, clearTimeout };
  vm.runInNewContext(src, ctx);
  return ctx.window.Captions;
}

test("a peer's caption is cut, cleaned, and checked", () => {
  const { clean } = load();
  assert.deepEqual({ ...clean({ seq: 3, text: " 안녕하세요\n", fin: true }) }, { seq: 3, text: "안녕하세요", fin: true });
  assert.equal(clean({ text: "x".repeat(1000) }).text.length, 300);
  assert.equal(clean({ seq: -1, text: "a", fin: "yes" }).seq, 0);
  assert.equal(clean({ seq: -1, text: "a", fin: "yes" }).fin, false);
  for (const bad of [null, 1, "text", {}, { text: 5 }]) assert.equal(clean(bad), null);
});

test("no captions where the browser cannot keep the voice on the device", async () => {
  // No recogniser at all.
  assert.equal(await load().availability("ko-KR"), "unavailable");
  // A recogniser without processLocally (it would send the voice away).
  function Old() {}
  Old.available = async () => "available";
  assert.equal(await load({ webkitSpeechRecognition: Old }).availability("ko-KR"), "unavailable");
  // One that can, and is asked to.
  let asked;
  function New() {}
  New.prototype.processLocally = false;
  New.available = async (o) => { asked = o; return "downloadable"; };
  assert.equal(await load({ SpeechRecognition: New }).availability("ko-KR"), "downloadable");
  assert.deepEqual(JSON.parse(JSON.stringify(asked)), { langs: ["ko-KR"], processLocally: true });
  // available() failing counts as no.
  New.available = async () => { throw new Error("no"); };
  assert.equal(await load({ SpeechRecognition: New }).availability("ko-KR"), "unavailable");
});
