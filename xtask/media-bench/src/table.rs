//! Rows, their Markdown table and the results file.

use serde_json::{Value, json};

use crate::proc::Meas;

#[derive(Debug, Clone)]
pub enum Cell {
    Meas(Meas),
    Text(String),
}

/// A duration in ms as "1.23 s", "45.6 ms" or "78 us".
fn dur(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else if ms >= 10.0 {
        format!("{ms:.0} ms")
    } else if ms >= 1.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{:.0} us", ms * 1000.0)
    }
}

impl Cell {
    pub fn text(&self) -> String {
        match self {
            Cell::Text(t) => t.clone(),
            Cell::Meas(m) => {
                let mut s =
                    format!("{}, cpu {} ({:.0}%), {:.0} MB", dur(m.wall_ms), dur(m.cpu_ms), m.cpu_pct(), m.rss_mb);
                let mut note = m.note.as_str();
                if let (Some(r), true) = (m.rate(), note.starts_with("fps")) {
                    s.push_str(&format!(", {r:.0} fps"));
                    note = note.trim_start_matches("fps").trim_start_matches("; ");
                }
                if !note.is_empty() {
                    s.push_str(&format!(" ({note})"));
                }
                s
            }
        }
    }

    pub fn meas(&self) -> Option<&Meas> {
        match self {
            Cell::Meas(m) => Some(m),
            _ => None,
        }
    }

    fn json(&self) -> Value {
        match self {
            Cell::Meas(m) => m.to_json(),
            Cell::Text(t) => json!({ "text": t }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verdict {
    Pass,
    Fail,
    /// The Lightair side doesn't exist yet.
    Pending,
    /// Informational: no target to judge by.
    Info,
}

impl Verdict {
    fn name(self) -> &'static str {
        match self {
            Verdict::Pass => "pass",
            Verdict::Fail => "FAIL",
            Verdict::Pending => "pending",
            Verdict::Info => "n/a",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Row {
    pub id: &'static str,
    pub path: String,
    pub file: String,
    pub lightair: Cell,
    pub best: Cell,
    pub today: Cell,
    pub ratio: String,
    pub target: String,
    pub verdict: Verdict,
}

impl Row {
    pub fn new(id: &'static str, path: &str, file: &str, target: &str) -> Row {
        Row {
            id,
            path: path.into(),
            file: file.into(),
            lightair: Cell::Text("-".into()),
            best: Cell::Text("-".into()),
            today: Cell::Text("-".into()),
            ratio: "-".into(),
            target: target.into(),
            verdict: Verdict::Pending,
        }
    }

    /// Fills the Lightair column from a result; an error becomes "pending".
    pub fn set_lightair(&mut self, r: Result<Meas, String>) {
        self.lightair = match r {
            Ok(m) => Cell::Meas(m),
            Err(e) => Cell::Text(format!("pending: {e}")),
        };
    }

    /// The ratio and the verdict from the Lightair measurement, when there is one: `judge` gets
    /// Lightair's, FFmpeg best's and today's.
    pub fn judge(&mut self, judge: impl Fn(&Meas, &Meas, &Meas) -> bool) {
        let (Some(l), Some(b), Some(t)) = (self.lightair.meas(), self.best.meas(), self.today.meas()) else {
            self.verdict = if self.lightair.meas().is_some() { Verdict::Info } else { Verdict::Pending };
            return;
        };
        self.ratio = format!(
            "wall {:.3}x, cpu {:.3}x of best; wall {:.3}x, cpu {:.3}x of today",
            l.wall_ms / b.wall_ms.max(1e-9),
            l.cpu_ms / b.cpu_ms.max(1e-9),
            l.wall_ms / t.wall_ms.max(1e-9),
            l.cpu_ms / t.cpu_ms.max(1e-9)
        );
        self.verdict = if judge(l, b, t) { Verdict::Pass } else { Verdict::Fail };
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "path": self.path, "file": self.file,
            "lightair": self.lightair.json(), "ffmpeg_best": self.best.json(), "ffmpeg_today": self.today.json(),
            "lightair_text": self.lightair.text(), "ffmpeg_best_text": self.best.text(), "ffmpeg_today_text": self.today.text(),
            "ratio": self.ratio, "target": self.target, "verdict": self.verdict.name(),
        })
    }
}

fn esc(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}

/// The Markdown table for the plan, from results JSON rows.
pub fn markdown(rows: &[Value]) -> String {
    let mut out = String::from(
        "| Path | File | Lightair | FFmpeg best | FFmpeg today | Ratio | Target | Result |\n|---|---|---|---|---|---|---|---|\n",
    );
    for r in rows {
        let g = |k: &str| esc(r[k].as_str().unwrap_or(""));
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |\n",
            g("path"),
            g("file"),
            g("lightair_text"),
            g("ffmpeg_best_text"),
            g("ffmpeg_today_text"),
            g("ratio"),
            g("target"),
            g("verdict")
        ));
    }
    out
}

/// Today's date, `YYYY-MM-DD`, local time.
#[cfg(not(windows))]
pub fn today() -> String {
    let out = std::process::Command::new("date").arg("+%F").output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

/// Today's date, `YYYY-MM-DD`, local time.
#[cfg(windows)]
pub fn today() -> String {
    // SAFETY: no arguments; it returns the local time by value
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
}
