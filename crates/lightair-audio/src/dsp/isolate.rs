//! Noise suppression's Voice isolation model: the neural voice isolator (`lightair-isolate`) on a
//! live track. The model runs on the GPU on a worker thread; the audio thread only moves samples
//! through lock-free rings, so it never waits. The output comes a fixed delay after the input
//! (the model's 63 ms, one frame being gathered and 20 ms of headroom for the GPU), and strength
//! mixes it with the dry sound delayed as much. Until the model has loaded, if it can't, or if the
//! worker ever falls behind, the delayed dry sound plays.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{Ctx, NoiseParams, Params, Processor};

/// The model's frame (10 ms at 48 kHz).
const HOP: usize = 480;
/// The delay this processor adds, in samples: the model's, one frame gathered and two of headroom.
pub const DELAY: usize = lightair_isolate::shared::LATENCY + 3 * HOP;
/// Room in the ring to the worker: five seconds, enough for the model to load.
const INBOUND: usize = 5 * 48_000;

pub struct Isolate {
    strength: f32,
    active: bool,
    tx: rtrb::Producer<f32>,
    rx: rtrb::Consumer<f32>,
    stop: Arc<AtomicBool>,
    dry: [Vec<f32>; 2],
    pos: usize,
    /// Outputs that didn't arrive in time: that many are skipped when they do.
    debt: usize,
    /// The worker stopped taking samples: the delayed dry sound from now on.
    broken: bool,
}

impl Isolate {
    pub fn new(p: NoiseParams, sr: f32) -> Self {
        let active = (sr - 48_000.0).abs() < 1.0; // the model works at 48 kHz
        let (tx, worker_rx) = rtrb::RingBuffer::<f32>::new(INBOUND);
        let (mut worker_tx, rx) = rtrb::RingBuffer::<f32>::new(INBOUND + DELAY);
        // the first outputs: the delay's worth of silence (the dry line starts silent too)
        for _ in 0..DELAY {
            let _ = worker_tx.push(0.0);
        }
        let stop = Arc::new(AtomicBool::new(false));
        if active {
            let stop = stop.clone();
            let _ = std::thread::Builder::new()
                .name("voice isolation".into())
                .spawn(move || work(worker_rx, worker_tx, &stop));
        }
        Self {
            strength: p.strength,
            active,
            tx,
            rx,
            stop,
            dry: [vec![0.0; DELAY], vec![0.0; DELAY]],
            pos: 0,
            debt: 0,
            broken: false,
        }
    }
}

impl Drop for Isolate {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The worker: the stream over whatever has arrived, its output sent back as it's released.
fn work(mut rx: rtrb::Consumer<f32>, mut tx: rtrb::Producer<f32>, stop: &AtomicBool) {
    let mut stream = lightair_isolate::shared::realtime().and_then(|m| m.stream()).ok();
    let mut input = Vec::with_capacity(8 * HOP);
    let mut output = Vec::with_capacity(16 * HOP);
    // samples fed to the stream and released by it: if the stream fails, the ones it still held
    // are sent as silence, so the output stays in step with the input
    let (mut fed, mut released) = (0usize, 0usize);
    while !stop.load(Ordering::Relaxed) {
        let n = rx.slots();
        if n == 0 {
            std::thread::sleep(std::time::Duration::from_millis(1));
            continue;
        }
        input.clear();
        if let Ok(chunk) = rx.read_chunk(n) {
            let (a, b) = chunk.as_slices();
            input.extend_from_slice(a);
            input.extend_from_slice(b);
            chunk.commit_all();
        }
        output.clear();
        match stream.as_mut() {
            Some(s) => match s.push(&input, &mut output) {
                Ok(()) => {
                    fed += input.len();
                    released += output.len();
                }
                Err(_) => {
                    stream = None;
                    output.resize(output.len() + (fed - released), 0.0);
                    output.extend_from_slice(&input);
                }
            },
            // no model: the input as it is (in step with what the stream would give)
            None => output.extend_from_slice(&input),
        }
        for &v in &output {
            if tx.push(v).is_err() {
                break;
            }
        }
    }
}

impl Processor for Isolate {
    fn kind(&self) -> &'static str {
        "audio.noise"
    }
    fn identity(&self) -> usize {
        // a different processor from the light model's: switching models makes a new one
        1
    }
    fn latency(&self) -> usize {
        if self.active { DELAY } else { 0 }
    }
    fn set(&mut self, params: &Params) {
        if let Params::Noise(p) = params {
            self.strength = p.strength;
        }
    }
    fn process(&mut self, l: &mut [f32], r: &mut [f32], _: &Ctx) {
        if !self.active {
            return;
        }
        let wet_share = self.strength.clamp(0.0, 1.0);
        for i in 0..l.len() {
            if !self.broken && self.tx.push(0.5 * (l[i] + r[i])).is_err() {
                self.broken = true;
            }
            // this sample's output is the next one after those owed; owed ones are dropped as they
            // come, and while any are still owed this one is missing too
            while self.debt > 0 && self.rx.pop().is_ok() {
                self.debt -= 1;
            }
            let wet = if self.broken {
                None
            } else if self.debt > 0 {
                self.debt += 1;
                None
            } else {
                match self.rx.pop() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        self.debt += 1;
                        None
                    }
                }
            };
            let (dl, dr) = (self.dry[0][self.pos], self.dry[1][self.pos]);
            self.dry[0][self.pos] = l[i];
            self.dry[1][self.pos] = r[i];
            self.pos = (self.pos + 1) % DELAY;
            match wet {
                Some(w) => {
                    l[i] = w * wet_share + dl * (1.0 - wet_share);
                    r[i] = w * wet_share + dr * (1.0 - wet_share);
                }
                None => {
                    l[i] = dl;
                    r[i] = dr;
                }
            }
        }
    }
}
