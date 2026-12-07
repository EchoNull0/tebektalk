// End-to-end encryption for one-to-one secret chats (Signal-style: X3DH to
// start, Double Ratchet for every message). Only WebCrypto, so the same file
// runs in browsers and in Node (tests/e2ee.test.mjs).
//
// Primitives: P-256 ECDH and ECDSA, HKDF-SHA-256, HMAC-SHA-256, AES-256-GCM.
// (X25519/Ed25519 are not yet available in every browser's WebCrypto.)
// Private keys are generated non-extractable: script can use them but never
// read them out, and they are stored as CryptoKey objects (IndexedDB).
//
// The server sees public keys and ciphertext only. It could still hand out
// someone else's keys; comparing safety numbers (safetyNumber) detects that.
"use strict";
(function (root) {
  const subtle = (root.crypto || globalThis.crypto).subtle;
  const getRandom = (n) => (root.crypto || globalThis.crypto).getRandomValues(new Uint8Array(n));
  const ECDH = { name: "ECDH", namedCurve: "P-256" };
  const ECDSA = { name: "ECDSA", namedCurve: "P-256" };
  const SIGN = { name: "ECDSA", hash: "SHA-256" };
  const VERSION = 1;
  const MAX_SKIP = 1000; // message keys kept for one chain's gap
  const MAX_SKIPPED_TOTAL = 2000; // all kept message keys of a session
  const enc = new TextEncoder();
  const dec = new TextDecoder();

  // ---- bytes ----
  function concat(...parts) {
    const n = parts.reduce((a, p) => a + p.length, 0);
    const out = new Uint8Array(n);
    let o = 0;
    for (const p of parts) {
      out.set(p, o);
      o += p.length;
    }
    return out;
  }
  function u32(n) {
    const b = new Uint8Array(4);
    new DataView(b.buffer).setUint32(0, n);
    return b;
  }
  function b64(bytes) {
    let s = "";
    for (const b of bytes) s += String.fromCharCode(b);
    return btoa(s);
  }
  function unb64(s) {
    if (typeof s !== "string") throw new Error("bad encoding");
    const bin = atob(s);
    const out = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
    return out;
  }
  function equal(a, b) {
    if (a.length !== b.length) return false;
    let d = 0;
    for (let i = 0; i < a.length; i++) d |= a[i] ^ b[i];
    return d === 0;
  }

  // ---- keys ----
  const newDh = () => subtle.generateKey(ECDH, false, ["deriveBits"]);
  const rawPub = async (key) => new Uint8Array(await subtle.exportKey("raw", key));
  const importDh = (raw) => subtle.importKey("raw", raw, ECDH, true, []);
  const importVerify = (raw) => subtle.importKey("raw", raw, ECDSA, true, ["verify"]);
  async function dh(priv, pubRaw) {
    if (!(pubRaw instanceof Uint8Array) || pubRaw.length !== 65) throw new Error("bad public key");
    const pub = await importDh(pubRaw);
    return new Uint8Array(await subtle.deriveBits({ name: "ECDH", public: pub }, priv, 256));
  }
  async function hkdf(ikm, salt, info, bytes) {
    const k = await subtle.importKey("raw", ikm, "HKDF", false, ["deriveBits"]);
    return new Uint8Array(
      await subtle.deriveBits({ name: "HKDF", hash: "SHA-256", salt, info: enc.encode(info) }, k, bytes * 8),
    );
  }
  async function hmac(key, data) {
    const k = await subtle.importKey("raw", key, { name: "HMAC", hash: "SHA-256" }, false, ["sign"]);
    return new Uint8Array(await subtle.sign("HMAC", k, data));
  }

  // What each signature covers, so one can never stand for another.
  const IK_LABEL = enc.encode("tebektalk e2ee v1 identity");
  const SPK_LABEL = enc.encode("tebektalk e2ee v1 signed prekey");

  /// A new device: identity (ECDH) and signing (ECDSA) keys, a signed prekey
  /// and `opkCount` one-time prekeys. All private keys non-extractable.
  async function newDevice(opkCount = 50) {
    const ik = await newDh();
    const sk = await subtle.generateKey(ECDSA, false, ["sign", "verify"]);
    const ikPub = await rawPub(ik.publicKey);
    const skPub = await rawPub(sk.publicKey);
    // The signing key vouches for the identity key: together they are "who".
    const ikSig = new Uint8Array(await subtle.sign(SIGN, sk.privateKey, concat(IK_LABEL, ikPub)));
    const device = { ik, sk, ikPub, skPub, ikSig, spk: null, opks: new Map(), nextOpk: 1 };
    await rotateSignedPrekey(device, 1);
    await addOneTimePrekeys(device, opkCount);
    return device;
  }

  async function rotateSignedPrekey(device, id) {
    const kp = await newDh();
    const pub = await rawPub(kp.publicKey);
    const sig = new Uint8Array(
      await subtle.sign(SIGN, device.sk.privateKey, concat(SPK_LABEL, u32(id), device.ikPub, pub)),
    );
    // The previous one stays for sessions started against it a little before.
    device.oldSpk = device.spk;
    device.spk = { id, kp, pub, sig };
  }

  async function addOneTimePrekeys(device, n) {
    const added = [];
    for (let i = 0; i < n; i++) {
      const id = device.nextOpk++;
      const kp = await newDh();
      const pub = await rawPub(kp.publicKey);
      device.opks.set(id, { kp, pub });
      added.push({ id, pub: b64(pub) });
    }
    return added;
  }

  /// What the server keeps and hands out: public keys only.
  function publicBundle(device) {
    return {
      v: VERSION,
      ik: b64(device.ikPub),
      sk: b64(device.skPub),
      ik_sig: b64(device.ikSig),
      spk: { id: device.spk.id, pub: b64(device.spk.pub), sig: b64(device.spk.sig) },
      opks: [...device.opks].map(([id, o]) => ({ id, pub: b64(o.pub) })),
    };
  }

  async function verifyIdentity(ik, sk, ikSig) {
    const key = await importVerify(sk);
    if (!(await subtle.verify(SIGN, key, ikSig, concat(IK_LABEL, ik)))) {
      throw new Error("identity signature does not verify");
    }
    return key;
  }

  /// The number both people compare (in person or over another channel):
  /// the same on both sides exactly when each has the other's real keys.
  async function safetyNumber(aIk, aSk, bIk, bSk) {
    const one = (ik, sk) => b64(concat(ik, sk));
    const [x, y] = [one(aIk, aSk), one(bIk, bSk)].sort();
    let h = enc.encode("tebektalk safety number v1|" + x + "|" + y);
    for (let i = 0; i < 5200; i++) h = new Uint8Array(await subtle.digest("SHA-512", h));
    const groups = [];
    for (let i = 0; i < 12; i++) {
      let n = 0;
      for (let j = 0; j < 5; j++) n = n * 256 + h[i * 5 + j];
      groups.push(String(n % 100000).padStart(5, "0"));
    }
    return groups.join(" ");
  }

  // ---- X3DH ----
  const ZERO32 = new Uint8Array(32);
  async function x3dhSecret(parts) {
    // 32 bytes of 0xFF first, as in X3DH, so the input never starts like a
    // plain shared secret.
    const ikm = concat(new Uint8Array(32).fill(0xff), ...parts);
    return hkdf(ikm, ZERO32, "tebektalk x3dh v1", 32);
  }
  const sessionAd = (initiatorIk, initiatorSk, responderIk, responderSk) =>
    concat(initiatorIk, initiatorSk, responderIk, responderSk);

  /// Starts a session with the owner of `bundle` (as fetched from the server,
  /// with at most one one-time prekey). Returns the session; its first
  /// messages carry the information the other side needs to join.
  async function startSession(device, bundle) {
    const ik = unb64(bundle.ik), sk = unb64(bundle.sk);
    await verifyIdentity(ik, sk, unb64(bundle.ik_sig));
    const spkPub = unb64(bundle.spk.pub);
    const key = await importVerify(sk);
    const signed = concat(SPK_LABEL, u32(bundle.spk.id), ik, spkPub);
    if (!(await subtle.verify(SIGN, key, unb64(bundle.spk.sig), signed))) {
      throw new Error("signed prekey does not verify");
    }
    const opk = bundle.opks && bundle.opks[0];
    const ek = await newDh();
    const parts = [
      await dh(device.ik.privateKey, spkPub),
      await dh(ek.privateKey, ik),
      await dh(ek.privateKey, spkPub),
    ];
    if (opk) parts.push(await dh(ek.privateKey, unb64(opk.pub)));
    const secret = await x3dhSecret(parts);
    const s = {
      v: VERSION,
      ad: sessionAd(device.ikPub, device.skPub, ik, sk),
      theirIk: ik,
      theirSk: sk,
      // Sent with every message until the other side answers.
      init: {
        ik: b64(device.ikPub),
        sk: b64(device.skPub),
        ik_sig: b64(device.ikSig),
        ek: b64(await rawPub(ek.publicKey)),
        spk: bundle.spk.id,
        opk: opk ? opk.id : null,
      },
      dhs: await newDh(),
      dhr: spkPub,
      rk: null,
      cks: null,
      ckr: null,
      ns: 0,
      nr: 0,
      pn: 0,
      skipped: new Map(),
    };
    s.dhsPub = await rawPub(s.dhs.publicKey);
    [s.rk, s.cks] = await kdfRk(secret, await dh(s.dhs.privateKey, s.dhr));
    return s;
  }

  /// Joins a session from the first message received in it. Uses up the
  /// one-time prekey named in it. Throws if the message does not decrypt, and
  /// then changes nothing.
  async function acceptSession(device, message) {
    const init = message.x3dh;
    if (!init) throw new Error("not the start of a session");
    const ik = unb64(init.ik), sk = unb64(init.sk);
    await verifyIdentity(ik, sk, unb64(init.ik_sig));
    const spk =
      device.spk && device.spk.id === init.spk ? device.spk
      : device.oldSpk && device.oldSpk.id === init.spk ? device.oldSpk
      : null;
    if (!spk) throw new Error("unknown signed prekey");
    const opk = init.opk == null ? null : device.opks.get(init.opk);
    if (init.opk != null && !opk) throw new Error("one-time prekey already used");
    const ek = unb64(init.ek);
    const parts = [
      await dh(spk.kp.privateKey, ik),
      await dh(device.ik.privateKey, ek),
      await dh(spk.kp.privateKey, ek),
    ];
    if (opk) parts.push(await dh(opk.kp.privateKey, ek));
    const secret = await x3dhSecret(parts);
    const s = {
      v: VERSION,
      ad: sessionAd(ik, sk, device.ikPub, device.skPub),
      theirIk: ik,
      theirSk: sk,
      init: null,
      dhs: spk.kp,
      dhsPub: spk.pub,
      dhr: null,
      rk: secret,
      cks: null,
      ckr: null,
      ns: 0,
      nr: 0,
      pn: 0,
      skipped: new Map(),
    };
    const { session, plaintext } = await decrypt(s, message);
    if (init.opk != null) device.opks.delete(init.opk);
    return { session, plaintext };
  }

  // ---- Double Ratchet ----
  async function kdfRk(rk, dhOut) {
    const out = await hkdf(dhOut, rk, "tebektalk ratchet v1", 64);
    return [out.slice(0, 32), out.slice(32)];
  }
  async function kdfCk(ck) {
    return [await hmac(ck, new Uint8Array([2])), await hmac(ck, new Uint8Array([1]))]; // [next chain, message key]
  }
  async function messageCipher(mk) {
    const out = await hkdf(mk, ZERO32, "tebektalk message v1", 44);
    const key = await subtle.importKey("raw", out.slice(0, 32), "AES-GCM", false, ["encrypt", "decrypt"]);
    return { key, iv: out.slice(32) };
  }
  const headerBytes = (h) => concat(new Uint8Array([VERSION]), h.dh, u32(h.pn), u32(h.n));

  function copy(s) {
    return { ...s, skipped: new Map(s.skipped) };
  }

  /// Encrypts `text` (a string). Returns the new session state and the
  /// message to send. Store the new state before sending: a message key
  /// must never encrypt two different texts (resending the same message is
  /// fine; the receiver ignores the copy).
  async function encrypt(session, text) {
    const s = copy(session);
    let mk;
    [s.cks, mk] = await kdfCk(s.cks);
    const header = { dh: s.dhsPub, pn: s.pn, n: s.ns };
    s.ns += 1;
    const hb = headerBytes(header);
    const { key, iv } = await messageCipher(mk);
    const ct = new Uint8Array(
      await subtle.encrypt({ name: "AES-GCM", iv, additionalData: concat(s.ad, hb) }, key, enc.encode(text)),
    );
    const message = { v: VERSION, h: b64(hb), c: b64(ct) };
    if (s.init) message.x3dh = s.init;
    return { session: s, message };
  }

  function parseHeader(hb) {
    if (hb.length !== 1 + 65 + 8 || hb[0] !== VERSION) throw new Error("bad header");
    const v = new DataView(hb.buffer, hb.byteOffset);
    return { dh: hb.slice(1, 66), pn: v.getUint32(66), n: v.getUint32(70) };
  }

  async function skipTo(s, until) {
    if (s.ckr == null) return;
    if (until - s.nr > MAX_SKIP) throw new Error("too many skipped messages");
    while (s.nr < until) {
      let mk;
      [s.ckr, mk] = await kdfCk(s.ckr);
      s.skipped.set(b64(s.dhr) + ":" + s.nr, mk);
      s.nr += 1;
      if (s.skipped.size > MAX_SKIPPED_TOTAL) {
        s.skipped.delete(s.skipped.keys().next().value); // oldest first
      }
    }
  }

  async function open(s, mk, hb, ct) {
    const { key, iv } = await messageCipher(mk);
    try {
      const pt = await subtle.decrypt({ name: "AES-GCM", iv, additionalData: concat(s.ad, hb) }, key, ct);
      return dec.decode(pt);
    } catch {
      throw new Error("message does not decrypt");
    }
  }

  /// Decrypts a received message. Returns the new session state and the text;
  /// on any failure throws and the given state stays as it was (a forged or
  /// replayed message changes nothing).
  async function decrypt(session, message) {
    if (!message || message.v !== VERSION) throw new Error("unknown message version");
    const hb = unb64(message.h);
    const ct = unb64(message.c);
    const h = parseHeader(hb);
    const s = copy(session);
    const id = b64(h.dh) + ":" + h.n;
    if (s.skipped.has(id)) {
      const text = await open(s, s.skipped.get(id), hb, ct);
      s.skipped.delete(id);
      return { session: s, plaintext: text };
    }
    if (!s.dhr || !equal(h.dh, s.dhr)) {
      await skipTo(s, h.pn);
      // DH ratchet step: their new key, then ours.
      s.pn = s.ns;
      s.ns = 0;
      s.nr = 0;
      s.dhr = h.dh;
      [s.rk, s.ckr] = await kdfRk(s.rk, await dh(s.dhs.privateKey, s.dhr));
      s.dhs = await newDh();
      s.dhsPub = await rawPub(s.dhs.publicKey);
      [s.rk, s.cks] = await kdfRk(s.rk, await dh(s.dhs.privateKey, s.dhr));
    }
    if (h.n < s.nr) throw new Error("message already received");
    await skipTo(s, h.n);
    let mk;
    [s.ckr, mk] = await kdfCk(s.ckr);
    s.nr += 1;
    const text = await open(s, mk, hb, ct);
    // An answer means the other side has joined: stop sending the start.
    s.init = null;
    return { session: s, plaintext: text };
  }

  const api = {
    newDevice,
    rotateSignedPrekey,
    addOneTimePrekeys,
    publicBundle,
    safetyNumber,
    startSession,
    acceptSession,
    encrypt,
    decrypt,
    b64,
    unb64,
  };
  root.TalkE2EE = api;
})(typeof window !== "undefined" ? window : globalThis);
