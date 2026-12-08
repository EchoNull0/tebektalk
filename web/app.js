// Tebektalk web client. No framework, no build step.
// User-supplied text is only ever placed with textContent, never as HTML.
"use strict";

const $ = (id) => document.getElementById(id);

const S = {
  me: null,
  users: new Map(),
  channels: new Map(),
  messages: new Map(), // channel id -> { list: [], loaded: bool, hasOlder: bool } (top level only)
  thread: null, // { root, replies, channel } of the open thread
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
  S.limits = st.limits || {};
  setRtc(st.rtc);
  S.seq = st.seq;
  S.users = new Map(st.users.map((u) => [u.id, u]));
  S.channels = new Map(st.channels.map((c) => [c.id, c]));
  S.messages = new Map();
  if (S.thread && !S.channels.get(S.thread.channel)?.member) closeThread();
  else if (S.thread) openThread(S.thread.root.id);
  $("login").hidden = true;
  $("app").hidden = false;
  $("me").textContent = S.me.display_name;
  $("new-channel-toggle").hidden = S.me.role === "guest";
  $("new-dm").hidden = S.me.role === "guest";
  const keep = S.current && S.channels.get(S.current)?.member ? S.current : null;
  renderSidebar();
  // Opened from a notification: ?c=<channel id>.
  const asked = Number(new URLSearchParams(location.search).get("c"));
  if (asked) history.replaceState(null, "", "/");
  const wanted = asked && S.channels.get(asked)?.member ? asked : null;
  const first = wanted || keep || [...S.channels.values()].find((c) => c.member)?.id || null;
  const askedSecret = Number(new URLSearchParams(location.search).get("s"));
  if (askedSecret) history.replaceState(null, "", "/");
  await openChannel(first);
  connect();
  setupPush();
  if (window.Secret) window.Secret.start(askedSecret || null);
  if (window.Admin) window.Admin.start();
}

function showLogin() {
  S.generation++;
  if (S.ws) { S.ws.onclose = null; S.ws.close(); S.ws = null; }
  $("app").hidden = true;
  $("login").hidden = false;
  $("login-name").focus();
  api("GET", "/api/auth/config").then((c) => {
    $("oidc-login").hidden = !c.oidc;
    $("oidc-login").textContent = c.oidc || "";
  }).catch(() => {});
}

// Back from a failed company sign-in: show why, once.
{
  const q = new URLSearchParams(location.search);
  if (q.has("login_error")) {
    $("login-error").textContent = q.get("login_error");
    history.replaceState(null, "", "/");
  }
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
  if (window.Secret) window.Secret.stop();
  // The next person on this browser must not get this one's notifications.
  try { await pushOff(); } catch (_) { /* best effort */ }
  try { await api("POST", "/api/logout", {}); } catch (_) { /* signed out anyway */ }
  S.current = null;
  showLogin();
});

// ---------- notifications (Web Push) ----------

const pushSupported = "serviceWorker" in navigator && "PushManager" in window && window.isSecureContext;

function b64urlBytes(s) {
  const b = atob(s.replace(/-/g, "+").replace(/_/g, "/"));
  return Uint8Array.from(b, (c) => c.charCodeAt(0));
}

async function pushSubscription() {
  const reg = await navigator.serviceWorker.getRegistration("/");
  return reg ? reg.pushManager.getSubscription() : null;
}

function showPush(on) {
  $("notify").hidden = false;
  $("notify").textContent = on ? "Notifications on" : "Notifications off";
  $("notify").setAttribute("aria-pressed", on ? "true" : "false");
}

// After sign-in: show the switch, and keep this browser's subscription with
// the person signed in now.
async function setupPush() {
  if (!pushSupported) return;
  let cfg;
  try { cfg = await api("GET", "/api/push"); } catch (_) { return; }
  if (!cfg.enabled) return;
  S.pushKey = cfg.key;
  let sub = await pushSubscription().catch(() => null);
  if (sub && Notification.permission === "granted") {
    const k = sub.options && sub.options.applicationServerKey;
    const same = k && btoa(String.fromCharCode(...new Uint8Array(k))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "") === cfg.key;
    if (!same) { await sub.unsubscribe().catch(() => {}); sub = null; }
  }
  if (sub && Notification.permission === "granted") {
    try { await api("POST", "/api/push/subscribe", sub.toJSON()); } catch (_) { /* shown as off */ sub = null; }
  }
  showPush(!!sub);
}

async function pushOn() {
  if (await Notification.requestPermission() !== "granted") {
    throw new Error("Notifications are blocked for this site in the browser settings.");
  }
  const reg = await navigator.serviceWorker.register("/sw.js");
  await navigator.serviceWorker.ready;
  const sub = await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: b64urlBytes(S.pushKey) });
  await api("POST", "/api/push/subscribe", sub.toJSON());
  await api("POST", "/api/push/test", {});
}

async function pushOff() {
  if (!pushSupported) return;
  const sub = await pushSubscription();
  if (!sub) return;
  try { await api("POST", "/api/push/unsubscribe", { endpoint: sub.endpoint }); } finally { await sub.unsubscribe(); }
}

$("notify").addEventListener("click", async () => {
  const on = $("notify").getAttribute("aria-pressed") === "true";
  $("notify").disabled = true;
  try {
    if (on) await pushOff(); else await pushOn();
    showPush(!on);
  } catch (e) {
    alert(e.message || String(e));
  } finally {
    $("notify").disabled = false;
  }
});

// A click on a notification while the chat is open: go to that channel.
if (pushSupported) {
  navigator.serviceWorker.addEventListener("message", (ev) => {
    const id = ev.data && ev.data.open;
    if (id && S.channels.get(id)?.member) openChannel(id);
    const secret = ev.data && ev.data.open_secret;
    if (secret && window.Secret) window.Secret.open(secret);
  });
}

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
    if (ev.type === "signal") { onSignal(ev); return; }
    if (ev.type === "call_signal") { if (window.Call) window.Call.onSignal(ev); return; }
    if (ev.type === "typing") { onTyping(ev); return; }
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
    case "message_posted":
      // Their message is here: they are no longer writing it.
      typingBoard.clear(d.channel_id, d.user_id);
      if (d.channel_id === S.current) renderTyping();
      if (d.thread_root) addReply(d); else addMessages(d.channel_id, [d]);
      break;
    case "message_updated": updateMessage(d); break;
    case "read_updated": {
      const ch = S.channels.get(d.channel_id);
      if (!ch) break;
      Object.assign(ch, { last_read: d.last_read, unread: d.unread, mentions: d.mentions });
      if (d.notify) ch.notify = d.notify;
      renderSidebar();
      if (ch.id === S.current) renderHeader();
      break;
    }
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
        if (S.thread && S.thread.channel === ch.id) closeThread();
        if (ch.kind !== "public" || S.me.role === "guest") S.channels.delete(ch.id);
        if (S.current === ch.id) openChannel(null);
      }
      renderSidebar();
      if (ch.id === S.current) renderHeader();
      break;
    }
    case "user_created": S.users.set(d.id, d); renderSidebar(); break;
    case "user_updated": {
      const u = S.users.get(d.id);
      if (d.disabled) S.users.delete(d.id);
      else S.users.set(d.id, Object.assign(u || {}, d));
      renderSidebar();
      if (window.Admin) window.Admin.refresh();
      break;
    }
    case "call_updated": if (window.Call) window.Call.onUpdate(d); break;
    case "secret_chat_started":
    case "secret_chat_ended":
    case "secret_message":
      if (window.Secret) window.Secret.onEvent(ev.kind, d);
      break;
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
  if (window.Secret) window.Secret.renderList();
}

function fillList(ul, chans) {
  ul.replaceChildren(...chans.map((c) => {
    const a = el("a", { href: `#c${c.id}`, "data-channel": String(c.id), text: channelTitle(c) });
    if (c.id === S.current) a.classList.add("current");
    // Muted: unread messages do not stand out, mentions still do.
    if (c.notify === "mute") a.classList.add("muted");
    if ((c.unread > 0 && c.notify !== "mute") || c.mentions > 0) a.classList.add("unread");
    if (c.mentions > 0) a.append(el("span", { class: "badge", text: String(c.mentions), "aria-label": "mentions" }));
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
  $("channel-notify").hidden = !ch || !ch.member;
  if (ch && ch.member) {
    $("channel-notify").value = ch.notify || "default";
    $("channel-notify").options[0].textContent =
      ch.kind === "dm" ? "🔔 Default (every message)" : "🔔 Default (mentions and replies)";
  }
  if (window.Call) window.Call.header(ch);
}

$("channel-notify").addEventListener("change", async () => {
  const id = S.current;
  const ch = S.channels.get(id);
  if (!ch) return;
  const level = $("channel-notify").value;
  try {
    const pos = await api("POST", `/api/channels/${id}/notify`, { notify: level });
    ch.notify = pos.notify;
  } catch (_) { /* the header below shows what the server has */ }
  renderSidebar();
  if (id === S.current) renderHeader();
});

async function openChannel(id) {
  if (window.Secret) window.Secret.close();
  S.current = id;
  renderSidebar();
  renderHeader();
  renderTyping();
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
  markRead(id);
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
  for (const m of res.messages) seen(id, m);
  mergeMessages(box, res.messages);
  if (S.current === id) renderMessages(initial);
}

function mergeMessages(box, msgs) {
  const have = new Set(box.list.map((m) => m.id));
  for (const m of msgs) if (!have.has(m.id)) box.list.push(m);
  box.list.sort((a, b) => a.id - b.id);
}

function mentionsMe(m) {
  return m.user_id !== S.me.id && (m.mention_channel || (m.mentions || []).includes(S.me.id));
}

// Notes the newest message id known in a channel (replies included), which
// is how far "read" goes when the channel is in view.
function seen(channelId, m) {
  const ch = S.channels.get(channelId);
  if (ch && m.id > (ch.newest || 0)) ch.newest = m.id;
}

function viewing(channelId) {
  return channelId === S.current && document.visibilityState === "visible";
}

// A new message from someone else: unread unless the channel is in view.
function countUnread(m) {
  const ch = S.channels.get(m.channel_id);
  if (!ch || m.user_id === S.me.id || m.id <= (ch.last_read || 0)) return;
  if (viewing(m.channel_id)) { markRead(m.channel_id); return; }
  if (!m.thread_root) ch.unread = (ch.unread || 0) + 1;
  if (mentionsMe(m)) ch.mentions = (ch.mentions || 0) + 1;
  renderSidebar();
}

function addMessages(channelId, msgs) {
  const box = S.messages.get(channelId);
  if (box) mergeMessages(box, msgs);
  for (const m of msgs) {
    seen(channelId, m);
    if (m.user_id === S.me.id) {
      const ch = S.channels.get(channelId);
      if (ch) ch.last_read = Math.max(ch.last_read || 0, m.id); // the server does the same
    } else {
      countUnread(m);
    }
  }
  if (channelId === S.current && box) renderMessages(false);
}

function addReply(m) {
  seen(m.channel_id, m);
  if (m.user_id !== S.me.id) countUnread(m);
  const t = S.thread;
  if (t && t.root.id === m.thread_root && !t.replies.some((r) => r.id === m.id)) {
    t.replies.push(m);
    t.replies.sort((a, b) => a.id - b.id);
    renderThread(false);
  }
}

// An edit, deletion, reaction or new reply count: the event carries the
// whole message.
function updateMessage(m) {
  if (!m.thread_root) {
    const box = S.messages.get(m.channel_id);
    const i = box ? box.list.findIndex((x) => x.id === m.id) : -1;
    if (i >= 0) {
      box.list[i] = m;
      if (m.channel_id === S.current) renderMessages(false);
    }
  }
  const t = S.thread;
  if (!t) return;
  if (t.root.id === m.id) { t.root = m; renderThread(false); return; }
  const j = t.replies.findIndex((x) => x.id === m.id);
  if (j >= 0) { t.replies[j] = m; renderThread(false); }
}

const reading = new Set(); // channels with a read request in flight

async function markRead(channelId) {
  const ch = S.channels.get(channelId);
  if (!ch || !ch.member || !viewing(channelId)) return;
  if (ch.unread || ch.mentions) { ch.unread = 0; ch.mentions = 0; renderSidebar(); }
  if (!ch.newest || ch.newest <= (ch.last_read || 0) || reading.has(channelId)) return;
  reading.add(channelId);
  try {
    const p = await api("POST", `/api/channels/${channelId}/read`, { message_id: ch.newest });
    ch.last_read = p.last_read;
  } catch (_) { /* tried again on the next message or visit */ }
  reading.delete(channelId);
  if (ch.newest > (ch.last_read || 0)) markRead(channelId);
}

document.addEventListener("visibilitychange", () => markRead(S.current));

function fmtTime(ms) {
  const d = new Date(ms);
  return d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

const MENTION = /(^|[^A-Za-z0-9._-])@([A-Za-z0-9._-]+)/g;
const CHANNEL_WORDS = ["channel", "here", "all"];

// Message text with mentions marked. Built from text nodes and spans only.
function bodyNodes(m) {
  const names = new Set((m.mentions || []).map((id) => S.users.get(id)?.name).filter(Boolean));
  const out = [];
  let last = 0;
  for (const x of m.body.matchAll(MENTION)) {
    const start = x.index + x[1].length;
    let word = x[2].toLowerCase();
    if (!names.has(word)) word = word.replace(/\.+$/, "");
    const hit = names.has(word) || (m.mention_channel && CHANNEL_WORDS.includes(word));
    if (!hit) continue;
    const end = start + 1 + word.length;
    out.push(m.body.slice(last, start));
    const me = word === S.me.name || CHANNEL_WORDS.includes(word);
    out.push(el("span", { class: me ? "mention me" : "mention", text: m.body.slice(start, end) }));
    last = end;
  }
  out.push(m.body.slice(last));
  return out;
}

const QUICK_REACTIONS = ["👍", "❤️", "😂", "🎉", "👀", "✅"];

function button(text, cls, onClick, label) {
  const b = el("button", { type: "button", class: cls, text });
  if (label) b.setAttribute("aria-label", label);
  b.addEventListener("click", onClick);
  return b;
}

async function act(method, path, body) {
  try {
    return await api(method, path, body);
  } catch (e) {
    alert(e.message);
    return null;
  }
}

function react(m, emoji, add) {
  return act("POST", `/api/messages/${m.id}/reactions`, { emoji, add }).then((r) => r && updateMessage(r));
}

// Must match the audio part of inline_type in src/files.rs.
const AUDIO_TYPES = ["audio/mpeg", "audio/mp4", "audio/x-m4a", "audio/ogg", "audio/webm", "audio/wav"];

function messageItem(m, extraClass, inThread) {
  const li = el("li", { "data-id": String(m.id ?? ""), class: extraClass || "" },
    el("span", { class: "who", text: userName(m.user_id) }),
    el("time", { datetime: new Date(m.created_at).toISOString(), text: fmtTime(m.created_at) }));
  if (m.edited_at && !m.deleted) li.append(el("span", { class: "edited", text: "(edited)" }));
  if (m.deleted) {
    li.classList.add("deleted");
    li.append(el("div", { class: "body", text: "This message was deleted." }));
  } else {
    li.append(el("div", { class: "body" }, ...bodyNodes(m)));
    if (mentionsMe(m)) li.classList.add("mentions-me");
  }
  if (m.id == null) return li; // not sent yet
  if (!m.deleted && m.files && m.files.length) {
    li.append(el("div", { class: "files" }, ...m.files.map((f) => {
      if (f.storage === "p2p") return directFileItem(f);
      const url = `/api/files/${f.id}/${encodeURIComponent(f.name)}`;
      if (["image/png", "image/jpeg", "image/gif", "image/webp"].includes(f.type)) {
        // The preview, sized ahead so the list does not jump; the link opens
        // the full picture.
        // (src last: an image starts loading as soon as it has one.)
        const attrs = { alt: f.name, loading: "lazy", src: url };
        if (f.thumb && window.Thumb) {
          const [w, h] = Thumb.fit(f.w, f.h, 320, 240);
          Object.assign(attrs, { width: String(w), height: String(h), src: `/api/thumbs/${f.id}` });
        }
        const img = el("img", attrs);
        return el("a", { href: url, target: "_blank", rel: "noopener", class: "image" }, img);
      }
      if (["video/mp4", "video/webm"].includes(f.type)) {
        // Played in place; the server answers Range requests, so seeking works.
        return el("div", { class: "video" },
          el("video", { src: url, controls: "", preload: "metadata", playsinline: "", title: f.name }),
          el("a", { href: url, class: "file", download: f.name }, `🎬 ${f.name} `,
            el("span", { class: "size", text: fmtSize(f.size) })));
      }
      if (AUDIO_TYPES.includes(f.type)) {
        return el("div", { class: "audio" },
          el("audio", { src: url, controls: "", preload: "metadata", title: f.name }),
          el("a", { href: url, class: "file", download: f.name }, `🎵 ${f.name} `,
            el("span", { class: "size", text: fmtSize(f.size) })));
      }
      return el("a", { href: url, class: "file", download: f.name }, `📄 ${f.name} `,
        el("span", { class: "size", text: fmtSize(f.size) }));
    })));
  }
  if (m.reactions && m.reactions.length) {
    li.append(el("div", { class: "reactions" }, ...m.reactions.map((r) => {
      const mine = r.users.includes(S.me.id);
      const b = button(`${r.emoji} ${r.users.length}`, mine ? "reaction mine" : "reaction",
        () => react(m, r.emoji, !mine));
      b.title = r.users.map(userName).join(", ");
      b.setAttribute("aria-pressed", String(mine));
      return b;
    })));
  }
  if (!inThread && m.reply_count > 0) {
    const n = m.reply_count;
    li.append(button(`${n} repl${n === 1 ? "y" : "ies"}`, "link replies", () => openThread(m.id)));
  }
  if (m.deleted || !S.channels.get(m.channel_id)?.member) return li;
  const actions = el("span", { class: "actions" });
  const picker = el("span", { class: "picker", hidden: "" },
    ...QUICK_REACTIONS.map((e) => button(e, "pick", () => { picker.hidden = true; react(m, e, true); }, `React ${e}`)));
  actions.append(button("☺", "link react", () => { picker.hidden = !picker.hidden; }, "Add reaction"), picker);
  if (!inThread) actions.append(button("Reply", "link reply", () => openThread(m.id)));
  if (m.user_id === S.me.id) actions.append(button("Edit", "link edit", () => startEdit(li, m)));
  if (m.user_id === S.me.id || S.me.role === "admin") {
    actions.append(button("Delete", "link delete", async () => {
      if (!confirm("Delete this message?")) return;
      const r = await act("POST", `/api/messages/${m.id}/delete`, {});
      if (r) updateMessage(r);
    }));
  }
  li.append(actions);
  return li;
}

function startEdit(li, m) {
  const body = li.querySelector(".body");
  const ta = el("textarea", { class: "edit-box", rows: "2", "aria-label": "Edit message" });
  ta.value = m.body;
  const form = el("form", { class: "edit" }, ta,
    el("button", { type: "submit", text: "Save" }),
    button("Cancel", "link", () => { form.replaceWith(body); redraw(); }));
  form.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    if (ta.value.trim() === m.body.trim()) { form.replaceWith(body); redraw(); return; }
    const r = await act("POST", `/api/messages/${m.id}/edit`, { body: ta.value });
    if (!r) return; // keep the text so it can be fixed or copied
    form.replaceWith(body);
    updateMessage(r);
  });
  ta.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape") { form.replaceWith(body); redraw(); }
    else if (isSendKey(ev)) { ev.preventDefault(); form.requestSubmit(); }
  });
  body.replaceWith(form);
  ta.focus();
}

function redraw() {
  if (S.current != null && S.messages.get(S.current)) renderMessages(false);
  renderThread(false);
}

function renderMessages(toBottom) {
  const sc = $("scroller");
  const nearBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight < 80;
  const box = S.messages.get(S.current);
  const pending = [...$("messages").querySelectorAll("li.pending, li.failed")];
  const editing = $("messages").querySelector("form.edit");
  if (editing) return; // do not throw away an edit in progress; redrawn after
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

// ---------- who is typing ----------

const typingBoard = Typing.board();
let typingTimer = null;

function onTyping(ev) {
  if (ev.user_id === S.me.id) return;
  typingBoard.seen(ev.channel_id, ev.user_id);
  if (ev.channel_id === S.current) renderTyping();
}

// The line under the open chat's messages, redrawn when someone's note runs out.
function renderTyping() {
  clearTimeout(typingTimer);
  const names = typingBoard.who(S.current).map(userName);
  $("typing").textContent = Typing.text(names);
  const next = typingBoard.next(S.current);
  if (next != null) typingTimer = setTimeout(renderTyping, Math.max(0, next - Date.now()) + 50);
}

const typingNotes = Typing.notifier((channel) => {
  api("POST", `/api/channels/${channel}/typing`, {}).catch(() => { /* only a hint */ });
});

// ---------- sending ----------

function newNonce() {
  if (crypto.randomUUID) return crypto.randomUUID();
  const b = crypto.getRandomValues(new Uint8Array(16));
  return [...b].map((x) => x.toString(16).padStart(2, "0")).join("");
}

async function uploadFile(channelId, file) {
  const r = await fetch(`/api/files?channel=${channelId}`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "content-type": file.type || "application/octet-stream", "x-file-name": encodeURIComponent(file.name) },
    body: file,
  });
  let data = {};
  try { data = await r.json(); } catch (_) { /* empty */ }
  if (!r.ok) throw new Error(`${file.name}: ${data.error || r.statusText}`);
  return data.id;
}

// `files` are { file, id } pairs; ids are filled in as uploads finish, so a
// retry does not upload the same file again.
async function send(channelId, root, body, nonce, li, files) {
  li.className = "pending";
  try {
    for (const f of files) {
      if (f.id != null) continue;
      if (f.direct) {
        const o = await api("POST", "/api/files/offer",
          { channel_id: channelId, name: f.file.name, size: f.file.size, type: f.file.type });
        S.offered.set(o.id, f.file);
        f.id = o.id;
      } else {
        f.id = await uploadFile(channelId, f.file);
        // A small preview, so a phone does not load the full picture.
        await window.Thumb?.attach(f.id, f.file);
      }
    }
    const m = await api("POST", "/api/messages", {
      channel_id: channelId, thread_root: root, body, nonce, file_ids: files.map((f) => f.id),
    });
    li.remove();
    if (root) addReply(m); else addMessages(channelId, [m]);
  } catch (e) {
    li.className = "failed";
    const retry = el("button", { type: "button", class: "link", text: "Retry" });
    const note = el("span", { class: "error", text: `Not sent: ${e.message} ` });
    retry.addEventListener("click", () => { note.remove(); retry.remove(); send(channelId, root, body, nonce, li, files); });
    li.querySelector(".body").after(note, retry);
  }
}

function fmtSize(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

function compose(form, input, list, scroller, target) {
  const picker = form.querySelector("input[type=file]");
  const chips = form.querySelector(".chosen");
  const direct = form.querySelector("input.direct");
  let chosen = [];
  // Direct (peer-to-peer) is the only way when the server keeps no files or
  // a file is over its upload limit; otherwise it is a choice.
  const mustBeDirect = () => S.limits.max_upload == null
    || chosen.some((f) => f.size > S.limits.max_upload);
  const showChosen = () => {
    chips.replaceChildren(...chosen.map((f, i) => el("span", { class: "chip" },
      `${f.name} (${fmtSize(f.size)}) `,
      button("✕", "link", () => { chosen.splice(i, 1); showChosen(); }, `Remove ${f.name}`))));
    chips.hidden = chosen.length === 0;
    direct.parentElement.hidden = chosen.length === 0;
    if (mustBeDirect()) { direct.checked = true; direct.disabled = true; } else { direct.disabled = false; }
  };
  const add = (list) => {
    const max = S.limits.max_p2p || Infinity;
    const tooBig = list.filter((f) => f.size > max);
    if (tooBig.length) alert(`Too large (limit ${fmtSize(max)}): ${tooBig.map((f) => f.name).join(", ")}`);
    const ok = list.filter((f) => f.size <= max && f.size > 0);
    chosen = chosen.concat(ok).slice(0, S.limits.max_files || 10);
    showChosen();
    input.focus();
  };
  picker.addEventListener("change", () => {
    const list = [...picker.files];
    picker.value = "";
    add(list);
  });
  // A voice message is attached like a chosen file: send it with Send.
  picker.parentElement.after(...Voice.controls((clip) => add([clip])));
  form.addEventListener("submit", (ev) => {
    ev.preventDefault();
    const body = input.value;
    const t = target();
    if ((!body.trim() && !chosen.length) || !t) return;
    const isDirect = chosen.length > 0 && (direct.checked || mustBeDirect());
    const files = chosen.map((file) => ({ file, id: null, direct: isDirect }));
    input.value = "";
    typingNotes.sent(t.channel);
    chosen = [];
    direct.checked = false;
    showChosen();
    const shown = body.trim() ? body : files.map((f) => f.file.name).join(", ");
    const li = messageItem({ user_id: S.me.id, created_at: Date.now(), body: shown }, "pending");
    list.append(li);
    scroller.scrollTop = scroller.scrollHeight;
    // The same nonce is reused on retry, so a send that reached the server
    // before the connection dropped is not posted twice.
    send(t.channel, t.root, body, newNonce(), li, files);
  });
  input.addEventListener("keydown", (ev) => {
    if (isSendKey(ev)) { ev.preventDefault(); form.requestSubmit(); }
  });
  input.addEventListener("input", () => {
    const t = target();
    if (t) typingNotes.input(t.channel, input.value);
  });
}

// Enter sends; Shift+Enter is a new line; never while an IME is composing
// (Korean, Japanese, …), where Enter confirms the character instead.
function isSendKey(ev) {
  return ev.key === "Enter" && !ev.shiftKey && !ev.isComposing && ev.keyCode !== 229;
}

compose($("composer"), $("compose"), $("messages"), $("scroller"),
  () => (S.current == null ? null : { channel: S.current, root: null }));
compose($("thread-composer"), $("thread-compose"), $("thread-messages"), $("thread-scroller"),
  () => (S.thread ? { channel: S.thread.channel, root: S.thread.root.id } : null));

// ---------- threads ----------

async function openThread(id) {
  let t;
  try {
    t = await api("GET", `/api/messages/${id}/thread`);
  } catch (_) {
    closeThread();
    return;
  }
  const same = S.thread && S.thread.root.id === t.root.id;
  S.thread = { root: t.root, replies: t.replies, channel: t.root.channel_id };
  for (const r of t.replies) seen(t.root.channel_id, r);
  closeSearch();
  $("app").classList.add("thread-open");
  $("thread").hidden = false;
  renderThread(!same);
  const ch = S.channels.get(S.thread.channel);
  $("thread-composer").hidden = !ch || !ch.member || t.root.deleted;
  if (!same && !$("thread-composer").hidden) $("thread-compose").focus();
}

function closeThread() {
  S.thread = null;
  $("thread").hidden = true;
  $("app").classList.remove("thread-open");
}

function renderThread(toBottom) {
  const t = S.thread;
  if (!t) return;
  const sc = $("thread-scroller");
  const nearBottom = sc.scrollHeight - sc.scrollTop - sc.clientHeight < 80;
  if ($("thread-messages").querySelector("form.edit") || $("thread-root").querySelector("form.edit")) return;
  $("thread-root").replaceChildren(messageItem(t.root, "root", true));
  const pending = [...$("thread-messages").querySelectorAll("li.pending, li.failed")];
  $("thread-messages").replaceChildren(...t.replies.map((m) => messageItem(m, "", true)), ...pending);
  $("thread-composer").hidden = t.root.deleted || !S.channels.get(t.channel)?.member;
  if (toBottom || nearBottom) sc.scrollTop = sc.scrollHeight;
}

$("thread-close").addEventListener("click", closeThread);

// ---------- direct (peer-to-peer) files ----------
//
// The bytes go from the sender's browser to the receiver's over a WebRTC
// data channel; the server only passes the two session descriptions (see
// /api/files/ID/signal) and stores the file's name and size. The sender's
// tab must be open: the file lives only there (S.offered).

S.offered = new Map(); // file id -> File, kept by this tab
const pendingAnswers = new Map(); // transfer id -> resolve(data)
const CHUNK = 64 * 1024;

window.addEventListener("beforeunload", (ev) => {
  if (S.offered.size) ev.preventDefault(); // others could no longer get them
});

// TURN credentials (--turn) are short-lived: ask for new ones halfway to
// their expiry, so a tab left open still connects.
function setRtc(rtc) {
  S.rtc = rtc || { ice_servers: [] };
  S.rtcRenew = S.rtc.expires ? (Date.now() / 1000 + S.rtc.expires) / 2 : null;
}
setInterval(() => {
  if (!S.rtcRenew || !S.me || Date.now() / 1000 < S.rtcRenew) return;
  api("GET", "/api/rtc").then(setRtc).catch(() => {});
}, 60000);

function iceServers() {
  const list = [...(S.rtc.ice_servers || [])];
  if (S.rtc.stun_port) list.push({ urls: `stun:${location.hostname}:${S.rtc.stun_port}` });
  return list;
}

// Whole descriptions, sent once candidates are gathered (no trickle: one
// signal each way).
function gathered(pc) {
  return new Promise((resolve) => {
    if (pc.iceGatheringState === "complete") return resolve();
    const t = setTimeout(resolve, 4000);
    pc.addEventListener("icegatheringstatechange", () => {
      if (pc.iceGatheringState === "complete") { clearTimeout(t); resolve(); }
    });
  });
}

function signal(fileId, to, data) {
  return api("POST", `/api/files/${fileId}/signal`, { to, data });
}

async function onSignal(ev) {
  const d = ev.data || {};
  if (d.kind === "answer" || d.kind === "gone") {
    const resolve = pendingAnswers.get(d.xfer);
    if (resolve) { pendingAnswers.delete(d.xfer); resolve(d); }
    return;
  }
  if (d.kind !== "offer") return;
  const file = S.offered.get(ev.file_id);
  if (!file) { signal(ev.file_id, ev.from, { kind: "gone", xfer: d.xfer }).catch(() => {}); return; }
  const pc = new RTCPeerConnection({ iceServers: iceServers() });
  pc.ondatachannel = (e) => sendOver(e.channel, file, pc);
  try {
    await pc.setRemoteDescription({ type: "offer", sdp: d.sdp });
    await pc.setLocalDescription(await pc.createAnswer());
    await gathered(pc);
    await signal(ev.file_id, ev.from, { kind: "answer", xfer: d.xfer, sdp: pc.localDescription.sdp });
  } catch (_) {
    pc.close();
  }
}

function sendOver(dc, file, pc) {
  dc.binaryType = "arraybuffer";
  dc.bufferedAmountLowThreshold = 1024 * 1024;
  const drained = () => new Promise((r) => {
    if (dc.bufferedAmount <= dc.bufferedAmountLowThreshold) return r();
    dc.addEventListener("bufferedamountlow", r, { once: true });
  });
  const start = async () => {
    try {
      dc.send(JSON.stringify({ size: file.size }));
      for (let off = 0; off < file.size; off += CHUNK) {
        if (dc.bufferedAmount > 4 * 1024 * 1024) await drained();
        if (dc.readyState !== "open") return;
        dc.send(await file.slice(off, off + CHUNK).arrayBuffer());
      }
      dc.send("done");
    } catch (_) {
      pc.close();
    }
  };
  // A channel announced by the other side may already be open.
  if (dc.readyState === "open") start(); else dc.onopen = start;
  dc.onclose = () => pc.close();
  setTimeout(() => { if (dc.readyState !== "open") pc.close(); }, 30000);
}

// Transfer status by file id; kept outside the DOM, which is redrawn when
// other messages change.
const fileStatus = new Map();

async function receive(f) {
  const say = (t) => {
    fileStatus.set(f.id, t);
    for (const n of document.querySelectorAll(`[data-file-status="${f.id}"]`)) n.textContent = t;
  };
  const pc = new RTCPeerConnection({ iceServers: iceServers() });
  const dc = pc.createDataChannel("file", { ordered: true });
  dc.binaryType = "arraybuffer";
  const xfer = newNonce();
  const parts = [];
  let got = 0, expected = f.size, finished = false;
  const done = new Promise((resolve, reject) => {
    dc.onmessage = (e) => {
      if (typeof e.data === "string") {
        if (e.data === "done") { finished = true; resolve(); } else expected = JSON.parse(e.data).size;
        return;
      }
      parts.push(e.data);
      got += e.data.byteLength;
      say(`Receiving… ${Math.floor((got / expected) * 100)}%`);
    };
    dc.onclose = () => { if (!finished) reject(new Error("the connection was closed")); };
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === "failed") reject(new Error("no direct connection could be made"));
    };
  });
  done.catch(() => {}); // awaited below only once connected; failures before that are reported there
  try {
    say("Connecting…");
    await pc.setLocalDescription(await pc.createOffer());
    await gathered(pc);
    const answered = new Promise((resolve) => {
      pendingAnswers.set(xfer, resolve);
      setTimeout(() => { if (pendingAnswers.delete(xfer)) resolve({ kind: "timeout" }); }, 15000);
    });
    const r = await signal(f.id, f.uploader, { kind: "offer", xfer, sdp: pc.localDescription.sdp });
    if (!r.delivered) { pendingAnswers.delete(xfer); throw new Error(`${userName(f.uploader)} is not online now`); }
    const a = await answered;
    if (a.kind === "gone") throw new Error(`${userName(f.uploader)} no longer has this file open`);
    if (a.kind !== "answer") throw new Error(`${userName(f.uploader)} did not answer`);
    await pc.setRemoteDescription({ type: "answer", sdp: a.sdp });
    await done;
    if (got !== expected) throw new Error("the file arrived incomplete");
    const url = URL.createObjectURL(new Blob(parts, { type: f.type }));
    const a2 = el("a", { href: url, download: f.name });
    document.body.append(a2);
    a2.click();
    a2.remove();
    setTimeout(() => URL.revokeObjectURL(url), 60000);
    say("Received.");
  } catch (e) {
    say(`Not received: ${e.message}.`);
  } finally {
    pc.close();
  }
}

function directFileItem(f) {
  const status = el("span", { class: "status", role: "status", "data-file-status": String(f.id),
    text: fileStatus.get(f.id) || "" });
  const box = el("span", { class: "file direct" }, `⇄ ${f.name} `,
    el("span", { class: "size", text: `${fmtSize(f.size)} · direct from ${userName(f.uploader)}` }), " ");
  if (f.uploader === S.me.id) {
    status.textContent = S.offered.has(f.id)
      ? "Kept in this tab: others can get it while it stays open."
      : "Not available: it was only in the tab you sent it from.";
  } else {
    box.append(button("Get", "link get", () => receive(f)));
  }
  box.append(" ", status);
  return box;
}

// ---------- search ----------

const SR = { q: "", oldest: null };

function closeSearch() {
  $("search").hidden = true;
  $("app").classList.remove("search-open");
}

// The query's words marked in a result. Text nodes and <mark> only.
function markTerms(text, q) {
  const terms = q.toLowerCase().split(/\s+/).filter((t) => t.length >= 2);
  const lower = text.toLowerCase();
  const out = [];
  let i = 0;
  while (i < text.length) {
    let best = -1, len = 0;
    for (const t of terms) {
      const j = lower.indexOf(t, i);
      if (j >= 0 && (best < 0 || j < best)) { best = j; len = t.length; }
    }
    if (best < 0 || lower.length !== text.length) break;
    out.push(text.slice(i, best), el("mark", { text: text.slice(best, best + len) }));
    i = best + len;
  }
  out.push(text.slice(i));
  return out;
}

function resultItem(m) {
  const ch = S.channels.get(m.channel_id);
  const where = (ch ? channelTitle(ch) : "") + (m.thread_root ? " · in a thread" : "");
  const li = el("li", { "data-id": String(m.id), tabindex: "0" },
    el("span", { class: "where", text: where }),
    el("span", { class: "who", text: userName(m.user_id) }),
    el("time", { datetime: new Date(m.created_at).toISOString(), text: new Date(m.created_at).toLocaleString() }),
    el("div", { class: "body" }, ...markTerms(m.body, SR.q)));
  const go = async () => {
    closeSearch();
    if (S.current !== m.channel_id) await openChannel(m.channel_id);
    if (m.thread_root) openThread(m.thread_root);
  };
  li.addEventListener("click", go);
  li.addEventListener("keydown", (ev) => { if (ev.key === "Enter") go(); });
  return li;
}

async function runSearch(more) {
  const q = SR.q;
  const before = more && SR.oldest ? `&before=${SR.oldest}` : "";
  $("search-status").textContent = more ? "" : "Searching…";
  let res;
  try {
    res = await api("GET", `/api/search?q=${encodeURIComponent(q)}&limit=20${before}`);
  } catch (e) {
    if (q === SR.q) { $("search-status").textContent = e.message; $("search-results").replaceChildren(); $("search-more").hidden = true; }
    return;
  }
  if (q !== SR.q) return; // a newer search started
  const items = res.results.map(resultItem);
  if (more) $("search-results").append(...items); else $("search-results").replaceChildren(...items);
  if (res.results.length) SR.oldest = res.results[res.results.length - 1].id;
  const n = $("search-results").children.length;
  $("search-status").textContent = n ? "" : "No messages found.";
  $("search-more").hidden = res.results.length < 20;
}

$("search-form").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const q = $("search-input").value.trim();
  if (!q) return;
  closeThread();
  SR.q = q;
  SR.oldest = null;
  $("search-title").textContent = `Search: ${q}`;
  $("search").hidden = false;
  $("app").classList.add("search-open");
  runSearch(false);
});
$("search-more").addEventListener("click", () => runSearch(true));
$("search-close").addEventListener("click", closeSearch);

start();
