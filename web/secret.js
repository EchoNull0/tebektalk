// Secret chats in the web client: one-to-one, end-to-end encrypted between
// this browser and one device of the other person (web/e2ee.js does the
// cryptography). Keys, sessions and the readable messages live only in this
// browser (IndexedDB), per signed-in person; the server relays ciphertext.
//
// Uses app.js's globals: $, el, api, S, userName.
"use strict";
(function () {
  const E = window.TalkE2EE;
  const PREKEYS_LOW = 20; // refill below this many one-time prekeys
  const PREKEYS_ADD = 50;
  const SPK_ROTATE_MS = 7 * 86400 * 1000;
  const LOCK = "tebektalk-secret"; // one tab at a time changes keys and sessions

  // ---------- storage (IndexedDB, one key-value store) ----------
  let dbPromise = null;
  function db() {
    if (!dbPromise) {
      dbPromise = new Promise((resolve, reject) => {
        const r = indexedDB.open("tebektalk-secret", 1);
        r.onupgradeneeded = () => r.result.createObjectStore("kv");
        r.onsuccess = () => resolve(r.result);
        r.onerror = () => reject(r.error);
      });
    }
    return dbPromise;
  }
  async function kv(mode, fn) {
    const d = await db();
    return new Promise((resolve, reject) => {
      const t = d.transaction("kv", mode);
      const store = t.objectStore("kv");
      let out;
      Promise.resolve(fn(store)).then((v) => { out = v; });
      t.oncomplete = () => resolve(out);
      t.onerror = () => reject(t.error);
      t.onabort = () => reject(t.error);
    });
  }
  const req = (r) => new Promise((resolve, reject) => { r.onsuccess = () => resolve(r.result); r.onerror = () => reject(r.error); });
  const get = (key) => kv("readonly", (s) => req(s.get(key)));
  const put = (key, value) => kv("readwrite", (s) => { s.put(value, key); });
  const del = (key) => kv("readwrite", (s) => { s.delete(key); });
  // Keys are per signed-in person on this browser.
  const k = (what, id) => `${S.me.id}:${what}${id === undefined ? "" : ":" + id}`;

  // Web Locks keep two tabs from using the same message key; without them
  // (old browsers) the work simply runs.
  function locked(fn) {
    if (navigator.locks) return navigator.locks.request(LOCK, fn);
    return fn();
  }

  // ---------- state ----------
  const X = {
    device: null, // { keys (e2ee device), id (server), spkAt }
    chats: new Map(), // id -> { id, peerUser, peerDevice, myDevice, ended, messages: [] }
    current: null,
    unread: new Set(),
    pulling: null,
    generation: 0,
  };

  function note(text) { $("secret-note").textContent = text || ""; }

  async function ensureDevice() {
    const server = await api("GET", "/api/secret");
    let saved = await get(k("device"));
    if (saved && !server.devices.some((d) => d.id === saved.id)) {
      // Removed elsewhere: its keys are useless now.
      await forgetAll();
      saved = null;
    }
    if (!saved) {
      const keys = await E.newDevice(PREKEYS_ADD);
      const label = (navigator.userAgentData?.platform || navigator.platform || "browser").slice(0, 40);
      const d = await api("POST", "/api/secret/devices", { label, ...E.publicBundle(keys) });
      saved = { id: d.id, keys, spkAt: Date.now() };
      await put(k("device"), saved);
      return { saved, server: await api("GET", "/api/secret") };
    }
    return { saved, server };
  }

  async function upkeep(saved, server) {
    const mine = server.devices.find((d) => d.id === saved.id);
    const body = {};
    if (mine && mine.prekeys < PREKEYS_LOW) {
      body.opks = await E.addOneTimePrekeys(saved.keys, PREKEYS_ADD);
    }
    if (Date.now() - (saved.spkAt || 0) > SPK_ROTATE_MS) {
      await E.rotateSignedPrekey(saved.keys, saved.keys.spk.id + 1);
      body.spk = { id: saved.keys.spk.id, pub: E.b64(saved.keys.spk.pub), sig: E.b64(saved.keys.spk.sig) };
      saved.spkAt = Date.now();
    }
    if (body.opks || body.spk) {
      // Stored first: the private halves must exist before anyone can use them.
      await put(k("device"), saved);
      await api("POST", `/api/secret/devices/${saved.id}`, body);
    }
  }

  async function loadChats(server) {
    const index = (await get(k("chats"))) || [];
    X.chats = new Map();
    for (const id of index) {
      const c = await get(k("chat", id));
      if (c) X.chats.set(id, c);
    }
    for (const c of server.chats) await learnChat(c);
    // Chats the server no longer lists have ended.
    const open = new Set(server.chats.map((c) => c.id));
    for (const c of X.chats.values()) {
      if (!c.ended && !open.has(c.id)) { c.ended = true; await saveChat(c); }
    }
  }

  async function saveChat(c) {
    await put(k("chat", c.id), c);
    await put(k("chats"), [...X.chats.keys()]);
  }

  /// A chat from the server: kept if it involves this device.
  async function learnChat(c) {
    const mineIsA = c.a_device === X.device.id;
    if (!mineIsA && c.b_device !== X.device.id) return null;
    let chat = X.chats.get(c.id);
    if (!chat) {
      chat = {
        id: c.id,
        peerUser: mineIsA ? c.b_user : c.a_user,
        peerDevice: mineIsA ? c.b_device : c.a_device,
        myDevice: X.device.id,
        ended: c.ended_at != null,
        messages: [],
      };
      X.chats.set(c.id, chat);
      await saveChat(chat);
    }
    return chat;
  }

  // ---------- receiving ----------
  /// Fetches, decrypts and stores what waits for this device, then lets the
  /// server forget it. One pass at a time.
  function pull() {
    if (!X.pulling) {
      X.pulling = locked(pullOnce).finally(() => { X.pulling = null; });
    }
    return X.pulling;
  }

  async function pullOnce() {
    if (!X.device) return;
    for (;;) {
      const { messages } = await api("GET", `/api/secret/inbox?device=${X.device.id}&limit=100`);
      if (!messages.length) return;
      for (const m of messages) await receiveOne(m);
      await api("POST", "/api/secret/inbox/ack", { device: X.device.id, upto: messages[messages.length - 1].id });
      if (messages.length < 100) return;
    }
  }

  async function receiveOne(m) {
    let chat = X.chats.get(m.chat_id);
    if (!chat) {
      const server = await api("GET", "/api/secret");
      const c = server.chats.find((x) => x.id === m.chat_id);
      chat = c ? await learnChat(c) : null;
      if (!chat) return; // ended before we saw it
    }
    let session = await get(k("session", chat.id));
    let text;
    try {
      let r;
      if (!session) {
        const saved = await get(k("device"));
        r = await E.acceptSession(saved.keys, m.data);
        await put(k("device"), saved); // its one-time prekey is used up
      } else {
        r = await E.decrypt(session, m.data);
      }
      session = r.session;
      const body = JSON.parse(r.plaintext);
      if (body.t === "hello") {
        // Opens the session so this side can write first; not shown.
        await put(k("session", chat.id), session);
        return;
      }
      text = typeof body.text === "string" ? body.text : null;
    } catch (e) {
      if (/already received/.test(e.message)) return; // a resend
      text = null;
    }
    if (session) await put(k("session", chat.id), session);
    chat.messages.push({
      id: "in" + m.id,
      dir: "in",
      text,
      at: m.created_at * 1000,
    });
    await saveChat(chat);
    if (X.current === chat.id) render(true);
    else { X.unread.add(chat.id); renderList(); }
  }

  // ---------- sending ----------
  async function send(text) {
    const chat = X.chats.get(X.current);
    if (!chat || chat.ended || !text.trim()) return;
    // The starter's first, invisible message may still be on its way.
    for (let i = 0; i < 20 && !(await get(k("session", chat.id))); i++) {
      await pull().catch(() => {});
      if (!(await get(k("session", chat.id)))) await new Promise((r) => setTimeout(r, 250));
    }
    if (!(await get(k("session", chat.id)))) {
      note("The other device has not opened this chat yet; try again in a moment.");
      $("secret-compose").value = text;
      return;
    }
    const entry = { id: "out" + Date.now() + Math.random(), dir: "out", text, at: Date.now(), pending: true };
    chat.messages.push(entry);
    render(true);
    let message;
    await locked(async () => {
      const session = await get(k("session", chat.id));
      const r = await E.encrypt(session, JSON.stringify({ t: "text", text }));
      // The new state is kept before sending: a message key is never used
      // twice, even if this send fails and the text is sent again.
      await put(k("session", chat.id), r.session);
      message = r.message;
    });
    await deliver(chat, entry, message);
  }

  async function deliver(chat, entry, message) {
    try {
      await api("POST", `/api/secret/chats/${chat.id}/messages`, { from_device: chat.myDevice, data: message });
      entry.pending = false;
      entry.failed = false;
    } catch (e) {
      if (e.status === 409) { chat.ended = true; }
      entry.failed = true;
      entry.retry = message; // the same ciphertext is safe to send again
    }
    const toSave = { ...chat, messages: chat.messages.map(({ retry, ...m }) => m) };
    await put(k("chat", chat.id), toSave);
    if (X.current === chat.id) render(true);
  }

  // ---------- starting ----------
  async function startWith(userId) {
    const { devices } = await api("GET", `/api/secret/users/${userId}/devices`);
    if (!devices.length) {
      note(`${userName(userId)} has no device with secret chats yet (they appear once the person signs in with a current browser).`);
      return;
    }
    let peer = devices[devices.length - 1];
    if (devices.length > 1) {
      const pick = prompt(
        `${userName(userId)} has ${devices.length} devices. Which one?\n` +
          devices.map((d, i) => `${i + 1}: ${d.label || "device"} (since ${new Date(d.created_at * 1000).toLocaleDateString()})`).join("\n"),
        String(devices.length),
      );
      const i = Number(pick) - 1;
      if (!(i >= 0 && i < devices.length)) return;
      peer = devices[i];
    }
    await locked(async () => {
      const r = await api("POST", "/api/secret/chats", { device_id: X.device.id, peer_device: peer.id });
      const saved = await get(k("device"));
      const session = await E.startSession(saved.keys, r.bundle);
      // A first, invisible message carries the start, so the other side has
      // the session at once and can write first.
      const hello = await E.encrypt(session, JSON.stringify({ t: "hello" }));
      await put(k("session", r.chat.id), hello.session);
      await learnChat(r.chat);
      await api("POST", `/api/secret/chats/${r.chat.id}/messages`, { from_device: X.device.id, data: hello.message });
    });
    renderList();
    const chat = [...X.chats.values()].filter((c) => c.peerDevice === peer.id && !c.ended).pop();
    if (chat) open(chat.id);
  }

  // ---------- screens ----------
  function renderList() {
    if (!S.me) return;
    const sel = $("new-secret-user");
    const prev = sel.value;
    sel.replaceChildren(...[...S.users.values()]
      .filter((u) => u.id !== S.me.id && u.role !== "guest" && !u.bot)
      .sort((a, b) => a.display_name.localeCompare(b.display_name))
      .map((u) => el("option", { value: String(u.id), text: u.display_name })));
    sel.value = prev;
    $("new-secret").hidden = !X.device;
    const chats = [...X.chats.values()].sort((a, b) => b.id - a.id);
    $("secrets").replaceChildren(...chats.map((c) => {
      const a = el("a", { href: `#s${c.id}`, text: "🔐 " + userName(c.peerUser) + (c.ended ? " (ended)" : "") });
      if (c.id === X.current) a.classList.add("current");
      if (X.unread.has(c.id)) a.classList.add("unread");
      a.addEventListener("click", (e) => { e.preventDefault(); open(c.id); });
      return el("li", {}, a);
    }));
  }

  function messageItem(m) {
    const li = el("li", { class: "message" + (m.dir === "out" ? " own" : "") });
    const who = m.dir === "out" ? S.me.display_name : userName(X.chats.get(X.current).peerUser);
    li.append(el("div", { class: "meta" },
      el("strong", { text: who }), " ",
      el("time", { text: new Date(m.at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" }) })));
    if (m.text == null) li.append(el("p", { class: "error", text: "This message could not be decrypted." }));
    else li.append(el("p", { class: "body", text: m.text }));
    if (m.pending && !m.failed) li.append(el("span", { class: "note", text: "sending…" }));
    if (m.failed) {
      const b = el("button", { type: "button", class: "link", text: "Not sent. Retry" });
      b.addEventListener("click", () => {
        const chat = X.chats.get(X.current);
        if (m.retry) deliver(chat, m, m.retry);
      });
      li.append(b);
    }
    return li;
  }

  function render(toBottom) {
    const chat = X.chats.get(X.current);
    if (!chat) return;
    const q = $("secret-search").value.trim().toLowerCase();
    const shown = q ? chat.messages.filter((m) => m.text && m.text.toLowerCase().includes(q)) : chat.messages;
    $("secret-messages").replaceChildren(...shown.map(messageItem));
    $("secret-title").textContent = "🔐 " + userName(chat.peerUser);
    $("secret-composer").hidden = chat.ended;
    $("secret-ended").hidden = !chat.ended;
    $("secret-end").hidden = chat.ended;
    if (toBottom) $("secret-scroller").scrollTop = $("secret-scroller").scrollHeight;
  }

  function open(id) {
    if (!X.chats.has(id)) return;
    // Leave the channel view.
    if (S.current != null) {
      S.current = null;
      if (typeof renderSidebar === "function") renderSidebar();
    }
    X.current = id;
    X.unread.delete(id);
    $("channel").hidden = true;
    $("secret").hidden = false;
    $("secret-safety-text").hidden = true;
    $("secret-search").value = "";
    render(true);
    renderList();
    $("secret-compose").focus();
  }

  function close() {
    if (X.current == null) return;
    X.current = null;
    $("secret").hidden = true;
    $("channel").hidden = false;
    renderList();
  }

  async function showSafety() {
    const chat = X.chats.get(X.current);
    const session = chat && (await get(k("session", chat.id)));
    if (!session) return;
    const saved = await get(k("device"));
    const n = await E.safetyNumber(saved.keys.ikPub, saved.keys.skPub, session.theirIk, session.theirSk);
    const p = $("secret-safety-text");
    p.textContent = `Safety number: ${n}. Compare it with ${userName(chat.peerUser)} in person or by phone. If both see the same number, nobody is in between.`;
    p.hidden = false;
  }

  async function endChat() {
    const chat = X.chats.get(X.current);
    if (!chat || !confirm("End this secret chat? Neither of you can send in it afterwards.")) return;
    try { await api("POST", `/api/secret/chats/${chat.id}/end`, {}); } catch (_) { /* ended anyway */ }
    chat.ended = true;
    await saveChat(chat);
    await del(k("session", chat.id));
    render();
    renderList();
  }

  async function forget() {
    const chat = X.chats.get(X.current);
    if (!chat || !confirm("Delete this chat's messages from this browser? They cannot be recovered.")) return;
    X.chats.delete(chat.id);
    await del(k("chat", chat.id));
    await del(k("session", chat.id));
    await put(k("chats"), [...X.chats.keys()]);
    close();
  }

  async function forgetAll() {
    const index = (await get(k("chats"))) || [];
    for (const id of index) {
      await del(k("chat", id));
      await del(k("session", id));
    }
    await del(k("chats"));
    await del(k("device"));
  }

  $("new-secret").addEventListener("submit", (ev) => {
    ev.preventDefault();
    const id = Number($("new-secret-user").value);
    if (id) startWith(id).catch((e) => note(e.message));
  });
  $("secret-composer").addEventListener("submit", (ev) => {
    ev.preventDefault();
    const text = $("secret-compose").value;
    $("secret-compose").value = "";
    send(text).catch((e) => note(e.message));
  });
  $("secret-compose").addEventListener("keydown", (ev) => {
    if (ev.key === "Enter" && !ev.shiftKey && !ev.isComposing) {
      ev.preventDefault();
      $("secret-composer").requestSubmit();
    }
  });
  $("secret-safety").addEventListener("click", () => showSafety().catch((e) => note(e.message)));
  $("secret-end").addEventListener("click", () => endChat().catch((e) => note(e.message)));
  $("secret-forget").addEventListener("click", () => forget().catch((e) => note(e.message)));
  $("secret-search").addEventListener("input", () => render());
  $("secret-search-form").addEventListener("submit", (ev) => ev.preventDefault());

  window.Secret = {
    async start(openId) {
      const gen = ++X.generation;
      X.device = null;
      X.chats = new Map();
      note("");
      renderList();
      if (!E || !window.isSecureContext || !window.indexedDB || S.me.role === "guest") {
        note(S.me.role === "guest" ? "" : "Secret chats need a secure (https) page.");
        return;
      }
      try {
        await locked(async () => {
          const { saved, server } = await ensureDevice();
          if (gen !== X.generation) return;
          X.device = saved;
          await upkeep(saved, server);
          await loadChats(server);
        });
        renderList();
        await pull();
        if (openId) open(openId);
      } catch (e) {
        note("Secret chats unavailable: " + e.message);
      }
    },
    stop() {
      X.generation++;
      close();
      X.device = null;
      X.chats = new Map();
      $("secrets").replaceChildren();
    },
    onEvent(kind, d) {
      if (!X.device) return;
      if (kind === "secret_message") {
        if (d.to_device === X.device.id) pull().catch(() => {});
      } else if (kind === "secret_chat_started") {
        learnChat(d).then(renderList);
      } else if (kind === "secret_chat_ended") {
        const c = X.chats.get(d.id);
        if (c && !c.ended) {
          c.ended = true;
          saveChat(c).then(() => del(k("session", c.id)));
          if (X.current === c.id) render();
          renderList();
        }
      }
    },
    open,
    close,
    renderList,
  };
})();
