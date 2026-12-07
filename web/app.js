// Tebektalk web client. No framework, no build step.
// User-supplied text is only ever placed with textContent, never as HTML.
"use strict";

const $ = (id) => document.getElementById(id);

const S = {
  me: null,
  users: new Map(),
  channels: new Map(),
  messages: new Map(), // channel id -> { list: [], loaded: bool, hasOlder: bool }
  unread: new Set(),
  current: null,
  seq: 0,
  ws: null,
  retry: 0,
  generation: 0, // bumps on (re)start so stale sockets are ignored
};

async function api(method, path, body) {
  const opts = { method, headers: {}, credentials: "same-origin" };
  if (body !== undefined) {
    opts.headers["content-type"] = "application/json";
    opts.body = JSON.stringify(body);
  }
  const r = await fetch(path, opts);
  let data = {};
  try { data = await r.json(); } catch (_) { /* empty body */ }
  if (!r.ok) {
    const e = new Error(data.error || r.statusText);
    e.status = r.status;
    throw e;
  }
  return data;
}

function el(tag, attrs, ...children) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (k === "class") n.className = v;
    else if (k === "text") n.textContent = v;
    else n.setAttribute(k, v);
  }
  for (const c of children) n.append(c);
  return n;
}

function userName(id) {
  const u = S.users.get(id);
  return u ? u.display_name : `user ${id}`;
}

function channelTitle(ch) {
  if (ch.kind === "dm") {
    const others = ch.members.filter((m) => m !== S.me.id);
    return others.length ? others.map(userName).join(", ") : `${userName(S.me.id)} (you)`;
  }
  return (ch.kind === "private" ? "🔒 " : "# ") + ch.name;
}

// ---------- start, sign-in ----------

async function start() {
  S.generation++;
  if (S.ws) { S.ws.onclose = null; S.ws.close(); S.ws = null; }
  let st;
  try {
    st = await api("GET", "/api/state");
  } catch (e) {
    if (e.status === 401) return showLogin();
    setConn("Cannot reach the server, retrying…");
    setTimeout(start, 3000);
    return;
  }
  S.me = st.me;
  S.seq = st.seq;
  S.users = new Map(st.users.map((u) => [u.id, u]));
  S.channels = new Map(st.channels.map((c) => [c.id, c]));
  S.messages = new Map();
  $("login").hidden = true;
  $("app").hidden = false;
  $("me").textContent = S.me.display_name;
  $("new-channel-toggle").hidden = S.me.role === "guest";
  $("new-dm").hidden = S.me.role === "guest";
  const keep = S.current && S.channels.get(S.current)?.member ? S.current : null;
  renderSidebar();
  const first = keep || [...S.channels.values()].find((c) => c.member)?.id || null;
  await openChannel(first);
  connect();
}

function showLogin() {
  S.generation++;
  if (S.ws) { S.ws.onclose = null; S.ws.close(); S.ws = null; }
  $("app").hidden = true;
  $("login").hidden = false;
  $("login-name").focus();
}

$("login-form").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  $("login-error").textContent = "";
  try {
    await api("POST", "/api/login", { name: $("login-name").value.trim(), password: $("login-password").value });
    $("login-password").value = "";
    await start();
  } catch (e) {
    $("login-error").textContent = e.message;
  }
});

$("logout").addEventListener("click", async () => {
  try { await api("POST", "/api/logout", {}); } catch (_) { /* signed out anyway */ }
  S.current = null;
  showLogin();
});

// ---------- event stream ----------

function setConn(text) { $("conn").textContent = text; }

function connect() {
  const gen = S.generation;
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const ws = new WebSocket(`${proto}//${location.host}/api/ws?since=${S.seq}`);
  S.ws = ws;
  ws.onopen = () => { S.retry = 0; setConn(""); };
  ws.onmessage = (m) => {
    if (gen !== S.generation) return;
    let ev;
    try { ev = JSON.parse(m.data); } catch (_) { return; }
    if (ev.type === "resync") { start(); return; }
    if (ev.type === "signed_out") { showLogin(); return; }
    if (ev.type !== "event") return;
    if (ev.seq <= S.seq) return; // already applied
    apply(ev);
    S.seq = ev.seq;
  };
  ws.onclose = () => {
    if (gen !== S.generation) return;
    S.ws = null;
    // Back off 1, 2, 4 … 30 s with jitter, then resume from S.seq.
    const delay = Math.min(30000, 1000 * 2 ** S.retry) * (0.5 + Math.random() / 2);
    S.retry = Math.min(S.retry + 1, 5);
    setConn("Reconnecting…");
    setTimeout(() => { if (gen === S.generation) connect(); }, delay);
  };
}

function apply(ev) {
  const d = ev.data;
  switch (ev.kind) {
    case "message_posted": addMessages(d.channel_id, [d]); break;
    case "channel_created":
    case "member_joined": {
      const ch = d.channel;
      ch.member = ch.members.includes(S.me.id);
      S.channels.set(ch.id, ch);
      renderSidebar();
      if (ch.id === S.current) renderHeader();
      break;
    }
    case "member_left": {
      const ch = S.channels.get(d.channel_id);
      if (!ch) break;
      ch.members = ch.members.filter((m) => m !== d.user_id);
      if (d.user_id === S.me.id) {
        ch.member = false;
        S.messages.delete(ch.id);
        if (ch.kind !== "public" || S.me.role === "guest") S.channels.delete(ch.id);
        if (S.current === ch.id) openChannel(null);
      }
      renderSidebar();
      if (ch.id === S.current) renderHeader();
      break;
    }
    case "user_created": S.users.set(d.id, d); renderSidebar(); break;
  }
}

// ---------- sidebar ----------

function renderSidebar() {
  const mine = [...S.channels.values()].filter((c) => c.member);
  const byTitle = (a, b) => channelTitle(a).localeCompare(channelTitle(b));
  fillList($("channels"), mine.filter((c) => c.kind !== "dm").sort(byTitle));
  fillList($("dms"), mine.filter((c) => c.kind === "dm").sort(byTitle));
  fillList($("browse"), [...S.channels.values()].filter((c) => !c.member).sort(byTitle));
  const sel = $("new-dm-user");
  const prev = sel.value;
  sel.replaceChildren(...[...S.users.values()]
    .filter((u) => u.id !== S.me.id)
    .sort((a, b) => a.display_name.localeCompare(b.display_name))
    .map((u) => el("option", { value: String(u.id), text: u.display_name })));
  sel.value = prev;
}

function fillList(ul, chans) {
  ul.replaceChildren(...chans.map((c) => {
    const a = el("a", { href: `#c${c.id}`, "data-channel": String(c.id), text: channelTitle(c) });
    if (c.id === S.current) a.classList.add("current");
    if (S.unread.has(c.id)) a.classList.add("unread");
    a.addEventListener("click", (e) => { e.preventDefault(); openChannel(c.id); });
    return el("li", {}, a);
  }));
}

$("new-channel-toggle").addEventListener("click", () => {
  $("new-channel").hidden = !$("new-channel").hidden;
  if (!$("new-channel").hidden) $("new-channel-name").focus();
});

$("new-channel").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  $("new-channel-error").textContent = "";
  try {
    const ch = await api("POST", "/api/channels", {
      name: $("new-channel-name").value.trim().toLowerCase(),
      private: $("new-channel-private").checked,
    });
    ch.member = true;
    S.channels.set(ch.id, ch);
    $("new-channel-name").value = "";
    $("new-channel").hidden = true;
    renderSidebar();
    openChannel(ch.id);
  } catch (e) {
    $("new-channel-error").textContent = e.message;
  }
});

$("new-dm").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  const id = Number($("new-dm-user").value);
  if (!id) return;
  const ch = await api("POST", "/api/dms", { user_ids: [id] });
  ch.member = true;
  S.channels.set(ch.id, ch);
  renderSidebar();
  openChannel(ch.id);
});

// ---------- channel view ----------

function renderHeader() {
  const ch = S.channels.get(S.current);
  $("channel-title").textContent = ch ? channelTitle(ch) : "";
  $("channel-members").textContent = ch ? `${ch.members.length} member${ch.members.length === 1 ? "" : "s"}` : "";
  $("composer").hidden = !ch || !ch.member;
  $("join-bar").hidden = !ch || ch.member || ch.kind !== "public";
}

async function openChannel(id) {
  S.current = id;
  S.unread.delete(id);
  renderSidebar();
  renderHeader();
  $("messages").replaceChildren();
  $("older").hidden = true;
  if (id == null) return;
  const box = S.messages.get(id);
  if (box && box.loaded) {
    renderMessages(true);
  } else {
    await loadOlder(id, true);
  }
  if (!$("composer").hidden) $("compose").focus();
}

async function loadOlder(id, initial) {
  const box = S.messages.get(id) || { list: [], loaded: false, hasOlder: true };
  S.messages.set(id, box);
  const before = box.list.length ? `&before=${box.list[0].id}` : "";
  let res;
  try {
    res = await api("GET", `/api/channels/${id}/messages?limit=50${before}`);
  } catch (e) {
    if (e.status === 404) { S.channels.delete(id); renderSidebar(); }
    return;
  }
  box.loaded = true;
  box.hasOlder = res.messages.length === 50;
  mergeMessages(box, res.messages);
  if (S.current === id) renderMessages(initial);
}

function mergeMessages(box, msgs) {
  const have = new Set(box.list.map((m) => m.id));
  for (const m of msgs) if (!have.has(m.id)) box.list.push(m);
  box.list.sort((a, b) => a.id - b.id);
}

function addMessages(channelId, msgs) {
  const box = S.messages.get(channelId);
  if (box) mergeMessages(box, msgs);
  if (channelId === S.current) {
    if (box) renderMessages(false);
  } else if (msgs.some((m) => m.user_id !== S.me.id)) {
    S.unread.add(channelId);
    renderSidebar();
  }
}

function fmtTime(ms) {
  const d = new Date(ms);
  return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function messageItem(m, extraClass) {
  const li = el("li", { "data-id": String(m.id ?? ""), class: extraClass || "" },
    el("span", { class: "who", text: userName(m.user_id) }),
    el("time", { datetime: new Date(m.created_at).toISOString(), text: fmtTime(m.created_at) }),
    el("div", { class: "body", text: m.body }));
  return li;
}

function renderMessages(toBottom) {
  const sc = $("scroller");
  const nearBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight < 80;
  const box = S.messages.get(S.current);
  const pending = [...$("messages").querySelectorAll("li.pending, li.failed")];
  $("messages").replaceChildren(...box.list.map((m) => messageItem(m)), ...pending);
  $("older").hidden = !box.hasOlder;
  if (toBottom || nearBottom) sc.scrollTop = sc.scrollHeight;
}

$("older").addEventListener("click", () => {
  const sc = $("scroller");
  const fromBottom = sc.scrollHeight - sc.scrollTop;
  loadOlder(S.current, false).then(() => { sc.scrollTop = sc.scrollHeight - fromBottom; });
});

$("join").addEventListener("click", async () => {
  const ch = await api("POST", `/api/channels/${S.current}/join`, {});
  ch.member = true;
  S.channels.set(ch.id, ch);
  renderSidebar();
  renderHeader();
});

// ---------- sending ----------

function newNonce() {
  if (crypto.randomUUID) return crypto.randomUUID();
  const b = crypto.getRandomValues(new Uint8Array(16));
  return [...b].map((x) => x.toString(16).padStart(2, "0")).join("");
}

async function send(channelId, body, nonce, li) {
  li.className = "pending";
  try {
    const m = await api("POST", "/api/messages", { channel_id: channelId, body, nonce });
    li.remove();
    addMessages(channelId, [m]);
  } catch (e) {
    li.className = "failed";
    const retry = el("button", { type: "button", class: "link", text: "Retry" });
    const note = el("span", { class: "error", text: `Not sent: ${e.message} ` });
    retry.addEventListener("click", () => { note.remove(); retry.remove(); send(channelId, body, nonce, li); });
    li.querySelector(".body").after(note, retry);
  }
}

$("composer").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const body = $("compose").value;
  if (!body.trim() || S.current == null) return;
  $("compose").value = "";
  const li = messageItem({ user_id: S.me.id, created_at: Date.now(), body }, "pending");
  $("messages").append(li);
  $("scroller").scrollTop = $("scroller").scrollHeight;
  // The same nonce is reused on retry, so a send that reached the server
  // before the connection dropped is not posted twice.
  send(S.current, body, newNonce(), li);
});

$("compose").addEventListener("keydown", (ev) => {
  // Enter sends; Shift+Enter is a new line; never while an IME is composing
  // (Korean, Japanese, …), where Enter confirms the character instead.
  if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing && ev.keyCode !== 229) {
    ev.preventDefault();
    $("composer").requestSubmit();
  }
});

start();
