// Voice and video calls in direct messages. Media goes browser to browser
// (WebRTC, DTLS-SRTP); the server passes the connection signals on and
// keeps who is in the call. Everyone in a call connects to everyone else.
// Uses app.js's globals: $, el, api, S, userName.
"use strict";
(function () {
  const C = {
    call: null, // the call this tab is in
    local: null, // MediaStream
    peers: new Map(), // user id -> { pc, pending: [] }
    ringing: null, // a call offered to us
  };

  function iceServers() {
    const r = S.rtc || {};
    const list = [...(r.ice_servers || [])];
    if (r.stun_port) list.push({ urls: `stun:${location.hostname}:${r.stun_port}` });
    return list;
  }

  const signal = (to, data) => api("POST", `/api/calls/${C.call.id}/signal`, { to, data }).catch(() => {});

  function peerVideo(id) {
    let v = $(`call-peer-${id}`);
    if (!v) {
      v = el("video", { id: `call-peer-${id}`, autoplay: "", playsinline: "", class: "peer" });
      const box = el("figure", { class: "call-tile", "data-user": String(id) }, v, el("figcaption", { text: userName(id) }));
      $("call-tiles").append(box);
    }
    return v;
  }

  function peer(id, offer) {
    let p = C.peers.get(id);
    if (p) return p;
    const pc = new RTCPeerConnection({ iceServers: iceServers() });
    p = { pc, pending: [] };
    C.peers.set(id, p);
    for (const t of C.local.getTracks()) pc.addTrack(t, C.local);
    // Before the offer, so the avatar channel is part of it.
    Avatar.attach(id, pc);
    Captions.attach(id, pc);
    pc.ontrack = (ev) => { peerVideo(id).srcObject = ev.streams[0]; };
    pc.onicecandidate = (ev) => { if (ev.candidate) signal(id, { candidate: ev.candidate.toJSON() }); };
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === "failed") status(`Could not connect to ${userName(id)} (a TURN relay may be needed).`);
      render();
    };
    if (offer) {
      pc.createOffer()
        .then((o) => pc.setLocalDescription(o))
        .then(() => signal(id, { sdp: pc.localDescription.toJSON() }));
    }
    return p;
  }

  function dropPeer(id) {
    const p = C.peers.get(id);
    if (!p) return;
    Avatar.detach(id);
    Captions.detach(id);
    p.pc.close();
    C.peers.delete(id);
    const tile = document.querySelector(`#call-tiles [data-user="${id}"]`);
    if (tile) tile.remove();
  }

  async function onSignal(ev) {
    if (!C.call || ev.call_id !== C.call.id) return;
    const p = peer(ev.from, false);
    const d = ev.data || {};
    try {
      if (d.sdp) {
        await p.pc.setRemoteDescription(d.sdp);
        for (const c of p.pending.splice(0)) await p.pc.addIceCandidate(c);
        if (d.sdp.type === "offer") {
          await p.pc.setLocalDescription(await p.pc.createAnswer());
          signal(ev.from, { sdp: p.pc.localDescription.toJSON() });
        }
      } else if (d.candidate) {
        if (p.pc.remoteDescription) await p.pc.addIceCandidate(d.candidate);
        else p.pending.push(d.candidate);
      }
    } catch (e) {
      status("Connection problem: " + e.message);
    }
  }

  function status(text) { $("call-status").textContent = text || ""; }

  async function media(video) {
    try {
      return await navigator.mediaDevices.getUserMedia({ audio: true, video });
    } catch (e) {
      if (video) {
        // No camera, or not allowed: go on with sound only.
        return navigator.mediaDevices.getUserMedia({ audio: true, video: false });
      }
      throw e;
    }
  }

  function render() {
    $("call").hidden = !C.call;
    if (!C.call) return;
    const ch = S.channels.get(C.call.channel_id);
    $("call-title").textContent = (C.call.video ? "📹 " : "📞 ") + (ch ? channelTitle(ch) : "Call");
    const others = C.call.active.filter((u) => u !== S.me.id);
    if (!others.length) status("Calling…");
    else {
      const states = [...C.peers.values()].map((p) => p.pc.connectionState);
      status(states.includes("connected") ? "" : "Connecting…");
    }
    $("call-mute").textContent = C.local && C.local.getAudioTracks().every((t) => !t.enabled) ? "Unmute" : "Mute";
    const cam = C.local && C.local.getVideoTracks();
    $("call-camera").hidden = !cam || !cam.length;
    $("call-camera").textContent = cam && cam.length && !cam[0].enabled ? "Camera on" : "Camera off";
  }

  function renderRinging() {
    const r = C.ringing;
    $("call-incoming").hidden = !r;
    if (!r) return;
    $("call-incoming-text").textContent = `${userName(r.started_by)}: ${r.video ? "video" : "voice"} call`;
  }

  function teardown() {
    for (const id of [...C.peers.keys()]) dropPeer(id);
    Avatar.reset();
    Captions.reset();
    if (C.local) for (const t of C.local.getTracks()) t.stop();
    C.local = null;
    C.call = null;
    $("call-tiles").replaceChildren();
    $("call-self").srcObject = null;
    render();
  }

  async function start(video) {
    const ch = S.channels.get(S.current);
    if (!ch || ch.kind !== "dm" || C.call) return;
    try {
      const local = await media(video);
      const call = await api("POST", "/api/calls", { channel_id: ch.id, video });
      C.local = local;
      $("call-self").srcObject = local;
      C.call = call;
      // A call already going on in this DM: connect to those in it.
      for (const u of call.active) if (u !== S.me.id) peer(u, true);
      render();
    } catch (e) {
      alert("Cannot start the call: " + e.message);
      teardown();
    }
  }

  async function accept() {
    const r = C.ringing;
    C.ringing = null;
    renderRinging();
    if (!r) return;
    try {
      const local = await media(r.video);
      const call = await api("POST", `/api/calls/${r.id}/join`, {});
      C.local = local;
      $("call-self").srcObject = local;
      C.call = call;
      // The newcomer offers to everyone already in the call.
      for (const u of call.active) if (u !== S.me.id) peer(u, true);
      render();
    } catch (e) {
      alert("Cannot join the call: " + e.message);
      teardown();
    }
  }

  async function decline() {
    const r = C.ringing;
    C.ringing = null;
    renderRinging();
    if (r) await api("POST", `/api/calls/${r.id}/decline`, {}).catch(() => {});
  }

  async function hangUp() {
    const call = C.call;
    teardown();
    if (call) await api("POST", `/api/calls/${call.id}/leave`, {}).catch(() => {});
  }

  function onUpdate(call) {
    const mine = call.active.includes(S.me.id);
    if (C.call && C.call.id === call.id) {
      if (call.ended_at || !mine) { teardown(); return; }
      for (const id of [...C.peers.keys()]) if (!call.active.includes(id)) dropPeer(id);
      C.call = call;
      render();
      return;
    }
    if (C.ringing && C.ringing.id === call.id && (call.ended_at || mine || call.declined.includes(S.me.id))) {
      C.ringing = null;
      renderRinging();
      return;
    }
    if (!call.ended_at && !mine && !call.declined.includes(S.me.id) && !C.call && call.started_by !== S.me.id) {
      C.ringing = call;
      renderRinging();
    }
  }

  $("call-audio").addEventListener("click", () => start(false));
  $("call-video").addEventListener("click", () => start(true));
  $("call-accept").addEventListener("click", accept);
  $("call-decline").addEventListener("click", decline);
  $("call-hangup").addEventListener("click", hangUp);
  $("call-mute").addEventListener("click", () => {
    for (const t of C.local.getAudioTracks()) t.enabled = !t.enabled;
    render();
  });
  $("call-avatar").addEventListener("click", () => Avatar.toggle());
  $("call-camera").addEventListener("click", () => {
    for (const t of C.local.getVideoTracks()) t.enabled = !t.enabled;
    render();
  });
  window.addEventListener("beforeunload", () => {
    if (C.call) {
      fetch(`/api/calls/${C.call.id}/leave`, {
        method: "POST", headers: { "content-type": "application/json" }, body: "{}", keepalive: true,
      });
    }
  });

  Avatar.init({
    peers: () => C.peers,
    local: () => C.local,
    tile: (id) => peerVideo(id).parentElement,
  });

  Captions.init({
    local: () => C.local,
    tile: (id) => peerVideo(id).parentElement,
  });

  window.Call = {
    onUpdate,
    onSignal,
    /// Shows the call buttons in a direct message.
    header(ch) {
      const can = !!(ch && ch.kind === "dm" && ch.member && window.RTCPeerConnection && navigator.mediaDevices);
      $("call-audio").hidden = !can;
      $("call-video").hidden = !can;
    },
    /// For tests: the connection states of this tab's call.
    state() {
      return { call: C.call && C.call.id, peers: [...C.peers.values()].map((p) => p.pc.connectionState) };
    },
  };
})();
