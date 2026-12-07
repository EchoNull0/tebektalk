// Avatar mode for calls: instead of the camera picture, the others see a
// drawn face that moves with you. No video leaves the browser while it is
// on; what goes out is a few numbers (how open the mouth is), about fifteen
// times a second, over a WebRTC data channel straight to each peer. The
// server never sees them.
//
// When the server has the face-tracking kit (serve --avatar-kit), the face
// is followed in this browser (MediaPipe's face landmarker on the camera
// picture): head tilt and turn, blinks, mouth and smile. Without it, or
// while no face is seen, the mouth moves with your voice (microphone level).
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
    face: null, // what is sent and drawn for us: see clean()
    look: { k: 0, h: null }, // our chosen look: see LOOKS and clean()
  };
  const SEND_MS = 66;

  // Face tracking: loaded on first use and kept for later calls.
  const K = {
    state: "off", // off | none (no kit on the server) | loading | ready | failed
    lm: null, // the FaceLandmarker
    video: null, // our camera, for the tracker only (never shown, never sent)
    last: 0,
    seen: null, // the last face found
    seenAt: 0,
    frames: 0,
    forced: null, // for tests: a face to use instead of the camera's
  };
  const KIT = "/avatar-kit/";

  /// The looks one can choose (k in a message is the index), and the
  /// colours (h is a hue; none means one from the user id).
  const LOOKS = ["Round", "Cat", "Bear", "Robot"];
  const COLOURS = [["Red", 0], ["Orange", 30], ["Yellow", 50], ["Green", 120], ["Teal", 170], ["Blue", 210], ["Purple", 270], ["Pink", 320]];
  const STORE = "tebektalk.avatar";

  const clamp = (v, lo, hi) => (Number.isFinite(v) ? Math.min(hi, Math.max(lo, v)) : 0);
  const round = (v) => Math.round(v * 100) / 100;

  /// A face as sent and drawn: mouth m, and when tracked (t), each eye's
  /// closing (bl: the eye on the picture's left, br: right), smile s, and
  /// head roll r (radians), turn y and nod p (-1 to 1). All in the camera
  /// picture's directions; our own preview is mirrored by the page.
  /// The look too: k one of LOOKS (else the first), h a whole hue from 0
  /// to 359 (else null).
  function clean(d) {
    const f = { m: clamp(d.m, 0, 1), t: d.t === 1, ...cleanLook(d) };
    if (f.t) {
      f.bl = clamp(d.bl, 0, 1);
      f.br = clamp(d.br, 0, 1);
      f.s = clamp(d.s, 0, 1);
      f.r = clamp(d.r, -0.6, 0.6);
      f.y = clamp(d.y, -1, 1);
      f.p = clamp(d.p, -1, 1);
    }
    return f;
  }

  function cleanLook(d) {
    const k = Number.isInteger(d && d.k) && d.k >= 0 && d.k < LOOKS.length ? d.k : 0;
    const h = Number.isInteger(d && d.h) && d.h >= 0 && d.h < 360 ? d.h : null;
    return { k, h };
  }

  function loadLook() {
    try { return cleanLook(JSON.parse(localStorage.getItem(STORE) || "{}")); } catch (e) { return cleanLook({}); }
  }

  function saveLook() {
    try { localStorage.setItem(STORE, JSON.stringify(A.look)); } catch (e) { /* private mode */ }
  }

  /// The face landmarker's result for one frame, as a face (or null).
  /// Landmarks are MediaPipe's face mesh: 33 and 263 the outer eye corners,
  /// 234 and 454 the sides of the face, 10 the top of the forehead, 152 the
  /// chin, 1 the tip of the nose.
  function readFace(r, w, h) {
    const p = r && r.faceLandmarks && r.faceLandmarks[0];
    if (!p || p.length < 455 || !(w > 0) || !(h > 0)) return null;
    const bs = {};
    const cats = (r.faceBlendshapes && r.faceBlendshapes[0] && r.faceBlendshapes[0].categories) || [];
    for (const c of cats) bs[c.categoryName] = c.score;
    const X = (i) => p[i].x * w;
    const Y = (i) => p[i].y * h;
    const span = X(454) - X(234);
    const tall = Y(152) - Y(10);
    return clean({
      t: 1,
      m: (bs.jawOpen || 0) * 1.6,
      // The blendshapes name the person's own eyes: their right eye is on
      // the picture's left.
      bl: bs.eyeBlinkRight || 0,
      br: bs.eyeBlinkLeft || 0,
      s: ((bs.mouthSmileLeft || 0) + (bs.mouthSmileRight || 0)) / 2,
      r: Math.atan2(Y(263) - Y(33), X(263) - X(33)),
      y: span > 0 ? ((X(1) - X(234)) / span - 0.5) * 2 : 0,
      p: tall > 0 ? ((Y(1) - Y(10)) / tall - 0.6) * 4 : 0,
    });
  }

  async function loadTracker() {
    if (K.state !== "off") return;
    if (!(S.rtc && S.rtc.avatar_kit)) { K.state = "none"; return; }
    K.state = "loading";
    try {
      const v = await import(`${KIT}vision_bundle.mjs`);
      const files = { wasmLoaderPath: `${KIT}vision_wasm_internal.js`, wasmBinaryPath: `${KIT}vision_wasm_internal.wasm` };
      const opts = (delegate) => ({
        baseOptions: { modelAssetPath: `${KIT}face_landmarker.task`, delegate },
        runningMode: "VIDEO",
        numFaces: 1,
        outputFaceBlendshapes: true,
      });
      try {
        K.lm = await v.FaceLandmarker.createFromOptions(files, opts("GPU"));
      } catch (e) {
        K.lm = await v.FaceLandmarker.createFromOptions(files, opts("CPU"));
      }
      K.state = "ready";
    } catch (e) {
      console.warn("avatar face tracking is not available:", e);
      K.state = "failed";
    }
  }

  function camera() {
    const local = A.hooks && A.hooks.local();
    return local && local.getVideoTracks()[0];
  }

  function watchCamera() {
    const cam = camera();
    if (!cam) return;
    if (!K.video) {
      K.video = document.createElement("video");
      K.video.muted = true;
      K.video.playsInline = true;
    }
    if (!K.video.srcObject || K.video.srcObject.getVideoTracks()[0] !== cam) {
      K.video.srcObject = new MediaStream([cam]);
      K.video.play().catch(() => {});
    }
  }

  function unwatchCamera() {
    if (K.video) { K.video.pause(); K.video.srcObject = null; }
  }

  /// The face in the camera now, or null.
  function track() {
    if (K.forced) return K.forced;
    const cam = camera();
    if (K.state !== "ready" || !K.video || !cam || !cam.enabled || K.video.readyState < 2) return null;
    const now = performance.now();
    if (now <= K.last) return null;
    K.last = now;
    let r;
    try { r = K.lm.detectForVideo(K.video, now); } catch (e) { return null; }
    K.frames += 1;
    return readFace(r, K.video.videoWidth, K.video.videoHeight);
  }

  const hue = (id) => (id * 137) % 360;

  function draw(canvas, id, face, t) {
    const w = canvas.clientWidth || 320;
    const h = canvas.clientHeight || 240;
    if (canvas.width !== w || canvas.height !== h) { canvas.width = w; canvas.height = h; }
    const g = canvas.getContext("2d");
    g.fillStyle = "#1b2027";
    g.fillRect(0, 0, w, h);
    const f = face || { m: 0, t: false, k: 0, h: null };
    const r = Math.min(w, h) * 0.32;
    const look = LOOKS[f.k] || LOOKS[0];
    const hu = f.h === null || f.h === undefined ? hue(id) : f.h;
    const skin = `hsl(${hu} 55% 62%)`;
    const dark = "#1b2027";
    g.save();
    if (f.t) {
      g.translate(w / 2 + f.y * r * 0.15, h / 2 + f.p * r * 0.1);
      g.rotate(f.r);
    } else {
      g.translate(w / 2, h / 2 + Math.sin(t / 700 + id) * r * 0.03);
    }
    head(g, look, r, skin, hu, dark);
    // The features move with the turn of the head, further than the head.
    const fx = f.t ? f.y * r * 0.3 : 0;
    const fy = f.t ? f.p * r * 0.2 : 0;
    face2(g, look, r, fx, fy, hu, dark);
    g.fillStyle = dark;
    // Eyes: closed as tracked, or blinking now and then (not all at the
    // same moment).
    const timer = (t + id * 1300) % 4200 < 130 ? 0.12 : 1;
    for (const [dx, shut] of [[-0.35, f.bl], [0.35, f.br]]) {
      const open = f.t ? Math.max(0.12, 1 - shut) : timer;
      g.beginPath();
      if (look === "Robot") {
        g.fillRect(fx + (dx - 0.1) * r, fy - (0.2 + 0.1 * open) * r, 0.2 * r, 0.2 * r * open);
      } else {
        g.ellipse(fx + dx * r, fy - 0.2 * r, 0.09 * r, 0.12 * r * open, 0, 0, Math.PI * 2);
        g.fill();
      }
    }
    const open = Math.max(0.03, Math.min(1, f.m));
    const smile = f.t ? f.s : 0;
    if (look === "Robot") {
      // A speaker grille that grows with the mouth.
      const mw = (0.5 + 0.1 * smile) * r;
      const mh = Math.max(0.05, open * 0.4) * r;
      g.fillRect(fx - mw / 2, fy + 0.38 * r - mh / 2, mw, mh);
      g.fillStyle = skin;
      for (let i = 1; i < 5; i++) g.fillRect(fx - mw / 2 + (mw * i) / 5 - 0.01 * r, fy + 0.38 * r - mh / 2, 0.02 * r, mh);
    } else if (smile > 0.3 && open < 0.15) {
      g.strokeStyle = dark;
      g.lineWidth = Math.max(2, 0.06 * r);
      g.lineCap = "round";
      g.beginPath();
      g.arc(fx, fy + 0.2 * r, 0.3 * r, Math.PI * 0.2, Math.PI * 0.8);
      g.stroke();
    } else {
      g.beginPath();
      g.ellipse(fx, fy + 0.38 * r, (0.28 + 0.08 * smile) * r, open * 0.3 * r, 0, 0, Math.PI * 2);
      g.fill();
    }
    g.restore();
  }

  /// The head of a look, ears and all, around (0, 0) with radius r.
  function head(g, look, r, skin, hu, dark) {
    g.fillStyle = skin;
    if (look === "Cat") {
      for (const s of [-1, 1]) {
        g.beginPath();
        g.moveTo(s * 0.85 * r, -0.45 * r);
        g.lineTo(s * 0.75 * r, -1.25 * r);
        g.lineTo(s * 0.2 * r, -0.9 * r);
        g.closePath();
        g.fill();
      }
    } else if (look === "Bear") {
      for (const s of [-1, 1]) {
        g.fillStyle = skin;
        g.beginPath();
        g.arc(s * 0.72 * r, -0.72 * r, 0.32 * r, 0, Math.PI * 2);
        g.fill();
        g.fillStyle = `hsl(${hu} 45% 45%)`;
        g.beginPath();
        g.arc(s * 0.72 * r, -0.72 * r, 0.16 * r, 0, Math.PI * 2);
        g.fill();
      }
      g.fillStyle = skin;
    } else if (look === "Robot") {
      g.strokeStyle = skin;
      g.lineWidth = Math.max(2, 0.06 * r);
      g.beginPath();
      g.moveTo(0, -0.9 * r);
      g.lineTo(0, -1.25 * r);
      g.stroke();
      g.beginPath();
      g.arc(0, -1.3 * r, 0.1 * r, 0, Math.PI * 2);
      g.fill();
      g.beginPath();
      g.roundRect(-0.95 * r, -0.9 * r, 1.9 * r, 1.8 * r, 0.25 * r);
      g.fill();
      return;
    }
    g.beginPath();
    g.arc(0, 0, r, 0, Math.PI * 2);
    g.fill();
  }

  /// What a look adds to the face besides eyes and mouth: a cat's nose
  /// and whiskers, a bear's muzzle.
  function face2(g, look, r, fx, fy, hu, dark) {
    if (look === "Cat") {
      g.fillStyle = dark;
      g.beginPath();
      g.moveTo(fx - 0.07 * r, fy + 0.05 * r);
      g.lineTo(fx + 0.07 * r, fy + 0.05 * r);
      g.lineTo(fx, fy + 0.13 * r);
      g.closePath();
      g.fill();
      g.strokeStyle = dark;
      g.lineWidth = Math.max(1, 0.02 * r);
      for (const s of [-1, 1]) {
        for (const dy of [-0.05, 0.05]) {
          g.beginPath();
          g.moveTo(fx + s * 0.25 * r, fy + 0.12 * r);
          g.lineTo(fx + s * 0.7 * r, fy + (0.12 + dy * 2) * r);
          g.stroke();
        }
      }
    } else if (look === "Bear") {
      g.fillStyle = `hsl(${hu} 40% 80%)`;
      g.beginPath();
      g.ellipse(fx, fy + 0.3 * r, 0.42 * r, 0.32 * r, 0, 0, Math.PI * 2);
      g.fill();
      g.fillStyle = dark;
      g.beginPath();
      g.ellipse(fx, fy + 0.08 * r, 0.1 * r, 0.07 * r, 0, 0, Math.PI * 2);
      g.fill();
    }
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
    const at = performance.now();
    const seen = track();
    if (seen) { K.seen = seen; K.seenAt = at; }
    const face = K.seen && at - K.seenAt < 500 ? K.seen : null;
    // Quick to open, slower to close, so speech does not flicker.
    const now = face ? face.m : level();
    A.mouth = now > A.mouth ? now : A.mouth * 0.6 + now * 0.4;
    if (face) {
      // Head movements a little smoothed against the tracker's jitter.
      const was = A.face && A.face.t ? A.face : face;
      const ease = (k) => was[k] * 0.4 + face[k] * 0.6;
      A.face = { ...A.look, m: A.mouth, t: true, bl: face.bl, br: face.br, s: ease("s"), r: ease("r"), y: ease("y"), p: ease("p") };
    } else {
      A.face = { ...A.look, m: A.mouth, t: false };
    }
    const msg = { on: true, m: round(A.mouth), k: A.look.k };
    if (A.look.h !== null) msg.h = A.look.h;
    if (A.face.t) {
      msg.t = 1;
      for (const k of ["bl", "br", "s", "r", "y", "p"]) msg[k] = round(A.face[k]);
    }
    send(msg);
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
      draw(r.canvas, id, t - r.at > 1000 ? { ...cleanLook(r.face), m: 0, t: false } : r.face, t);
      any = true;
    }
    const self = $("call-self-avatar");
    if (A.on) {
      draw(self, S.me.id, A.face || { ...A.look, m: 0, t: false }, t);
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
    $("call-avatar-look").hidden = !A.on;
    $("call-avatar-colour").hidden = !A.on;
  }

  /// The look choosers: filled once, saved in this browser on change.
  function choosers() {
    const look = $("call-avatar-look");
    const colour = $("call-avatar-colour");
    if (!look || look.options.length) return;
    LOOKS.forEach((name, i) => look.append(el("option", { value: String(i) }, name)));
    colour.append(el("option", { value: "" }, "Own colour"));
    for (const [name, h] of COLOURS) colour.append(el("option", { value: String(h) }, name));
    A.look = loadLook();
    look.value = String(A.look.k);
    colour.value = A.look.h === null ? "" : String(A.look.h);
    if (colour.value === "" && A.look.h !== null) A.look.h = null;
    const change = () => {
      A.look = cleanLook({ k: Number(look.value), h: colour.value === "" ? null : Number(colour.value) });
      saveLook();
      if (A.face) Object.assign(A.face, A.look);
      wake();
    };
    look.addEventListener("change", change);
    colour.addEventListener("change", change);
  }

  window.Avatar = {
    init(hooks) { A.hooks = hooks; choosers(); },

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
        const r = A.remote.get(id) || { on: false, m: 0, max: 0, at: 0, canvas: null, face: null };
        const was = r.on;
        r.on = d.on === true;
        r.face = clean(d);
        r.m = r.face.m;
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
        loadTracker().then(() => { if (A.on) watchCamera(); });
        watchCamera();
        videoOutAll(false);
        A.timer = setInterval(tick, SEND_MS);
        wake();
      } else {
        clearInterval(A.timer);
        A.timer = 0;
        A.mouth = 0;
        A.face = null;
        unwatchCamera();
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
      A.face = null;
      K.seen = null;
      unwatchCamera();
      for (const id of [...A.channels.keys()]) this.detach(id);
      if (A.audio) A.audio.ctx.close().catch(() => {});
      A.audio = null;
      render();
    },

    /// For tests.
    state() {
      const remote = {};
      for (const [id, r] of A.remote) remote[id] = { on: r.on, m: r.m, max: r.max, face: r.face };
      let video = 0;
      for (const p of A.hooks.peers().values()) {
        for (const s of p.pc.getSenders()) if (s.track && s.track.kind === "video") video += 1;
      }
      return { on: A.on, mouth: A.mouth, look: { ...A.look }, remote, videoSending: video, tracker: K.state, frames: K.frames };
    },

    /// For tests: use this landmarker result (or none, with null) instead
    /// of the camera's, and the reading of one.
    feed(result, w, h) { K.forced = result ? readFace(result, w, h) : null; },
    readFace,
    clean,
    LOOKS,
  };
})();
