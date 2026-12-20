//! The compiled mixer: strips in processing order with their buffers and effects.

use std::collections::HashMap;
use std::sync::Arc;

use crate::dsp::{Ctx, Params, Processor};
use crate::meter::{LoudnessMeter, Meter};
use crate::smooth::Smoothed;
use crate::spec::{Channels, Dest, EffectSpec, GraphSpec, MAX_SYNC_MS, NodeId, Role, Talk, Warning};

mod pdc;
mod sync_delay;
use crate::strip::pan_gains;
use crate::{MAX_BLOCK, db_to_gain};
use pdc::Line;
use sync_delay::SyncDelay;

/// The smallest delay-compensation ring (frames): 170 ms at 48 kHz, room for voice isolation's
/// and most plugins' latency without a new ring (and its gap) on every change.
const PDC_LINE: usize = 8_192;

/// One input's audio for a block: planar channels, each at least `frames` long.
pub struct InputBlock<'a> {
    pub id: NodeId,
    pub channels: &'a [&'a [f32]],
}

/// Where the graph finds its inputs' audio for a block. Implemented by a slice of
/// [`InputBlock`]s, and by the real-time host's input table (no per-block allocation).
pub trait Inputs {
    /// Channel `ch` of input `input`, at least `frames` long; `None` when it has none.
    fn channel(&self, input: NodeId, ch: u16) -> Option<&[f32]>;
}

impl Inputs for [InputBlock<'_>] {
    fn channel(&self, input: NodeId, ch: u16) -> Option<&[f32]> {
        self.iter().find(|b| b.id == input).and_then(|b| b.channels.get(ch as usize).copied())
    }
}

impl<const N: usize> Inputs for [InputBlock<'_>; N] {
    fn channel(&self, input: NodeId, ch: u16) -> Option<&[f32]> {
        self.as_slice().channel(input, ch)
    }
}

/// Where to listen to a strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tap {
    /// As it arrives, before its sync offset, trim, polarity and mono: the clean source, the
    /// strip's settings left to apply later (a recording's unbaked file).
    Source,
    /// After trim and polarity, before the inserts.
    Input,
    /// After trim and inserts, before the fader (what multitrack recording usually wants).
    PreFader,
    /// After the fader and pan (what the strip sends on).
    PostFader,
}

struct Stereo {
    l: Box<[f32]>,
    r: Box<[f32]>,
}

impl Stereo {
    fn new() -> Self {
        Self { l: vec![0.0; MAX_BLOCK].into_boxed_slice(), r: vec![0.0; MAX_BLOCK].into_boxed_slice() }
    }
    fn clear(&mut self, n: usize) {
        self.l[..n].fill(0.0);
        self.r[..n].fill(0.0);
    }
}

/// `line`'s latest block as `tap` delays it, into `dl`, through the fader and pan gains when
/// given (a path after the fader).
fn delayed(line: &Line, tap: &mut pdc::Tap, n: usize, dl: &mut Stereo, post: Option<(&[f32], &[f32], &[f32])>) {
    line.read(tap, n, &mut dl.l, &mut dl.r);
    if let Some((g, gl, gr)) = post {
        for i in 0..n {
            dl.l[i] *= g[i] * gl[i];
            dl.r[i] *= g[i] * gr[i];
        }
    }
}

fn add_scaled(dst: &mut Stereo, src_l: &[f32], src_r: &[f32], gain: &[f32]) {
    let n = src_l.len();
    for i in 0..n {
        dst.l[i] += src_l[i] * gain[i];
        dst.r[i] += src_r[i] * gain[i];
    }
}

struct Slot {
    id: NodeId,
    enabled: bool,
    params: Params,
    proc: Box<dyn Processor>,
    /// The sidechain key it listens to (an index into the graph's keys).
    key: Option<usize>,
}

impl Slot {
    fn new(e: &EffectSpec, sample_rate: f32, keys: &HashMap<NodeId, usize>) -> Self {
        let key = e.params.sidechain().and_then(|src| keys.get(&src).copied());
        Self { id: e.id, enabled: e.enabled, params: e.params.clone(), proc: e.params.make(sample_rate), key }
    }
}

#[derive(Clone, Copy)]
enum Out {
    Program,
    Bus(usize),
    Nowhere,
}

struct SendRt {
    mix: usize,
    mix_id: NodeId,
    level: Smoothed,
    pre: bool,
    /// Delay compensation on this path.
    tap: pdc::Tap,
}

enum Source {
    Track { input: NodeId, channels: Channels },
    Bus(usize),
}

struct StripRt {
    id: NodeId,
    source: Source,
    /// A track's sync offset (none on buses).
    delay: Option<SyncDelay>,
    trim: Smoothed,
    mono: bool,
    inserts: Vec<Slot>,
    fader: Smoothed,
    /// Push to talk or push to mute, and its gain.
    talk: Option<(Talk, Smoothed)>,
    pan_l: Smoothed,
    pan_r: Smoothed,
    out: Out,
    sends: Vec<SendRt>,
    /// Solo: this strip's post-fader signal into the cue (1 while soloed without a cue send).
    solo_feed: Smoothed,
    /// Its sound as it arrives ([`Tap::Source`]).
    arrived: Stereo,
    input: Stereo,
    pre: Stereo,
    post: Stereo,
    meter: Arc<Meter>,
    /// Others duck from this strip: its signal is published here each block.
    key_out: Option<usize>,
    /// Delay compensation: its signal after the inserts, kept for the paths that must wait for
    /// slower ones (to its output, and to the cue when soloed).
    line: Line,
    out_tap: pdc::Tap,
    solo_tap: pdc::Tap,
    /// Latency (frames) of the sound arriving at it, and leaving its inserts.
    lat_in: usize,
    lat_out: usize,
}

struct MixRt {
    id: NodeId,
    /// Added into Program (after its own inserts and fader).
    to_program: bool,
    /// Added into the cue mix.
    to_cue: bool,
    /// Gain before the inserts.
    trim: Smoothed,
    inserts: Vec<Slot>,
    fader: Smoothed,
    /// Balance: each side's gain (unity at the centre).
    pan_l: Smoothed,
    pan_r: Smoothed,
    sum: Stereo,
    meter: Arc<Meter>,
    loudness: LoudnessMeter,
    /// Delay compensation on its way into Program and the cue.
    line: Line,
    prog_tap: pdc::Tap,
    cue_tap: pdc::Tap,
    /// Latency (frames) of the sound arriving at it (the slowest path), and leaving it.
    lat_in: usize,
    lat_out: usize,
}

/// The mixer, ready to process. Made by [`crate::Engine`].
pub struct Graph {
    sample_rate: f32,
    strips: Vec<StripRt>,
    bus_sums: Vec<Stereo>,
    mixes: Vec<MixRt>,
    program: MixRt,
    /// Which of `mixes` is the cue (finished last).
    cue: Option<usize>,
    /// Program is heard in the cue.
    program_to_cue: bool,
    /// Gain of everything but soloed strips into the cue: 1, or 0 while any strip is soloed.
    others_to_cue: Smoothed,
    /// Sidechain keys (mono post-fader signals of strips something listens to).
    keys: Vec<Box<[f32]>>,
    scratch: [Box<[f32]>; 5],
    /// Program without some tracks' sound ([`Self::process_minus`]), one per exclusion set.
    minus: Vec<Stereo>,
    /// A delayed path's block.
    dl: Stereo,
    /// Each bus's arrival latency, worked out each block.
    bus_in: Vec<usize>,
    /// The latency of what the outputs take: the slowest of Program and the mixes (frames).
    latency: usize,
    frames: usize,
    pub(crate) warnings: Vec<Warning>,
}

/// The most mix-minus sets a block makes at once ([`Graph::process_minus`]).
pub const MAX_MINUS: usize = 16;

impl Graph {
    /// Compiles `spec` (off the audio thread). `meter` gives each node its meter (kept across
    /// compiles by the engine, so the UI's handles stay valid).
    pub(crate) fn compile(spec: &GraphSpec, sample_rate: u32, mut meter: impl FnMut(NodeId) -> Arc<Meter>) -> Self {
        let sr = sample_rate as f32;
        let ramp = (sr * 0.01) as usize; // 10 ms
        let mut warnings = Vec::new();
        let buses: HashMap<NodeId, usize> =
            spec.strips.iter().filter(|s| s.role == Role::Bus).enumerate().map(|(i, s)| (s.id, i)).collect();
        let mix_index: HashMap<NodeId, usize> = spec.mixes.iter().enumerate().map(|(i, m)| (m.id, i)).collect();

        // A strip's destination, following buses: a loop or a missing bus goes to Program.
        let dest_of = |id: NodeId, d: Dest| -> Dest {
            let Dest::Bus(b) = d else { return d };
            if !buses.contains_key(&b) || b == id {
                return Dest::Program;
            }
            let mut seen = vec![id];
            let mut cur = b;
            loop {
                if seen.contains(&cur) {
                    return Dest::Program;
                }
                seen.push(cur);
                match spec.strips.iter().find(|s| s.id == cur).map(|s| s.dest) {
                    Some(Dest::Bus(next)) if buses.contains_key(&next) => cur = next,
                    _ => return d,
                }
            }
        };
        // How many buses down a strip's output passes before Program: buses feeding others
        // are processed before them.
        let depth = |id: NodeId| -> usize {
            let mut n = 0;
            let mut cur = id;
            while let Some(Dest::Bus(b)) = spec.strips.iter().find(|s| s.id == cur).map(|s| dest_of(s.id, s.dest)) {
                n += 1;
                cur = b;
                if n > spec.strips.len() {
                    break;
                }
            }
            n
        };
        // Sidechain sources: strips some effect listens to. They're processed first among the
        // tracks, so their key is this block's (a source processed later is a block behind).
        let mut keys: HashMap<NodeId, usize> = HashMap::new();
        let all_inserts = spec.strips.iter().flat_map(|s| &s.inserts).chain(&spec.program.inserts);
        for e in all_inserts.chain(spec.mixes.iter().flat_map(|m| &m.inserts)) {
            if let Some(src) = e.params.sidechain()
                && spec.strips.iter().any(|s| s.id == src)
            {
                let next = keys.len();
                keys.entry(src).or_insert(next);
            }
        }
        let mut order: Vec<usize> = (0..spec.strips.len()).filter(|&i| spec.strips[i].role != Role::Bus).collect();
        order.sort_by_key(|&i| !keys.contains_key(&spec.strips[i].id));
        let mut bus_order: Vec<usize> = (0..spec.strips.len()).filter(|&i| spec.strips[i].role == Role::Bus).collect();
        bus_order.sort_by_key(|&i| std::cmp::Reverse(depth(spec.strips[i].id)));
        order.extend(bus_order);

        let cue = spec.cue.and_then(|c| spec.mixes.iter().position(|m| m.id == c));
        let solo_any = cue.is_some() && spec.strips.iter().any(|s| s.solo);
        let strips = order
            .into_iter()
            .map(|i| {
                let s = &spec.strips[i];
                let dest = dest_of(s.id, s.dest);
                if dest != s.dest {
                    warnings.push(Warning::BadRoute { strip: s.id });
                }
                let (gl, gr) = pan_gains(s.pan);
                let sends = s
                    .sends
                    .iter()
                    .filter_map(|send| match mix_index.get(&send.mix) {
                        Some(&mix) => Some(SendRt {
                            mix,
                            mix_id: send.mix,
                            // while another strip is soloed, the cue hears none of this one
                            level: Smoothed::new(
                                db_to_gain(send.level_db)
                                    * if solo_any && !s.solo && Some(mix) == cue { 0.0 } else { 1.0 },
                                ramp,
                            ),
                            pre: send.pre_fader,
                            tap: pdc::Tap::default(),
                        }),
                        None => {
                            warnings.push(Warning::BadSend { strip: s.id, mix: send.mix });
                            None
                        }
                    })
                    .collect();
                let delay = matches!(s.role, Role::Track { .. }).then(|| {
                    let max = (sr * MAX_SYNC_MS / 1000.0) as usize;
                    let want = (s.delay_ms.clamp(0.0, MAX_SYNC_MS) * sr / 1000.0).round() as usize;
                    SyncDelay::new(max, (sr * 0.02) as usize, want)
                });
                let has_cue_send = cue.is_some_and(|c| s.sends.iter().any(|x| x.mix == spec.mixes[c].id));
                StripRt {
                    delay,
                    solo_feed: Smoothed::new(if solo_any && s.solo && !has_cue_send { 1.0 } else { 0.0 }, ramp),
                    id: s.id,
                    source: match &s.role {
                        Role::Track { input, channels } => Source::Track { input: *input, channels: *channels },
                        Role::Bus => Source::Bus(buses[&s.id]),
                    },
                    trim: Smoothed::new(crate::strip::trim_gain(s.trim_db, s.invert), ramp),
                    mono: s.mono,
                    inserts: s.inserts.iter().map(|e| Slot::new(e, sr, &keys)).collect(),
                    fader: Smoothed::new(if s.mute { 0.0 } else { db_to_gain(s.gain_db) }, ramp),
                    talk: s.talk.clone().map(|t| {
                        let open = if t.open() { 1.0 } else { 0.0 };
                        (t, Smoothed::new(open, ramp))
                    }),
                    pan_l: Smoothed::new(gl, ramp),
                    pan_r: Smoothed::new(gr, ramp),
                    out: match dest {
                        Dest::Program => Out::Program,
                        Dest::Bus(b) => Out::Bus(buses[&b]),
                        Dest::Nowhere => Out::Nowhere,
                    },
                    sends,
                    arrived: Stereo::new(),
                    input: Stereo::new(),
                    pre: Stereo::new(),
                    post: Stereo::new(),
                    meter: meter(s.id),
                    key_out: keys.get(&s.id).copied(),
                    line: Line::default(),
                    out_tap: pdc::Tap::default(),
                    solo_tap: pdc::Tap::default(),
                    lat_in: 0,
                    lat_out: 0,
                }
            })
            .collect();
        let mix_rt = |id: NodeId, inserts: &[EffectSpec], gain_db: f32, mute: bool, meter: Arc<Meter>| MixRt {
            id,
            to_program: false,
            to_cue: false,
            trim: Smoothed::new(1.0, ramp),
            pan_l: Smoothed::new(1.0, ramp),
            pan_r: Smoothed::new(1.0, ramp),
            inserts: inserts.iter().map(|e| Slot::new(e, sr, &keys)).collect(),
            fader: Smoothed::new(if mute { 0.0 } else { db_to_gain(gain_db) }, ramp),
            sum: Stereo::new(),
            meter,
            loudness: LoudnessMeter::new(sample_rate),
            line: Line::default(),
            prog_tap: pdc::Tap::default(),
            cue_tap: pdc::Tap::default(),
            lat_in: 0,
            lat_out: 0,
        };
        let mixes = spec
            .mixes
            .iter()
            .map(|m| {
                let (gl, gr) = pan_gains(m.pan);
                MixRt {
                    to_program: m.to_program,
                    to_cue: m.to_cue,
                    trim: Smoothed::new(db_to_gain(m.trim_db), ramp),
                    pan_l: Smoothed::new(gl, ramp),
                    pan_r: Smoothed::new(gr, ramp),
                    ..mix_rt(m.id, &m.inserts, m.gain_db, m.mute, meter(m.id))
                }
            })
            .collect();
        let program = MixRt {
            trim: Smoothed::new(db_to_gain(spec.program.trim_db), ramp),
            ..mix_rt(
                crate::PROGRAM,
                &spec.program.inserts,
                spec.program.gain_db,
                spec.program.mute,
                meter(crate::PROGRAM),
            )
        };
        let bus_count = buses.len();
        let mut graph = Self {
            cue,
            program_to_cue: spec.program.to_cue,
            others_to_cue: Smoothed::new(if solo_any { 0.0 } else { 1.0 }, ramp),
            sample_rate: sr,
            strips,
            bus_sums: (0..buses.len()).map(|_| Stereo::new()).collect(),
            mixes,
            program,
            keys: (0..keys.len()).map(|_| vec![0.0; MAX_BLOCK].into_boxed_slice()).collect(),
            scratch: std::array::from_fn(|_| vec![0.0; MAX_BLOCK].into_boxed_slice()),
            minus: (0..MAX_MINUS).map(|_| Stereo::new()).collect(),
            dl: Stereo::new(),
            bus_in: vec![0; bus_count],
            latency: 0,
            frames: 0,
            warnings,
        };
        // delay compensation: each path's delay as the effects report their latency now, and a
        // ring for whatever must wait (settled at once: nothing to fade from in a new graph)
        graph.plan();
        let ring =
            |most: usize| if most == 0 { Line::default() } else { Line::new((most + MAX_BLOCK + 1).max(PDC_LINE)) };
        for s in &mut graph.strips {
            let most =
                s.sends.iter().map(|x| x.tap.delay()).chain([s.out_tap.delay(), s.solo_tap.delay()]).max().unwrap_or(0);
            s.line = ring(most);
            s.out_tap = pdc::Tap::at(s.out_tap.delay());
            s.solo_tap = pdc::Tap::at(s.solo_tap.delay());
            for x in &mut s.sends {
                x.tap = pdc::Tap::at(x.tap.delay());
            }
        }
        for m in graph.mixes.iter_mut().chain(std::iter::once(&mut graph.program)) {
            m.line = ring(m.prog_tap.delay().max(m.cue_tap.delay()));
            m.prog_tap = pdc::Tap::at(m.prog_tap.delay());
            m.cue_tap = pdc::Tap::at(m.cue_tap.delay());
        }
        graph
    }

    /// Delay compensation: works out the latency the effects add along every path (from their
    /// own reports, so a plugin that changes its latency is followed) and sets each path's
    /// delay so everything summed together arrives aligned: tracks into a bus, Program and the
    /// mixes; buses, mixes (effects returns) and Program into theirs and into the cue. Cheap:
    /// runs every block.
    fn plan(&mut self) {
        let Self { strips, bus_sums: _, mixes, program, cue, program_to_cue, bus_in, latency, .. } = self;
        let inserts = |slots: &[Slot]| slots.iter().filter(|e| e.enabled).map(|e| e.proc.latency()).sum::<usize>();
        bus_in.fill(0);
        for s in strips.iter_mut() {
            s.lat_in = match s.source {
                Source::Track { .. } => 0,
                Source::Bus(b) => bus_in[b],
            };
            s.lat_out = s.lat_in + inserts(&s.inserts);
            if let Out::Bus(b) = s.out {
                bus_in[b] = bus_in[b].max(s.lat_out);
            }
        }
        // what arrives at each mix: sends (and soloed strips, into the cue)
        for (k, m) in mixes.iter_mut().enumerate() {
            m.lat_in = strips
                .iter()
                .filter(|s| s.sends.iter().any(|x| x.mix == k) || (Some(k) == *cue && s.solo_feed.target() > 0.0))
                .map(|s| s.lat_out)
                .max()
                .unwrap_or(0);
        }
        for (k, m) in mixes.iter_mut().enumerate() {
            if Some(k) != *cue {
                m.lat_out = m.lat_in + inserts(&m.inserts);
            }
        }
        program.lat_in = strips
            .iter()
            .filter(|s| matches!(s.out, Out::Program))
            .map(|s| s.lat_out)
            .chain(mixes.iter().enumerate().filter(|(k, m)| m.to_program && Some(*k) != *cue).map(|(_, m)| m.lat_out))
            .max()
            .unwrap_or(0);
        program.lat_out = program.lat_in + inserts(&program.inserts);
        let mut cue_in = 0;
        if let Some(c) = *cue {
            cue_in = mixes[c].lat_in;
            for (k, m) in mixes.iter().enumerate() {
                if k != c && m.to_cue {
                    cue_in = cue_in.max(m.lat_out);
                }
            }
            if *program_to_cue {
                cue_in = cue_in.max(program.lat_out);
            }
            mixes[c].lat_in = cue_in;
            mixes[c].lat_out = cue_in + inserts(&mixes[c].inserts);
        }
        // each path waits for the slowest into the same sum
        for s in strips.iter_mut() {
            let dest = match s.out {
                Out::Program => program.lat_in,
                Out::Bus(b) => bus_in[b],
                Out::Nowhere => s.lat_out,
            };
            s.out_tap.set(dest - s.lat_out);
            for x in &mut s.sends {
                x.tap.set(mixes[x.mix].lat_in.saturating_sub(s.lat_out));
            }
            s.solo_tap.set(if cue.is_some() { cue_in.saturating_sub(s.lat_out) } else { 0 });
        }
        for (k, m) in mixes.iter_mut().enumerate() {
            if Some(k) == *cue {
                continue;
            }
            m.prog_tap.set(if m.to_program { program.lat_in - m.lat_out } else { 0 });
            m.cue_tap.set(if m.to_cue && cue.is_some() { cue_in.saturating_sub(m.lat_out) } else { 0 });
        }
        program.cue_tap.set(if *program_to_cue && cue.is_some() { cue_in.saturating_sub(program.lat_out) } else { 0 });
        *latency = mixes
            .iter()
            .enumerate()
            .filter(|(k, _)| Some(*k) != *cue)
            .map(|(_, m)| m.lat_out)
            .chain([program.lat_out])
            .max()
            .unwrap_or(0);
    }

    /// Takes over a running graph's state: effect history (same id and kind), levels mid-ramp,
    /// loudness measurement. Audio thread: no allocation.
    pub(crate) fn adopt(&mut self, old: &mut Graph) {
        fn slots(new: &mut [Slot], old: &mut [Slot]) {
            for s in new.iter_mut() {
                if let Some(o) = old
                    .iter_mut()
                    .find(|o| o.id == s.id && o.proc.kind() == s.proc.kind() && o.proc.identity() == s.proc.identity())
                {
                    std::mem::swap(&mut s.proc, &mut o.proc);
                    s.proc.set(&s.params);
                }
            }
        }
        for s in &mut self.strips {
            let Some(o) = old.strips.iter_mut().find(|o| o.id == s.id) else { continue };
            if let (Some(d), Some(od)) = (&mut s.delay, &mut o.delay) {
                d.continue_from(od);
            }
            s.solo_feed.continue_from(&o.solo_feed);
            s.line.continue_from(&mut o.line);
            s.out_tap.continue_from(&o.out_tap);
            s.solo_tap.continue_from(&o.solo_tap);
            s.trim.continue_from(&o.trim);
            s.fader.continue_from(&o.fader);
            if let (Some((_, g)), Some((_, og))) = (&mut s.talk, &o.talk) {
                g.continue_from(og);
            }
            s.pan_l.continue_from(&o.pan_l);
            s.pan_r.continue_from(&o.pan_r);
            for send in &mut s.sends {
                if let Some(os) = o.sends.iter().find(|os| os.mix_id == send.mix_id) {
                    send.level.continue_from(&os.level);
                    send.tap.continue_from(&os.tap);
                }
            }
            slots(&mut s.inserts, &mut o.inserts);
        }
        let mix = |new: &mut MixRt, old: &mut MixRt| {
            new.fader.continue_from(&old.fader);
            new.trim.continue_from(&old.trim);
            new.pan_l.continue_from(&old.pan_l);
            new.pan_r.continue_from(&old.pan_r);
            slots(&mut new.inserts, &mut old.inserts);
            std::mem::swap(&mut new.loudness, &mut old.loudness);
            new.line.continue_from(&mut old.line);
            new.prog_tap.continue_from(&old.prog_tap);
            new.cue_tap.continue_from(&old.cue_tap);
        };
        self.others_to_cue.continue_from(&old.others_to_cue);
        mix(&mut self.program, &mut old.program);
        for m in &mut self.mixes {
            if let Some(o) = old.mixes.iter_mut().find(|o| o.id == m.id) {
                mix(m, o);
            }
        }
    }

    /// Mixes one block of `frames` (≤ [`MAX_BLOCK`]) from `inputs`. Real-time safe.
    pub fn process(&mut self, inputs: &(impl Inputs + ?Sized), frames: usize) {
        self.process_minus(inputs, frames, &[]);
    }

    /// [`Self::process`], and for each of up to [`MAX_MINUS`] sets of inputs also makes the
    /// program without the tracks taking those inputs ([`Self::minus`]): the sum of every strip
    /// routed straight to Program (and every mix sent to it) but those, after the faders, with
    /// Program's trim and fader but before its inserts. A mix-minus for someone who hears the
    /// program but mustn't hear themselves. Costs nothing when `minus` is empty. Real-time safe.
    pub fn process_minus(&mut self, inputs: &(impl Inputs + ?Sized), frames: usize, minus: &[&[NodeId]]) {
        let n = frames.min(MAX_BLOCK);
        let active = minus.len().min(MAX_MINUS);
        let minus = &minus[..active];
        self.frames = n;
        self.plan();
        let sr = self.sample_rate;
        let Self {
            strips,
            bus_sums,
            mixes,
            program,
            keys,
            scratch,
            cue,
            program_to_cue,
            others_to_cue,
            dl,
            minus: minus_sums,
            ..
        } = self;
        let minus_sums = &mut minus_sums[..active];
        for m in minus_sums.iter_mut() {
            m.clear(n);
        }
        program.sum.clear(n);
        for m in mixes.iter_mut() {
            m.sum.clear(n);
        }
        for b in bus_sums.iter_mut() {
            b.clear(n);
        }
        let [g0, g1, g2, g3, g4] = scratch;
        for s in strips.iter_mut() {
            // source
            match &s.source {
                Source::Track { input, channels } => {
                    let ch = |c: u16| inputs.channel(*input, c).map(|c| &c[..n]);
                    let (l, r) = match *channels {
                        Channels::Mono(c) => (ch(c), ch(c)),
                        Channels::Stereo(a, b) => (ch(a), ch(b)),
                    };
                    match l {
                        Some(l) => s.pre.l[..n].copy_from_slice(l),
                        None => s.pre.l[..n].fill(0.0),
                    }
                    match r {
                        Some(r) => s.pre.r[..n].copy_from_slice(r),
                        None => s.pre.r[..n].fill(0.0),
                    }
                }
                Source::Bus(b) => {
                    s.pre.l[..n].copy_from_slice(&bus_sums[*b].l[..n]);
                    s.pre.r[..n].copy_from_slice(&bus_sums[*b].r[..n]);
                }
            }
            s.arrived.l[..n].copy_from_slice(&s.pre.l[..n]);
            s.arrived.r[..n].copy_from_slice(&s.pre.r[..n]);
            // sync offset
            if let Some(d) = &mut s.delay {
                d.process(&mut s.pre.l[..n], &mut s.pre.r[..n]);
            }
            // trim (and polarity), mono
            s.trim.fill(&mut g0[..n]);
            for i in 0..n {
                s.pre.l[i] *= g0[i];
                s.pre.r[i] *= g0[i];
            }
            if s.mono {
                for i in 0..n {
                    (s.pre.l[i], s.pre.r[i]) = crate::strip::mono(s.pre.l[i], s.pre.r[i]);
                }
            }
            s.input.l[..n].copy_from_slice(&s.pre.l[..n]);
            s.input.r[..n].copy_from_slice(&s.pre.r[..n]);
            // inserts
            let mut reduction = 0f32;
            for slot in s.inserts.iter_mut().filter(|e| e.enabled) {
                let ctx = Ctx { sample_rate: sr, key: slot.key.map(|k| &keys[k][..n]) };
                slot.proc.process(&mut s.pre.l[..n], &mut s.pre.r[..n], &ctx);
                reduction += slot.proc.reduction_db();
            }
            // fader (and push to talk) and pan
            s.fader.fill(&mut g0[..n]);
            if let Some((t, g)) = &mut s.talk {
                let want = if t.open() { 1.0 } else { 0.0 };
                if g.target() != want {
                    g.set(want);
                }
                g.fill(&mut g3[..n]);
                for (a, b) in g0[..n].iter_mut().zip(&g3[..n]) {
                    *a *= b;
                }
            }
            s.pan_l.fill(&mut g1[..n]);
            s.pan_r.fill(&mut g2[..n]);
            for i in 0..n {
                s.post.l[i] = s.pre.l[i] * g0[i] * g1[i];
                s.post.r[i] = s.pre.r[i] * g0[i] * g2[i];
            }
            s.meter.feed(&s.post.l[..n], &s.post.r[..n]);
            s.meter.feed_reduction(reduction);
            if let Some(k) = s.key_out {
                for ((key, l), r) in keys[k][..n].iter_mut().zip(&s.post.l[..n]).zip(&s.post.r[..n]) {
                    *key = (l + r) * 0.5;
                }
            }
            // route (a path waiting for slower ones reads the signal back delayed)
            s.line.push(&s.pre.l[..n], &s.pre.r[..n]);
            let post_gains = Some((&g0[..n], &g1[..n], &g2[..n]));
            g3[..n].fill(1.0);
            let dest = match s.out {
                Out::Program => Some(&mut program.sum),
                Out::Bus(b) => Some(&mut bus_sums[b]),
                Out::Nowhere => None,
            };
            if let Some(dest) = dest {
                let idle = s.out_tap.idle();
                if idle {
                    add_scaled(dest, &s.post.l[..n], &s.post.r[..n], &g3[..n]);
                } else {
                    delayed(&s.line, &mut s.out_tap, n, dl, post_gains);
                    add_scaled(dest, &dl.l[..n], &dl.r[..n], &g3[..n]);
                }
                // what a mix-minus takes away (summed here, taken off Program's sum below)
                if let (Out::Program, Source::Track { input, .. }) = (&s.out, &s.source) {
                    for (set, sum) in minus.iter().zip(minus_sums.iter_mut()) {
                        if set.contains(input) {
                            let (l, r) = if idle { (&s.post.l, &s.post.r) } else { (&dl.l, &dl.r) };
                            add_scaled(sum, &l[..n], &r[..n], &g3[..n]);
                        }
                    }
                }
            }
            for send in &mut s.sends {
                send.level.fill(&mut g4[..n]);
                if send.tap.idle() {
                    let src = if send.pre { &s.pre } else { &s.post };
                    add_scaled(&mut mixes[send.mix].sum, &src.l[..n], &src.r[..n], &g4[..n]);
                } else {
                    delayed(&s.line, &mut send.tap, n, dl, if send.pre { None } else { post_gains });
                    add_scaled(&mut mixes[send.mix].sum, &dl.l[..n], &dl.r[..n], &g4[..n]);
                }
            }
            // solo: a soloed strip is heard in the cue (after fader and pan)
            if let Some(c) = *cue
                && !s.solo_feed.silent()
            {
                s.solo_feed.fill(&mut g4[..n]);
                if s.solo_tap.idle() {
                    add_scaled(&mut mixes[c].sum, &s.post.l[..n], &s.post.r[..n], &g4[..n]);
                } else {
                    delayed(&s.line, &mut s.solo_tap, n, dl, post_gains);
                    add_scaled(&mut mixes[c].sum, &dl.l[..n], &dl.r[..n], &g4[..n]);
                }
            }
        }
        let master = |m: &mut MixRt, g: &mut [f32], gl: &mut [f32], gr: &mut [f32], mm: &mut [Stereo]| {
            m.trim.fill(&mut g[..n]);
            for (i, g) in g[..n].iter().enumerate() {
                m.sum.l[i] *= g;
                m.sum.r[i] *= g;
                for x in mm.iter_mut() {
                    x.l[i] *= g;
                    x.r[i] *= g;
                }
            }
            for slot in m.inserts.iter_mut().filter(|e| e.enabled) {
                let ctx = Ctx { sample_rate: sr, key: slot.key.map(|k| &keys[k][..n]) };
                slot.proc.process(&mut m.sum.l[..n], &mut m.sum.r[..n], &ctx);
            }
            m.fader.fill(&mut g[..n]);
            m.pan_l.fill(&mut gl[..n]);
            m.pan_r.fill(&mut gr[..n]);
            for i in 0..n {
                m.sum.l[i] *= g[i] * gl[i];
                m.sum.r[i] *= g[i] * gr[i];
                for x in mm.iter_mut() {
                    x.l[i] *= g[i] * gl[i];
                    x.r[i] *= g[i] * gr[i];
                }
            }
            m.meter.feed(&m.sum.l[..n], &m.sum.r[..n]);
            m.loudness.feed(&m.sum.l[..n], &m.sum.r[..n], &m.meter);
        };
        // mixes first (the ones that feed Program are part of it), then Program, then the cue,
        // which can hear any of them
        let cue = *cue;
        g3[..n].fill(1.0);
        others_to_cue.fill(&mut g4[..n]);
        for k in 0..mixes.len() {
            if Some(k) == cue {
                continue;
            }
            master(&mut mixes[k], g0, g1, g2, &mut []);
            let m = &mut mixes[k];
            m.line.push(&m.sum.l[..n], &m.sum.r[..n]);
            if m.to_program {
                if m.prog_tap.idle() {
                    add_scaled(&mut program.sum, &m.sum.l[..n], &m.sum.r[..n], &g3[..n]);
                } else {
                    delayed(&m.line, &mut m.prog_tap, n, dl, None);
                    add_scaled(&mut program.sum, &dl.l[..n], &dl.r[..n], &g3[..n]);
                }
            }
            if let Some(c) = cue.filter(|_| mixes[k].to_cue) {
                let (from, to) = if k < c {
                    let (a, b) = mixes.split_at_mut(c);
                    (&mut a[k], &mut b[0])
                } else {
                    let (a, b) = mixes.split_at_mut(k);
                    (&mut b[0], &mut a[c])
                };
                if from.cue_tap.idle() {
                    add_scaled(&mut to.sum, &from.sum.l[..n], &from.sum.r[..n], &g4[..n]);
                } else {
                    delayed(&from.line, &mut from.cue_tap, n, dl, None);
                    add_scaled(&mut to.sum, &dl.l[..n], &dl.r[..n], &g4[..n]);
                }
            }
        }
        // Program's sum, less the excluded tracks (each set's sum becomes the mix-minus here)
        for m in minus_sums.iter_mut() {
            for i in 0..n {
                m.l[i] = program.sum.l[i] - m.l[i];
                m.r[i] = program.sum.r[i] - m.r[i];
            }
        }
        master(program, g0, g1, g2, minus_sums);
        program.line.push(&program.sum.l[..n], &program.sum.r[..n]);
        if let Some(c) = cue {
            if *program_to_cue {
                if program.cue_tap.idle() {
                    add_scaled(&mut mixes[c].sum, &program.sum.l[..n], &program.sum.r[..n], &g4[..n]);
                } else {
                    delayed(&program.line, &mut program.cue_tap, n, dl, None);
                    add_scaled(&mut mixes[c].sum, &dl.l[..n], &dl.r[..n], &g4[..n]);
                }
            }
            master(&mut mixes[c], g0, g1, g2, &mut []);
        }
    }

    /// The program (master) output of the last block.
    pub fn program(&self) -> (&[f32], &[f32]) {
        (&self.program.sum.l[..self.frames], &self.program.sum.r[..self.frames])
    }

    /// A mix's output of the last block.
    pub fn mix(&self, id: NodeId) -> Option<(&[f32], &[f32])> {
        let m = self.mixes.iter().find(|m| m.id == id)?;
        Some((&m.sum.l[..self.frames], &m.sum.r[..self.frames]))
    }

    /// Set `k`'s program without its tracks in the last block ([`Self::process_minus`]).
    pub fn minus(&self, k: usize) -> Option<(&[f32], &[f32])> {
        let m = self.minus.get(k)?;
        Some((&m.l[..self.frames], &m.r[..self.frames]))
    }

    /// Latency (frames) of a mix-minus: Program's, before its inserts.
    pub fn minus_latency(&self) -> usize {
        self.program.lat_in
    }

    /// A strip's signal in the last block.
    pub fn tap(&self, id: NodeId, tap: Tap) -> Option<(&[f32], &[f32])> {
        let s = self.strips.iter().find(|s| s.id == id)?;
        let b = match tap {
            Tap::Source => &s.arrived,
            Tap::Input => &s.input,
            Tap::PreFader => &s.pre,
            Tap::PostFader => &s.post,
        };
        Some((&b.l[..self.frames], &b.r[..self.frames]))
    }

    /// Latency (frames) the effects add to what the outputs take: the slowest of Program and the
    /// mixes (each is compensated to it by whoever takes them: [`Self::output_latency`]). What the
    /// picture must wait to line up with the sound.
    pub fn latency(&self) -> usize {
        self.latency
    }

    /// Latency (frames) of a strip's signal at `tap`, of a mix's output, or of Program's
    /// ([`crate::PROGRAM`]); `None` for neither. Delaying it by [`Self::latency`] minus this lines
    /// it up with every other output (multitrack files, the mixes).
    pub fn output_latency(&self, id: NodeId, tap: Tap) -> Option<usize> {
        if id == crate::PROGRAM {
            return Some(self.program.lat_out);
        }
        if let Some(m) = self.mixes.iter().find(|m| m.id == id) {
            return Some(m.lat_out);
        }
        let s = self.strips.iter().find(|s| s.id == id)?;
        Some(match tap {
            Tap::Source | Tap::Input => s.lat_in,
            Tap::PreFader | Tap::PostFader => s.lat_out,
        })
    }

    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }
}
