//! Loudness as streaming platforms and podcasts measure it (ITU-R BS.1770, EBU R128): the
//! sound K-weighted (a high shelf for the head, a high-pass), its power over 400 ms blocks
//! (momentary), 3 s blocks (short-term) and the whole (integrated, gated), the loudness range,
//! and the peak, sampled and true (four times oversampled). [`Meter`] takes interleaved stereo
//! f32 at any rate, in pieces; [`Loudness`] is what it found, and the gain that brings it to a
//! target.

/// The loudness a stream or a podcast is brought to on export.
#[derive(Debug, Clone, Copy, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoudnessTarget {
    /// As it's mixed.
    #[default]
    Off,
    /// −14 LUFS: what YouTube, Spotify, Twitch and most streaming platforms play at.
    Streaming,
    /// −16 LUFS: podcasts and spoken word.
    Podcast,
    /// Any other (LUFS).
    Lufs { lufs: f32 },
}

impl LoudnessTarget {
    pub const ALL: [(&'static str, LoudnessTarget); 3] = [
        ("Off", LoudnessTarget::Off),
        ("Streaming (−14 LUFS)", LoudnessTarget::Streaming),
        ("Podcast (−16 LUFS)", LoudnessTarget::Podcast),
    ];

    /// The target in LUFS; `None`: off.
    pub fn lufs(self) -> Option<f32> {
        match self {
            LoudnessTarget::Off => None,
            LoudnessTarget::Streaming => Some(-14.0),
            LoudnessTarget::Podcast => Some(-16.0),
            LoudnessTarget::Lufs { lufs } => Some(lufs.clamp(-40.0, 0.0)),
        }
    }

    pub fn is_off(&self) -> bool {
        *self == LoudnessTarget::Off
    }
}

/// The true peak a normalised export stays under (dBTP).
pub const CEILING_DB: f32 = -1.0;

/// The ceiling for sound that's then encoded lossily (AAC, MP3, Opus): lower, since encoding
/// raises peaks a little.
pub const LOSSY_CEILING_DB: f32 = -1.5;

/// How close to its target a normalised export lands (LU).
pub const TOLERANCE_LU: f32 = 0.1;

/// What a measurement found. Loudness in LUFS (`None`: silence, or too short to say), peaks in
/// dB (`f32::NEG_INFINITY`: silence).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Loudness {
    /// The whole, gated (what a target is about).
    pub integrated: Option<f32>,
    /// The loudest 3 s.
    pub short_term_max: Option<f32>,
    /// The loudest 400 ms.
    pub momentary_max: Option<f32>,
    /// How far loud and quiet stretches are apart (LU, EBU R128's loudness range).
    pub range: f32,
    /// The highest peak between samples (dBTP).
    pub true_peak_db: f32,
    /// The highest sample (dBFS).
    pub sample_peak_db: f32,
}

/// The gain that brings a measured sound to a target, and whether its peaks then need the
/// true-peak limiter to hold them under `ceiling_db`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Normalize {
    pub gain_db: f32,
    pub limit: bool,
    pub ceiling_db: f32,
}

impl Normalize {
    /// Makes up the loudness a limiter takes back: iterates gain, limit, measure on the gain
    /// (secant steps, at most 12 passes, stopping within half of [`TOLERANCE_LU`]) and keeps the
    /// gain that landed closest to `target`. `measure` renders the stretch through the given
    /// normalisation and says its integrated loudness (`None`: silence, nothing to make up).
    pub fn made_up(self, target: f32, mut measure: impl FnMut(Normalize) -> Option<f32>) -> Normalize {
        let mut n = self;
        let mut tried: Vec<(f32, f32)> = Vec::new(); // (gain dB, loudness after)
        let mut best: Option<(f32, f32)> = None; // (error, gain)
        for _ in 0..12 {
            let Some(after) = measure(n) else { break };
            let err = target - after;
            if best.is_none_or(|(e, _)| err.abs() < e) {
                best = Some((err.abs(), n.gain_db));
            }
            if err.abs() <= TOLERANCE_LU * 0.5 {
                break;
            }
            tried.push((n.gain_db, after));
            // the limiter takes back part of each dB added: the slope of loudness on gain is
            // between 0 and 1, from the last two passes when they say it
            let slope = match tried.as_slice() {
                [.., (g0, l0), (g1, l1)] if (g1 - g0).abs() > 1e-4 => ((l1 - l0) / (g1 - g0)).clamp(0.05, 1.0),
                _ => 1.0,
            };
            n.gain_db = (n.gain_db + err / slope).clamp(-40.0, 60.0);
        }
        if let Some((_, gain)) = best {
            n.gain_db = gain;
        }
        n
    }

    /// The gain as a factor.
    pub fn gain(&self) -> f32 {
        10f32.powf(self.gain_db / 20.0)
    }
}

impl Loudness {
    /// The gain to `target` LUFS with peaks under [`CEILING_DB`] (`None` for silence).
    pub fn normalize_to(&self, target: f32) -> Option<Normalize> {
        self.normalize_under(target, CEILING_DB)
    }

    /// The gain to `target` LUFS with peaks under `ceiling_db` (`None` for silence). A first
    /// guess when a limiter is needed: what it takes off is measured and made up after.
    pub fn normalize_under(&self, target: f32, ceiling_db: f32) -> Option<Normalize> {
        let now = self.integrated?;
        let gain_db = (target - now).clamp(-40.0, 40.0);
        Some(Normalize { gain_db, limit: self.true_peak_db + gain_db > ceiling_db - 0.1, ceiling_db })
    }
}

/// The limiter's look-ahead (ms): it starts turning down this long before a peak.
pub const LOOK_MS: f32 = 5.0;
/// How long it takes to come back up (ms, a time constant).
pub const RELEASE_MS: f32 = 100.0;

/// Frames after a stretch the limiter needs to see (its look-ahead and the interpolator's).
pub fn limiter_tail(rate: u32) -> usize {
    (LOOK_MS / 1000.0 * rate as f32).ceil() as usize + TAPS + 2
}

/// Turns `stereo` (interleaved) up by `gain` and holds its true peak (four times oversampled)
/// under `ceiling_db`, returning `frames` frames from frame `lead`. The input runs on at least
/// [`limiter_tail`] frames past them; what's before `lead` settles the limiter (a few hundred
/// ms make a stretch come out as it would in a run).
///
/// The gain each frame gets is never more than the peaks within the look-ahead allow: the
/// lowest gain any peak in the window needs, averaged over the window behind (so it moves
/// smoothly), then let back up slowly. Each frame's averaged gain is an average of minimums of
/// windows that all hold that frame, so it never passes what the frame itself needs.
pub fn limit(stereo: &[f32], gain: f32, ceiling_db: f32, rate: u32, lead: usize, frames: usize) -> Vec<f32> {
    let n = stereo.len() / 2;
    let ceiling = 10f32.powf((ceiling_db - 0.1) / 20.0);
    let y: Vec<f32> = stereo.iter().map(|v| v * gain).collect();
    // each frame's peak, between samples too (the interpolator's phases centre TAPS/2 behind)
    let phases = phases();
    let mut peak = vec![0f32; n];
    let half = TAPS / 2;
    for c in 0..2 {
        for k in 0..n {
            let mut p = y[k * 2 + c].abs();
            if k + 1 >= TAPS {
                for phase in &phases {
                    let v: f32 = (0..TAPS).map(|t| phase[t] * y[(k + 1 - TAPS + t) * 2 + c]).sum();
                    p = p.max(v.abs());
                }
                // (the phases' values lie around TAPS/2 frames back: given to the frames there)
                let at = k + 1 - half;
                for q in &mut peak[at.saturating_sub(1)..=(at + 1).min(n - 1)] {
                    *q = q.max(p);
                }
            }
            peak[k] = peak[k].max(y[k * 2 + c].abs());
        }
    }
    let need: Vec<f32> = peak.iter().map(|p| if *p > ceiling { ceiling / p } else { 1.0 }).collect();
    let w = ((LOOK_MS / 1000.0 * rate as f32).ceil() as usize).max(1);
    // the lowest need in each frame's window ahead (a deque of rising minimums)
    let mut ahead = vec![1f32; n];
    let mut dq: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    for i in (0..n).rev() {
        while dq.back().is_some_and(|&j| need[j] >= need[i]) {
            dq.pop_back();
        }
        dq.push_back(i);
        while dq.front().is_some_and(|&j| j > i + w) {
            dq.pop_front();
        }
        ahead[i] = need[*dq.front().expect("one at least")];
    }
    // averaged over the window behind, then let back up slowly
    let k = 1.0 - (-1.0 / (RELEASE_MS / 1000.0 * rate as f32)).exp();
    let mut sum: f64 = 0.0;
    let mut g = 1f32;
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..n {
        sum += ahead[i] as f64;
        if i > w {
            sum -= ahead[i - w - 1] as f64;
        }
        let avg = (sum / (i.min(w) + 1) as f64) as f32;
        // (before the window is full, the average of fewer minimums: each still holds frame i)
        g = if avg < g { avg } else { g + (avg - g) * k };
        if i >= lead && i < lead + frames {
            out.push(y[i * 2] * g);
            out.push(y[i * 2 + 1] * g);
        }
    }
    out
}

/// A second-order filter in direct form I, in f64 (the K-weighting's high-pass sits at 38 Hz).
#[derive(Clone, Copy, Default)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.b[1] * self.x[0] + self.b[2] * self.x[1]
            - self.a[0] * self.y[0]
            - self.a[1] * self.y[1];
        self.x = [x, self.x[0]];
        self.y = [y, self.y[0]];
        y
    }
}

/// BS.1770's K-weighting at `rate`: the head's high shelf (+4 dB above ~1.7 kHz), then the
/// revised low-frequency B-curve (a high-pass at ~38 Hz), from their analogue definitions.
fn k_weighting(rate: f64) -> [Biquad; 2] {
    let (f0, gain_db, q) = (1681.974450955533, 3.999843853973347, 0.7071752369554196);
    let k = (std::f64::consts::PI * f0 / rate).tan();
    let vh = 10f64.powf(gain_db / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let shelf = Biquad {
        b: [(vh + vb * k / q + k * k) / a0, 2.0 * (k * k - vh) / a0, (vh - vb * k / q + k * k) / a0],
        a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
        ..Biquad::default()
    };
    let (f0, q) = (38.13547087602444, 0.5003270373238773);
    let k = (std::f64::consts::PI * f0 / rate).tan();
    let a0 = 1.0 + k / q + k * k;
    let high_pass =
        Biquad { b: [1.0, -2.0, 1.0], a: [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0], ..Biquad::default() };
    [shelf, high_pass]
}

/// Taps per phase of the true-peak interpolator (32: the 12-tap one read inter-sample peaks about
/// 0.15 dB low, so a limited sound measured over its ceiling).
const TAPS: usize = 32;
/// How many times the true peak is oversampled.
const OVERSAMPLE: usize = 4;

/// The interpolator's phases: a windowed sinc cut into `OVERSAMPLE` phases of `TAPS` taps.
fn phases() -> [[f32; TAPS]; OVERSAMPLE] {
    let mut out = [[0f32; TAPS]; OVERSAMPLE];
    let n = (TAPS * OVERSAMPLE) as f64;
    for (p, phase) in out.iter_mut().enumerate() {
        for (t, tap) in phase.iter_mut().enumerate() {
            // position of this tap from the centre, in input samples
            let i = (t * OVERSAMPLE + p) as f64;
            let x = (i - (n - 1.0) / 2.0) / OVERSAMPLE as f64;
            let sinc = if x.abs() < 1e-9 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
            let window = 0.5 - 0.5 * (std::f64::consts::TAU * (i + 0.5) / n).cos();
            *tap = (sinc * window) as f32;
        }
    }
    out
}

/// Measures loudness: push stereo in pieces, then ask [`Meter::loudness`].
pub struct Meter {
    rate: f64,
    filters: [[Biquad; 2]; 2],
    /// Squares summed per channel over the current 100 ms.
    sum: [f64; 2],
    filled: usize,
    /// Frames in 100 ms.
    step: usize,
    /// Each finished 100 ms's mean square, both channels summed.
    steps: Vec<f64>,
    sample_peak: f32,
    true_peak: f32,
    history: [[f32; TAPS]; 2],
    phases: [[f32; TAPS]; OVERSAMPLE],
}

impl Meter {
    pub fn new(rate: u32) -> Meter {
        let rate = rate.max(8_000) as f64;
        let k = k_weighting(rate);
        Meter {
            rate,
            filters: [k, k],
            sum: [0.0; 2],
            filled: 0,
            step: (rate / 10.0).round() as usize,
            steps: Vec::new(),
            sample_peak: 0.0,
            true_peak: 0.0,
            history: [[0.0; TAPS]; 2],
            phases: phases(),
        }
    }

    /// Takes interleaved stereo frames.
    pub fn push(&mut self, stereo: &[f32]) {
        for f in stereo.as_chunks::<2>().0 {
            for (c, &s) in f.iter().enumerate() {
                self.sample_peak = self.sample_peak.max(s.abs());
                let h = &mut self.history[c];
                h.copy_within(1.., 0);
                h[TAPS - 1] = s;
                for phase in &self.phases {
                    let v: f32 = phase.iter().zip(h.iter()).map(|(a, b)| a * b).sum();
                    self.true_peak = self.true_peak.max(v.abs());
                }
                let [shelf, hp] = &mut self.filters[c];
                let y = hp.run(shelf.run(s as f64));
                self.sum[c] += y * y;
            }
            self.filled += 1;
            if self.filled == self.step {
                self.steps.push((self.sum[0] + self.sum[1]) / self.step as f64);
                self.sum = [0.0; 2];
                self.filled = 0;
            }
        }
    }

    /// Mean squares of the windows `n` steps long, one starting at each step.
    fn windows(&self, n: usize) -> Vec<f64> {
        if self.steps.len() < n {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.steps.len() - n + 1);
        let mut acc: f64 = self.steps[..n].iter().sum();
        out.push(acc / n as f64);
        for i in n..self.steps.len() {
            acc += self.steps[i] - self.steps[i - n];
            out.push(acc.max(0.0) / n as f64);
        }
        out
    }

    /// What it measured so far.
    pub fn loudness(&self) -> Loudness {
        let lufs = |z: f64| -0.691 + 10.0 * z.max(1e-20).log10();
        let momentary = self.windows(4);
        let short = self.windows(30);
        // integrated: 400 ms blocks above −70 LUFS, then those within 10 LU of their mean
        let above: Vec<f64> = momentary.iter().copied().filter(|z| lufs(*z) > -70.0).collect();
        let integrated = (!above.is_empty()).then(|| {
            let relative = lufs(above.iter().sum::<f64>() / above.len() as f64) - 10.0;
            let kept: Vec<f64> = above.iter().copied().filter(|z| lufs(*z) > relative).collect();
            lufs(kept.iter().sum::<f64>() / kept.len().max(1) as f64) as f32
        });
        // the range: 10th to 95th percentile of the 3 s blocks above −70, within 20 LU of their mean
        let mut st: Vec<f64> = short.iter().copied().filter(|z| lufs(*z) > -70.0).map(lufs).collect();
        let range = if st.is_empty() {
            0.0
        } else {
            let mean = st.iter().map(|l| 10f64.powf((l + 0.691) / 10.0)).sum::<f64>() / st.len() as f64;
            let relative = lufs(mean) - 20.0;
            st.retain(|l| *l > relative);
            st.sort_by(f64::total_cmp);
            let at = |p: f64| st[((st.len() - 1) as f64 * p).round() as usize];
            if st.is_empty() { 0.0 } else { (at(0.95) - at(0.10)) as f32 }
        };
        let max = |w: &[f64]| w.iter().copied().fold(None, |m: Option<f64>, z| Some(m.map_or(z, |m| m.max(z))));
        let loud = |z: Option<f64>| z.map(lufs).filter(|l| *l > -70.0).map(|l| l as f32);
        let db = |v: f32| if v > 0.0 { 20.0 * v.log10() } else { f32::NEG_INFINITY };
        Loudness {
            integrated,
            short_term_max: loud(max(&short)),
            momentary_max: loud(max(&momentary)),
            range,
            true_peak_db: db(self.true_peak.max(self.sample_peak)),
            sample_peak_db: db(self.sample_peak),
        }
    }

    /// Seconds measured.
    pub fn seconds(&self) -> f64 {
        (self.steps.len() * self.step + self.filled) as f64 / self.rate
    }
}
