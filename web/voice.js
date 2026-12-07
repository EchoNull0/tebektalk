// Voice messages: record from the microphone in the browser and attach the
// clip like any chosen file, so it can be sent with or without text and goes
// through the same upload (or direct) path. Nothing is sent while recording.
// Uses app.js's global: el.
"use strict";
(function () {
  const MAX_MS = 5 * 60 * 1000; // a clip stops itself after five minutes
  // Opus in WebM (Chrome, Firefox, Edge), then MP4/AAC (Safari). All of the
  // base types are ones the server plays in place.
  const TYPES = ["audio/webm;codecs=opus", "audio/webm", "audio/mp4", "audio/ogg;codecs=opus", "audio/ogg"];
  const EXT = { "audio/webm": "webm", "audio/mp4": "m4a", "audio/ogg": "ogg" };

  /// The recorder type to ask for, or "" for the browser's default.
  function pickType(supported) {
    for (const t of TYPES) {
      try { if (supported(t)) return t; } catch (_) { /* treat as unsupported */ }
    }
    return "";
  }

  /// "audio/webm;codecs=opus" -> "audio/webm" (what the file is labelled).
  function baseType(t) {
    const b = String(t || "").split(";")[0].trim().toLowerCase();
    return b.startsWith("audio/") ? b : "audio/webm";
  }

  /// A name that sorts by time: "Voice 2026-12-08 14.03.22.webm".
  function fileName(d, type) {
    const p = (n) => String(n).padStart(2, "0");
    const ext = EXT[baseType(type)] || "audio";
    return `Voice ${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} `
      + `${p(d.getHours())}.${p(d.getMinutes())}.${p(d.getSeconds())}.${ext}`;
  }

  function clock(ms) {
    const s = Math.floor(ms / 1000);
    return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
  }

  /// A 🎤 button and its cancel button. `onClip(file)` gets each finished
  /// recording. Absent (empty array) where the browser cannot record.
  function controls(onClip) {
    if (typeof MediaRecorder === "undefined" || !navigator.mediaDevices
      || !navigator.mediaDevices.getUserMedia) return [];
    const mic = el("button", { type: "button", class: "mic link", title: "Record a voice message",
      "aria-label": "Record a voice message", "aria-pressed": "false", text: "🎤" });
    const cancel = el("button", { type: "button", class: "mic-cancel link", hidden: "",
      "aria-label": "Discard the recording", text: "✕" });
    let cur = null; // { rec, stream, parts, keep, started, timer }
    let asking = false; // waiting for the microphone permission

    const idle = () => {
      mic.textContent = "🎤";
      mic.setAttribute("aria-pressed", "false");
      mic.setAttribute("aria-label", "Record a voice message");
      mic.classList.remove("recording");
      cancel.hidden = true;
    };

    const finish = (keep) => {
      if (!cur || cur.rec.state === "inactive") return;
      cur.keep = keep;
      cur.rec.stop();
    };

    const start = async () => {
      if (asking) return;
      asking = true;
      let stream;
      try {
        stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      } catch (e) {
        alert(`The microphone is not available: ${e.message || e.name}`);
        return;
      } finally {
        asking = false;
      }
      const type = pickType((t) => MediaRecorder.isTypeSupported(t));
      let rec;
      try {
        rec = new MediaRecorder(stream, type ? { mimeType: type } : {});
      } catch (e) {
        stream.getTracks().forEach((t) => t.stop());
        alert(`This browser cannot record audio: ${e.message || e.name}`);
        return;
      }
      const c = { rec, stream, parts: [], keep: false, started: Date.now(), timer: 0 };
      cur = c;
      rec.ondataavailable = (e) => { if (e.data && e.data.size) c.parts.push(e.data); };
      rec.onstop = () => {
        clearInterval(c.timer);
        stream.getTracks().forEach((t) => t.stop());
        if (cur === c) cur = null;
        idle();
        if (!c.keep || !c.parts.length) return;
        const t = baseType(rec.mimeType || type);
        const blob = new Blob(c.parts, { type: t });
        if (blob.size) onClip(new File([blob], fileName(new Date(c.started), t), { type: t }));
      };
      rec.start(1000);
      mic.classList.add("recording");
      mic.setAttribute("aria-pressed", "true");
      mic.setAttribute("aria-label", "Stop and attach the recording");
      cancel.hidden = false;
      const tick = () => {
        const ms = Date.now() - c.started;
        mic.textContent = `■ ${clock(ms)}`;
        if (ms >= MAX_MS) finish(true);
      };
      tick();
      c.timer = setInterval(tick, 250);
    };

    mic.addEventListener("click", () => { if (cur) finish(true); else start(); });
    cancel.addEventListener("click", () => finish(false));
    return [mic, cancel];
  }

  window.Voice = { pickType, baseType, fileName, clock, controls, MAX_MS };
})();
