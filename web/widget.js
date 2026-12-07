// Inquiry window shown inside the website frame. The visitor has no account:
// the server gives a token, kept in this frame's storage so the
// conversation continues when the window is opened again.
"use strict";

const $ = (id) => document.getElementById(id);
const KEY = "tebektalk-visitor-token";
const W = { token: null, me: null, channel: null, users: new Map(), list: [], seq: 0, ws: null, retry: 0, gen: 0 };

async function api(method, path, body) {
  const headers = {};
  if (W.token) headers.authorization = `Bearer ${W.token}`;
  if (body !== undefined) headers["content-type"] = "application/json";
  const r = await fetch(path, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), credentials: "omit" });
  let data = {};
  try { data = await r.json(); } catch (_) { /* empty */ }
  if (!r.ok) { const e = new Error(data.error || r.statusText); e.status = r.status; throw e; }
  return data;
}

function storeToken(t) {
  W.token = t;
  try { if (t) localStorage.setItem(KEY, t); else localStorage.removeItem(KEY); } catch (_) { /* storage blocked: lasts this visit */ }
}

async function init() {
  const cfg = await api("GET", "/api/widget/config").catch(() => ({ enabled: false }));
  if (!cfg.enabled) { $("closed").hidden = false; return; }
  $("title").textContent = cfg.title;
  document.title = cfg.title;
  $("notice").textContent = cfg.notice || "";
  try { W.token = localStorage.getItem(KEY); } catch (_) { W.token = null; }
  if (W.token && await load()) return;
  storeToken(null);
  $("intro").hidden = false;
  $("name").focus();
}

$("start").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  $("start-error").textContent = "";
  try {
    const r = await api("POST", "/api/visitor/start", { name: $("name").value });
    storeToken(r.token);
    $("intro").hidden = true;
    await load();
  } catch (e) {
    $("start-error").textContent = e.message;
  }
});

async function load() {
  W.gen++;
  if (W.ws) { W.ws.onclose = null; W.ws.close(); W.ws = null; }
  let st;
  try { st = await api("GET", "/api/state"); } catch (e) { return false; }
  W.me = st.me.id;
  W.seq = st.seq;
  W.users = new Map(st.users.map((u) => [u.id, u]));
  const ch = st.channels.find((c) => c.member);
  if (!ch) return false;
  W.channel = ch.id;
  const res = await api("GET", `/api/channels/${ch.id}/messages?limit=100`);
  W.list = res.messages.reverse();
  $("chat").hidden = false;
  render(true);
  connect();
  $("compose").focus();
  return true;
}

function connect() {
  const gen = W.gen;
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${proto}//${location.host}/api/ws?since=${W.seq}&access_token=${encodeURIComponent(W.token)}`);
  W.ws = ws;
  ws.onopen = () => { W.retry = 0; $("conn").textContent = ""; };
  ws.onmessage = (m) => {
    if (gen !== W.gen) return;
    let ev;
    try { ev = JSON.parse(m.data); } catch (_) { return; }
    if (ev.type === "resync") { load(); return; }
    if (ev.type === "signed_out") { storeToken(null); location.reload(); return; }
    if (ev.type !== "event" || ev.seq <= W.seq) return;
    W.seq = ev.seq;
    const d = ev.data;
    if (ev.kind === "user_created") W.users.set(d.id, d);
    if ((ev.kind === "message_posted" || ev.kind === "message_updated") && d.channel_id === W.channel && !d.thread_root) {
      const i = W.list.findIndex((x) => x.id === d.id);
      if (i >= 0) W.list[i] = d; else W.list.push(d);
      render(false);
    }
    if (ev.kind === "member_joined" && !W.users.has(d.user_id)) {
      api("GET", "/api/state").then((st) => { for (const u of st.users) W.users.set(u.id, u); render(false); }).catch(() => {});
    }
  };
  ws.onclose = () => {
    if (gen !== W.gen) return;
    const delay = Math.min(30000, 1000 * 2 ** W.retry) * (0.5 + Math.random() / 2);
    W.retry = Math.min(W.retry + 1, 5);
    $("conn").textContent = "다시 연결하는 중…";
    setTimeout(() => { if (gen === W.gen) connect(); }, delay);
  };
}

function item(m, cls) {
  const li = document.createElement("li");
  if (cls) li.className = cls;
  const who = document.createElement("span");
  who.className = "who";
  who.textContent = W.users.get(m.user_id)?.display_name || "";
  const body = document.createElement("span");
  body.textContent = m.deleted ? "삭제된 메시지입니다." : m.body;
  li.append(who, body);
  return li;
}

function render(toBottom) {
  const box = $("messages");
  const near = box.scrollHeight - box.scrollTop - box.clientHeight < 60;
  const pending = [...box.querySelectorAll("li.pending")];
  box.replaceChildren(...W.list.map((m) => item(m, m.user_id === W.me ? "mine" : "")), ...pending);
  if (toBottom || near) box.scrollTop = box.scrollHeight;
}

function nonce() {
  return crypto.randomUUID ? crypto.randomUUID() : String(Math.random()).slice(2);
}

async function send(body, n, li) {
  try {
    const m = await api("POST", "/api/messages", { channel_id: W.channel, body, nonce: n });
    li.remove();
    if (!W.list.some((x) => x.id === m.id)) W.list.push(m);
    render(true);
  } catch (e) {
    li.className = "mine failed";
    li.title = e.message;
    li.addEventListener("click", () => { li.className = "mine pending"; send(body, n, li); }, { once: true });
  }
}

$("composer").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const body = $("compose").value;
  if (!body.trim()) return;
  $("compose").value = "";
  const li = item({ user_id: W.me, body }, "mine pending");
  $("messages").append(li);
  $("messages").scrollTop = $("messages").scrollHeight;
  send(body, nonce(), li);
});

$("compose").addEventListener("keydown", (ev) => {
  if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing && ev.keyCode !== 229) {
    ev.preventDefault();
    $("composer").requestSubmit();
  }
});

init();
