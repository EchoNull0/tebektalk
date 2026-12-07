// Avatar mode for calls: instead of the camera picture, the others see a
// drawn face that moves with you. No video leaves the browser while it is
// on; what goes out is a few numbers (how open the mouth is), about fifteen
// times a second, over a WebRTC data channel straight to each peer. The
// server never sees them.
//
// This first version moves the mouth with your voice (microphone level).
// Following the face itself (camera landmarks, worked out in the browser)
// can come later and send more numbers on the same channel.
"use strict";
(function () {
  const A = {
    on: false,
    channels: new Map(), // user id -> RTCDataChannel
    remote: new Map(), // user id -> { on, m, max, at, canvas }
    audio: null, // { ctx, analyser, buf }
    mouth: 0,
    timer: 0,
    frame: 0,
    hooks: null, // from call.js: { peers(), local(), tile(id) }
  };
  const SEND_MS = 66;

  const hue = (id) => (id * 137) % 360;

  function draw(canvas, id, mouth, t) {
    const w = canvas.clientWidth || 320;
    const h = canvas.clientHeight || 240;
    if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
    const g = canvas.getContext("2d");
    g.fillStyle = "#1b2027";
    g.fillRect(0, 0, w, h);
    const r = Math.min(w, h) * 0.32;
    const cx = w / 2;
    const cy = h / 2 + Math.sin(t / 700 + id) * r * 0.03;
    g.fillStyle = `hsl(${hue(id)} 55% 62%)`;
    g.beginPath();
    g.arc(cx, cy, r, 0, Math.PI * 2);
    g.fill();
    // Eyes, blinking now and then (not all at the same moment).
    const blink = (t + id * 1300) % 4200 < 130 ? 0.12 : 1;
    g.fillStyle = "#1b2027";
    for (const dx of [-0.35, 0.35]) {
      g.beginPath();
      g.ellipse(cx + dx * r, cy - 0.2 * r, 0.09 * r, 0.12 * r * blink, 0, 0, Math.PI * 2);
      g.fill();
    }
    const open = Math.max(0.03, Math.min(1, mouth));
    g.beginPath();
    g.ellipse(cx, cy + 0.38 * r, 0.28 * r, open * 0.3 * r, 0, 0, Math.PI * 2);
    g.fill();
  }

  /// How loud the microphone is now, as a mouth opening from 0 to 1.
  function level() {
    const a = A.audio;
    const local = A.hooks && A.hooks.local();
    if (!a || !local || local.getAudioTracks().every((t) => !t.enabled)) return 0;
    a.analyser.getFloatTimeDomainData(a.buf);
    let sum = 0;
    for (const v of a.buf) sum += v * v;
    const rms = Math.sqrt(sum / a.buf.length);
    return Math.min(1, Math.max(0, (rms - 0.01) * 8));
  }

  function listen(local) {
    const track = local.getAudioTracks()[0];
    if (!track || A.audio) return;
    const ctx = new AudioContext();
    const analyser = ctx.createAnalyser();
    analyser.fftSize = 512;
    ctx.createMediaStreamSource(new MediaStream([track])).connect(analyser);
    ctx.resume().catch(() => {});
    A.audio = { ctx, analyser, buf: new Float32Array(analyser.fftSize) };
  }

  function send(msg) {
    const text = JSON.stringify(msg);
    for (const ch of A.channels.values()) {
      if (ch.readyState === "open") {
        try { ch.send(text); } catch (e) { /* closing */ }
      }
    }
  }

  function tick() {
    // Quick to open, slower to close, so speech does not flicker.
    const now = level();
    A.mouth = now > A.mouth ? now : A.mouth * 0.6 + now * 0.4;
    send({ on: true, m: Math.round(A.mouth * 100) / 100 });
  }

  /// Stops or restarts the camera picture going to a peer. The receiver
  /// tells the kind even while nothing is being sent.
  function videoOut(pc, on) {
    const local = A.hooks.local();
    const cam = local && local.getVideoTracks()[0];
    if (on && !cam) return;
    for (const t of pc.getTransceivers()) {
      if (t.receiver.track.kind === "video" && !t.stopped) t.sender.replaceTrack(on ? cam : null).catch(() => {});
    }
  }

  function videoOutAll(on) {
    for (const p of A.hooks.peers().values()) videoOut(p.pc, on);
  }

  function canvasIn(box, id) {
    let c = box.querySelector("canvas.avatar");
    if (!c) {
      c = el("canvas", { class: "avatar", "data-user": String(id) });
      box.prepend(c);
    }
    return c;
  }

  function showRemote(id) {
    const r = A.remote.get(id);
    const box = A.hooks.tile(id);
    const video = box.querySelector("video");
    const c = canvasIn(box, id);
    c.hidden = !r.on;
    video.hidden = r.on;
    r.canvas = c;
  }

  function animate(t) {
    A.frame = 0;
    let any = false;
    for (const [id, r] of A.remote) {
      if (!r.on || !r.canvas) continue;
      // No word for a while (a dropped connection): close the mouth.
      draw(r.canvas, id, t - r.at > 1000 ? 0 : r.m, t);
      any = true;
    }
    const self = $("call-self-avatar");
    if (A.on) {
      draw(self, S.me.id, A.mouth, t);
      any = true;
    }
    if (any) A.frame = requestAnimationFrame(animate);
  }

  function wake() {
    if (!A.frame) A.frame = requestAnimationFrame(animate);
  }

  function render() {
    $("call-avatar").textContent = A.on ? "Show camera" : "Avatar";
    $("call-self").hidden = A.on;
    $("call-self-avatar").hidden = !A.on;
  }

  window.Avatar = {
    init(hooks) { A.hooks = hooks; },

    /// A new connection to a peer: its avatar channel. Called before the
    /// connection is negotiated; both sides make the same channel (id 0), so
    /// no extra signalling is needed.
    attach(id, pc) {
      const ch = pc.createDataChannel("avatar", { negotiated: true, id: 0, ordered: false, maxRetransmits: 0 });
      A.channels.set(id, ch);
      ch.onmessage = (ev) => {
        let d;
        try { d = JSON.parse(ev.data); } catch (e) { return; }
        if (typeof d !== "object" || !d) return;
        const r = A.remote.get(id) || { on: false, m: 0, max: 0, at: 0, canvas: null };
        const was = r.on;
        r.on = d.on === true;
        r.m = Number.isFinite(d.m) ? Math.min(1, Math.max(0, d.m)) : 0;
        r.max = Math.max(r.max, r.m);
        r.at = performance.now();
        A.remote.set(id, r);
        if (was !== r.on || !r.canvas) showRemote(id);
        if (r.on) wake();
      };
      if (A.on) videoOut(pc, false);
    },

    detach(id) {
      const ch = A.channels.get(id);
      if (ch) ch.close();
      A.channels.delete(id);
      A.remote.delete(id);
    },

    toggle() {
      const local = A.hooks.local();
      if (!local) return;
      A.on = !A.on;
      if (A.on) {
        listen(local);
        videoOutAll(false);
        A.timer = setInterval(tick, SEND_MS);
        wake();
      } else {
        clearInterval(A.timer);
        A.timer = 0;
        A.mouth = 0;
        send({ on: false });
        videoOutAll(true);
      }
      render();
    },

    /// The call is over: forget everything.
    reset() {
      clearInterval(A.timer);
      A.timer = 0;
      A.on = false;
      A.mouth = 0;
      for (const id of [...A.channels.keys()]) this.detach(id);
      if (A.audio) A.audio.ctx.close().catch(() => {});
      A.audio = null;
      render();
    },

    /// For tests.
    state() {
      const remote = {};
      for (const [id, r] of A.remote) remote[id] = { on: r.on, m: r.m, max: r.max };
      let video = 0;
      for (const p of A.hooks.peers().values()) {
        for (const s of p.pc.getSenders()) if (s.track && s.track.kind === "video") video += 1;
      }
      return { on: A.on, mouth: A.mouth, remote, videoSending: video };
    },
  };
})();
