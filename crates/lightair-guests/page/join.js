// Lightair's join page: a guest's camera and microphone to the host's Mac over WebRTC, and their
// own full-quality recording, kept in this browser and sent to the host in pieces.
// The protocol: lightair-docs/lightair/docs/plans/guests-signalling-protocol.md.
//
// One file, three uses, so the page needs nothing but 'self' in its Content Security Policy:
// the page itself, its AudioWorklet (raw samples for a lossless recording) and its Worker (writes
// into the origin private file system where the browser has no createWritable, as Safari).
// Everything shown that came from elsewhere (names, titles) is set as text, never as markup.
"use strict";

if (typeof registerProcessor === "function") {
  // ------------------------------------------------------------------ AudioWorklet
  class Pcm extends AudioWorkletProcessor {
    constructor() {
      super();
      this.blocks = [];
      this.frames = 0;
    }
    process(inputs) {
      const input = inputs[0];
      if (input && input.length && input[0].length) {
        this.blocks.push(input.map((c) => c.slice(0)));
        this.frames += input[0].length;
        if (this.frames >= 4800) {
          this.port.postMessage(this.blocks);
          this.blocks = [];
          this.frames = 0;
        }
      }
      return true;
    }
  }
  registerProcessor("lightair-pcm", Pcm);
} else if (typeof WorkerGlobalScope !== "undefined" && self instanceof WorkerGlobalScope) {
  // ------------------------------------------------------------------ file-writing Worker
  self.onmessage = async (e) => {
    const { id, dir, name, data } = e.data;
    try {
      let d = await navigator.storage.getDirectory();
      for (const part of dir) d = await d.getDirectoryHandle(part, { create: true });
      const f = await d.getFileHandle(name, { create: true });
      const h = await f.createSyncAccessHandle();
      h.truncate(0);
      h.write(new Uint8Array(data), { at: 0 });
      h.flush();
      h.close();
      self.postMessage({ id, ok: true });
    } catch (err) {
      self.postMessage({ id, ok: false, error: String(err) });
    }
  };
} else {
  page();
}

function page() {
  const $ = (id) => document.getElementById(id);
  const base = location.pathname.replace(/\/+$/, "");
  const secret = base.split("/").pop() || "";
  const now = () => performance.timeOrigin + performance.now();
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const device = detectDevice();
  const PHONE = device.mobile;
  const MAX_PIECE = 8 * 1024 * 1024;

  // ---------------------------------------------------------------- presets (§5)
  const PRESETS = {
    podcast: { video: [1920, 1080, 30], liveHeight: 1080, liveKbps: 2500, stereo: false, opusKbps: 64, echo: true, recKbps: 12000 },
    interview: { video: [3840, 2160, 30], liveHeight: 1080, liveKbps: 6000, stereo: false, opusKbps: 64, echo: true, recKbps: 24000 },
    music: { video: [1280, 720, 30], liveHeight: 720, liveKbps: 1500, stereo: true, opusKbps: 256, echo: false, recKbps: 8000, pcm: true, soundFirst: true },
    screen: { video: [1280, 720, 30], screen: true, liveHeight: 2160, liveKbps: 2500, stereo: false, opusKbps: 64, echo: true, recKbps: 8000 },
    voice: { video: null, stereo: false, opusKbps: 64, echo: true, recKbps: 0 },
    max: { video: [3840, 2160, 30], liveHeight: 2160, liveKbps: 12000, stereo: true, opusKbps: 510, echo: false, recKbps: 30000, pcm: true },
  };

  const S = {
    welcome: null,
    presetName: "podcast",
    stream: null, // camera and microphone at capture size (the recording's; the call is scaled)
    screen: null,
    cameraId: "",
    micId: "",
    speakerId: "",
    micOn: true,
    camOn: true,
    hostMuted: false,
    echo: { on: true, by: "preset", seq: 0 },
    echoSeen: 0,
    phase: "loading",
    ws: null,
    wsOpened: false,
    wsFails: 0,
    token: null,
    purpose: "join",
    knocked: false,
    precheck: { stun: "unknown", ipv6: false },
    blocked: false,
    pc: null,
    epoch: 0,
    offering: false,
    wantOffer: null,
    early: [],
    control: null,
    upload: null,
    maxChunk: 16384,
    ice: [],
    policy: "all",
    returnVideo: false,
    onAir: false,
    probe: null,
    ctx: null,
    tooLoud: false,
    loudTimes: [],
    uploadPolicy: { mode: "auto", dest: "mac" },
    grantKbps: null,
    showEnded: false,
    leaving: false,
    recs: new Map(), // rec → recording
    recording: null, // the rec being recorded now
    upState: { state: "idle", reason: null, kbps: 0 },
    rate: { bytes: 0, since: 0, kbps: 0 },
    stats: null,
    baseRtt: Infinity,
    battery: null,
    pressure: null,
    wakeLock: null,
    linkKey: "",
    removed: false,
    camWanted: true,
  };
  const preset = () => PRESETS[S.presetName] || PRESETS.podcast;
  const hostName = () => (S.welcome && S.welcome.host) || "The host";
  const myName = () => $("name").value.trim().slice(0, 40) || (S.welcome && S.welcome.guest) || "Guest";

  // ---------------------------------------------------------------- screens

  const screens = ["loading", "precheck", "show", "after", "ended"];
  function show(id) {
    S.phase = id;
    screens.forEach((s) => { $(s).hidden = s !== id; });
    document.body.dataset.phase = id;
    renderTop();
  }

  function ended(title, line, again) {
    S.phase = "ended";
    hangUp();
    stopMedia();
    releaseWake();
    closeSocket();
    show("ended");
    $("ended-title").textContent = title;
    $("ended-line").textContent = line;
    $("again").hidden = !again;
  }

  function setRow(id, state, text) {
    const row = $(id);
    row.dataset.state = state;
    if (text !== undefined) {
      const v = row.querySelector(".plain");
      if (v) v.textContent = text;
    }
    updateAsk();
  }

  // ---------------------------------------------------------------- signalling (§3)

  function sig(msg) {
    if (S.ws && S.ws.readyState === WebSocket.OPEN) {
      S.ws.send(JSON.stringify(msg));
      return true;
    }
    return false;
  }

  function closeSocket() {
    if (S.ws) {
      const ws = S.ws;
      S.ws = null;
      ws.onclose = null;
      try { ws.close(1000); } catch (e) { /* closed */ }
    }
  }

  function connectSocket() {
    const url = (location.protocol === "https:" ? "wss://" : "ws://") + location.host + base + "/ws";
    let ws;
    try {
      ws = new WebSocket(url);
    } catch (e) {
      return retrySocket();
    }
    S.ws = ws;
    ws.onopen = () => {
      S.wsOpened = true;
      S.wsFails = 0;
    };
    ws.onmessage = (e) => {
      let m;
      try { m = JSON.parse(e.data); } catch (err) { return; }
      if (m && typeof m.t === "string") onSignal(m);
    };
    ws.onclose = (e) => {
      if (S.ws !== ws) return;
      S.ws = null;
      if (S.phase === "ended") return;
      if (e.code === 4004) return inviteEnded();
      if (e.code === 4403) return declined();
      if (e.code === 4410) return removed();
      if (e.code === 4009) {
        if (S.phase === "show" || S.knocked) return ended("Opened somewhere else", "This link was opened in another window, which took over.", true);
      }
      S.knocked = false;
      retrySocket(e.code === 4029 ? 10000 : 0);
    };
  }

  function retrySocket(extra) {
    S.wsFails += 1;
    if (!S.wsOpened && S.wsFails >= 4 && S.phase === "loading") {
      show("ended");
      $("ended-title").textContent = "Can't reach the show";
      $("ended-line").textContent = "Check your connection. This page keeps trying.";
    }
    const wait = Math.min(30000, 1000 * Math.pow(2, Math.min(5, S.wsFails - 1))) * (0.75 + Math.random() / 2) + (extra || 0);
    setTimeout(() => { if (!S.ws && S.phase !== "ended") connectSocket(); }, wait);
  }

  setInterval(() => sig({ t: "ping" }), 25000);

  function onSignal(m) {
    switch (m.t) {
      case "welcome": return welcome(m);
      case "host":
        if (S.welcome) S.welcome.hostOnline = !!m.online;
        renderWaiting();
        if (m.online && !S.knocked && S.purpose === "upload" && S.phase === "after") knock("upload");
        return;
      case "waiting":
        S.token = m.token;
        try { localStorage.setItem("lightair-guest:token:" + S.linkKey, m.token); } catch (e) { /* private */ }
        return;
      case "admitted": return admitted(m);
      case "declined": return declined();
      case "removed": return removed();
      case "ended": return inviteEnded();
      case "probe": return runProbe(m);
      case "offer":
      case "answer":
      case "candidate":
        if (m.pc === "probe") return probeSignal(m);
        return callSignal(m);
      case "restart": return offer(true);
      case "put-urls": return addUrls(m);
      case "error": return signalError(m);
      default: return;
    }
  }

  function signalError(m) {
    if (m.re !== "knock") return;
    S.knocked = false;
    if (S.phase !== "precheck") return;
    const text = {
      "in-use": "Someone else is already using this link.",
      rate: "Too many tries. Wait a moment and try again.",
      locked: "Too many tries. Wait a few minutes and try again.",
    }[m.code] || "Asking to join didn't work. Try again.";
    showAsk(text);
  }

  // ---------------------------------------------------------------- start

  async function start() {
    if (!window.isSecureContext || !navigator.mediaDevices || !window.RTCPeerConnection || !window.WebSocket) {
      show("ended");
      $("ended-title").textContent = "This browser can't join";
      $("ended-line").textContent = "Open the link in a current version of Chrome, Edge, Safari or Firefox.";
      return;
    }
    S.linkKey = (await sha256Hex(new TextEncoder().encode(secret))).slice(0, 16);
    try { S.token = localStorage.getItem("lightair-guest:token:" + S.linkKey); } catch (e) { S.token = null; }
    connectSocket();
  }

  let welcomed = false;
  async function welcome(m) {
    const again = welcomed;
    welcomed = true;
    S.welcome = m;
    if (S.phase === "precheck" || S.phase === "loading") renderWaiting();
    if (again) {
      // a reconnect: knock again where we were
      if (S.phase === "show" || (S.phase === "precheck" && !$("waiting").hidden)) knock(S.purpose, true);
      else if (S.phase === "after" && unconfirmed().length) knock("upload", true);
      return;
    }
    S.presetName = PRESETS[m.preset] ? m.preset : "podcast";
    S.echo = { on: preset().echo, by: "preset", seq: 0 };
    const title = m.show || "";
    document.title = title ? "Join " + title : "Join the show";
    document.querySelectorAll(".title-text").forEach((el) => { el.textContent = title ? "You're invited to " + title : "You're invited"; });
    document.querySelectorAll(".sub-text").forEach((el) => { el.textContent = hostName() + " is waiting for you."; });
    $("show-name-text").textContent = title;
    let remembered = null;
    try { remembered = localStorage.getItem("lightair-guest:name:" + S.linkKey); } catch (e) { /* private */ }
    $("name").value = remembered || m.guest || "";
    await loadRecordings();
    if (unconfirmed().length) {
      S.purpose = "upload";
      show("after");
      renderAfter(true);
      if (m.hostOnline) knock("upload");
      return;
    }
    enterPrecheck();
  }

  // ---------------------------------------------------------------- pre-check

  async function enterPrecheck() {
    S.purpose = "join";
    show("precheck");
    $("ask").hidden = false;
    $("waiting").hidden = true;
    renderEcho();
    nudge();
    battery();
    $("join").disabled = true;
    try {
      await openMedia();
    } catch (e) {
      setRow("row-camera", "bad");
      setRow("row-mic", "bad");
      showAsk("Allow your camera and microphone for this page, then reload it.");
    }
    testConnection();
    checkRoom();
    updateAsk();
  }

  function nudge() {
    let text = null;
    if (PHONE && device.browser === "Firefox") text = device.os === "iOS" ? "Recording works best in Safari" : "Recording works best in Chrome";
    else if (device.os === "iOS" && device.browser && device.browser !== "Safari") text = "Recording works best in Safari";
    $("nudge").hidden = !text;
    if (text) $("nudge-text").textContent = text;
  }

  function updateAsk() {
    if (S.phase !== "precheck") return;
    const ready = !!S.stream && !(S.blocked && !(S.welcome && S.welcome.relay));
    $("join").disabled = !ready || S.knocked;
  }

  function showAsk(error) {
    $("ask").hidden = false;
    $("waiting").hidden = true;
    $("ask-error").hidden = !error;
    $("ask-error").textContent = error || "";
    updateAsk();
  }

  async function askToJoin() {
    if (preset().screen && !S.screen) {
      try {
        await shareScreen();
      } catch (e) {
        return showAsk("Choose a screen or window to share, then ask again.");
      }
    }
    try { localStorage.setItem("lightair-guest:name:" + S.linkKey, myName()); } catch (e) { /* private */ }
    $("ask").hidden = true;
    $("waiting").hidden = false;
    $("ask-error").hidden = true;
    renderWaiting();
    knock("join");
  }

  function knock(purpose, quiet) {
    S.purpose = purpose;
    const ok = sig({
      t: "knock",
      name: myName(),
      device,
      purpose,
      token: S.token,
      pending: unconfirmed().slice(0, 8).map((r) => ({ rec: r.rec, bytes: r.total - r.here })),
      precheck: S.precheck,
    });
    S.knocked = ok;
    if (!ok && !quiet && S.phase === "precheck") renderWaiting();
  }

  function renderWaiting() {
    const online = !!(S.welcome && S.welcome.hostOnline);
    $("waiting-title").textContent = online ? "Waiting for " + hostName() + " to let you in" : hostName() + " isn't here yet";
    $("waiting-line").textContent = online ? "Your camera and microphone are ready." : "You'll be let in when they arrive.";
    if (S.phase === "after") renderAfter();
  }

  function cancelKnock() {
    sig({ t: "cancel" });
    S.knocked = false;
    showAsk();
  }

  // devices and preview -------------------------------------------------

  function gum(c) {
    return navigator.mediaDevices.getUserMedia(c);
  }

  function audioConstraints(micId) {
    const p = preset();
    const a = {
      echoCancellation: S.echo.on,
      noiseSuppression: false,
      autoGainControl: false,
      channelCount: { ideal: p.stereo ? 2 : 1 },
      sampleRate: { ideal: 48000 },
    };
    if (micId) a.deviceId = { exact: micId };
    return a;
  }

  function videoConstraints(cameraId) {
    const p = preset();
    if (!p.video || !S.camWanted) return false;
    let [w, h, fps] = p.video;
    if (PHONE && h > 1080) { w = 1920; h = 1080; }
    const v = { width: { ideal: w }, height: { ideal: h }, frameRate: { ideal: fps } };
    if (cameraId) v.deviceId = { exact: cameraId };
    else if (PHONE) v.facingMode = "user";
    return v;
  }

  async function openMedia() {
    const video = videoConstraints(S.cameraId);
    const audio = audioConstraints(S.micId);
    let s;
    try {
      s = await gum({ video, audio });
    } catch (e) {
      if (!video) throw e;
      s = await gum({ video: false, audio });
    }
    const old = S.stream;
    S.stream = s;
    s.getAudioTracks().forEach((t) => { t.enabled = S.micOn && !S.hostMuted; });
    s.getVideoTracks().forEach((t) => { t.enabled = S.camOn; });
    const v = s.getVideoTracks()[0];
    const a = s.getAudioTracks()[0];
    if (v) S.cameraId = v.getSettings().deviceId || S.cameraId;
    if (a) S.micId = a.getSettings().deviceId || S.micId;
    attachSelf();
    meter();
    await listDevices();
    setRow("row-camera", v ? "ok" : preset().video ? "warn" : "ok");
    setRow("row-mic", a ? (S.tooLoud ? "warn" : "ok") : "bad");
    if (S.pc) replaceTracks();
    if (a) plugRecMic(a);
    if (S.recording && old) restartRecorders();
    if (old && old !== s) old.getTracks().forEach((t) => t.stop());
  }

  function attachSelf() {
    const s = S.stream;
    const hasVideo = !!(s && s.getVideoTracks().length);
    ["self", "self-big", "self-small"].forEach((id) => {
      const el = $(id);
      if (el.srcObject !== s) el.srcObject = s;
      el.classList.toggle("mirror", true);
    });
    $("no-camera").hidden = hasVideo && S.camOn;
    $("no-camera").textContent = !preset().video ? "Voice only" : hasVideo ? "Camera off" : "No camera";
  }

  function stopMedia() {
    if (S.meterStop) { S.meterStop(); S.meterStop = null; }
    [S.stream, S.screen].forEach((s) => s && s.getTracks().forEach((t) => t.stop()));
    S.stream = null;
    S.screen = null;
  }

  async function shareScreen() {
    const s = await navigator.mediaDevices.getDisplayMedia({ video: { frameRate: { ideal: 15, max: 15 } }, audio: false });
    const t = s.getVideoTracks()[0];
    if (t && "contentHint" in t) t.contentHint = "detail";
    t.addEventListener("ended", () => { S.screen = null; });
    S.screen = s;
  }

  async function listDevices() {
    let devices = [];
    try { devices = await navigator.mediaDevices.enumerateDevices(); } catch (e) { /* none */ }
    const fill = (ids, kind, current, fallback) => {
      ids.forEach((id) => {
        const select = $(id);
        select.textContent = "";
        devices.filter((d) => d.kind === kind && d.deviceId !== "communications").forEach((d, i) => {
          const o = document.createElement("option");
          o.value = d.deviceId;
          o.textContent = d.label || fallback + " " + (i + 1);
          if (d.deviceId === current || (!current && d.deviceId === "default")) o.selected = true;
          select.appendChild(o);
        });
      });
    };
    fill(["camera", "s-camera"], "videoinput", S.cameraId, "Camera");
    fill(["microphone", "s-microphone"], "audioinput", S.micId, "Microphone");
    const outputs = devices.filter((d) => d.kind === "audiooutput");
    const canPick = outputs.length > 0 && "setSinkId" in HTMLMediaElement.prototype;
    fill(["speakers", "s-speakers"], "audiooutput", S.speakerId, "Speakers");
    $("speakers").closest(".sel").hidden = !canPick;
    document.querySelectorAll(".s-speakers").forEach((el) => { el.hidden = !canPick; });
    $("s-speakers").closest(".sel").hidden = !canPick;
    $("speakers-text").hidden = canPick && !PHONE;
    if (!PHONE && !canPick) $("speakers-text").textContent = "Your system's speakers";
    const out = outputs.find((d) => d.deviceId === (S.speakerId || "default")) || outputs[0];
    headphonesHint(out ? out.label : "");
    S.devices = {
      cameras: devices.filter((d) => d.kind === "videoinput").map((d) => ({ id: d.deviceId, label: d.label })).slice(0, 16),
      mics: devices.filter((d) => d.kind === "audioinput").map((d) => ({ id: d.deviceId, label: d.label })).slice(0, 16),
      speakers: outputs.map((d) => ({ id: d.deviceId, label: d.label })).slice(0, 16),
    };
  }

  function headphonesHint(label) {
    S.headphones = /head(phone|set)|airpods|buds|earpods|beats/i.test(label || "");
  }

  function audioContext() {
    if (!S.ctx) {
      const Ctx = window.AudioContext || window.webkitAudioContext;
      if (!Ctx) return null;
      S.ctx = new Ctx({ latencyHint: "interactive" });
    }
    if (S.ctx.state === "suspended") S.ctx.resume().catch(() => {});
    return S.ctx;
  }

  // The level: drawn while the pre-check shows; in the show only read (for Too loud), not drawn.
  function meter() {
    if (S.meterStop) { S.meterStop(); S.meterStop = null; }
    const box = $("meter");
    if (!box.children.length) {
      for (let i = 0; i < 24; i++) {
        const seg = document.createElement("span");
        if (i >= 19) seg.className = i >= 22 ? "hi top" : "hi";
        box.appendChild(seg);
      }
    }
    const track = S.stream && S.stream.getAudioTracks()[0];
    const ctx = audioContext();
    if (!track || !ctx) return;
    const src = ctx.createMediaStreamSource(new MediaStream([track]));
    const an = ctx.createAnalyser();
    an.fftSize = 1024;
    src.connect(an);
    const buf = new Float32Array(an.fftSize);
    const segs = Array.from(box.children);
    let lit = -1;
    let frame = 0;
    let timer = 0;
    const read = () => {
      an.getFloatTimeDomainData(buf);
      let peak = 0;
      for (let i = 0; i < buf.length; i++) {
        const x = Math.abs(buf[i]);
        if (x > peak) peak = x;
      }
      loudness(peak);
      return peak;
    };
    const draw = () => {
      const peak = read();
      const db = 20 * Math.log10(peak + 1e-6);
      const n = Math.max(0, Math.min(24, Math.round((db + 54) / 2.25)));
      if (n !== lit) {
        lit = n;
        segs.forEach((c, i) => c.classList.toggle("on", i < n));
        box.setAttribute("aria-valuenow", String(n));
      }
      frame = requestAnimationFrame(tick);
    };
    const tick = () => {
      if (S.phase === "precheck" && !document.hidden) return draw();
      // not on screen: read ten times a second, draw nothing
      read();
      timer = setTimeout(tick, 100);
    };
    tick();
    S.meterStop = () => { cancelAnimationFrame(frame); clearTimeout(timer); src.disconnect(); };
  }

  // Too loud: the signal at full scale three times in two seconds; clears after three clean seconds.
  function loudness(peak) {
    const t = performance.now();
    if (peak >= 0.985) S.loudTimes.push(t);
    while (S.loudTimes.length && t - S.loudTimes[0] > 2000) S.loudTimes.shift();
    const loud = S.loudTimes.length >= 3 || (S.tooLoud && S.loudTimes.length > 0);
    if (loud !== S.tooLoud) {
      if (!loud && S.loudSince && t - S.loudSince < 3000) return;
      S.tooLoud = loud;
      S.loudSince = t;
      $("loud").hidden = !loud;
      if (S.phase === "precheck") setRow("row-mic", loud ? "warn" : "ok");
    }
  }

  async function testSound() {
    const ctx = new (window.AudioContext || window.webkitAudioContext)();
    const dest = ctx.createMediaStreamDestination();
    const at = ctx.currentTime + 0.05;
    [[659.25, 0], [880, 0.18]].forEach(([f, d]) => {
      const o = ctx.createOscillator();
      const g = ctx.createGain();
      o.type = "sine";
      o.frequency.value = f;
      g.gain.setValueAtTime(0, at + d);
      g.gain.linearRampToValueAtTime(0.3, at + d + 0.02);
      g.gain.exponentialRampToValueAtTime(0.001, at + d + 0.5);
      o.connect(g).connect(dest);
      o.start(at + d);
      o.stop(at + d + 0.55);
    });
    const el = new Audio();
    el.srcObject = dest.stream;
    if (S.speakerId && el.setSinkId) { try { await el.setSinkId(S.speakerId); } catch (e) { /* default */ } }
    try { await el.play(); } catch (e) { /* blocked */ }
    setTimeout(() => { el.pause(); ctx.close(); }, 1000);
    setRow("row-speakers", "ok");
    $("speakers-text").textContent = "Played";
  }

  async function setSpeaker(id) {
    S.speakerId = id;
    const back = $("back");
    if (back.setSinkId) { try { await back.setSinkId(id); } catch (e) { /* default */ } }
    const out = (S.devices && S.devices.speakers.find((d) => d.id === id)) || null;
    headphonesHint(out ? out.label : "");
    ["speakers", "s-speakers"].forEach((sid) => { $(sid).value = id; });
  }

  // connection: can this network reach the internet directly (STUN)? -----

  async function testConnection() {
    setRow("row-connection", "idle", "Testing…");
    $("blocked").hidden = true;
    const stun = (S.welcome && S.welcome.stun && S.welcome.stun.length) ? S.welcome.stun : ["stun:stun.cloudflare.com:3478", "stun:stun.l.google.com:19302"];
    let pc;
    try { pc = new RTCPeerConnection({ iceServers: [{ urls: stun }] }); } catch (e) { return; }
    pc.createDataChannel("test");
    const t0 = performance.now();
    let first = 0;
    let ipv6 = false;
    const done = new Promise((resolve) => {
      pc.onicecandidate = (e) => {
        if (!e.candidate) return resolve();
        const c = e.candidate.candidate || "";
        if (/ typ srflx/.test(c)) {
          if (!first) first = performance.now() - t0;
          const addr = c.split(" ")[4] || "";
          if (addr.includes(":")) ipv6 = true;
        }
      };
      setTimeout(resolve, 5000);
    });
    try {
      await pc.setLocalDescription(await pc.createOffer());
      await done;
    } catch (e) { /* counted as blocked */ }
    pc.close();
    S.precheck = { stun: first ? "ok" : "blocked", ipv6 };
    S.blocked = !first;
    if (first) {
      setRow("row-connection", "ok", "Direct · " + Math.max(1, Math.round(first)) + " ms");
    } else if (S.welcome && S.welcome.relay) {
      setRow("row-connection", "ok", "Through " + hostName() + "'s relay");
    } else {
      setRow("row-connection", "bad", "Blocked");
      $("blocked").hidden = false;
    }
  }

  // room for the recording ------------------------------------------------

  function bytesPerMinute() {
    const p = preset();
    let kbps = (p.recKbps || 0) + 256;
    if (PHONE && kbps > 12256) kbps = 12256;
    let bytes = (kbps * 1000 / 8) * 60;
    if (p.pcm) bytes += 48000 * 3 * (p.stereo ? 2 : 1) * 60;
    return bytes;
  }

  function roomText(ms) {
    const min = Math.floor(ms / 60000);
    if (min >= 120) return "About " + Math.floor(min / 60) + " h of room";
    if (min >= 60) return "About 1 h of room";
    return "About " + Math.max(0, Math.round(min / 5) * 5 || min) + " min of room";
  }

  async function checkRoom() {
    let opfs = true;
    try { await navigator.storage.getDirectory(); } catch (e) { opfs = false; }
    let free = 0;
    let quota = 0;
    try {
      const e = await navigator.storage.estimate();
      quota = e.quota || 0;
      free = Math.max(0, quota - (e.usage || 0));
    } catch (e) { /* unknown */ }
    S.roomMs = free ? (free * 0.9 / bytesPerMinute()) * 60000 : 0;
    // A private window, as far as browsers let a page tell: no private file system (Firefox), a
    // tiny quota, or Chromium's fixed whole-GiB quota for incognito (a normal profile's is a
    // share of the disk, never a round number). A hint only; they can still ask to join.
    const GiB = 1073741824;
    const chromiumIncognito = /Chrome|Edge|Opera/.test(device.browser || "") && quota > 0 && quota <= 16 * GiB && quota % GiB === 0;
    const priv = !opfs || (quota > 0 && quota < 600e6 && !PHONE) || chromiumIncognito;
    S.privateWindow = priv;
    $("private").hidden = !priv;
    if (priv) return setRow("row-room", "warn", "Private window");
    if (!quota) return setRow("row-room", "ok", "Room unknown");
    setRow("row-room", S.roomMs < 45 * 60000 ? "warn" : "ok", roomText(S.roomMs));
  }

  async function battery() {
    if (!navigator.getBattery) return;
    try {
      const b = await navigator.getBattery();
      const update = () => {
        S.battery = { level: b.level, charging: b.charging };
        const low = b.level < 0.2 && !b.charging;
        $("row-battery").hidden = !low;
        $("battery-text").textContent = Math.round(b.level * 100) + "%: plug in first";
      };
      b.addEventListener("levelchange", update);
      b.addEventListener("chargingchange", update);
      update();
    } catch (e) { /* not offered */ }
  }

  // ---------------------------------------------------------------- echo cancellation (§6.2)

  function renderEcho() {
    const on = S.echo.on;
    ["echo", "s-echo"].forEach((id) => $(id).setAttribute("aria-checked", String(on)));
    const note = S.echo.by === "host" ? (on ? "Turned on by the host" : "Turned off by the host") : "";
    $("echo-note").textContent = note;
    $("echo-note").hidden = !note;
    $("s-echo-note").textContent = note;
    document.querySelectorAll(".headphones-hint").forEach((el) => { el.hidden = !on; });
  }

  async function setEcho(on, by, seq) {
    S.echoSeen = Math.max(S.echoSeen, seq);
    S.echo = { on, by, seq };
    renderEcho();
    const track = S.stream && S.stream.getAudioTracks()[0];
    if (!track) return;
    try {
      await track.applyConstraints(Object.assign({}, audioConstraints(S.micId), { deviceId: undefined }));
    } catch (e) { /* reopened below */ }
    const got = track.getSettings().echoCancellation;
    if (got !== undefined && got !== on) await openMedia().catch(() => {});
  }

  function toggleEcho() {
    const seq = S.echoSeen + 1;
    setEcho(!S.echo.on, "guest", seq);
    sendControl({ t: "echo", on: S.echo.on, by: "guest", seq });
    sendState();
  }

  function remoteEcho(m) {
    if (typeof m.on !== "boolean" || typeof m.seq !== "number") return;
    S.echoSeen = Math.max(S.echoSeen, m.seq);
    if (m.seq > S.echo.seq || (m.seq === S.echo.seq && m.by === "host")) setEcho(m.on, m.by === "guest" ? "guest" : "host", m.seq);
  }

  // ---------------------------------------------------------------- mic and camera

  function setMic(on, byHost) {
    S.micOn = on;
    if (!on && byHost) S.hostMuted = true;
    if (on) S.hostMuted = false;
    if (S.stream) S.stream.getAudioTracks().forEach((t) => { t.enabled = on; });
    ["pre-mic", "mic"].forEach((id) => {
      $(id).setAttribute("aria-pressed", String(on));
      $(id).setAttribute("aria-label", on ? "Microphone on" : "Microphone off");
    });
    renderLine();
    sendState();
  }

  function setCam(on) {
    S.camOn = on;
    if (S.stream) S.stream.getVideoTracks().forEach((t) => { t.enabled = on; });
    ["pre-cam", "cam"].forEach((id) => {
      $(id).setAttribute("aria-pressed", String(on));
      $(id).setAttribute("aria-label", on ? "Camera on" : "Camera off");
    });
    attachSelf();
    sendState();
  }

  // ---------------------------------------------------------------- the call (§4)

  async function admitted(m) {
    S.knocked = true;
    S.ice = Array.isArray(m.ice) ? m.ice : [];
    S.policy = m.policy === "relay" ? "relay" : "all";
    S.returnVideo = !!m.returnVideo;
    if (m.upload) S.uploadPolicy = { mode: m.upload.mode || "auto", dest: m.upload.dest || "mac" };
    if (m.preset && PRESETS[m.preset] && m.preset !== S.presetName) {
      S.presetName = m.preset;
      if (S.stream) await openMedia().catch(() => {});
    }
    if (m.echo) remoteEcho(m.echo);
    if (S.pc && (S.pc.connectionState === "connected" || S.pc.connectionState === "connecting")) {
      // signalling came back while the call itself carried on
      try { S.pc.setConfiguration({ iceServers: S.ice, iceTransportPolicy: S.policy }); } catch (e) { /* kept */ }
      return;
    }
    if (S.purpose === "upload") {
      renderAfter();
    } else {
      show("show");
      wake();
      renderLine();
    }
    newPc();
    offer(false);
  }

  function hangUp() {
    if (S.pc) { try { S.pc.close(); } catch (e) { /* closed */ } }
    S.pc = null;
    S.control = null;
    S.upload = null;
    if (S.probe) { try { S.probe.pc.close(); } catch (e) { /* closed */ } S.probe = null; }
  }

  function codecOrder(transceiver) {
    if (!transceiver.setCodecPreferences || !window.RTCRtpSender || !RTCRtpSender.getCapabilities) return;
    const caps = RTCRtpSender.getCapabilities("video");
    if (!caps) return;
    const rank = (c) => (/h264/i.test(c.mimeType) ? 0 : /vp8/i.test(c.mimeType) ? 1 : /rtx|red|ulpfec|flexfec/i.test(c.mimeType) ? 2 : 3);
    const codecs = caps.codecs.filter((c) => rank(c) < 3).sort((a, b) => rank(a) - rank(b));
    try { transceiver.setCodecPreferences(codecs); } catch (e) { /* the browser's order */ }
  }

  function liveEncoding(track) {
    const p = preset();
    const s = track.getSettings();
    const h = s.height || p.liveHeight || 720;
    const scale = p.liveHeight && h > p.liveHeight ? h / p.liveHeight : 1;
    const e = { maxBitrate: (S.liveKbps || p.liveKbps || 2500) * 1000, scaleResolutionDownBy: scale };
    if (p.soundFirst) e.priority = "low";
    return e;
  }

  function newPc() {
    hangUp();
    const pc = new RTCPeerConnection({ iceServers: S.ice, iceTransportPolicy: S.policy });
    S.pc = pc;
    S.epoch = 0;
    S.offering = false;
    S.early = [];
    const p = preset();
    if (S.purpose !== "upload") {
      const media = S.stream || new MediaStream();
      const videos = [];
      if (S.screen) videos.push([S.screen.getVideoTracks()[0], true]);
      const cam = S.stream && S.stream.getVideoTracks()[0];
      if (cam) videos.push([cam, false]);
      videos.forEach(([track, isScreen]) => {
        const enc = isScreen ? { maxBitrate: p.liveKbps * 1000, maxFramerate: 15 } : liveEncoding(track);
        const t = pc.addTransceiver(track, { direction: "sendonly", streams: [media], sendEncodings: [enc] });
        codecOrder(t);
        t.isScreen = isScreen;
        if (isScreen) {
          const params = t.sender.getParameters();
          params.degradationPreference = "maintain-resolution";
          t.sender.setParameters(params).catch(() => {});
        }
      });
      const mic = S.stream && S.stream.getAudioTracks()[0];
      const aenc = { maxBitrate: p.opusKbps * 1000 };
      if (p.soundFirst) aenc.priority = "high";
      if (mic) pc.addTransceiver(mic, { direction: "sendrecv", streams: [media], sendEncodings: [aenc] });
      else pc.addTransceiver("audio", { direction: "recvonly" });
      if (S.returnVideo) codecOrder(pc.addTransceiver("video", { direction: "recvonly" }));
    }
    const control = pc.createDataChannel("control", { ordered: true });
    const upload = pc.createDataChannel("upload", { ordered: true });
    upload.binaryType = "arraybuffer";
    upload.bufferedAmountLowThreshold = 256 * 1024;
    control.onopen = () => { if (S.pc === pc) controlOpen(control, upload); };
    control.onmessage = (e) => { if (S.pc === pc) onControl(e.data); };
    control.onclose = () => { if (S.control === control) S.control = null; };
    pc.onicecandidate = (e) => {
      if (S.pc !== pc) return;
      sig({ t: "candidate", pc: "call", epoch: S.epoch || 1, c: e.candidate ? e.candidate.toJSON() : null });
    };
    pc.ontrack = (e) => {
      if (e.track.kind === "audio") {
        const el = $("back");
        el.srcObject = new MediaStream([e.track]);
        if (S.speakerId && el.setSinkId) el.setSinkId(S.speakerId).catch(() => {});
        el.play().catch(() => {});
      } else {
        const v = $("program");
        v.srcObject = new MediaStream([e.track]);
        // on a desktop the program fills the stage and you go to the corner; a phone stacks both
        const on = () => { v.hidden = false; $("stage-empty").hidden = !PHONE; $("pip").hidden = PHONE; };
        e.track.onunmute = on;
        e.track.onmute = () => { v.hidden = true; $("stage-empty").hidden = false; $("pip").hidden = true; };
        if (!e.track.muted) on();
        v.play().catch(() => {});
      }
    };
    let restartTimer = 0;
    pc.onconnectionstatechange = () => {
      if (S.pc !== pc) return;
      const st = pc.connectionState;
      clearTimeout(restartTimer);
      if (st === "disconnected" || st === "failed") {
        restartTimer = setTimeout(() => { if (S.pc === pc && pc.connectionState !== "connected") offer(true); }, st === "failed" ? 500 : 4000);
      }
      renderLine();
      renderTop();
    };
  }

  // Opus: in-band FEC always; stereo and the preset's bitrate for Music and Max quality.
  function opus(sdp) {
    const p = preset();
    const m = /a=rtpmap:(\d+) opus\/48000\/2/i.exec(sdp);
    if (!m) return sdp;
    const pt = m[1];
    const want = { useinbandfec: "1", maxaveragebitrate: String(p.opusKbps * 1000) };
    if (p.stereo) { want.stereo = "1"; want["sprop-stereo"] = "1"; }
    const re = new RegExp("a=fmtp:" + pt + " ([^\\r\\n]*)");
    const f = re.exec(sdp);
    const params = {};
    if (f) f[1].split(";").forEach((kv) => { const [k, v] = kv.split("="); if (k) params[k.trim()] = (v || "").trim(); });
    Object.assign(params, want);
    const line = "a=fmtp:" + pt + " " + Object.entries(params).map(([k, v]) => k + "=" + v).join(";");
    if (f) return sdp.replace(re, line);
    return sdp.replace(m[0], m[0] + "\r\n" + line);
  }

  async function offer(iceRestart) {
    const pc = S.pc;
    if (!pc || S.phase === "ended") return;
    if (S.offering) { S.wantOffer = { iceRestart: !!iceRestart || (S.wantOffer && S.wantOffer.iceRestart) }; return; }
    S.offering = true;
    S.epoch += 1;
    try {
      const o = await pc.createOffer({ iceRestart: !!iceRestart });
      o.sdp = opus(o.sdp);
      await pc.setLocalDescription(o);
      if (S.pc !== pc) return;
      if (!sig({ t: "offer", pc: "call", epoch: S.epoch, sdp: pc.localDescription.sdp })) S.offering = false;
    } catch (e) {
      S.offering = false;
    }
  }

  async function callSignal(m) {
    const pc = S.pc;
    if (!pc || typeof m.epoch !== "number") return;
    try {
      if (m.t === "answer") {
        if (m.epoch !== S.epoch || pc.signalingState !== "have-local-offer") return;
        await pc.setRemoteDescription({ type: "answer", sdp: opus(m.sdp) });
        S.offering = false;
        flushEarly();
        if (S.wantOffer) { const w = S.wantOffer; S.wantOffer = null; offer(w.iceRestart); }
      } else if (m.t === "offer") {
        // the Mac renegotiating (§4.2)
        if (pc.signalingState !== "stable" || m.epoch < S.epoch) return;
        S.epoch = m.epoch;
        await pc.setRemoteDescription({ type: "offer", sdp: m.sdp });
        const a = await pc.createAnswer();
        a.sdp = opus(a.sdp);
        await pc.setLocalDescription(a);
        sig({ t: "answer", pc: "call", epoch: m.epoch, sdp: pc.localDescription.sdp });
        flushEarly();
      } else if (m.t === "candidate") {
        if (m.epoch < S.epoch) return;
        if (!pc.remoteDescription || m.epoch > S.epoch) {
          if (S.early.length < 100) S.early.push(m);
          return;
        }
        await addCandidate(pc, m.c);
      }
    } catch (e) { /* the next restart sorts it out */ }
  }

  async function addCandidate(pc, c) {
    try {
      if (c && c.candidate) await pc.addIceCandidate(c);
      else await pc.addIceCandidate();
    } catch (e) { /* end-of-candidates not taken everywhere */ }
  }

  function flushEarly() {
    const keep = [];
    S.early.forEach((m) => { if (m.epoch === S.epoch) addCandidate(S.pc, m.c); else if (m.epoch > S.epoch) keep.push(m); });
    S.early = keep;
  }

  function replaceTracks() {
    if (!S.pc) return;
    S.pc.getTransceivers().forEach((t) => {
      const s = t.sender;
      if (!s || t.direction === "recvonly" || t.isScreen) return;
      const kind = t.receiver && t.receiver.track ? t.receiver.track.kind : null;
      const next = kind === "audio" ? S.stream.getAudioTracks()[0] : S.stream.getVideoTracks()[0];
      if (next) s.replaceTrack(next).catch(() => {});
    });
  }

  // the lobby test (§4.4) -------------------------------------------------

  async function runProbe(m) {
    if (S.probe) { try { S.probe.pc.close(); } catch (e) { /* closed */ } }
    const pc = new RTCPeerConnection({ iceServers: Array.isArray(m.ice) ? m.ice : [], iceTransportPolicy: m.policy === "relay" ? "relay" : "all" });
    const probe = { pc, t0: performance.now(), done: false, early: [] };
    S.probe = probe;
    pc.createDataChannel("probe");
    const finish = async (ok) => {
      if (probe.done) return;
      probe.done = true;
      let route = null;
      if (ok) route = await selectedRoute(pc);
      sig({ t: "probe-result", ok, route, ms: Math.round(performance.now() - probe.t0) });
      pc.close();
      if (S.probe === probe) S.probe = null;
    };
    pc.onicecandidate = (e) => sig({ t: "candidate", pc: "probe", epoch: 1, c: e.candidate ? e.candidate.toJSON() : null });
    pc.onconnectionstatechange = () => {
      if (pc.connectionState === "connected") finish(true);
      else if (pc.connectionState === "failed") finish(false);
    };
    setTimeout(() => finish(false), 15000);
    const o = await pc.createOffer();
    await pc.setLocalDescription(o);
    sig({ t: "offer", pc: "probe", epoch: 1, sdp: pc.localDescription.sdp });
  }

  async function probeSignal(m) {
    const probe = S.probe;
    if (!probe || probe.done) return;
    try {
      if (m.t === "answer") {
        await probe.pc.setRemoteDescription({ type: "answer", sdp: m.sdp });
        probe.early.forEach((c) => addCandidate(probe.pc, c));
        probe.early = [];
      } else if (m.t === "candidate") {
        if (!probe.pc.remoteDescription) probe.early.push(m.c);
        else await addCandidate(probe.pc, m.c);
      }
    } catch (e) { /* reported as failed */ }
  }

  async function selectedRoute(pc) {
    try {
      const r = await pc.getStats();
      let pair = null;
      r.forEach((s) => {
        if (s.type === "transport" && s.selectedCandidatePairId) pair = r.get(s.selectedCandidatePairId);
      });
      if (!pair) r.forEach((s) => { if (s.type === "candidate-pair" && s.nominated && s.state === "succeeded") pair = s; });
      const local = pair && r.get(pair.localCandidateId);
      return local ? local.candidateType : null;
    } catch (e) {
      return null;
    }
  }

  // ---------------------------------------------------------------- the data channels (§6)

  function sendControl(msg) {
    if (S.control && S.control.readyState === "open") {
      try { S.control.send(JSON.stringify(msg)); return true; } catch (e) { return false; }
    }
    return false;
  }

  function controlOpen(control, upload) {
    S.control = control;
    S.upload = upload;
    let mime = [];
    if (window.MediaRecorder) mime = recorderTypes().filter((t) => MediaRecorder.isTypeSupported(t));
    sendControl({
      t: "hello",
      v: 1,
      device,
      caps: {
        opfs: !!(navigator.storage && navigator.storage.getDirectory),
        saveToFolder: !!window.showDirectoryPicker,
        wakeLock: !!navigator.wakeLock,
        pcm: !!(window.AudioWorkletNode),
        mime,
      },
      devices: S.devices || { cameras: [], mics: [], speakers: [] },
      echo: S.echo,
    });
    sendState();
    sendIndex();
    statsLoop();
    pump();
  }

  function sendState() {
    sendControl({ t: "state", mic: S.micOn, camera: S.camOn, echo: S.echo });
  }

  function onControl(data) {
    if (typeof data !== "string" || data.length > 16384) return;
    let m;
    try { m = JSON.parse(data); } catch (e) { return; }
    if (!m || typeof m.t !== "string") return;
    switch (m.t) {
      case "hello":
        if (typeof m.maxChunk === "number") S.maxChunk = Math.max(1024, Math.min(65520, m.maxChunk | 0));
        return;
      case "time":
        return sendControl({ t: "time", id: m.id, mac: m.mac, page: Math.round(now()) });
      case "echo": return remoteEcho(m);
      case "set": return remoteSet(m);
      case "talkback":
        $("talkback").hidden = !m.on;
        $("talkback-text").textContent = hostName() + " is talking to you only";
        return;
      case "preset":
        if (PRESETS[m.preset] && m.preset !== S.presetName) {
          S.presetName = m.preset;
          openMedia().then(() => { if (S.pc) S.pc.getSenders().forEach(tuneSender); }).catch(() => {});
        }
        return;
      case "program":
        S.onAir = !!m.onAir;
        return renderLine();
      case "record":
        if (m.on) startRecording(m); else stopRecording(m.rec);
        return;
      case "upload-policy":
        if (["auto", "during", "after"].includes(m.mode)) S.uploadPolicy.mode = m.mode;
        if (m.dest === "mac" || m.dest === "storage") S.uploadPolicy.dest = m.dest;
        return pump();
      case "upload-grant":
        S.grantKbps = typeof m.kbps === "number" ? Math.max(0, m.kbps) : null;
        return pump();
      case "put-urls": return addUrls(m);
      case "piece-ok": return pieceOk(m);
      case "piece-bad": return pieceBad(m);
      case "need": return need(m);
      case "rec-complete": return recComplete(m.rec);
      case "show-ended": return showEnded();
      case "remove": return removed();
      default: return;
    }
  }

  function tuneSender(sender) {
    if (!sender.track || sender.track.kind !== "video") return;
    const params = sender.getParameters();
    if (!params.encodings || !params.encodings.length) return;
    Object.assign(params.encodings[0], liveEncoding(sender.track));
    if (S.liveFps) params.encodings[0].maxFramerate = S.liveFps;
    sender.setParameters(params).catch(() => {});
  }

  // The host switched this guest's microphone: only the microphone is opened again; the call's
  // sender takes the new track, the recording's bus its sound; the guest is told which one.
  async function switchMic() {
    let s;
    try { s = await gum({ audio: audioConstraints(S.micId), video: false }); } catch (e) { return false; }
    const a = s.getAudioTracks()[0];
    if (!a) return false;
    const old = S.stream ? S.stream.getAudioTracks() : [];
    if (S.stream) { old.forEach((t) => S.stream.removeTrack(t)); S.stream.addTrack(a); } else S.stream = s;
    a.enabled = S.micOn && !S.hostMuted;
    S.micId = a.getSettings().deviceId || S.micId;
    plugRecMic(a);
    if (S.pc) replaceTracks();
    // a recording that took the microphone as it was (no running audio context): it starts new
    // numbered tracks rather than going silent (the Mac lines them up by time)
    const onBus = S.recBus && S.recBus.mic === a;
    if (S.recording && !onBus) await restartRecorders();
    old.forEach((t) => t.stop());
    meter();
    await listDevices();
    S.micNote = { text: "The host switched your microphone to " + (a.label || "another one"), until: Date.now() + 6000 };
    renderLine();
    setTimeout(renderLine, 6100);
    return true;
  }

  async function remoteSet(m) {
    if (typeof m.mic === "boolean") setMic(m.mic, true);
    if (typeof m.camera === "boolean") setCam(m.camera);
    if (typeof m.maxKbps === "number") S.liveKbps = Math.max(100, Math.min(20000, m.maxKbps));
    if (typeof m.fps === "number") S.liveFps = Math.max(5, Math.min(60, m.fps));
    if (typeof m.height === "number") PRESETS[S.presetName] = Object.assign({}, preset(), { liveHeight: Math.max(240, Math.min(2160, m.height)) });
    let reopen = false;
    if (typeof m.cameraId === "string" && m.cameraId !== S.cameraId) { S.cameraId = m.cameraId; reopen = true; }
    // the microphone alone: switched in place, so the call and this guest's own recording carry
    // on (the recording's sound comes through a node whose source changes, in the same file)
    if (typeof m.micId === "string" && m.micId !== S.micId) {
      S.micId = m.micId;
      if (!reopen && !(await switchMic())) reopen = true;
    }
    if (reopen) await openMedia().catch(() => {});
    if (S.pc) S.pc.getSenders().forEach(tuneSender);
  }

  // stats every two seconds (§6.4), and what Auto upload reads from them ----

  let statsRunning = false;
  async function statsLoop() {
    if (statsRunning) return;
    statsRunning = true;
    let prev = null;
    while (S.pc && S.phase !== "ended") {
      const pc = S.pc;
      try {
        const r = await pc.getStats();
        let bytes = 0;
        let qlr = "none";
        let width = 0;
        let height = 0;
        let fps = 0;
        let loss = 0;
        let rtt = null;
        let avail = null;
        let pair = null;
        r.forEach((s) => {
          if (s.type === "outbound-rtp") {
            bytes += s.bytesSent || 0;
            if (s.kind === "video") {
              if (s.qualityLimitationReason && s.qualityLimitationReason !== "none") qlr = s.qualityLimitationReason;
              width = Math.max(width, s.frameWidth || 0);
              height = Math.max(height, s.frameHeight || 0);
              fps = Math.max(fps, s.framesPerSecond || 0);
            }
          } else if (s.type === "remote-inbound-rtp") {
            if (typeof s.fractionLost === "number") loss = Math.max(loss, s.fractionLost);
          } else if (s.type === "transport" && s.selectedCandidatePairId) {
            pair = r.get(s.selectedCandidatePairId);
          }
        });
        if (!pair) r.forEach((s) => { if (s.type === "candidate-pair" && s.nominated && s.state === "succeeded") pair = s; });
        if (pair) {
          if (typeof pair.availableOutgoingBitrate === "number") avail = pair.availableOutgoingBitrate / 1000;
          if (typeof pair.currentRoundTripTime === "number") rtt = pair.currentRoundTripTime * 1000;
        }
        const t = performance.now();
        const sendKbps = prev ? Math.max(0, ((bytes - prev.bytes) * 8) / (t - prev.t)) : 0;
        prev = { bytes, t };
        if (rtt !== null) S.baseRtt = Math.min(S.baseRtt, rtt);
        S.stats = { availableKbps: avail, sendKbps, qualityLimitationReason: qlr, width, height, fps: Math.round(fps), rttMs: rtt === null ? null : Math.round(rtt), loss };
        sendControl({
          t: "stats",
          cpu: S.pressure,
          battery: S.battery,
          net: navigator.connection ? { type: navigator.connection.type || null, saveData: !!navigator.connection.saveData } : null,
          out: S.stats,
          tooLoud: S.tooLoud,
          hidden: document.hidden,
        });
        decideUpload();
      } catch (e) { /* closed */ }
      await sleep(2000);
    }
    statsRunning = false;
  }

  if (window.PressureObserver) {
    try {
      const po = new PressureObserver((records) => { const last = records[records.length - 1]; if (last) S.pressure = last.state; });
      po.observe("cpu", { sampleInterval: 2000 }).catch(() => {});
    } catch (e) { /* not offered */ }
  }

  // ---------------------------------------------------------------- recording (§6.5)

  function recorderTypes() {
    return ["video/webm;codecs=vp9,opus", "video/webm;codecs=vp8,opus", "video/webm", "video/mp4;codecs=avc1,mp4a.40.2", "video/mp4", "audio/webm;codecs=opus", "audio/mp4", "audio/webm"];
  }
  function bestType(audioOnly) {
    if (!window.MediaRecorder) return null;
    const list = recorderTypes().filter((t) => t.startsWith(audioOnly ? "audio/" : "video/"));
    return list.find((t) => MediaRecorder.isTypeSupported(t)) || "";
  }

  // The origin private file system: lightair/<link>/<rec>/meta.json and t<tag>-<n>.bin
  let fsWorker = null;
  const fsWaits = new Map();
  let fsId = 0;
  async function dirFor(rec, create) {
    let d = await navigator.storage.getDirectory();
    for (const part of ["lightair", S.linkKey, rec]) d = await d.getDirectoryHandle(part, { create });
    return d;
  }
  async function writeFile(rec, name, data) {
    const d = await dirFor(rec, true);
    const f = await d.getFileHandle(name, { create: true });
    if (f.createWritable) {
      const w = await f.createWritable();
      await w.write(data);
      await w.close();
      return;
    }
    // Safari: through the Worker's sync access handle
    if (!fsWorker) {
      fsWorker = new Worker("page.js");
      fsWorker.onmessage = (e) => { const w = fsWaits.get(e.data.id); if (w) { fsWaits.delete(e.data.id); w(e.data); } };
    }
    const id = ++fsId;
    const copy = data instanceof ArrayBuffer ? data.slice(0) : await new Blob([data]).arrayBuffer();
    const res = await new Promise((resolve) => { fsWaits.set(id, resolve); fsWorker.postMessage({ id, dir: ["lightair", S.linkKey, rec], name, data: copy }, [copy]); });
    if (!res.ok) throw new Error(res.error);
  }
  async function readFile(rec, name) {
    const d = await dirFor(rec, false);
    return (await d.getFileHandle(name)).getFile();
  }

  // What's kept beside the pieces: written at once when a piece or a track is added (so a tab
  // closed a moment later loses nothing), a little later when only confirmations change.
  function saveMeta(r, atOnce) {
    clearTimeout(r.metaTimer);
    const write = () => {
      const meta = {
        v: 1, rec: r.rec, kind: r.kind, startedAt: r.startedAt, show: S.welcome && S.welcome.show, name: myName(), done: r.done,
        tracks: r.tracks.map((t) => ({ info: t.info, pieces: t.pieces.map((p) => ({ n: p.n, size: p.size, sha256: p.sha256, startedAt: p.startedAt, ms: p.ms, last: p.last, ok: p.ok, slot: p.slot })) })),
      };
      return writeFile(r.rec, "meta.json", new TextEncoder().encode(JSON.stringify(meta)).buffer).catch(() => {});
    };
    if (atOnce) return write();
    r.metaTimer = setTimeout(write, 400);
    return Promise.resolve();
  }

  async function loadRecordings() {
    try {
      let d = await navigator.storage.getDirectory();
      d = await d.getDirectoryHandle("lightair", { create: false });
      d = await d.getDirectoryHandle(S.linkKey, { create: false });
      for await (const [name] of d.entries()) {
        try {
          const meta = JSON.parse(await (await readFile(name, "meta.json")).text());
          const r = makeRec(meta.rec, meta.kind);
          r.startedAt = meta.startedAt;
          r.done = true;
          r.tracks = meta.tracks.map((t) => ({ info: t.info, pieces: t.pieces.map((p) => Object.assign({}, p, { sent: false })) }));
          r.tracks.forEach((t) => { t.next = t.pieces.length; t.queue = Promise.resolve(); });
          recount(r);
          // cut off before its first piece was kept: nothing to send
          if (!r.tracks.some((t) => t.pieces.length)) {
            S.recs.delete(r.rec);
            await d.removeEntry(name, { recursive: true }).catch(() => {});
          }
        } catch (e) { /* not ours, or half-written */ }
      }
    } catch (e) { /* nothing kept */ }
  }

  function makeRec(rec, kind) {
    let r = S.recs.get(rec);
    if (!r) {
      r = { rec, kind: kind || "recording", tracks: [], startedAt: 0, done: false, total: 0, here: 0, totalMs: 0, hereMs: 0, urls: [], manifest: null, nextSlot: 0, sinceManifest: 0 };
      S.recs.set(rec, r);
    }
    return r;
  }

  function recount(r) {
    let total = 0, here = 0, totalMs = 0, hereMs = 0;
    r.tracks.forEach((t) => t.pieces.forEach((p) => {
      total += p.size;
      if (p.ok || p.stored) here += p.size;
      if (t.info.tag === 0 || r.tracks.length === 1) { totalMs += p.ms; if (p.ok || p.stored) hereMs += p.ms; }
    }));
    Object.assign(r, { total, here, totalMs, hereMs });
  }

  // Recordings the host hasn't confirmed whole yet (`rec-complete`): kept, and sent.
  function unconfirmed() {
    return Array.from(S.recs.values()).filter((r) => !r.deleted && r.tracks.length > 0);
  }

  async function startRecording(m) {
    if (typeof m.rec !== "string" || !/^[A-Za-z0-9_-]{1,32}$/.test(m.rec)) return;
    if (S.recording && S.recording.rec === m.rec) return;
    if (S.recording) await stopRecording(S.recording.rec);
    if (navigator.storage && navigator.storage.persist) navigator.storage.persist().catch(() => {});
    const r = makeRec(m.rec, m.kind === "raw" ? "raw" : "recording");
    r.startedAt = Math.round(now());
    r.done = false;
    S.recording = r;
    r.recorders = [];
    startRecorders(r);
    sendControl({ t: "rec-state", rec: r.rec, state: "recording", bytes: 0, ms: 0, roomMs: Math.round(S.roomMs || 0) });
    renderTop();
    wake();
  }

  // The recording's microphone: through a node whose source can change, so a microphone the host
  // switches carries on in the same file (the recorders never restart for it).
  function recMic(mic) {
    const ctx = audioContext();
    // (a context the browser hasn't let run yet would record silence: the microphone as it is)
    if (!ctx || !mic || !ctx.createMediaStreamDestination || ctx.state !== "running") return mic;
    if (!S.recBus) {
      const dest = ctx.createMediaStreamDestination();
      const input = ctx.createGain();
      if (!preset().stereo) { dest.channelCount = 1; dest.channelCountMode = "explicit"; }
      input.connect(dest);
      S.recBus = { dest, input, src: null, mic: null };
    }
    plugRecMic(mic);
    return S.recBus.dest.stream.getAudioTracks()[0];
  }

  function plugRecMic(mic) {
    const b = S.recBus;
    const ctx = audioContext();
    if (!b || !mic || !ctx || b.mic === mic) return;
    if (b.src) b.src.disconnect();
    b.src = ctx.createMediaStreamSource(new MediaStream([mic]));
    b.src.connect(b.input);
    b.mic = mic;
  }

  function startRecorders(r) {
    const p = preset();
    const rawMic = S.stream && S.stream.getAudioTracks()[0];
    const mic = rawMic ? recMic(rawMic) : null;
    const cam = S.stream && S.stream.getVideoTracks()[0];
    const screen = S.screen && S.screen.getVideoTracks()[0];
    const add = (kind, tracks, videoKbps) => {
      const audioOnly = !tracks.some((t) => t.kind === "video");
      const type = bestType(audioOnly);
      if (type === null || !tracks.length) return;
      const kbps = Math.min(videoKbps || 0, PHONE ? 12000 : 1e9);
      const opts = { audioBitsPerSecond: p.stereo ? 320000 : 256000 };
      if (type) opts.mimeType = type;
      if (!audioOnly) opts.videoBitsPerSecond = kbps * 1000;
      let mr;
      try { mr = new MediaRecorder(new MediaStream(tracks), opts); } catch (e) { return sendControl({ t: "rec-state", rec: r.rec, state: "error", error: String(e).slice(0, 200) }); }
      const s = cam && kind === "camera" ? cam.getSettings() : screen && kind === "screen" ? screen.getSettings() : {};
      const track = newTrack(r, {
        kind, container: /mp4/.test(mr.mimeType || type) ? "mp4" : "webm", mime: mr.mimeType || type || "video/webm",
        width: s.width || null, height: s.height || null, sampleRate: null, channels: null, bits: null,
      });
      const bits = (kbps + 320) * 1000;
      const slice = Math.max(1000, Math.min(4000, Math.floor((MAX_PIECE * 8 * 0.8 / bits) * 1000)));
      let last = 0;
      mr.onstart = () => { last = Math.round(now()); track.info.startedAt = last; sendTrack(r, track); };
      mr.ondataavailable = (e) => {
        const at = Math.round(now());
        const startedAt = last;
        last = at;
        if (e.data && e.data.size) addPiece(r, track, e.data, startedAt, at - startedAt, mr.state === "inactive");
        else if (mr.state === "inactive") markLast(r, track);
      };
      mr.start(slice);
      r.recorders.push({ stop: () => new Promise((res) => { mr.addEventListener("stop", () => setTimeout(res, 50), { once: true }); try { mr.stop(); } catch (e) { res(); } }) });
    };
    if (screen) {
      add("screen", mic ? [screen, mic] : [screen], p.recKbps);
      if (cam) add("camera", [cam], p.recKbps);
    } else if (cam && p.video) {
      add("camera", mic ? [cam, mic] : [cam], p.recKbps);
    } else if (mic) {
      add("audio", [mic], 0);
    }
    if (p.pcm && mic && window.AudioWorkletNode) startPcm(r, mic);
  }

  async function startPcm(r, mic) {
    const ctx = audioContext();
    if (!ctx) return;
    try {
      if (!S.workletReady) { await ctx.audioWorklet.addModule("page.js"); S.workletReady = true; }
    } catch (e) { return; }
    const channels = Math.min(2, mic.getSettings().channelCount || (preset().stereo ? 2 : 1));
    const src = ctx.createMediaStreamSource(new MediaStream([mic]));
    const node = new AudioWorkletNode(ctx, "lightair-pcm", { channelCount: channels, channelCountMode: "explicit", numberOfInputs: 1, numberOfOutputs: 1 });
    const mute = ctx.createGain();
    mute.gain.value = 0;
    src.connect(node).connect(mute).connect(ctx.destination);
    const track = newTrack(r, { kind: "audio", container: "pcm", mime: "audio/L24", width: null, height: null, sampleRate: ctx.sampleRate, channels, bits: 24 });
    track.info.startedAt = Math.round(now() - (ctx.baseLatency || 0) * 1000);
    sendTrack(r, track);
    const frameBytes = 3 * channels;
    const perPiece = ctx.sampleRate * 4;
    let chunks = [];
    let frames = 0;
    let startedAt = track.info.startedAt;
    const flush = (lastOne) => {
      if (!frames) { if (lastOne) markLast(r, track); return; }
      const out = new Uint8Array(frames * frameBytes);
      let o = 0;
      chunks.forEach((block) => {
        const n = block[0].length;
        for (let i = 0; i < n; i++) {
          for (let c = 0; c < channels; c++) {
            const x = Math.max(-1, Math.min(1, (block[c] || block[0])[i]));
            const v = Math.round(x < 0 ? x * 8388608 : x * 8388607);
            out[o++] = v & 255; out[o++] = (v >> 8) & 255; out[o++] = (v >> 16) & 255;
          }
        }
      });
      const ms = Math.round((frames / ctx.sampleRate) * 1000);
      addPiece(r, track, out.buffer, startedAt, ms, lastOne);
      startedAt += ms;
      chunks = [];
      frames = 0;
    };
    node.port.onmessage = (e) => {
      e.data.forEach((block) => { chunks.push(block); frames += block[0].length; });
      if (frames >= perPiece) flush(false);
    };
    r.recorders.push({ stop: async () => { node.port.onmessage = null; src.disconnect(); node.disconnect(); flush(true); } });
  }

  function newTrack(r, info) {
    const tag = r.tracks.length;
    info.tag = tag;
    const track = { info, pieces: [], queue: Promise.resolve(), next: 0 };
    r.tracks.push(track);
    return track;
  }

  function sendTrack(r, track) {
    sendControl(Object.assign({ t: "rec-track", rec: r.rec }, track.info));
    saveMeta(r, true);
  }

  function addPiece(r, track, data, startedAt, ms, last) {
    const n = track.next++;
    track.queue = track.queue.then(async () => {
      const buf = data instanceof ArrayBuffer ? data : await data.arrayBuffer();
      const sha = b64u(await crypto.subtle.digest("SHA-256", buf));
      try {
        await writeFile(r.rec, "t" + track.info.tag + "-" + n + ".bin", buf);
      } catch (e) {
        sendControl({ t: "rec-state", rec: r.rec, state: "error", error: "Couldn't save to this browser's storage" });
        return;
      }
      const piece = { n, size: buf.byteLength, sha256: sha, startedAt, ms, last: !!last, ok: false, sent: false, stored: false, slot: null };
      track.pieces.push(piece);
      recount(r);
      await saveMeta(r, true);
      renderTop();
      pump();
    });
  }

  function markLast(r, track) {
    track.queue = track.queue.then(() => {
      const p = track.pieces[track.pieces.length - 1];
      if (p) { p.last = true; return saveMeta(r, true); }
    });
  }

  async function stopRecording(rec) {
    const r = S.recs.get(rec);
    if (!r || r.done) return;
    r.done = true;
    if (S.recording === r) S.recording = null;
    await Promise.all((r.recorders || []).map((x) => x.stop()));
    await Promise.all(r.tracks.map((t) => t.queue));
    recount(r);
    saveMeta(r);
    sendControl({ t: "rec-state", rec: r.rec, state: "stopped", bytes: r.total, ms: r.totalMs, roomMs: 0 });
    renderTop();
    pump();
  }

  async function restartRecorders() {
    const r = S.recording;
    if (!r) return;
    await Promise.all((r.recorders || []).map((x) => x.stop()));
    r.recorders = [];
    startRecorders(r);
  }

  // ---------------------------------------------------------------- the upload (§6.4, §6.5)

  function sendIndex() {
    S.recs.forEach((r) => {
      const all = [];
      r.tracks.forEach((t) => t.pieces.forEach((p) => { if (!p.ok) all.push({ tag: t.info.tag, n: p.n, size: p.size, sha256: p.sha256 }); }));
      if (r.deleted || !r.tracks.length) return;
      r.tracks.forEach((t) => sendControl(Object.assign({ t: "rec-track", rec: r.rec }, t.info)));
      for (let i = 0; i === 0 || i < all.length; i += 400) {
        sendControl({ t: "index", rec: r.rec, pieces: all.slice(i, i + 400), done: i + 400 >= all.length && r.done });
      }
      r.tracks.forEach((t) => t.pieces.forEach((p) => { if (!p.ok) { p.sent = false; p.indexed = true; } }));
    });
  }

  function findPiece(rec, tag, n) {
    const r = S.recs.get(rec);
    const t = r && r.tracks[tag];
    const p = t && t.pieces.find((x) => x.n === n);
    return p ? { r, t, p } : null;
  }

  // The upload's rate: bytes the host confirmed (or the storage took) over the last ten seconds.
  const arrived = [];
  function measure(bytes) {
    const t = performance.now();
    arrived.push([t, bytes]);
    while (arrived.length > 1 && t - arrived[0][0] > 10000) arrived.shift();
    const span = Math.max(1000, t - arrived[0][0]);
    const sum = arrived.reduce((a, x) => a + x[1], 0);
    S.rate.kbps = (sum * 8) / span;
  }

  function pieceOk(m) {
    const f = findPiece(m.rec, m.tag, m.n);
    if (!f) return;
    if (!f.p.ok) measure(f.p.size);
    f.p.ok = true;
    f.p.sent = true;
    recount(f.r);
    saveMeta(f.r);
    renderTop();
    pump();
  }

  function pieceBad(m) {
    const f = findPiece(m.rec, m.tag, m.n);
    if (f) { f.p.sent = false; f.p.stored = false; }
    pump();
  }

  function need(m) {
    const r = S.recs.get(m.rec);
    if (!r || !Array.isArray(m.pieces)) return;
    const wanted = new Set(m.pieces.map((x) => x.tag + ":" + x.n));
    r.tracks.forEach((t) => t.pieces.forEach((p) => {
      if (wanted.has(t.info.tag + ":" + p.n)) { p.ok = false; p.sent = false; }
      else if (p.indexed) { p.ok = true; }
    }));
    recount(r);
    saveMeta(r);
    pump();
  }

  async function recComplete(rec) {
    const r = S.recs.get(rec);
    if (!r) return;
    r.tracks.forEach((t) => t.pieces.forEach((p) => { p.ok = true; }));
    recount(r);
    clearTimeout(r.metaTimer);
    try {
      const d = await navigator.storage.getDirectory();
      const l = await (await d.getDirectoryHandle("lightair")).getDirectoryHandle(S.linkKey);
      await l.removeEntry(rec, { recursive: true });
    } catch (e) { /* gone already */ }
    r.deleted = true;
    renderTop();
  }

  function addUrls(m) {
    const r = makeRec(m.rec);
    if (!Array.isArray(m.urls) || typeof m.from !== "number") return;
    const origin = S.welcome && S.welcome.uploadOrigin;
    m.urls.forEach((u, i) => {
      try { if (new URL(u).origin === origin) r.urls[m.from + i] = u; } catch (e) { /* refused */ }
    });
    if (typeof m.manifest === "string") r.manifest = m.manifest;
    r.urlsAsked = false;
    pump();
  }

  // When to send (Auto), from the call's own measurements.
  function decideUpload() {
    const mode = S.uploadPolicy.mode;
    const afterShow = S.showEnded || S.purpose === "upload" || !S.stream;
    let state = "sending", reason = null, kbps = Infinity;
    if (afterShow) {
      state = "sending";
    } else if (mode === "after") {
      state = "after"; reason = "host";
    } else if (mode === "during") {
      state = "sending";
    } else {
      const st = S.stats;
      const cellular = navigator.connection && navigator.connection.type === "cellular";
      const lowBattery = S.battery && S.battery.level < 0.2 && !S.battery.charging;
      if (cellular) { state = "after"; reason = "mobile"; }
      else if (lowBattery) { state = "after"; reason = "battery"; }
      else if (!st) { state = "paused"; reason = "call"; }
      else if (st.qualityLimitationReason === "bandwidth" || st.loss > 0.02 || (st.rttMs !== null && isFinite(S.baseRtt) && st.rttMs > 1.5 * S.baseRtt + 50)) {
        state = "paused"; reason = "struggling";
      } else if (st.availableKbps === null) {
        state = "paused"; reason = "call";
      } else {
        const margin = Math.max(300, st.sendKbps / 4) + 300;
        const room = st.availableKbps - st.sendKbps - margin;
        if (room > 0) kbps = room; else { state = "paused"; reason = "call"; }
      }
    }
    if (S.uploadPolicy.dest === "mac" && state === "sending" && S.grantKbps !== null) {
      if (S.grantKbps <= 0) { state = "waiting"; reason = "host"; } else kbps = Math.min(kbps, S.grantKbps);
    }
    if (!unconfirmed().length) { state = "done"; reason = null; }
    else if (!nextPiece() && state === "sending") reason = "confirming";
    const changed = state !== S.upState.state || reason !== S.upState.reason;
    S.upState = { state, reason, kbps };
    if (changed) reportUpload();
    if (state === "sending") pump();
    renderTop();
  }

  function reportUpload() {
    S.recs.forEach((r) => {
      sendControl({
        t: "upload", rec: r.rec, state: S.upState.state, reason: S.upState.reason, here: r.here, total: r.total,
        kbps: Math.round(S.rate.kbps), etaS: eta(r), dest: S.uploadPolicy.dest,
      });
    });
  }

  function eta(r) {
    const left = r.total - r.here;
    if (left <= 0) return 0;
    if (S.rate.kbps <= 0) return null;
    return Math.round((left * 8) / (S.rate.kbps * 1000));
  }

  let pumping = false;
  async function pump() {
    if (pumping) return;
    pumping = true;
    try {
      let reported = performance.now();
      for (;;) {
        if (S.upState.state !== "sending" && S.upState.state !== "idle") break;
        if (S.upState.state === "idle") { decideUpload(); if (S.upState.state !== "sending") break; }
        const next = nextPiece();
        if (!next) break;
        const t0 = performance.now();
        const ok = S.uploadPolicy.dest === "storage" ? await putPiece(next) : await sendPiece(next);
        if (!ok) break;
        const dt = Math.max(1, performance.now() - t0);
        // wait so the average stays under what Auto allows
        const limit = S.upState.kbps;
        if (isFinite(limit) && limit > 0) {
          const minMs = (next.p.size * 8) / limit;
          if (minMs > dt) await sleep(minMs - dt);
        }
        if (performance.now() - reported > 2000) { reportUpload(); reported = performance.now(); }
        renderTop();
      }
    } finally {
      pumping = false;
    }
    reportUpload();
  }

  function nextPiece() {
    const storage = S.uploadPolicy.dest === "storage";
    let outstanding = 0;
    let found = null;
    S.recs.forEach((r) => r.tracks.forEach((t) => t.pieces.forEach((p) => {
      if (p.ok) return;
      if (!storage && p.sent) { outstanding++; return; }
      if (storage && p.stored) return;
      if (!found || p.startedAt < found.p.startedAt) found = { r, t, p };
    })));
    if (!storage && outstanding >= 4) return null;
    return found;
  }

  async function sendPiece({ r, t, p }) {
    const ch = S.upload;
    if (!ch || ch.readyState !== "open" || !S.control) return false;
    let file;
    try { file = await readFile(r.rec, "t" + t.info.tag + "-" + p.n + ".bin"); } catch (e) { p.ok = true; return true; }
    sendControl({ t: "piece", rec: r.rec, tag: t.info.tag, n: p.n, size: p.size, sha256: p.sha256, startedAt: p.startedAt, ms: p.ms, last: p.last });
    const buf = new Uint8Array(await file.arrayBuffer());
    const chunk = S.maxChunk - 12;
    for (let off = 0; off < buf.length; off += chunk) {
      if (ch.readyState !== "open") return false;
      while (ch.bufferedAmount > 1024 * 1024) {
        await new Promise((res) => { ch.onbufferedamountlow = () => { ch.onbufferedamountlow = null; res(); }; setTimeout(res, 500); });
        if (ch.readyState !== "open") return false;
      }
      const len = Math.min(chunk, buf.length - off);
      const msg = new Uint8Array(12 + len);
      const dv = new DataView(msg.buffer);
      dv.setUint8(0, 1);
      dv.setUint8(1, t.info.tag);
      dv.setUint16(2, 0);
      dv.setUint32(4, p.n);
      dv.setUint32(8, off);
      msg.set(buf.subarray(off, off + len), 12);
      ch.send(msg.buffer);
    }
    p.sent = true;
    const sentAt = performance.now();
    setTimeout(() => { if (!p.ok && p.sent && performance.now() - sentAt >= 60000) { p.sent = false; pump(); } }, 60000);
    return true;
  }

  async function putPiece({ r, t, p }) {
    let slot = p.slot;
    if (slot === null || slot === undefined) slot = r.nextSlot;
    const url = r.urls[slot];
    if (!url) {
      if (!r.urlsAsked) { r.urlsAsked = true; sendControl({ t: "more-urls", rec: r.rec, from: r.nextSlot }); }
      return false;
    }
    if (r.urls.length - r.nextSlot < 16 && !r.urlsAsked) { r.urlsAsked = true; sendControl({ t: "more-urls", rec: r.rec, from: r.urls.length }); }
    let file;
    try { file = await readFile(r.rec, "t" + t.info.tag + "-" + p.n + ".bin"); } catch (e) { p.ok = true; return true; }
    try {
      const res = await fetch(url, { method: "PUT", body: file, headers: { "content-type": "application/octet-stream" }, credentials: "omit", cache: "no-store", referrerPolicy: "no-referrer" });
      if (!res.ok) { await sleep(3000); return false; }
    } catch (e) {
      await sleep(3000);
      return false;
    }
    p.slot = slot;
    p.stored = true;
    measure(p.size);
    if (slot >= r.nextSlot) r.nextSlot = slot + 1;
    recount(r);
    saveMeta(r);
    r.sinceManifest += 1;
    const complete = r.done && r.tracks.every((x) => x.pieces.every((y) => y.stored || y.ok));
    if (r.sinceManifest >= 8 || complete) { r.sinceManifest = 0; await putManifest(r, complete); }
    sendControl({ t: "upload", rec: r.rec, state: "sending", reason: null, here: r.here, total: r.total, kbps: Math.round(S.rate.kbps), etaS: eta(r), dest: "storage" });
    return true;
  }

  async function putManifest(r, done) {
    if (!r.manifest) return;
    const body = {
      v: 1, rec: r.rec, tracks: r.tracks.map((t) => t.info), done,
      pieces: [].concat(...r.tracks.map((t) => t.pieces.filter((p) => p.stored || p.ok).map((p) => ({ tag: t.info.tag, n: p.n, slot: p.slot, size: p.size, sha256: p.sha256, startedAt: p.startedAt, ms: p.ms })))),
    };
    try {
      await fetch(r.manifest, { method: "PUT", body: JSON.stringify(body), headers: { "content-type": "application/json" }, credentials: "omit", cache: "no-store", referrerPolicy: "no-referrer" });
    } catch (e) { /* next time */ }
  }

  // ---------------------------------------------------------------- after the show

  function showEnded() {
    S.showEnded = true;
    const tasks = [];
    if (S.recording) tasks.push(stopRecording(S.recording.rec));
    Promise.all(tasks).then(() => {
      if (!S.recs.size) {
        sig({ t: "leave" });
        return ended("The show is over", "Thanks for joining, " + firstName() + ". You can close this page.", false);
      }
      // the call's media stops; the connection stays for the upload
      if (S.pc) S.pc.getSenders().forEach((s) => { if (s.track) s.replaceTrack(null).catch(() => {}); });
      stopMedia();
      show("after");
      renderAfter();
      decideUpload();
    });
  }

  function leave() {
    S.leaving = true;
    const pending = unconfirmed().length > 0;
    if (pending) {
      // keep the connection for the upload; the host sees them leave the show
      sendControl({ t: "leave" });
      showEnded();
      return;
    }
    sig({ t: "leave" });
    try { localStorage.removeItem("lightair-guest:token:" + S.linkKey); } catch (e) { /* private */ }
    ended("You left", "Your camera and microphone are no longer shared.", true);
  }

  function percent(r) {
    return r.total ? Math.floor((r.here / r.total) * 100) : 0;
  }

  function totals() {
    let total = 0, here = 0, totalMs = 0, hereMs = 0;
    S.recs.forEach((r) => { if (r.deleted) return; total += r.total; here += r.here; totalMs += r.totalMs; hereMs += r.hereMs; });
    return { total, here, totalMs, hereMs, pct: total ? Math.floor((here / total) * 100) : 100 };
  }

  function renderAfter(resumed) {
    if (S.phase !== "after") return;
    if (resumed) S.resumed = true;
    const t = totals();
    const pending = unconfirmed().length > 0;
    const title = $("after-title");
    const icon = $("after-icon").querySelector("use");
    $("after-title").parentElement.classList.toggle("done", !pending);
    if (!pending) {
      icon.setAttribute("href", "#i-check");
      title.textContent = "All sent. Thanks, " + firstName();
      $("after-line").textContent = hostName() + " has your recording, and nothing is left on this computer. You can close this page.";
      $("after-bar-box").hidden = true;
      $("save-folder").hidden = true;
      $("download").hidden = true;
      $("join-instead").hidden = true;
      releaseWake();
      return;
    }
    $("after-bar-box").hidden = false;
    setWidth("after-bar", t.pct);
    const left = S.rate.kbps > 0 ? Math.max(1, Math.round(((t.total - t.here) * 8) / (S.rate.kbps * 1000) / 60)) : null;
    const online = S.welcome && S.welcome.hostOnline;
    if (S.resumed) {
      icon.setAttribute("href", "#i-refresh");
      setText("after-title", "Picking up where it stopped: " + t.pct + "%");
      setText("after-line", !online
        ? "Your recording is safe on this computer. It sends when " + hostName() + " is back."
        : "Your recording was safe on this computer." + (left ? " About " + left + " min left." : ""));
      $("join-instead").hidden = false;
    } else {
      icon.setAttribute("href", "#i-upload");
      setText("after-title", "Uploading " + t.pct + "%… keep this page open");
      setText("after-line", left ? "About " + left + " min left." : PHONE ? "Stay on this page until it's done." : "Starting…");
    }
    const desktopChromium = !!window.showDirectoryPicker && !PHONE;
    $("save-folder").hidden = !desktopChromium;
    $("download").hidden = false;
    $("download").className = desktopChromium ? "link" : "ghost";
  }

  async function filesFor(r) {
    const out = [];
    for (const t of r.tracks) {
      const parts = [];
      let size = 0;
      for (const p of t.pieces.slice().sort((a, b) => a.n - b.n)) {
        try { const f = await readFile(r.rec, "t" + t.info.tag + "-" + p.n + ".bin"); parts.push(f); size += f.size; } catch (e) { /* deleted */ }
      }
      if (!parts.length) continue;
      const info = t.info;
      let type = info.mime;
      let ext = info.container === "mp4" ? "mp4" : "webm";
      if (info.container === "pcm") {
        parts.unshift(wavHeader(size, info.sampleRate, info.channels));
        type = "audio/wav";
        ext = "wav";
      } else if (info.kind === "audio") {
        ext = info.container === "mp4" ? "m4a" : "webm";
      }
      const stem = [S.welcome && S.welcome.show, myName(), info.kind === "audio" && info.container === "pcm" ? "sound" : info.kind]
        .filter(Boolean).join(" - ").replace(/[\\/:*?"<>|]+/g, " ").trim();
      out.push({ name: stem + (r.tracks.length > 1 ? "" : "") + "." + ext, blob: new Blob(parts, { type }) });
    }
    return out;
  }

  function wavHeader(dataBytes, rate, channels) {
    const b = new ArrayBuffer(44);
    const v = new DataView(b);
    const s = (o, str) => { for (let i = 0; i < 4; i++) v.setUint8(o + i, str.charCodeAt(i)); };
    s(0, "RIFF"); v.setUint32(4, 36 + dataBytes, true); s(8, "WAVE"); s(12, "fmt ");
    v.setUint32(16, 16, true); v.setUint16(20, 1, true); v.setUint16(22, channels, true);
    v.setUint32(24, rate, true); v.setUint32(28, rate * channels * 3, true); v.setUint16(32, channels * 3, true);
    v.setUint16(34, 24, true); s(36, "data"); v.setUint32(40, dataBytes, true);
    return b;
  }

  async function download() {
    for (const r of S.recs.values()) {
      for (const f of await filesFor(r)) {
        const a = document.createElement("a");
        a.href = URL.createObjectURL(f.blob);
        a.download = f.name;
        document.body.appendChild(a);
        a.click();
        a.remove();
        setTimeout(() => URL.revokeObjectURL(a.href), 60000);
      }
    }
  }

  async function saveToFolder() {
    let dir;
    try { dir = await window.showDirectoryPicker({ mode: "readwrite", id: "lightair-recordings" }); } catch (e) { return; }
    let n = 0;
    for (const r of S.recs.values()) {
      for (const f of await filesFor(r)) {
        const h = await dir.getFileHandle(f.name, { create: true });
        const w = await h.createWritable();
        await w.write(f.blob);
        await w.close();
        n++;
      }
    }
    $("after-note").hidden = false;
    $("after-note").textContent = n ? "Saved a copy to “" + dir.name + "”." : "Nothing to save yet.";
  }

  // ---------------------------------------------------------------- endings

  function declined() {
    ended("You weren't let in", hostName() + " didn't let you in this time.", false);
  }
  function removed() {
    S.removed = true;
    ended(hostName() + " ended your call", "You can close this page.", false);
  }
  function inviteEnded() {
    try { localStorage.removeItem("lightair-guest:token:" + S.linkKey); } catch (e) { /* private */ }
    ended("This invite has ended", "Ask " + ((S.welcome && S.welcome.host) || "the host") + " for a new link.", false);
  }

  // ---------------------------------------------------------------- the top line and the show's line

  // Writes only what changed, so the lines refreshed every couple of seconds draw nothing at rest.
  function setText(id, text) {
    const el = $(id);
    if (el.textContent !== text) el.textContent = text;
  }
  function setWidth(id, pct) {
    const el = $(id);
    const w = pct + "%";
    if (el.style.width !== w) el.style.width = w;
  }

  function clock(ms) {
    const s = Math.max(0, Math.floor(ms / 1000));
    const h = Math.floor(s / 3600);
    const mm = String(Math.floor((s % 3600) / 60)).padStart(2, "0");
    const ss = String(s % 60).padStart(2, "0");
    return h ? h + ":" + mm + ":" + ss : mm + ":" + ss;
  }

  let recTimer = 0;
  let recTimerFor = null;
  function renderTop() {
    const rec = S.recording;
    const inShow = S.phase === "show";
    $("rec-pill").hidden = !(inShow && rec);
    $("phone-rec").hidden = !(inShow && rec);
    $("stay").hidden = !(inShow && rec && PHONE);
    $("rec-pill-text").textContent = PHONE ? "Recording on this phone" : "Recording on this computer";
    // the clock ticks once a second, only while recording in the show
    if (!(inShow && rec) || recTimerFor !== rec) {
      clearInterval(recTimer);
      recTimerFor = null;
    }
    if (inShow && rec && recTimerFor !== rec) {
      recTimerFor = rec;
      const tick = () => { const txt = clock(now() - rec.startedAt); $("rec-time").textContent = txt; $("phone-rec-time").textContent = txt; };
      tick();
      recTimer = setInterval(tick, 1000);
    }
    const t = totals();
    $("up-pill").hidden = !(inShow && t.total > 0);
    $("phone-up").hidden = $("up-pill").hidden;
    if (inShow) {
      const line = upLine(t);
      setText("up-pill-text", line);
      setText("phone-up-text", line);
      const pct = t.totalMs ? Math.floor((t.hereMs / t.totalMs) * 100) : 0;
      setWidth("up-pill-bar", pct);
      setWidth("phone-up-bar", pct);
    }
    if (S.phase === "after") renderAfter();
  }

  function minutes(ms) {
    return Math.max(0, Math.round(ms / 60000));
  }
  const firstName = () => myName().split(" ")[0];

  function upLine(t) {
    const total = Math.max(1, Math.ceil(t.totalMs / 60000));
    const of = Math.min(total, Math.floor(t.hereMs / 60000)) + " of " + total + " min";
    if (!unconfirmed().length) return S.recording ? "Sent " + of : "All sent";
    const st = S.upState;
    if (st.state === "after") return "Sends after the show" + (t.total ? " · about " + Math.max(1, minutes(t.totalMs - t.hereMs)) + " min" : "");
    if (st.state === "paused") return "Paused while the call needs the connection";
    if (st.state === "waiting") return "Waiting its turn · " + of;
    if (S.uploadPolicy.dest === "storage") return "Sending to the host's storage · " + of;
    return "Sending while there's room · " + of;
  }

  function renderLine() {
    if (S.phase !== "show") return;
    const pc = S.pc;
    let text;
    if (!pc || pc.connectionState === "new" || pc.connectionState === "connecting") text = "Connecting…";
    else if (pc.connectionState === "disconnected" || pc.connectionState === "failed") text = "Reconnecting…";
    else if (S.hostMuted && !S.micOn) text = "Muted by the host. Unmute when you're ready.";
    else text = S.onAir ? "You're on air" : "You're in. " + hostName() + " will bring you on air.";
    if (S.micNote && S.micNote.until > Date.now()) text = S.micNote.text;
    $("show-line").textContent = text;
  }

  // ---------------------------------------------------------------- phones: keep the screen on

  async function wake() {
    if (!navigator.wakeLock || document.hidden || S.wakeLock) return;
    try {
      S.wakeLock = await navigator.wakeLock.request("screen");
      S.wakeLock.addEventListener("release", () => { S.wakeLock = null; });
    } catch (e) { /* not now */ }
  }
  function releaseWake() {
    if (S.wakeLock) { S.wakeLock.release().catch(() => {}); S.wakeLock = null; }
  }
  document.addEventListener("visibilitychange", () => {
    if (!document.hidden && (S.phase === "show" || (S.phase === "after" && unconfirmed().length))) wake();
    if (!document.hidden) { pump(); if (S.phase === "precheck") meter(); }
  });

  // ---------------------------------------------------------------- helpers

  function detectDevice() {
    const u = navigator.userAgent;
    const ipad = /Macintosh/.test(u) && navigator.maxTouchPoints > 1;
    const mobile = /iPhone|iPad|iPod|Android/i.test(u) || ipad;
    const os = /iPhone|iPad|iPod/.test(u) || ipad ? "iOS" : /Android/.test(u) ? "Android" : /Mac OS X/.test(u) ? "macOS" : /Windows/.test(u) ? "Windows" : /Linux|CrOS/.test(u) ? "Linux" : null;
    const browser = /Edg\/|EdgA\/|EdgiOS\//.test(u) ? "Edge" : /Firefox\/|FxiOS\//.test(u) ? "Firefox" : /OPR\//.test(u) ? "Opera" : /Chrome\/|CriOS\//.test(u) ? "Chrome" : /Safari\//.test(u) ? "Safari" : null;
    return { browser, os, mobile };
  }

  function b64u(buf) {
    const a = new Uint8Array(buf);
    let s = "";
    for (let i = 0; i < a.length; i++) s += String.fromCharCode(a[i]);
    return btoa(s).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
  }

  async function sha256Hex(bytes) {
    const d = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
    return Array.from(d, (x) => x.toString(16).padStart(2, "0")).join("");
  }

  async function copyLink() {
    try { await navigator.clipboard.writeText(location.href); } catch (e) { /* not allowed */ }
  }

  // ---------------------------------------------------------------- wiring

  const pick = (id, fn) => $(id).addEventListener("change", (e) => fn(e.target.value));
  pick("camera", (v) => { S.cameraId = v; openMedia().catch(() => {}); });
  pick("s-camera", (v) => { S.cameraId = v; openMedia().catch(() => {}); });
  pick("microphone", (v) => { S.micId = v; openMedia().catch(() => {}); });
  pick("s-microphone", (v) => { S.micId = v; openMedia().catch(() => {}); });
  pick("speakers", setSpeaker);
  pick("s-speakers", setSpeaker);
  $("test-sound").addEventListener("click", testSound);
  $("row-speakers").addEventListener("click", (e) => { if (PHONE && !e.target.closest("select")) testSound(); });
  $("echo").addEventListener("click", toggleEcho);
  $("s-echo").addEventListener("click", toggleEcho);
  $("retest").addEventListener("click", testConnection);
  $("join").addEventListener("click", askToJoin);
  $("name").addEventListener("keydown", (e) => { if (e.key === "Enter" && !$("join").disabled) askToJoin(); });
  $("cancel").addEventListener("click", cancelKnock);
  $("pre-mic").addEventListener("click", () => setMic(!S.micOn));
  $("mic").addEventListener("click", () => setMic(!S.micOn));
  $("pre-cam").addEventListener("click", () => setCam(!S.camOn));
  $("cam").addEventListener("click", () => setCam(!S.camOn));
  $("leave").addEventListener("click", leave);
  $("again").addEventListener("click", () => location.reload());
  $("download").addEventListener("click", download);
  $("save-folder").addEventListener("click", saveToFolder);
  $("join-instead").addEventListener("click", () => { S.resumed = false; S.knocked = false; enterPrecheck(); });
  document.querySelectorAll("[data-copy-link]").forEach((b) => b.addEventListener("click", copyLink));
  $("settings").addEventListener("click", () => {
    const open = $("sound").hidden;
    $("sound").hidden = !open;
    $("settings").setAttribute("aria-expanded", String(open));
  });
  document.addEventListener("click", (e) => {
    if (!$("sound").hidden && !e.target.closest(".pop-anchor")) {
      $("sound").hidden = true;
      $("settings").setAttribute("aria-expanded", "false");
    }
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && !$("sound").hidden) { $("sound").hidden = true; $("settings").setAttribute("aria-expanded", "false"); $("settings").focus(); }
  });
  ["pointerdown", "keydown"].forEach((ev) => document.addEventListener(ev, () => { if (S.ctx && S.ctx.state === "suspended") S.ctx.resume().catch(() => {}); }, { passive: true }));
  if (navigator.mediaDevices && navigator.mediaDevices.addEventListener) navigator.mediaDevices.addEventListener("devicechange", () => listDevices());
  window.addEventListener("beforeunload", (e) => {
    if ((S.recording || unconfirmed().length) && S.phase !== "ended") { e.preventDefault(); e.returnValue = ""; }
  });

  start();
}
