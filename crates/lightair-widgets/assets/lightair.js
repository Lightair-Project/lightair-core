// Lightair's widget bridge: the page's line to Lightair's events, settings and storage.
//   lightair.on('load', fn)     settings, session, recent events and storage are ready
//   lightair.on('event', fn)    every event (chat messages included)
//   lightair.on('alert', fn)    the alert box's queue: call lightair.done() when it has gone
//   lightair.on('session'|'fields'|'button'|'storage', fn)
//   lightair.on('message', fn)  a message from the script plugin whose overlay this is
//   lightair.on('placeholder', fn)  the placeholder was turned on or off (the Inspector, while
//                               it's set up): show lightair.samples (events it would get) and
//                               keep them on screen while lightair.placeholder is true. A page
//                               that doesn't is given one: the samples as events, a sample
//                               alert again and again (an alert box's skin), sample live data
//                               where there's none; nothing they cause is stored, spoken or
//                               played, and the page loads again when it's turned off
//   lightair.send(message)      a message to that script
(function () {
  var m = location.pathname.match(/^\/w\/([^/]+)/);
  var id = m ? m[1] : '';
  var key = new URLSearchParams(location.search).get('key') || '';
  var born = performance.now();
  // Lightair kept what this page was handed and runs it again (a raw take in the Editor): its
  // messages come from there, and nothing it says goes out
  var replay = window.__lightairReplay || null;
  // random numbers a raw take can draw again: the same generator, from a seed it keeps
  var seed = 0;
  if (replay) replay.begin();
  if (!replay && document.currentScript && /[?&]seeded/.test(document.currentScript.src)) {
    seed = (Math.random() * 4294967296) >>> 0;
    var rng = seed | 0;
    Math.random = function () {
      var t = (rng = (rng + 0x6d2b79f5) | 0);
      t = Math.imul(t ^ (t >>> 15), t | 1);
      t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
      return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
    // whether it draws on every frame, for the replay to do as much: said once
    var raf = window.requestAnimationFrame, frames = 0;
    window.requestAnimationFrame = function (fn) {
      if (++frames === 240) { send({ type: 'draws' }); window.requestAnimationFrame = raf; }
      return raf.call(window, fn);
    };
  }
  var handlers = {}, pointsRef = 0, pointsWaiting = {}, fetchRef = 0, fetchWaiting = {};
  // what the page itself listens to: its own handlers (not a compatibility shim's), and what a
  // shim heard it ask for in that platform's terms
  var own = {}, heard = {};
  var ws = null;
  // the placeholder given to a page that doesn't show its own: on, the sample alert showing,
  // the next one's timer, and while samples are being handed in (nothing they cause goes out)
  var given = { on: false, alert: false, timer: null, sampling: false };
  var api = (window.lightair = {
    id: id,
    fields: {},
    session: {},
    storage: {},
    recents: [],
    data: {},
    // how long before `load` the page had been open (ms): more than nothing only when a raw take
    // is replayed from its middle
    since: 0,
    placeholder: false,
    samples: [],
    loaded: false,
    on: function (name, fn) {
      var fresh = !own[name];
      own[name] = true;
      (handlers[name] = handlers[name] || []).push(fn);
      if (name === 'load' && api.loaded) fn(api);
      if (fresh && api.loaded) listens();
      return api;
    },
    // a compatibility shim's handler (not counted as the page listening)
    adapt: function (name, fn) { (handlers[name] = handlers[name] || []).push(fn); return api; },
    // a shim saw the page ask for `name` in its platform's terms
    hears: function (name) { if (!heard[name]) { heard[name] = true; if (api.loaded) listens(); } },
    done: function () {
      // a sample alert gone: the next one after a moment
      if (given.alert) { given.alert = false; given.timer = setTimeout(sampleAlert, 600); return; }
      send({ type: 'done' });
      if (given.on) given.timer = setTimeout(sampleAlert, 1500);
    },
    send: function (message) { send({ type: 'message', message: message }); },
    // says a viewer's text aloud with Lightair's voice (its Voice track); Lightair filters it
    speak: function (text) { if (text && !given.sampling) send({ type: 'speak', text: String(text) }); },
    // runs this page's handlers as if Lightair had sent it (trying a widget out)
    emit: function (name, data) { emit(name, data); },
    // gives (delta > 0) or takes a viewer's points; cb(ok, balance): not ok when they haven't
    // enough to take
    points: function (platform, id, name, delta, cb) {
      if (given.sampling) { if (cb) setTimeout(function () { cb(false); }, 0); return; }
      var ref = ++pointsRef; pointsWaiting[ref] = cb || function () {};
      send({ type: 'points', platform: platform, id: id, name: name, delta: delta, ref: ref });
    },
    store: function (k, v) { api.storage[k] = v; if (!given.sampling) send({ type: 'storage.set', key: k, value: v }); },
    // reads a web address one of this widget's settings names, through Lightair (pages can't
    // read most sites themselves); cb({ok, status, body, error})
    fetch: function (url, cb) {
      var ref = ++fetchRef; fetchWaiting[ref] = cb || function () {};
      if (replay) return replay.fetch(url, ref);
      send({ type: 'fetch', url: url, ref: ref });
    },
    escape: function (s) {
      return String(s == null ? '' : s).replace(/[&<>"']/g, function (c) {
        return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
      });
    },
    // a message's fragments as HTML (emotes as pictures, never the sender's own HTML)
    render: function (e, size) {
      var h = size || '1.6em';
      if (!e.fragments || !e.fragments.length) return api.escape(e.text || '');
      return e.fragments.map(function (f) {
        if (f.type === 'emote') return '<img class="emote" alt="' + api.escape(f.code) + '" src="' + api.escape(f.image) + '" style="height:' + h + ';vertical-align:middle">';
        if (f.type === 'mention') return '<b>' + api.escape(f.name) + '</b>';
        if (f.type === 'link') return '<span class="link">' + api.escape(f.url) + '</span>';
        return api.escape(f.text);
      }).join('');
    },
    icon: function (platform) { return '/icons/' + encodeURIComponent(platform) + '.svg'; },
    // a setting naming a file on this machine, as an address the page can load
    file: function (v) {
      if (!v) return '';
      if (/^(https?:|data:|blob:)/.test(v)) return v;
      if (replay) return replay.file(v);
      if (v.lastIndexOf('/w/' + id + '/', 0) === 0) return v;
      return '/w/' + id + '/file?key=' + encodeURIComponent(key) + '&path=' + encodeURIComponent(v);
    },
    // "{name} gave {amount}" with an event's values
    format: function (template, e) {
      var vals = {
        name: e.user ? e.user.display_name : '',
        amount: e.paid ? e.paid.display : (e.kind && e.kind.viewers != null ? e.kind.viewers : ''),
        viewers: e.kind && e.kind.viewers != null ? e.kind.viewers : '',
        message: e.text || '',
        headline: e.headline || '',
        platform: e.platform || ''
      };
      return String(template || '').replace(/\{(\w+)\}/g, function (all, k) { return k in vals ? vals[k] : all; });
    },
    kindOf: function (e) {
      var t = e.kind && e.kind.type;
      if (t === 'follow') return 'follow';
      if (t === 'membership') return 'sub';
      if (t === 'raid') return 'raid';
      if (t === 'paid') return e.paid && e.paid.currency === 'BITS' ? 'cheer' : 'paid';
      if (t === 'message') return 'message';
      return t || '';
    }
  });
  function emit(name, data) {
    (handlers[name] || []).forEach(function (fn) {
      try { fn(data); } catch (err) { console.error(err); }
    });
  }
  function send(msg) { if (ws && ws.readyState === 1) ws.send(JSON.stringify(msg)); }
  // tells Lightair what this page listens to (its Inspector offers tests and a placeholder by it)
  function listens() {
    var on = Object.keys(own);
    Object.keys(heard).forEach(function (n) { if (on.indexOf(n) < 0) on.push(n); });
    send({ type: 'listens', on: on });
  }

  // ---- the placeholder given to a page that doesn't show its own
  // Live data a page may read, while there's none
  var SAMPLE_DATA = {
    now_playing: { title: 'Song title', artist: 'Artist', album: 'Album' },
    captions: { lines: [{ text: 'This is how your captions look.', translation: 'Así se ven tus subtítulos.' }], partial: '' },
    heart_rate: 72,
    leaderboard: ['NightOwl', 'pixel_pat', 'Mochi', 'TurboTaco', 'Sora', 'lumen', 'Kitsune', 'Bramble'].map(function (n, i) { return { name: n, points: 5000 - i * 450 }; })
  };
  // runs fn with nothing it causes going out: no storing, points, speech or sound
  function sampling(fn) {
    var play = HTMLMediaElement.prototype.play;
    given.sampling = true;
    HTMLMediaElement.prototype.play = function () { return Promise.resolve(); };
    try { fn(); } catch (err) { console.error(err); }
    finally { given.sampling = false; HTMLMediaElement.prototype.play = play; }
  }
  function shown(v) { return v != null && v !== '' && !(Array.isArray(v) && !v.length) && !(v.lines && !v.lines.length && !v.partial); }
  function give(on) {
    if (handlers.placeholder && handlers.placeholder.length) return;
    if (!on) {
      // what the samples left on the page goes with it
      if (given.on) location.reload();
      return;
    }
    if (given.on) return;
    given.on = true;
    sampling(function () {
      api.samples.forEach(function (e) { emit('event', e); });
      Object.keys(SAMPLE_DATA).forEach(function (k) {
        if (shown(api.data[k])) return;
        var v = k === 'captions' ? Object.assign({ at: Date.now() }, SAMPLE_DATA[k]) : SAMPLE_DATA[k];
        api.data[k] = v;
        emit('data', { key: k, value: v });
      });
      if (!shown(api.data.featured) && api.samples.length) {
        api.data.featured = api.samples.filter(function (e) { return api.kindOf(e) === 'message'; })[0] || null;
        if (api.data.featured) emit('data', { key: 'featured', value: api.data.featured });
      }
      // a lower third on screen
      if (api.kind === 'lower-third') {
        api.storage = Object.assign({}, api.storage, { shown: true, shownAt: Date.now() });
        emit('storage', api.storage);
      }
    });
    sampleAlert();
  }
  // an alert box's skin: the first sample its settings show, again after each
  function sampleAlert() {
    clearTimeout(given.timer);
    if (!given.on || !handlers.alert || api.kind !== 'alert-box') return;
    var f = api.fields;
    var e = api.samples.filter(function (s) { var k = api.kindOf(s); return k !== 'message' && f[k + 'Enabled'] !== false; })[0];
    if (!e) return;
    given.alert = true;
    sampling(function () { emit('alert', e); });
  }
  function receive(msg) {
    switch (msg.type) {
        case 'load':
          api.fields = msg.fields || {};
          api.session = msg.session || {};
          api.storage = msg.storage || {};
          api.recents = msg.recents || [];
          api.data = msg.data || {};
          api.placeholder = !!msg.placeholder;
          api.samples = msg.placeholder || [];
          api.kind = msg.kind || '';
          api.since = msg.since || 0;
          var first = !api.loaded;
          api.loaded = true;
          emit(first ? 'load' : 'reload', api);
          if (!first) emit('placeholder', api.placeholder);
          listens();
          give(api.placeholder);
          break;
        case 'fields': api.fields = msg.fields || {}; emit('fields', api.fields); break;
        case 'reload': location.reload(); break;
        case 'session': api.session = msg.session || {}; emit('session', api.session); break;
        case 'storage': api.storage = msg.storage || {}; emit('storage', api.storage); break;
        case 'event': emit('event', msg.event); break;
        case 'alert': given.alert = false; clearTimeout(given.timer); emit('alert', msg.event); break;
        case 'button': emit('button', msg.name); break;
        case 'message': emit('message', msg.message); break;
        case 'skip': emit('skip'); break;
        case 'placeholder': api.placeholder = !!msg.on; api.samples = msg.samples || []; emit('placeholder', api.placeholder); give(api.placeholder); break;
        case 'speak': emit('speak', msg.text); break;
        case 'data': api.data[msg.key] = msg.value; emit('data', { key: msg.key, value: msg.value }); break;
        case 'sound': emit('sound', msg); break;
        case 'points': var cb = pointsWaiting[msg.ref]; delete pointsWaiting[msg.ref]; if (cb) cb(msg.ok, msg.balance); break;
        case 'fetched': var fc = fetchWaiting[msg.ref]; delete fetchWaiting[msg.ref]; if (fc) fc(msg); break;
      }
  }
  function connect() {
    if (replay) { replay.connect(receive); return; }
    var own = new URLSearchParams(location.search).get('own') ? '&own=1' : '';
    ws = new WebSocket('ws://' + location.host + '/w/' + id + '/ws?key=' + encodeURIComponent(key) + own);
    ws.onopen = function () { send({ type: 'hello', seed: seed, up: performance.now() - born }); };
    ws.onmessage = function (ev) {
      var msg;
      try { msg = JSON.parse(ev.data); } catch (e) { return; }
      receive(msg);
    };
    ws.onclose = function () { setTimeout(connect, 1000); };
  }
  connect();
})();
