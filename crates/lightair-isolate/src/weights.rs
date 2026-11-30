//! A checkpoint file: safetensors (float32 tensors), its architecture in the header's metadata.

use std::collections::HashMap;
use std::path::Path;

use serde::Deserialize;

use crate::Error;

/// The architecture a checkpoint declares. Only what this crate implements is accepted.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub width: usize,
    pub num_heads: usize,
    pub n_fft: usize,
    pub hop_length: usize,
    pub sample_rate: u32,
    pub band_plan: Vec<(f64, f64)>,
    pub block_types: Vec<String>,
    pub correction_bound: f32,
    pub chunk_seconds: f64,
    pub overlap_seconds: f64,
    #[serde(default)]
    pub causal: bool,
    #[serde(default)]
    pub lookahead_frames_choices: Vec<usize>,
    #[serde(default)]
    pub attention_window_frames: usize,
    #[serde(default = "sixteen")]
    pub mamba_state: usize,
    #[serde(default = "four")]
    pub mamba_conv: usize,
    #[serde(default = "two")]
    pub mamba_expand: usize,
    #[serde(default)]
    pub exclusive_axes: Option<String>,
    #[serde(default)]
    pub exclusive_self_attention: Option<bool>,
    #[serde(default)]
    pub dual_mode: bool,
    #[serde(default)]
    pub mode_film: bool,
}

fn sixteen() -> usize {
    16
}
fn four() -> usize {
    4
}
fn two() -> usize {
    2
}

impl Config {
    fn check(&self) -> Result<(), Error> {
        let ok = self.width == 512
            && self.num_heads == 8
            && self.n_fft == 2048
            && self.hop_length == 480
            && self.sample_rate == 48_000
            && self.mamba_state == 16
            && self.mamba_conv == 4
            && self.mamba_expand == 2
            && !self.dual_mode
            && !self.mode_film
            && self.exclusive_self_attention != Some(false)
            && self.exclusive_axes.as_deref().unwrap_or("time") == "time"
            && self.block_types.iter().all(|b| b == "transformer" || b == "mamba");
        if ok { Ok(()) } else { Err(Error::Model(format!("an architecture this build doesn't run: {self:?}"))) }
    }

    /// Bin ranges `[start, end)` of the bands, covering every bin once.
    pub fn band_edges(&self) -> Vec<(usize, usize)> {
        let bins = self.n_fft / 2 + 1;
        let hz_per_bin = self.sample_rate as f64 / self.n_fft as f64;
        let mut edges = Vec::new();
        let mut start = 0;
        for &(width_hz, upto_hz) in &self.band_plan {
            let width = ((width_hz / hz_per_bin).round_ties_even() as usize).max(1);
            let upto = ((upto_hz / hz_per_bin).round_ties_even() as usize).min(bins);
            while start < upto {
                let end = (start + width).min(upto);
                edges.push((start, end));
                start = end;
            }
        }
        if start < bins {
            edges.push((start, bins));
        }
        edges
    }
}

pub(crate) struct Tensor {
    pub shape: Vec<usize>,
    pub data: Vec<f32>,
}

pub(crate) struct Checkpoint {
    pub config: Config,
    tensors: HashMap<String, Tensor>,
}

#[derive(Deserialize)]
struct Entry {
    dtype: String,
    shape: Vec<usize>,
    data_offsets: (usize, usize),
}

impl Checkpoint {
    pub(crate) fn open(path: &Path) -> Result<Checkpoint, Error> {
        let bytes = std::fs::read(path).map_err(|e| Error::Model(format!("{}: {e}", path.display())))?;
        let bad = |why: &str| Error::Model(format!("{}: {why}", path.display()));
        if bytes.len() < 8 {
            return Err(bad("too short"));
        }
        let n = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
        let header = bytes.get(8..8 + n).ok_or_else(|| bad("header past the end"))?;
        let mut header: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(header).map_err(|e| bad(&format!("header: {e}")))?;
        let meta = header.remove("__metadata__").ok_or_else(|| bad("no metadata"))?;
        let config =
            meta.get("config").and_then(|c| c.as_str()).ok_or_else(|| bad("no architecture in the metadata"))?;
        let config: Config = serde_json::from_str(config).map_err(|e| bad(&format!("architecture: {e}")))?;
        config.check()?;
        let data = &bytes[8 + n..];
        let mut tensors = HashMap::new();
        for (name, v) in header {
            let e: Entry = serde_json::from_value(v).map_err(|e| bad(&format!("{name}: {e}")))?;
            if e.dtype != "F32" {
                return Err(bad(&format!("{name} is {}, not F32", e.dtype)));
            }
            let raw =
                data.get(e.data_offsets.0..e.data_offsets.1).ok_or_else(|| bad(&format!("{name} past the end")))?;
            let values: Vec<f32> = raw.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
            if values.len() != e.shape.iter().product::<usize>() {
                return Err(bad(&format!("{name}'s size doesn't match its shape")));
            }
            tensors.insert(name, Tensor { shape: e.shape, data: values });
        }
        Ok(Checkpoint { config, tensors })
    }

    pub(crate) fn get(&self, name: &str) -> Result<&Tensor, Error> {
        self.tensors.get(name).ok_or_else(|| Error::Model(format!("the checkpoint has no {name}")))
    }

    pub(crate) fn has(&self, name: &str) -> bool {
        self.tensors.contains_key(name)
    }
}
