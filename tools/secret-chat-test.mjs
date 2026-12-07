// Secret chats end to end: the real server binary, two people, each with a
// device made by web/e2ee.js (the browser code, here under Node's
// WebCrypto). Checks that messages arrive and decrypt, and that the server
// never holds the text: not in its database, not in what it hands out.
//
// usage: node tools/secret-chat-test.mjs PATH-TO-TEBEKTALK WORKDIR
import { readFileSync, rmSync, mkdirSync, readdirSync } from "node:fs";
import { spawn, spawnSync } from "node:child_process";
import vm from "node:vm";
import path from "node:path";

const [bin, work] = process.argv.slice(2);
vm.runInThisContext(readFileSync(new URL("../web/e2ee.js", import.meta.url), "utf8"));
const E = globalThis.TalkE2EE;
const PORT = 18795;
const BASE = `http://127.0.0.1:${PORT}`;
const SECRET = "이건-서버가-몰라야-하는-문장-7f3a";
let failed = 0;
function check(name, ok, detail = "") {
  console.log((ok ? "ok   " : "FAIL ") + name + (ok ? "" : `  [${detail}]`));
  if (!ok) failed++;
}

rmSync(work, { recursive: true, force: true });
mkdirSync(work, { recursive: true });
for (const name of ["ana", "ben", "eve"]) {
  const r = spawnSync(bin, ["user", "add", name, "--data", work], { input: "password-123\n" });
  if (r.status !== 0) throw new Error(r.stderr.toString());
}
const srv = spawn(bin, ["serve", "--data", work, "--listen", `127.0.0.1:${PORT}`, "--no-push"], {
  stdio: ["ignore", "inherit", "inherit"],
});
try {
  for (let i = 0; ; i++) {
    try {
      await fetch(BASE + "/");
      break;
    } catch {
      if (i > 100) throw new Error("server did not come up");
      await new Promise((r) => setTimeout(r, 100));
    }
  }

  async function login(name) {
    const r = await fetch(BASE + "/api/login", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name, password: "password-123" }),
    });
    const v = await r.json();
    const call = async (method, p, body) => {
      const r = await fetch(BASE + p, {
        method,
        headers: { authorization: "Bearer " + v.token, "content-type": "application/json" },
        body: body === undefined ? undefined : JSON.stringify(body),
      });
      return { status: r.status, body: await r.json().catch(() => null) };
    };
    return { id: v.user.id, call };
  }
  const ana = await login("ana");
  const ben = await login("ben");
  const eve = await login("eve");

  // Each registers a device (public keys only).
  const anaDev = await E.newDevice(5);
  const benDev = await E.newDevice(5);
  const reg = async (who, dev, label) => {
    const r = await who.call("POST", "/api/secret/devices", { label, ...E.publicBundle(dev) });
    return r;
  };
  const ra = await reg(ana, anaDev, "ana laptop");
  const rb = await reg(ben, benDev, "ben phone");
  check("devices register", ra.status === 201 && rb.status === 201, JSON.stringify([ra, rb]));
  check("one-time prekeys stored", rb.body.prekeys === 5, JSON.stringify(rb.body));
  const forged = { ...E.publicBundle(benDev), sk: E.publicBundle(anaDev).sk };
  check("a bundle whose signatures do not verify is refused", (await ana.call("POST", "/api/secret/devices", forged)).status === 400);

  // Ana finds Ben's device and starts a chat.
  const list = await ana.call("GET", `/api/secret/users/${ben.id}/devices`);
  check("ben's device is listed", list.body.devices.length === 1 && list.body.devices[0].id === rb.body.id);
  const start = await ana.call("POST", "/api/secret/chats", { device_id: ra.body.id, peer_device: rb.body.id });
  check("chat starts with a bundle holding one prekey", start.status === 201 && start.body.bundle.opks.length === 1, JSON.stringify(start));
  const chat = start.body.chat.id;
  let a = await E.startSession(anaDev, start.body.bundle);
  const left = (await ben.call("GET", "/api/secret")).body.devices[0].prekeys;
  check("the handed-out prekey is gone from the server", left === 4, String(left));

  // Ana sends three messages; Ben fetches, decrypts, acknowledges.
  for (const t of [SECRET, "둘째", "셋째"]) {
    let m;
    ({ session: a, message: m } = await E.encrypt(a, t));
    const r = await ana.call("POST", `/api/secret/chats/${chat}/messages`, { from_device: ra.body.id, data: m });
    check("send " + t.slice(0, 4), r.status === 201, JSON.stringify(r));
  }
  check("eve cannot send into the chat", (await eve.call("POST", `/api/secret/chats/${chat}/messages`, { from_device: ra.body.id, data: { v: 1 } })).status === 404);
  check("eve cannot read ben's inbox", (await eve.call("GET", `/api/secret/inbox?device=${rb.body.id}`)).status === 404);

  const inbox = await ben.call("GET", `/api/secret/inbox?device=${rb.body.id}`);
  check("three messages wait for ben", inbox.body.messages.length === 3);
  check("what the server hands out has no text", !JSON.stringify(inbox.body).includes("서버가"));
  let b = null;
  const got = [];
  for (const msg of inbox.body.messages) {
    if (!b) ({ session: b, plaintext: got[got.length] } = await E.acceptSession(benDev, msg.data));
    else ({ session: b, plaintext: got[got.length] } = await E.decrypt(b, msg.data));
  }
  check("ben reads them", JSON.stringify(got) === JSON.stringify([SECRET, "둘째", "셋째"]), JSON.stringify(got));

  // The database file holds no plaintext (WAL and all). Control: an
  // ordinary channel message is found by the same check.
  const PLAIN = "평범한-채널-메시지-91c2";
  const ch = await ana.call("POST", "/api/channels", { name: "general" });
  await ana.call("POST", "/api/messages", { channel_id: ch.body.id, body: PLAIN });
  const dbText = () =>
    readdirSync(work)
      .filter((f) => f.startsWith("tebektalk.db"))
      .map((f) => readFileSync(path.join(work, f)).toString("latin1"))
      .join("");
  const latin = (t) => Buffer.from(t, "utf8").toString("latin1");
  const raw = dbText();
  check("control: an ordinary message is in the database", raw.includes(latin(PLAIN)));
  check("the database never contains the secret text", !raw.includes(latin(SECRET)));

  const ack = await ben.call("POST", "/api/secret/inbox/ack", { device: rb.body.id, upto: inbox.body.messages[2].id });
  check("acknowledged messages are deleted", ack.body.removed === 3 && (await ben.call("GET", `/api/secret/inbox?device=${rb.body.id}`)).body.messages.length === 0);

  // Ben answers.
  let m;
  ({ session: b, message: m } = await E.encrypt(b, "답장"));
  await ben.call("POST", `/api/secret/chats/${chat}/messages`, { from_device: rb.body.id, data: m });
  const back = await ana.call("GET", `/api/secret/inbox?device=${ra.body.id}`);
  ({ session: a } = await E.decrypt(a, back.body.messages[0].data).then((r) => (check("ana reads the answer", r.plaintext === "답장"), r)));

  // Safety numbers agree.
  const na = await E.safetyNumber(anaDev.ikPub, anaDev.skPub, a.theirIk, a.theirSk);
  const nb = await E.safetyNumber(benDev.ikPub, benDev.skPub, b.theirIk, b.theirSk);
  check("safety numbers agree", na === nb);

  // Search never finds secret chats.
  const s = await ana.call("GET", "/api/search?q=" + encodeURIComponent("둘째"));
  check("search does not see secret chats", s.status === 200 && s.body.results.length === 0, JSON.stringify(s.body));

  // Ending the chat stops it.
  check("ben ends the chat", (await ben.call("POST", `/api/secret/chats/${chat}/end`, {})).status === 200);
  ({ session: a, message: m } = await E.encrypt(a, "too late"));
  check("no more messages after the end", (await ana.call("POST", `/api/secret/chats/${chat}/messages`, { from_device: ra.body.id, data: m })).status === 409);

  // Removing a device takes its keys off the server.
  check("ben removes his device", (await ben.call("POST", `/api/secret/devices/${rb.body.id}/remove`, {})).status === 200);
  check("a removed device is not offered", (await ana.call("GET", `/api/secret/users/${ben.id}/devices`)).body.devices.length === 0);
} finally {
  srv.kill();
}
console.log(failed ? `${failed} failed` : "all passed");
process.exit(failed ? 1 : 0);
