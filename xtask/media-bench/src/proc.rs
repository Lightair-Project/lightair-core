//! Running a program and measuring it: wall time, CPU time (user + system, from the kernel's
//! `wait4` accounting of that one child) and its peak resident memory.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Instant;

pub const FFMPEG: &str = "/opt/homebrew/bin/ffmpeg";
pub const FFPROBE: &str = "/opt/homebrew/bin/ffprobe";

/// One measurement of one run (or the per-operation mean of many).
#[derive(Debug, Clone, Default)]
pub struct Meas {
    pub wall_ms: f64,
    pub cpu_ms: f64,
    pub rss_mb: f64,
    /// Units of work done (frames, samples/1000, files...), when the path counts them.
    pub work: Option<f64>,
    /// What the numbers mean or anything else worth reading.
    pub note: String,
}

impl Meas {
    pub fn cpu_pct(&self) -> f64 {
        if self.wall_ms > 0.0 { 100.0 * self.cpu_ms / self.wall_ms } else { 0.0 }
    }

    pub fn rate(&self) -> Option<f64> {
        self.work.map(|w| w / (self.wall_ms / 1000.0).max(1e-9))
    }

    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "wall_ms": round(self.wall_ms, 3), "cpu_ms": round(self.cpu_ms, 3), "rss_mb": round(self.rss_mb, 1),
            "work": self.work, "note": self.note,
        })
    }
}

pub fn round(v: f64, places: i32) -> f64 {
    let k = 10f64.powi(places);
    (v * k).round() / k
}

/// What a finished child left behind.
pub struct Done {
    pub meas: Meas,
    pub success: bool,
    pub stdout_bytes: u64,
    pub stdout: Vec<u8>,
}

type Feed = Box<dyn FnOnce(&mut dyn Write) + Send>;

#[derive(Default)]
pub struct Options {
    /// Keep stdout (else it's counted and dropped).
    pub keep_stdout: bool,
    /// Written to the child's stdin by a thread, then closed.
    pub feed: Option<Feed>,
}

fn tv_ms(t: libc::timeval) -> f64 {
    t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0
}

/// Runs `cmd`, draining its stdout, and measures it.
pub fn measure(mut cmd: Command, opts: Options) -> anyhow::Result<Done> {
    cmd.stdin(if opts.feed.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let start = Instant::now();
    let mut child = cmd.spawn()?;
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take().unwrap();
    let keep = opts.keep_stdout;
    let reader = std::thread::spawn(move || {
        let mut kept = Vec::new();
        let mut buf = vec![0u8; 1 << 20];
        let mut total = 0u64;
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    total += n as u64;
                    if keep {
                        kept.extend_from_slice(&buf[..n]);
                    }
                }
            }
        }
        (total, kept)
    });
    let feeder = opts.feed.map(|f| {
        let mut stdin = child.stdin.take().unwrap();
        std::thread::spawn(move || {
            f(&mut stdin);
        })
    });
    let mut status = 0i32;
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::wait4(pid, &mut status, 0, &mut ru) };
    let wall = start.elapsed();
    anyhow::ensure!(r == pid, "wait4 failed");
    // the std handle must not wait again
    std::mem::forget(child);
    if let Some(f) = feeder {
        let _ = f.join();
    }
    let (total, kept) = reader.join().unwrap_or((0, Vec::new()));
    let success = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
    Ok(Done {
        meas: Meas {
            wall_ms: wall.as_secs_f64() * 1000.0,
            cpu_ms: tv_ms(ru.ru_utime) + tv_ms(ru.ru_stime),
            // macOS reports bytes
            rss_mb: ru.ru_maxrss as f64 / (1024.0 * 1024.0),
            work: None,
            note: String::new(),
        },
        success,
        stdout_bytes: total,
        stdout: kept,
    })
}

#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
/// This process's CPU time so far (user + system), in ms.
pub fn self_cpu_ms() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    tv_ms(ru.ru_utime) + tv_ms(ru.ru_stime)
}

pub fn ffmpeg(args: &[&str]) -> Command {
    let mut c = Command::new(FFMPEG);
    c.args(["-hide_banner", "-nostdin", "-v", "error"]).args(args);
    c
}

pub fn ffmpeg_owned(args: &[String]) -> Command {
    let mut c = Command::new(FFMPEG);
    c.args(["-hide_banner", "-nostdin", "-v", "error"]).args(args);
    c
}

/// Runs a command to completion and returns its stdout (not measured).
pub fn capture(mut cmd: Command) -> anyhow::Result<Vec<u8>> {
    let out = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output()?;
    anyhow::ensure!(out.status.success(), "{cmd:?} failed");
    Ok(out.stdout)
}

pub fn run_ok(mut cmd: Command) -> anyhow::Result<()> {
    let out = cmd.stdin(Stdio::null()).output()?;
    anyhow::ensure!(out.status.success(), "{cmd:?} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

/// The median of runs by wall time (CPU and memory from that same run).
pub fn median(mut runs: Vec<Meas>) -> Meas {
    runs.sort_by(|a, b| a.wall_ms.total_cmp(&b.wall_ms));
    let mid = runs.len() / 2;
    runs.swap_remove(mid)
}

/// `p`-th percentile (0..1) of a list.
pub fn percentile(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    v[((v.len() - 1) as f64 * p).round() as usize]
}

#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
/// This process's peak resident memory in MB.
pub fn self_rss_mb() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    ru.ru_maxrss as f64 / (1024.0 * 1024.0)
}
