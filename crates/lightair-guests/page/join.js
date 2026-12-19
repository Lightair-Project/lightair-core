// Lightair's joining page: a guest's camera and microphone to the host, over WebRTC.
// Everything shown that came from elsewhere (names) is set as text, never as markup.
"use strict";

(function () {
  const base = location.pathname.replace(/\/+$/, "");
  const key = "lightair-guest:" + base;
  const $ = (id) => document.getElementById(id);
  const screens = ["loading", "setup", "lobby", "room", "ended"];
  const show = (id) => screens.forEach((s) => { $(s).hidden = s !== id; });

  let info = null;
  let stream = null;
  let session = sessionStorage.getItem(key) || null;
  let pc = null;
  let polling = null;
  let picturing = false;
  let meterStop = null;
  let joined = false;
  let reconnecting = null;
  let unreachable = 0;

  const hostName = () => (info && info.host) || "The host";
  const hostLower = () => (info && info.host) || "the host";

  async function api(path, options) {
    const o = options || {};
    o.headers = Object.assign({}, o.headers || {});
    if (session) o.headers["X-Lightair-Session"] = session;
    o.cache = "no-store";
    o.credentials = "omit";
    return fetch(base + "/" + path, o);
  }

  function ended(title, line, again) {
    joined = false;
    stopPolling();
    hangUp();
    show("ended");
    $("ended-title").textContent = title;
    $("ended-line").textContent = line;
    $("again").hidden = !again;
  }

  function endedInvite() {
    sessionStorage.removeItem(key);
    session = null;
    ended("This invite has ended", "Ask " + hostLower() + " for a new link.", false);
    stopMedia();
  }

  // ------------------------------------------------------------ devices and preview

  async function openMedia(cameraId, micId) {
    const height = (info && info.height) || 720;
    const voice = !(info && info.music);
    const video = { height: { ideal: height }, frameRate: { ideal: 30, max: 30 } };
    if (cameraId) video.deviceId = { exact: cameraId };
    const audio = { echoCancellation: voice, noiseSuppression: voice, autoGainControl: voice, channelCount: voice ? 1 : 2 };
    if (micId) audio.deviceId = { exact: micId };
    let s;
    try {
      s = await navigator.mediaDevices.getUserMedia({ video, audio });
    } catch (e) {
      // no camera: the microphone alone
      s = await navigator.mediaDevices.getUserMedia({ video: false, audio });
    }
    stopMedia();
    stream = s;
    $("self").srcObject = s;
    $("room-self").srcObject = s;
    const hasVideo = s.getVideoTracks().length > 0;
    $("no-camera").hidden = hasVideo;
    $("room-no-camera").hidden = hasVideo;
    meter(s);
    await listDevices();
    if (pc) replaceTracks();
  }

  function stopMedia() {
    if (meterStop) { meterStop(); meterStop = null; }
    if (stream) stream.getTracks().forEach((t) => t.stop());
    stream = null;
  }

  async function listDevices() {
    const devices = await navigator.mediaDevices.enumerateDevices();
    const fill = (select, kind, current) => {
      select.textContent = "";
      devices.filter((d) => d.kind === kind).forEach((d, i) => {
        const o = document.createElement("option");
        o.value = d.deviceId;
        o.textContent = d.label || (kind === "videoinput" ? "Camera " : "Microphone ") + (i + 1);
        if (d.deviceId === current) o.selected = true;
        select.appendChild(o);
      });
    };
    const v = stream && stream.getVideoTracks()[0];
    const a = stream && stream.getAudioTracks()[0];
    fill($("camera"), "videoinput", v && v.getSettings().deviceId);
    fill($("microphone"), "audioinput", a && a.getSettings().deviceId);
  }

  function meter(s) {
    const box = $("meter");
    if (!box.children.length) {
      for (let i = 0; i < 20; i++) box.appendChild(document.createElement("span"));
    }
    const track = s.getAudioTracks()[0];
    if (!track) return;
    const Ctx = window.AudioContext || window.webkitAudioContext;
    if (!Ctx) return;
    const ctx = new Ctx();
    const src = ctx.createMediaStreamSource(new MediaStream([track]));
    const an = ctx.createAnalyser();
    an.fftSize = 512;
    src.connect(an);
    const buf = new Float32Array(an.fftSize);
    let lit = -1;
    let frame = 0;
    const tick = () => {
      an.getFloatTimeDomainData(buf);
      let peak = 0;
      for (const x of buf) peak = Math.max(peak, Math.abs(x));
      const db = 20 * Math.log10(peak + 1e-6);
      const n = Math.max(0, Math.min(20, Math.round((db + 60) / 3)));
      if (n !== lit) {
        lit = n;
        Array.from(box.children).forEach((c, i) => c.classList.toggle("on", i < n));
        box.setAttribute("aria-valuenow", String(n));
      }
      frame = requestAnimationFrame(tick);
    };
    tick();
    meterStop = () => { cancelAnimationFrame(frame); ctx.close(); };
  }

  // ------------------------------------------------------------ the lobby

  async function join() {
    const name = $("name").value.trim().slice(0, 40);
    $("join").disabled = true;
    $("setup-error").hidden = true;
    let r;
    try {
      r = await api("knock", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ name: name, session: session }),
      });
    } catch (e) {
      return setupError("Lightair can't be reached. Check your connection and try again.");
    }
    if (r.status === 404) return endedInvite();
    if (r.status === 409) return setupError("Someone else has already joined with this link.");
    if (r.status === 403) return declined();
    if (r.status === 429) return setupError("Too many tries. Wait a minute and try again.");
    if (!r.ok) return setupError("Joining didn't work. Try again.");
    const j = await r.json();
    session = j.session;
    sessionStorage.setItem(key, session);
    show("lobby");
    $("lobby-title").textContent = "Waiting to be let in";
    $("lobby-line").textContent = hostName() + " will let you in in a moment.";
    poll(1000);
  }

  function setupError(text) {
    $("setup-error").textContent = text;
    $("setup-error").hidden = false;
    $("join").disabled = false;
  }

  function declined() {
    sessionStorage.removeItem(key);
    session = null;
    ended("You weren't let in", hostName() + " didn't let you in this time.", false);
    stopMedia();
  }

  function stopPolling() {
    if (polling) clearTimeout(polling);
    polling = null;
  }

  function poll(every) {
    stopPolling();
    const once = async () => {
      polling = null;
      let r;
      try {
        r = await api("state");
        unreachable = 0;
      } catch (e) {
        // Lightair gone (the last link stopped, or it quit): after a while, the invite has ended
        unreachable += 1;
        if (unreachable >= 15) return endedInvite();
        polling = setTimeout(once, every);
        return;
      }
      if (r.status === 404) return endedInvite();
      if (r.ok) {
        const s = await r.json();
        if (s.host) info.host = s.host;
        if (s.phase === "declined") return declined();
        if (s.phase === "admitted" && !joined) {
          joined = true;
          enter();
        }
      }
      polling = setTimeout(once, joined ? 3000 : every);
    };
    polling = setTimeout(once, 0);
  }

  // ------------------------------------------------------------ the connection

  function enter() {
    show("room");
    $("room-line").textContent = "Connecting…";
    connect();
    pictures();
  }

  function hangUp() {
    if (reconnecting) { clearTimeout(reconnecting); reconnecting = null; }
    if (pc) { pc.close(); pc = null; }
    picturing = false;
  }

  function replaceTracks() {
    if (!pc || !stream) return;
    pc.getSenders().forEach((s) => {
      if (!s.track) return;
      const t = s.track.kind === "video" ? stream.getVideoTracks()[0] : stream.getAudioTracks()[0];
      if (t) s.replaceTrack(t);
    });
  }

  function gathered(conn) {
    return new Promise((resolve) => {
      if (conn.iceGatheringState === "complete") return resolve();
      const done = () => { if (conn.iceGatheringState === "complete") resolve(); };
      conn.addEventListener("icegatheringstatechange", done);
      setTimeout(resolve, 3000);
    });
  }

  async function connect() {
    if (pc) { pc.close(); pc = null; }
    const conn = new RTCPeerConnection({ iceServers: (info.ice || []).map((u) => ({ urls: u })) });
    pc = conn;
    const v = stream && stream.getVideoTracks()[0];
    const a = stream && stream.getAudioTracks()[0];
    const kbps = info.kbps || 2500;
    if (v) {
      const t = conn.addTransceiver(v, { direction: "sendonly", streams: [stream], sendEncodings: [{ maxBitrate: kbps * 1000 }] });
      // H.264 first: what Lightair decodes
      if (t.setCodecPreferences && window.RTCRtpSender && RTCRtpSender.getCapabilities) {
        const caps = RTCRtpSender.getCapabilities("video");
        if (caps) {
          const h264 = caps.codecs.filter((c) => /h264/i.test(c.mimeType));
          if (h264.length) t.setCodecPreferences(h264.concat(caps.codecs.filter((c) => /rtx|red|ulpfec/i.test(c.mimeType))));
        }
      }
    }
    if (a) conn.addTransceiver(a, { direction: "sendrecv", streams: [stream], sendEncodings: [{ maxBitrate: info.music ? 128000 : 64000 }] });
    else conn.addTransceiver("audio", { direction: "recvonly" });
    conn.ontrack = (e) => {
      if (e.track.kind === "audio") {
        const el = $("back");
        el.srcObject = new MediaStream([e.track]);
        el.play().catch(() => {});
      }
    };
    conn.onconnectionstatechange = () => {
      if (pc !== conn) return;
      const s = conn.connectionState;
      if (s === "connected") {
        $("room-line").textContent = "You're in. " + hostName() + " will bring you on air.";
      } else if (s === "disconnected" || s === "failed") {
        $("room-line").textContent = "Reconnecting…";
        if (!reconnecting) {
          reconnecting = setTimeout(() => {
            reconnecting = null;
            if (joined && pc === conn && conn.connectionState !== "connected") connect();
          }, s === "failed" ? 1000 : 5000);
        }
      }
    };
    const offer = await conn.createOffer();
    await conn.setLocalDescription(offer);
    await gathered(conn);
    if (pc !== conn) return;
    let r;
    try {
      r = await api("offer", { method: "POST", headers: { "Content-Type": "application/sdp" }, body: conn.localDescription.sdp });
    } catch (e) {
      r = null;
    }
    if (pc !== conn) return;
    if (r && r.status === 404) return endedInvite();
    if (r && r.status === 403) { joined = false; show("lobby"); poll(1000); return; }
    if (!r || r.status !== 201) {
      $("room-line").textContent = "Reconnecting…";
      reconnecting = setTimeout(() => { reconnecting = null; if (joined) connect(); }, 3000);
      return;
    }
    const sdp = await r.text();
    await conn.setRemoteDescription({ type: "answer", sdp: sdp });
  }

  async function pictures() {
    if (picturing) return;
    picturing = true;
    const img = $("program");
    let url = null;
    while (picturing && joined) {
      let wait = 100;
      try {
        const r = await api("program");
        if (r.status === 404) return endedInvite();
        if (r.status === 200) {
          const blob = await r.blob();
          const next = URL.createObjectURL(blob);
          img.src = next;
          img.hidden = false;
          if (url) URL.revokeObjectURL(url);
          url = next;
        } else {
          wait = 1000;
        }
      } catch (e) {
        wait = 1000;
      }
      await new Promise((res) => setTimeout(res, wait));
    }
  }

  async function leave() {
    joined = false;
    stopPolling();
    hangUp();
    try { await api("leave", { method: "POST" }); } catch (e) { /* gone already */ }
    sessionStorage.removeItem(key);
    session = null;
    stopMedia();
    ended("You left", "Your camera and microphone are no longer shared.", true);
  }

  function toggle(button, kind) {
    if (!stream) return;
    const tracks = kind === "video" ? stream.getVideoTracks() : stream.getAudioTracks();
    if (!tracks.length) return;
    const on = !tracks[0].enabled;
    tracks.forEach((t) => { t.enabled = on; });
    button.setAttribute("aria-pressed", String(on));
    button.setAttribute("aria-label", (kind === "video" ? "Camera " : "Microphone ") + (on ? "on" : "off"));
    if (kind === "video") $("room-no-camera").hidden = on;
  }

  // ------------------------------------------------------------ start

  async function start() {
    if (!window.isSecureContext || !navigator.mediaDevices || !window.RTCPeerConnection) {
      show("ended");
      $("ended-title").textContent = "This browser can't join";
      $("ended-line").textContent = "Open the link in a current version of Chrome, Edge, Firefox or Safari.";
      return;
    }
    let r;
    try {
      r = await fetch(base + "/info", { cache: "no-store", credentials: "omit" });
    } catch (e) {
      r = null;
    }
    if (!r || !r.ok) {
      show("ended");
      $("ended-title").textContent = "This invite has ended";
      $("ended-line").textContent = "Ask the host for a new link.";
      return;
    }
    info = await r.json();
    document.title = info.show ? "Join " + info.show : "Join the show";
    $("title").textContent = info.show ? "You're invited to " + info.show : "You're invited";
    $("subtitle").textContent = hostName() + " is waiting for you.";
    $("name").value = info.name || "";
    $("self-name").textContent = info.name || "";
    show("setup");
    try {
      await openMedia(null, null);
      $("join").disabled = false;
    } catch (e) {
      setupError("Allow your camera and microphone for this page to join.");
    }
  }

  $("name").addEventListener("input", () => { $("self-name").textContent = $("name").value.trim().slice(0, 40); });
  $("camera").addEventListener("change", () => openMedia($("camera").value, $("microphone").value).catch(() => {}));
  $("microphone").addEventListener("change", () => openMedia($("camera").value, $("microphone").value).catch(() => {}));
  $("join").addEventListener("click", join);
  $("name").addEventListener("keydown", (e) => { if (e.key === "Enter" && !$("join").disabled) join(); });
  $("cancel").addEventListener("click", leave);
  $("leave").addEventListener("click", leave);
  $("again").addEventListener("click", () => { location.reload(); });
  $("toggle-mic").addEventListener("click", (e) => toggle(e.currentTarget, "audio"));
  $("toggle-camera").addEventListener("click", (e) => toggle(e.currentTarget, "video"));
  start();
})();
