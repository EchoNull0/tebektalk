// Live captions in calls. Each browser turns only its own speaker's voice
// into text, on the device, and sends the text to the others over a data
// channel; the server never hears or sees it.
//
// The browser's speech recogniser (Web Speech API) sends the voice to a
// speech service unless asked to process locally. So captions are only
// offered where `processLocally` is supported and the language's model is on
// the device (or can be installed); there is no fallback to a service.
// Reading others' captions works in every browser.
// Uses app.js's globals: $, el, userName.
"use strict";
(function () {
  const MAX = 300; // characters in one caption
  const KEEP_MS = 6000; // a finished caption stays this long
  const LANGS = [["ko-KR", "한국어"], ["en-US", "English"], ["ja-JP", "日本語"], ["zh-CN", "中文"]];
  const KEY = "tebektalk.captions.lang";

  const P = {
    hooks: null,
    channels: new Map(), // user id -> RTCDataChannel
    on: false,
    rec: null,
    seq: 0, // the caption being spoken; a new number after each final one
  };

  /// What a peer sent, made safe to show: text is cut and must be a
  /// string, `fin` is a boolean. Anything else is dropped (null).
  function clean(d) {
    if (typeof d !== "object" || !d || typeof d.text !== "string") return null;
    const seq = Number.isSafeInteger(d.seq) && d.seq >= 0 ? d.seq : 0;
    const text = d.text.replace(/[\u0000-\u001f\u007f]/g, " ").trim().slice(0, MAX);
    return { seq, text, fin: d.fin === true };
  }

  const Recogniser = () => window.SpeechRecognition || window.webkitSpeechRecognition;

  /// Whether captions can be made on this device for `lang`: "available",
  /// "downloadable", "downloading" or "unavailable". Never "available" when
  /// the browser cannot promise to keep the voice on the device.
  async function availability(lang) {
    const R = Recogniser();
    if (!R || !("processLocally" in R.prototype) || typeof R.available !== "function") return "unavailable";
    try {
      return await R.available({ langs: [lang], processLocally: true });
    } catch (e) {
      return "unavailable";
    }
  }

  function lang() {
    const sel = $("call-captions-lang");
    return sel.value || LANGS[0][0];
  }

  function status(text) { $("call-status").textContent = text || ""; }

  function send(msg) {
    const s = JSON.stringify(msg);
    for (const ch of P.channels.values()) if (ch.readyState === "open") ch.send(s);
  }

  /// Shows a caption under a tile (`id`), or under one's own picture.
  function show(id, c) {
    const box = id === null ? $("call-self-caption") : captionBox(id);
    if (!box) return;
    box.textContent = c.text;
    box.hidden = !c.text;
    clearTimeout(box._timer);
    if (c.fin) box._timer = setTimeout(() => { box.hidden = true; box.textContent = ""; }, KEEP_MS);
  }

  function captionBox(id) {
    const tile = P.hooks.tile(id);
    if (!tile) return null;
    let box = tile.querySelector(".caption");
    if (!box) {
      box = el("p", { class: "caption", "aria-live": "polite", hidden: "" });
      tile.append(box);
    }
    return box;
  }

  /// A recognised piece of speech: shown to oneself and sent, unless the
  /// microphone is muted.
  function spoken(text, fin) {
    const local = P.hooks.local();
    if (local && local.getAudioTracks().every((t) => !t.enabled)) return;
    const c = clean({ seq: P.seq, text, fin });
    if (!c || !c.text) return;
    show(null, c);
    send(c);
    if (fin) P.seq += 1;
  }

  function listen() {
    const R = Recogniser();
    const rec = new R();
    rec.lang = lang();
    rec.processLocally = true;
    rec.continuous = true;
    rec.interimResults = true;
    rec.onresult = (ev) => {
      for (let i = ev.resultIndex; i < ev.results.length; i++) {
        const r = ev.results[i];
        spoken(r[0].transcript, r.isFinal);
      }
    };
    rec.onerror = (ev) => {
      // "no-speech" and "aborted" are part of normal use.
      if (ev.error === "no-speech" || ev.error === "aborted") return;
      status("Captions stopped: " + ev.error);
      stop();
    };
    // The recogniser stops by itself after a while; go on while wanted.
    rec.onend = () => { if (P.on && P.rec === rec) start(rec); };
    P.rec = rec;
    start(rec);
  }

  function start(rec) {
    // Newer browsers can listen to the call's own microphone track.
    const track = P.hooks.local() && P.hooks.local().getAudioTracks()[0];
    try {
      if (track) rec.start(track);
      else rec.start();
    } catch (e) {
      try { rec.start(); } catch (e2) { status("Captions could not start: " + e2.message); stop(); }
    }
  }

  function stop() {
    P.on = false;
    const rec = P.rec;
    P.rec = null;
    if (rec) { try { rec.abort(); } catch (e) { /* already stopped */ } }
    show(null, { text: "", fin: false });
    render();
  }

  async function toggle() {
    if (P.on) { stop(); return; }
    const l = lang();
    let a = await availability(l);
    if (a === "downloadable" || a === "downloading") {
      if (a === "downloadable" && !confirm("Captions need this language's speech model on this device (a one-time download by the browser). Download it?")) return;
      status("Getting the speech model…");
      let ok = false;
      try { ok = await Recogniser().install({ langs: [l] }); } catch (e) { ok = false; }
      a = ok ? "available" : "unavailable";
    }
    if (a !== "available") {
      status("Captions need on-device speech recognition, which this browser does not offer for this language. Your voice is never sent to a speech service.");
      return;
    }
    status("");
    P.on = true;
    listen();
    render();
  }

  function render() {
    const b = $("call-captions");
    b.textContent = P.on ? "Captions off" : "Captions";
    b.setAttribute("aria-pressed", String(P.on));
  }

  function choosers() {
    const sel = $("call-captions-lang");
    const own = navigator.language || "";
    const langs = [...LANGS];
    if (own && !langs.some(([v]) => v.toLowerCase() === own.toLowerCase())) langs.push([own, own]);
    for (const [v, name] of langs) sel.append(el("option", { value: v }, name));
    let saved = null;
    try { saved = localStorage.getItem(KEY); } catch (e) { /* no storage */ }
    const want = saved || own;
    const hit = langs.find(([v]) => v.toLowerCase() === want.toLowerCase()) ||
      langs.find(([v]) => v.slice(0, 2) === want.slice(0, 2));
    if (hit) sel.value = hit[0];
    sel.addEventListener("change", () => {
      try { localStorage.setItem(KEY, sel.value); } catch (e) { /* no storage */ }
      if (P.on) { stop(); toggle(); }
    });
  }

  window.Captions = {
    init(hooks) {
      P.hooks = hooks;
      choosers();
      $("call-captions").addEventListener("click", toggle);
      render();
    },

    /// A new connection to a peer: its captions channel (id 1, in order,
    /// reliable). Made before the connection is negotiated, as the avatar's.
    attach(id, pc) {
      const ch = pc.createDataChannel("captions", { negotiated: true, id: 1 });
      P.channels.set(id, ch);
      ch.onmessage = (ev) => {
        let d;
        try { d = JSON.parse(ev.data); } catch (e) { return; }
        const c = clean(d);
        if (c) show(id, c);
      };
    },

    detach(id) {
      const ch = P.channels.get(id);
      if (ch) ch.close();
      P.channels.delete(id);
    },

    reset() {
      stop();
      for (const id of [...P.channels.keys()]) this.detach(id);
      P.seq = 0;
    },

    /// For tests: as if the recogniser heard `text`.
    feed(text, fin) { spoken(text, fin); },
    /// For tests.
    state() { return { on: P.on, open: [...P.channels.values()].filter((c) => c.readyState === "open").length }; },
    availability,
    clean,
  };
})();
