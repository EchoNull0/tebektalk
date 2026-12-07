// Tests for web/e2ee.js (run: node --test tests/e2ee.test.mjs). The file is
// loaded as the browser loads it, a plain script defining TalkE2EE.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

const src = readFileSync(new URL("../web/e2ee.js", import.meta.url), "utf8");
vm.runInThisContext(src, { filename: "web/e2ee.js" });
const E = globalThis.TalkE2EE;

/// The server's part: hands out a bundle with at most one one-time prekey
/// and forgets that prekey.
function fetchBundle(device) {
  const b = E.publicBundle(device);
  b.opks = b.opks.slice(0, 1);
  return b;
}

async function pair() {
  const alice = await E.newDevice(3);
  const bob = await E.newDevice(3);
  let a = await E.startSession(alice, fetchBundle(bob));
  let m;
  ({ session: a, message: m } = await E.encrypt(a, "안녕하세요"));
  const { session: b, plaintext } = await E.acceptSession(bob, m);
  assert.equal(plaintext, "안녕하세요");
  return { alice, bob, a, b };
}

async function send(s, text) {
  const r = await E.encrypt(s, text);
  return [r.session, r.message];
}
async function recv(s, m) {
  const r = await E.decrypt(s, m);
  return [r.session, r.plaintext];
}

test("messages go both ways over many ratchet steps", async () => {
  let { a, b } = await pair();
  for (let round = 0; round < 5; round++) {
    for (let i = 0; i < 3; i++) {
      let m, t;
      [a, m] = await send(a, `a${round}.${i}`);
      [b, t] = await recv(b, m);
      assert.equal(t, `a${round}.${i}`);
    }
    let m, t;
    [b, m] = await send(b, `b${round}`);
    assert.equal(m.x3dh, undefined, "the answering side never sends a start");
    [a, t] = await recv(a, m);
    assert.equal(t, `b${round}`);
    // Once answered, the start is no longer sent.
    const [, next] = await send(a, "x");
    assert.equal(next.x3dh, undefined);
  }
});

test("messages arriving out of order, also across ratchet steps", async () => {
  let { a, b } = await pair();
  const sent = [];
  for (let i = 0; i < 4; i++) {
    let m;
    [a, m] = await send(a, `first ${i}`);
    sent.push(m);
  }
  let m, t;
  [b, t] = await recv(b, sent[3]);
  assert.equal(t, "first 3");
  [b, m] = await send(b, "reply");
  [a, t] = await recv(a, m);
  const later = [];
  for (let i = 0; i < 2; i++) {
    [a, m] = await send(a, `second ${i}`);
    later.push(m);
  }
  // New chain first, then the gaps of the old one.
  [b, t] = await recv(b, later[1]);
  assert.equal(t, "second 1");
  for (const [i, msg] of [[1, sent[1]], [0, sent[0]], [2, sent[2]]]) {
    [b, t] = await recv(b, msg);
    assert.equal(t, `first ${i}`);
  }
  [b, t] = await recv(b, later[0]);
  assert.equal(t, "second 0");
  // A late message is accepted once only.
  await assert.rejects(E.decrypt(b, sent[1]));
});

test("a forged or replayed message is refused and changes nothing", async () => {
  let { a, b } = await pair();
  let m, t;
  [a, m] = await send(a, "real");
  const forged = { ...m, c: E.b64(E.unb64(m.c).map((x, i) => (i === 3 ? x ^ 1 : x))) };
  await assert.rejects(E.decrypt(b, forged), /does not decrypt/);
  const header = E.unb64(m.h);
  header[70] ^= 1; // another message number
  await assert.rejects(E.decrypt(b, { ...m, h: E.b64(header) }));
  [b, t] = await recv(b, m); // the state was not touched
  assert.equal(t, "real");
  await assert.rejects(E.decrypt(b, m), /already received|does not decrypt/);
});

test("ciphertext does not carry the text", async () => {
  let { a } = await pair();
  const [, m] = await send(a, "secret-word-12345");
  assert.ok(!JSON.stringify(m).includes("secret-word"));
  assert.ok(!atob(m.c).includes("secret-word"));
});

test("a one-time prekey works once", async () => {
  const alice = await E.newDevice(1);
  const bob = await E.newDevice(1);
  const bundle = fetchBundle(bob);
  const [, m1] = await send(await E.startSession(alice, bundle), "one");
  await E.acceptSession(bob, m1);
  const [, m2] = await send(await E.startSession(alice, bundle), "two");
  await assert.rejects(E.acceptSession(bob, m2), /already used/);
  // Without one-time prekeys left, sessions still start (signed prekey only).
  const b2 = fetchBundle(bob);
  assert.equal(b2.opks.length, 0);
  const [, m3] = await send(await E.startSession(alice, b2), "three");
  assert.equal((await E.acceptSession(bob, m3)).plaintext, "three");
});

test("keys not signed by the identity are refused", async () => {
  const alice = await E.newDevice(1);
  const bob = await E.newDevice(1);
  const mallory = await E.newDevice(1);
  const b = fetchBundle(bob);
  const m = fetchBundle(mallory);
  // Bob's identity with Mallory's signed prekey.
  await assert.rejects(E.startSession(alice, { ...b, spk: m.spk }), /signed prekey/);
  // Bob's identity key claimed by Mallory's signing key.
  await assert.rejects(E.startSession(alice, { ...b, sk: m.sk }), /identity signature/);
  // A start message claiming Alice's identity but made by Mallory.
  const [, start] = await send(await E.startSession(mallory, fetchBundle(bob)), "hi");
  const ab = E.publicBundle(alice);
  await assert.rejects(E.acceptSession(bob, { ...start, x3dh: { ...start.x3dh, ik: ab.ik } }));
  // ...even with all of Alice's public identity copied in: Mallory lacks her
  // private key, so the shared secret differs and nothing decrypts.
  const forged = { ...start.x3dh, ik: ab.ik, sk: ab.sk, ik_sig: ab.ik_sig };
  await assert.rejects(E.acceptSession(bob, { ...start, x3dh: forged }), /does not decrypt/);
});

test("safety numbers match exactly when nobody is in the middle", async () => {
  const { alice, bob, a, b } = await pair();
  const fromA = await E.safetyNumber(alice.ikPub, alice.skPub, a.theirIk, a.theirSk);
  const fromB = await E.safetyNumber(bob.ikPub, bob.skPub, b.theirIk, b.theirSk);
  assert.equal(fromA, fromB);
  assert.match(fromA, /^(\d{5} ){11}\d{5}$/);
  // The server swaps in Mallory's keys: Alice's number no longer matches Bob's.
  const mallory = await E.newDevice(1);
  const a2 = await E.startSession(alice, fetchBundle(mallory));
  const seenByAlice = await E.safetyNumber(alice.ikPub, alice.skPub, a2.theirIk, a2.theirSk);
  assert.notEqual(seenByAlice, fromB);
});

test("a huge gap is refused", async () => {
  let { a, b } = await pair();
  let m;
  for (let i = 0; i < 1002; i++) [a, m] = await send(a, "x");
  await assert.rejects(E.decrypt(b, m), /too many skipped/);
});

test("session and device survive a structured clone (IndexedDB)", async () => {
  let { alice, bob, a, b } = await pair();
  a = structuredClone(a);
  b = structuredClone(b);
  const bob2 = structuredClone(bob);
  let m, t;
  [a, m] = await send(a, "after storing");
  [b, t] = await recv(b, m);
  assert.equal(t, "after storing");
  assert.ok(bob2.ik.privateKey instanceof CryptoKey);
  assert.equal(bob2.ik.privateKey.extractable, false, "private keys stay non-extractable");
  void alice;
});
