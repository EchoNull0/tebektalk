// web/typing.js: when a note is sent, how long one is shown, and the line.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const src = readFileSync(new URL("../web/typing.js", import.meta.url), "utf8");
const ctx = { window: {} };
vm.runInNewContext(src, ctx);
const { notifier, board, text, SEND_EVERY, SHOW_FOR } = ctx.window.Typing;

test("a note while writing, at most every SEND_EVERY per chat", () => {
  const sent = [];
  const n = notifier((c) => sent.push(c));
  assert.equal(n.input(1, "   ", 0), false); // nothing written yet
  assert.equal(n.input(null, "hi", 0), false); // no chat open
  assert.equal(n.input(1, "h", 0), true);
  assert.equal(n.input(1, "hi", SEND_EVERY - 1), false);
  assert.equal(n.input(2, "hi", 10), true); // another chat is its own
  assert.equal(n.input(1, "hi!", SEND_EVERY), true);
  // once sent, the next message's first key tells again
  n.sent(1);
  assert.equal(n.input(1, "n", SEND_EVERY + 1), true);
  assert.deepEqual(sent, [1, 2, 1, 1]);
  // notes must be further apart than the server's 2 s, or some are dropped
  assert.ok(SEND_EVERY > 2000 && SHOW_FOR >= 2 * SEND_EVERY);
});

test("shown until SHOW_FOR after the last note, first writer first", () => {
  const b = board();
  b.seen(1, 7, 0);
  b.seen(1, 8, 1000);
  b.seen(2, 9, 0);
  assert.deepEqual([...b.who(1, 1000)], [7, 8]);
  assert.equal(b.next(1, 1000), SHOW_FOR);
  b.seen(1, 7, 2000); // still writing: kept, and in the same place
  assert.deepEqual([...b.who(1, SHOW_FOR + 500)], [7, 8]);
  assert.deepEqual([...b.who(1, SHOW_FOR + 1000)], [7]);
  assert.equal(b.next(1, SHOW_FOR + 1000), SHOW_FOR + 2000);
  assert.deepEqual([...b.who(1, SHOW_FOR + 2000)], []);
  assert.equal(b.next(1, SHOW_FOR + 2000), null);
  // a message from them ends it at once, in that chat only
  b.seen(1, 9, 0);
  b.clear(2, 9);
  assert.deepEqual([...b.who(2, 1)], []);
  assert.deepEqual([...b.who(1, 1)], [9]);
  b.clear(5, 1); // unknown chat: nothing to do
});

test("the line", () => {
  assert.equal(text([]), "");
  assert.equal(text(["Ana"]), "Ana is typing…");
  assert.equal(text(["Ana", "Ben"]), "Ana and Ben are typing…");
  assert.equal(text(["Ana", "Ben", "Cat"]), "Ana, Ben and Cat are typing…");
  assert.equal(text(["Ana", "Ben", "Cat", "Dan", "Eve"]), "Ana, Ben and 3 others are typing…");
});
