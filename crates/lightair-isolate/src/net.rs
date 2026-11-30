//! The network on the GPU: its weights in the kernels' layouts, the scratch it works in, and the
//! dispatches of each layer. Shared by the realtime stream and the offline renderer.

use crate::Error;
use crate::gpu::{Buf, Gpu, Pass};
use crate::weights::{Checkpoint, Config};

pub(crate) const WIDTH: usize = 512;
pub(crate) const HEADS: usize = 8;
pub(crate) const INNER: usize = 1024;
pub(crate) const DT_RANK: usize = 32;
pub(crate) const DBC: usize = DT_RANK + 32;
const LN_EPS: f32 = 1e-5;

/// A linear layer, its weight stored [in, out] (the transpose of the checkpoint's).
pub(crate) struct Lin {
    w: Buf,
    b: Option<Buf>,
    k: usize,
    n: usize,
}

pub(crate) struct Ln {
    w: Buf,
    b: Buf,
}

pub(crate) struct MambaW {
    in_w: Lin,
    conv_w: Buf, // [4, C]
    conv_b: Buf,
    x_w: Lin,
    dt_w: Buf, // [C, 32]: the step's projection, applied inside the scan
    dt_b: Buf,
    a: Buf, // [C, 16], negative
    d: Buf,
    out_w: Lin,
}

pub(crate) struct AttnW {
    n1: Ln,
    qkv: Lin,
    proj: Lin,
    n2: Ln,
    f1: Lin,
    f2: Lin,
    bn1: Ln,
    b_in: Lin,
    b_out: Lin,
    bn2: Ln,
    b1: Lin,
    b2: Lin,
}

pub(crate) struct MambaBlockW {
    t: MambaW,
    tb: Option<MambaW>,
    t_out: Lin,
    t_norm: Ln,
    ff: MambaW,
    fb: MambaW,
    f_out: Lin,
    f_norm: Ln,
}

pub(crate) enum Block {
    Attn(Box<AttnW>),
    Mamba(Box<MambaBlockW>),
}

/// The per-band encoders and heads, packed to the widest band so each is one batched multiply.
pub(crate) struct Bands {
    pub(crate) n: usize,
    pub(crate) inputs: usize,
    pub(crate) outputs: usize,
    gather: Buf,
    counts: Buf,
    nw: Buf,
    nb: Buf,
    enc_w: Buf,
    enc_b: Buf,
    pre_w: Buf,
    pre_b: Buf,
    h_nw: Buf,
    h_nb: Buf,
    h_w: Buf,
    h_b: Buf,
    o_w: Buf,
    o_b: Buf,
    bin_band: Buf,
    bin_start: Buf,
}

pub(crate) struct Net {
    pub(crate) gpu: Gpu,
    pub(crate) cfg: Config,
    pub(crate) bins: usize,
    pub(crate) bands: Bands,
    blocks: Vec<Block>,
    half: bool,
}

/// Buffers a step works in, sized for `t_max` frames.
pub(crate) struct Scratch {
    pub(crate) f: Buf,
    n: Buf,
    o: Buf,
    h: Buf, // rows x 2048: the attention projections, the feed-forward and Mamba's in-projection
    u: Buf,
    delta: Buf,
    y: Buf,
    dbc: Buf,
    /// Two directions' Mamba outputs side by side [rows, 2 * width], projected together.
    gab: Buf,
    pub(crate) comps: Buf,
    enc_x: Buf,
    dec_h: Buf,
    dec_o: Buf,
    pub(crate) raw: Buf,
}

// ---- parameter blocks, as the kernels read them ----

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct GemmP {
    pub(crate) m: u32,
    pub(crate) n: u32,
    pub(crate) k: u32,
    pub(crate) lda: u32,
    pub(crate) ldb: u32,
    pub(crate) ldc: u32,
    pub(crate) ldr: u32,
    pub(crate) sa: u32,
    pub(crate) sb: u32,
    pub(crate) sc: u32,
    pub(crate) sr: u32,
    pub(crate) sbias: u32,
    pub(crate) act: u32,
    pub(crate) has_bias: u32,
    pub(crate) has_res: u32,
    pub(crate) trans_b: u32,
    pub(crate) alpha: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct LnP {
    rows: u32,
    d: u32,
    ldx: u32,
    ldy: u32,
    eps: f32,
    has_pre: u32,
    has_affine: u32,
    group_rows: u32,
    accumulate: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SeqP {
    s: u32,
    l: u32,
    seq_stride: u32,
    elem_stride: u32,
    reverse: u32,
    c: u32,
    ld_in: u32,
    carry: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ScanP {
    s: u32,
    l: u32,
    seq_stride: u32,
    elem_stride: u32,
    reverse: u32,
    c: u32,
    ld_dbc: u32,
    ld_z: u32,
    carry: u32,
    dt_rank: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RopeP {
    pub(crate) t: u32,
    pub(crate) heads: u32,
    pub(crate) r: u32,
    pub(crate) kv_f32: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct AttnP {
    pub(crate) t: u32,
    pub(crate) r: u32,
    pub(crate) window: u32,
    pub(crate) heads: u32,
    pub(crate) scale: f32,
    pub(crate) kv_f32: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct FlashP {
    pub(crate) t: u32,
    pub(crate) heads: u32,
    pub(crate) scale: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BandP {
    t: u32,
    bands: u32,
    heads: u32,
    scale: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EncP {
    t: u32,
    inputs: u32,
    eps: f32,
}

pub(crate) const ACT_NONE: u32 = 0;
pub(crate) const ACT_GELU: u32 = 1;

/// One multiply: C = R + act(alpha * A·B + bias), batched.
pub(crate) struct Mm<'a> {
    pub a: (&'a Buf, usize),
    pub lda: usize,
    pub b: (&'a Buf, usize),
    pub ldb: usize,
    pub half_b: bool,
    pub trans_b: bool,
    pub c: (&'a Buf, usize),
    pub ldc: usize,
    pub bias: Option<(&'a Buf, usize)>,
    pub res: Option<(&'a Buf, usize, usize)>,
    pub m: usize,
    pub n: usize,
    pub k: usize,
    pub act: u32,
    pub alpha: f32,
    pub batch: usize,
    pub sa: usize,
    pub sb: usize,
    pub sc: usize,
    pub sr: usize,
    pub sbias: usize,
}

pub(crate) fn mm(pass: &Pass, x: &Mm) {
    let p = GemmP {
        m: x.m as u32,
        n: x.n as u32,
        k: x.k as u32,
        lda: x.lda as u32,
        ldb: x.ldb as u32,
        ldc: x.ldc as u32,
        ldr: x.res.map_or(0, |r| r.2) as u32,
        sa: x.sa as u32,
        sb: x.sb as u32,
        sc: x.sc as u32,
        sr: x.sr as u32,
        sbias: x.sbias as u32,
        act: x.act,
        has_bias: x.bias.is_some() as u32,
        has_res: x.res.is_some() as u32,
        trans_b: x.trans_b as u32,
        alpha: x.alpha,
    };
    let (bias, bias_off) = x.bias.unwrap_or(x.c);
    let (res, res_off) = x.res.map_or(x.c, |r| (r.0, r.1));
    // Few rows (a stream's frames, aligned shapes): K split between simdgroups so each weight is
    // read once and the GPU still has work for every core. Many rows (a recording): 64 x 64 tiles.
    let (name, groups, threads): (&'static str, [usize; 3], usize) =
        if !x.trans_b && x.k.is_multiple_of(8) && x.n.is_multiple_of(16) && x.m <= 192 {
            // (rows per threadgroup, the K split's simdgroups, kernel)
            let (mf, sk, name) = match (x.m <= 8, x.half_b) {
                (true, true) => (1, 8, "gemm_sk_h1"),
                (true, false) => (1, 8, "gemm_sk_f1"),
                (false, true) => (3, 16, "gemm_sk_h3"),
                (false, false) => (6, 8, "gemm_sk_f6"),
            };
            (name, [x.n / 16, x.m.div_ceil(8 * mf), x.batch], sk * 32)
        } else {
            // half weights are panelled for the few-row kernel only (the live model)
            assert!(!x.half_b, "half-precision weights need few rows and aligned shapes");
            if !x.trans_b
                && x.k.is_multiple_of(16)
                && x.n.is_multiple_of(64)
                && x.lda.is_multiple_of(4)
                && x.a.1.is_multiple_of(16)
            {
                ("gemm_pipe_f", [x.n / 64, x.m.div_ceil(64), x.batch], 128)
            } else {
                ("gemm_tile_f", [x.n.div_ceil(64), x.m.div_ceil(64), x.batch], 256)
            }
        };
    pass.kernel(name)
        .buf(0, x.a.0, x.a.1)
        .buf(1, x.b.0, x.b.1)
        .buf(2, x.c.0, x.c.1)
        .buf(3, bias, bias_off)
        .buf(4, res, res_off)
        .val(5, &p)
        .groups(groups, [threads, 1, 1]);
}

// ---- loading ----

fn transpose(data: &[f32], rows: usize, cols: usize) -> Vec<f32> {
    let mut out = vec![0f32; data.len()];
    for r in 0..rows {
        for c in 0..cols {
            out[c * rows + r] = data[r * cols + c];
        }
    }
    out
}

/// Weights as the multiplies read them: float32 [K, N] row-major; or, in half precision (the live
/// model, whose multiplies have few rows), in 16-column panels [N / 16][K][16], so a simdgroup's
/// eight rows of a panel are one contiguous run. `data` holds one or more [k, n] matrices.
fn upload_w(gpu: &Gpu, data: &[f32], half: bool, k: usize, n: usize) -> Result<Buf, Error> {
    if !half {
        return gpu.upload(data);
    }
    let mut out = vec![0u16; data.len()];
    for (m, src) in data.chunks_exact(k * n).enumerate() {
        let dst = &mut out[m * k * n..(m + 1) * k * n];
        for row in 0..k {
            for col in 0..n {
                dst[((col / 16) * k + row) * 16 + col % 16] = half::f16::from_f32(src[row * n + col]).to_bits();
            }
        }
    }
    gpu.upload(&out)
}

struct Loader<'a> {
    gpu: &'a Gpu,
    ck: &'a Checkpoint,
    half: bool,
}

impl Loader<'_> {
    fn raw(&self, name: &str) -> Result<Buf, Error> {
        self.gpu.upload(&self.ck.get(name)?.data)
    }

    /// A torch Linear: weight [out, in], optional bias.
    fn lin(&self, weight: &str, bias: Option<&str>) -> Result<Lin, Error> {
        let t = self.ck.get(weight)?;
        let (n, k) = (t.shape[0], t.shape[1]);
        let w = upload_w(self.gpu, &transpose(&t.data, n, k), self.half, k, n)?;
        let b = match bias {
            Some(b) => Some(self.raw(b)?),
            None => None,
        };
        Ok(Lin { w, b, k, n })
    }

    fn ln(&self, prefix: &str) -> Result<Ln, Error> {
        Ok(Ln { w: self.raw(&format!("{prefix}.weight"))?, b: self.raw(&format!("{prefix}.bias"))? })
    }

    fn mamba(&self, p: &str) -> Result<MambaW, Error> {
        let conv = self.ck.get(&format!("{p}conv1d.weight"))?; // [C, 1, 4]
        let c = conv.shape[0];
        let mut conv_w = vec![0f32; 4 * c];
        for ch in 0..c {
            for k in 0..4 {
                conv_w[k * c + ch] = conv.data[ch * 4 + k];
            }
        }
        let a: Vec<f32> = self.ck.get(&format!("{p}A_log"))?.data.iter().map(|v| -v.exp()).collect();
        Ok(MambaW {
            in_w: self.lin(&format!("{p}in_proj.weight"), None)?,
            conv_w: self.gpu.upload(&conv_w)?,
            conv_b: self.raw(&format!("{p}conv1d.bias"))?,
            x_w: self.lin(&format!("{p}x_proj.weight"), None)?,
            dt_w: self.raw(&format!("{p}dt_proj.weight"))?,
            dt_b: self.raw(&format!("{p}dt_proj.bias"))?,
            a: self.gpu.upload(&a)?,
            d: self.raw(&format!("{p}D"))?,
            out_w: self.lin(&format!("{p}out_proj.weight"), None)?,
        })
    }
}

impl Net {
    /// The network of `ck` on `gpu`: weights in half precision when `half`; `lookahead` picks the
    /// streaming position of a checkpoint that has several.
    pub(crate) fn load(gpu: Gpu, ck: &Checkpoint, half: bool, lookahead: usize) -> Result<Net, Error> {
        let cfg = ck.config.clone();
        let l = Loader { gpu: &gpu, ck, half };
        let mut blocks = Vec::new();
        for (i, kind) in cfg.block_types.iter().enumerate() {
            let p = format!("blocks.{i}.");
            if kind == "transformer" {
                let t = format!("{p}time_transformer.");
                let b = format!("{p}band_transformer.");
                blocks.push(Block::Attn(Box::new(AttnW {
                    n1: l.ln(&format!("{t}norm1"))?,
                    qkv: l.lin(&format!("{t}attn.qkv.weight"), Some(&format!("{t}attn.qkv.bias")))?,
                    proj: l.lin(&format!("{t}attn.proj.weight"), Some(&format!("{t}attn.proj.bias")))?,
                    n2: l.ln(&format!("{t}norm2"))?,
                    f1: l.lin(&format!("{t}ffn.0.weight"), Some(&format!("{t}ffn.0.bias")))?,
                    f2: l.lin(&format!("{t}ffn.3.weight"), Some(&format!("{t}ffn.3.bias")))?,
                    bn1: l.ln(&format!("{b}norm1"))?,
                    b_in: l
                        .lin(&format!("{b}self_attn.in_proj_weight"), Some(&format!("{b}self_attn.in_proj_bias")))?,
                    b_out: l
                        .lin(&format!("{b}self_attn.out_proj.weight"), Some(&format!("{b}self_attn.out_proj.bias")))?,
                    bn2: l.ln(&format!("{b}norm2"))?,
                    b1: l.lin(&format!("{b}linear1.weight"), Some(&format!("{b}linear1.bias")))?,
                    b2: l.lin(&format!("{b}linear2.weight"), Some(&format!("{b}linear2.bias")))?,
                })));
            } else {
                let tm = format!("{p}time_mamba.");
                let fm = format!("{p}freq_mamba.");
                let backward = format!("{tm}backward_blocks.");
                blocks.push(Block::Mamba(Box::new(MambaBlockW {
                    t: l.mamba(&format!("{tm}forward_blocks."))?,
                    tb: if ck.has(&format!("{backward}A_log")) { Some(l.mamba(&backward)?) } else { None },
                    t_out: l.lin(&format!("{tm}output_proj.weight"), Some(&format!("{tm}output_proj.bias")))?,
                    t_norm: l.ln(&format!("{tm}norm"))?,
                    ff: l.mamba(&format!("{fm}forward_blocks."))?,
                    fb: l.mamba(&format!("{fm}backward_blocks."))?,
                    f_out: l.lin(&format!("{fm}output_proj.weight"), Some(&format!("{fm}output_proj.bias")))?,
                    f_norm: l.ln(&format!("{fm}norm"))?,
                })));
            }
        }
        let bands = Self::bands(&l, &cfg, lookahead)?;
        let bins = cfg.n_fft / 2 + 1;
        Ok(Net { gpu, cfg, bins, bands, blocks, half })
    }

    fn bands(l: &Loader, cfg: &Config, lookahead: usize) -> Result<Bands, Error> {
        let edges = cfg.band_edges();
        let n = edges.len();
        let widths: Vec<usize> = edges.iter().map(|(s, e)| e - s).collect();
        let max_w = *widths.iter().max().unwrap_or(&1);
        // padded to the multiply's alignment (the padding is zeros)
        let (inputs, outputs) = ((2 * max_w).next_multiple_of(8), (4 * max_w).next_multiple_of(64));
        let bins = cfg.n_fft / 2 + 1;
        let mut gather = vec![(2 * bins) as i32; n * inputs];
        let mut counts = vec![0f32; n];
        let mut nw = vec![0f32; n * inputs];
        let mut nb = vec![0f32; n * inputs];
        let mut enc_w = vec![0f32; n * inputs * WIDTH];
        let mut enc_b = vec![0f32; n * WIDTH];
        let mut h_nw = vec![0f32; n * WIDTH];
        let mut h_nb = vec![0f32; n * WIDTH];
        let mut h_w = vec![0f32; n * WIDTH * WIDTH];
        let mut h_b = vec![0f32; n * WIDTH];
        let mut o_w = vec![0f32; n * WIDTH * outputs];
        let mut o_b = vec![0f32; n * outputs];
        let mut bin_band = vec![0i32; bins];
        let mut bin_start = vec![0i32; bins];
        let band_emb = l.ck.get("band_embedding")?;
        let look: Option<Vec<f32>> = if cfg.lookahead_frames_choices.is_empty() {
            None
        } else {
            let idx = cfg
                .lookahead_frames_choices
                .iter()
                .position(|&c| c == lookahead)
                .ok_or_else(|| Error::Model(format!("look-ahead {lookahead} isn't one of the trained ones")))?;
            Some(l.ck.get("lookahead_embedding.weight")?.data[idx * WIDTH..(idx + 1) * WIDTH].to_vec())
        };
        for (k, &(s, e)) in edges.iter().enumerate() {
            let w = e - s;
            for i in 0..2 * w {
                gather[k * inputs + i] = (2 * s + i) as i32;
            }
            counts[k] = (2 * w) as f32;
            let norm_w = &l.ck.get(&format!("encoders.{k}.0.weight"))?.data;
            let norm_b = &l.ck.get(&format!("encoders.{k}.0.bias"))?.data;
            nw[k * inputs..k * inputs + 2 * w].copy_from_slice(norm_w);
            nb[k * inputs..k * inputs + 2 * w].copy_from_slice(norm_b);
            let lw = &l.ck.get(&format!("encoders.{k}.1.weight"))?.data; // [512, 2w]
            for o in 0..WIDTH {
                for i in 0..2 * w {
                    enc_w[(k * inputs + i) * WIDTH + o] = lw[o * 2 * w + i];
                }
            }
            let lb = &l.ck.get(&format!("encoders.{k}.1.bias"))?.data;
            for o in 0..WIDTH {
                enc_b[k * WIDTH + o] = lb[o] + band_emb.data[k * WIDTH + o] + look.as_ref().map_or(0.0, |v| v[o]);
            }
            let h = format!("denoise_decoder.heads.{k}.");
            h_nw[k * WIDTH..(k + 1) * WIDTH].copy_from_slice(&l.ck.get(&format!("{h}0.weight"))?.data);
            h_nb[k * WIDTH..(k + 1) * WIDTH].copy_from_slice(&l.ck.get(&format!("{h}0.bias"))?.data);
            let hw = &l.ck.get(&format!("{h}1.weight"))?.data; // [512, 512]
            for o in 0..WIDTH {
                for i in 0..WIDTH {
                    h_w[(k * WIDTH + i) * WIDTH + o] = hw[o * WIDTH + i];
                }
            }
            h_b[k * WIDTH..(k + 1) * WIDTH].copy_from_slice(&l.ck.get(&format!("{h}1.bias"))?.data);
            let ow = &l.ck.get(&format!("{h}3.weight"))?.data; // [4w, 512]
            for o in 0..4 * w {
                for i in 0..WIDTH {
                    o_w[(k * WIDTH + i) * outputs + o] = ow[o * WIDTH + i];
                }
            }
            o_b[k * outputs..k * outputs + 4 * w].copy_from_slice(&l.ck.get(&format!("{h}3.bias"))?.data);
            for bin in s..e {
                bin_band[bin] = k as i32;
                bin_start[bin] = s as i32;
            }
        }
        // the decoder's conditioning: scale and shift from its controls (1, 0)
        let cw = &l.ck.get("denoise_decoder.condition.weight")?.data; // [1024, 2]
        let cb = &l.ck.get("denoise_decoder.condition.bias")?.data;
        let cond: Vec<f32> = (0..2 * WIDTH).map(|i| cw[i * 2] + cb[i]).collect();
        let pre_w: Vec<f32> = cond[..WIDTH].iter().map(|v| 1.0 + v).collect();
        let pre_b = cond[WIDTH..].to_vec();
        let g = l.gpu;
        Ok(Bands {
            n,
            inputs,
            outputs,
            gather: g.upload(&gather)?,
            counts: g.upload(&counts)?,
            nw: g.upload(&nw)?,
            nb: g.upload(&nb)?,
            enc_w: upload_w(g, &enc_w, l.half, inputs, WIDTH)?,
            enc_b: g.upload(&enc_b)?,
            pre_w: g.upload(&pre_w)?,
            pre_b: g.upload(&pre_b)?,
            h_nw: g.upload(&h_nw)?,
            h_nb: g.upload(&h_nb)?,
            h_w: upload_w(g, &h_w, l.half, WIDTH, WIDTH)?,
            h_b: g.upload(&h_b)?,
            o_w: upload_w(g, &o_w, l.half, WIDTH, outputs)?,
            o_b: g.upload(&o_b)?,
            bin_band: g.upload(&bin_band)?,
            bin_start: g.upload(&bin_start)?,
        })
    }

    pub(crate) fn scratch(&self, t_max: usize) -> Result<Scratch, Error> {
        let g = &self.gpu;
        let rows = self.bands.n * t_max;
        let f = |n: usize| g.zeroed(n * 4);
        Ok(Scratch {
            f: f(rows * WIDTH)?,
            n: f(rows * WIDTH)?,
            o: f(rows * WIDTH)?,
            h: f(rows * 4 * WIDTH)?,
            u: f(rows * INNER)?,
            delta: f(rows * INNER)?,
            y: f(rows * INNER)?,
            dbc: f(rows * DBC)?,
            gab: f(rows * 2 * WIDTH)?,
            comps: f(t_max * (2 * self.bins + 1))?,
            enc_x: f(rows * self.bands.inputs)?,
            dec_h: f(rows * WIDTH)?,
            dec_o: f(rows * self.bands.outputs)?,
            raw: f(t_max * self.bins * 4)?,
        })
    }

    // ---- layers ----

    #[allow(clippy::too_many_arguments)]
    fn lin(
        &self,
        pass: &Pass,
        l: &Lin,
        x: (&Buf, usize),
        ldx: usize,
        out: (&Buf, usize),
        ldo: usize,
        rows: usize,
        act: u32,
        res: Option<(&Buf, usize, usize)>,
    ) {
        self.lin_part(pass, l, 0, l.k, true, x, ldx, out, ldo, rows, act, res);
    }

    /// Rows `[k0, k0 + k)` of a linear layer's [in, out] weight: one half of a projection of two
    /// concatenated inputs.
    #[allow(clippy::too_many_arguments)]
    fn lin_part(
        &self,
        pass: &Pass,
        l: &Lin,
        k0: usize,
        k: usize,
        with_bias: bool,
        x: (&Buf, usize),
        ldx: usize,
        out: (&Buf, usize),
        ldo: usize,
        rows: usize,
        act: u32,
        res: Option<(&Buf, usize, usize)>,
    ) {
        mm(
            pass,
            &Mm {
                a: x,
                lda: ldx,
                b: if self.half { (&l.w, k0 * 16 * 2) } else { (&l.w, k0 * l.n * 4) },
                ldb: if self.half { l.k * 16 } else { l.n },
                half_b: self.half,
                trans_b: false,
                c: out,
                ldc: ldo,
                bias: if with_bias { l.b.as_ref().map(|b| (b, 0)) } else { None },
                res,
                m: rows,
                n: l.n,
                k,
                act,
                alpha: 1.0,
                batch: 1,
                sa: 0,
                sb: 0,
                sc: 0,
                sr: 0,
                sbias: 0,
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn ln(&self, pass: &Pass, x: &Buf, y: &Buf, rows: usize, w: Option<&Ln>, accumulate: bool) {
        let p = LnP {
            rows: rows as u32,
            d: WIDTH as u32,
            ldx: WIDTH as u32,
            ldy: WIDTH as u32,
            eps: LN_EPS,
            has_pre: 0,
            has_affine: w.is_some() as u32,
            group_rows: 0,
            accumulate: accumulate as u32,
        };
        let (wb, bb) = w.map_or((x, x), |l| (&l.w, &l.b));
        pass.kernel("layernorm")
            .buf(0, x, 0)
            .buf(1, y, 0)
            .buf(2, wb, 0)
            .buf(3, bb, 0)
            .buf(4, x, 0)
            .buf(5, x, 0)
            .val(6, &p)
            .groups([rows, 1, 1], [32, 1, 1]);
    }

    /// The band encoders: spectra in `s.comps` ([T, 2*bins+1]) to `s.f` [bands, T, width].
    pub(crate) fn encode(&self, pass: &Pass, s: &Scratch, t: usize) {
        let b = &self.bands;
        let row_len = (2 * self.bins + 1) as u32;
        pass.kernel("encode_norm")
            .buf(0, &s.comps, 0)
            .buf(1, &b.gather, 0)
            .buf(2, &b.counts, 0)
            .buf(3, &b.nw, 0)
            .buf(4, &b.nb, 0)
            .buf(5, &s.enc_x, 0)
            .val(6, &EncP { t: t as u32, inputs: b.inputs as u32, eps: LN_EPS })
            .val(7, &row_len)
            .groups([t, b.n, 1], [32, 1, 1]);
        mm(
            pass,
            &Mm {
                a: (&s.enc_x, 0),
                lda: b.inputs,
                b: (&b.enc_w, 0),
                ldb: if self.half { b.inputs * 16 } else { WIDTH },
                half_b: self.half,
                trans_b: false,
                c: (&s.f, 0),
                ldc: WIDTH,
                bias: Some((&b.enc_b, 0)),
                res: None,
                m: t,
                n: WIDTH,
                k: b.inputs,
                act: ACT_NONE,
                alpha: 1.0,
                batch: b.n,
                sa: t * b.inputs,
                sb: b.inputs * WIDTH,
                sc: t * WIDTH,
                sr: 0,
                sbias: WIDTH,
            },
        );
    }

    /// The band heads: `s.f` to the decoder's output in `s.raw` [T, bins, 4].
    pub(crate) fn decode(&self, pass: &Pass, s: &Scratch, t: usize) {
        let b = &self.bands;
        let rows = b.n * t;
        let p = LnP {
            rows: rows as u32,
            d: WIDTH as u32,
            ldx: WIDTH as u32,
            ldy: WIDTH as u32,
            eps: LN_EPS,
            has_pre: 1,
            has_affine: 1,
            group_rows: t as u32,
            accumulate: 0,
        };
        pass.kernel("layernorm")
            .buf(0, &s.f, 0)
            .buf(1, &s.n, 0)
            .buf(2, &b.h_nw, 0)
            .buf(3, &b.h_nb, 0)
            .buf(4, &b.pre_w, 0)
            .buf(5, &b.pre_b, 0)
            .val(6, &p)
            .groups([rows, 1, 1], [32, 1, 1]);
        let batched = |a: &Buf, w: &Buf, c: &Buf, bias: &Buf, n: usize, k: usize, act: u32| {
            mm(
                pass,
                &Mm {
                    a: (a, 0),
                    lda: k,
                    b: (w, 0),
                    ldb: if self.half { k * 16 } else { n },
                    half_b: self.half,
                    trans_b: false,
                    c: (c, 0),
                    ldc: n,
                    bias: Some((bias, 0)),
                    res: None,
                    m: t,
                    n,
                    k,
                    act,
                    alpha: 1.0,
                    batch: b.n,
                    sa: t * k,
                    sb: k * n,
                    sc: t * n,
                    sr: 0,
                    sbias: n,
                },
            )
        };
        batched(&s.n, &b.h_w, &s.dec_h, &b.h_b, WIDTH, WIDTH, ACT_GELU);
        batched(&s.dec_h, &b.o_w, &s.dec_o, &b.o_b, b.outputs, WIDTH, ACT_NONE);
        let dims = [t as u32, self.bins as u32, b.outputs as u32, 0];
        pass.kernel("decode_gather")
            .buf(0, &s.dec_o, 0)
            .buf(1, &b.bin_band, 0)
            .buf(2, &b.bin_start, 0)
            .buf(3, &s.raw, 0)
            .val(4, &dims)
            .groups([(self.bins * 4).div_ceil(64), t, 1], [64, 1, 1]);
    }

    /// The blocks, in order. `time_attn` runs each attention block's attention along time (it
    /// differs between the stream and the offline renderer), writing its output to `s.o`;
    /// `carry` gives the causal time Mamba's state per Mamba block (the stream's).
    pub(crate) fn blocks(
        &self,
        pass: &Pass,
        s: &Scratch,
        t: usize,
        mut time_attn: impl FnMut(&Pass, usize),
        carry: Option<&[(Buf, Buf)]>,
    ) {
        let rows = self.bands.n * t;
        let (mut ai, mut mi) = (0, 0);
        for block in &self.blocks {
            match block {
                Block::Attn(w) => {
                    self.norm_lin(pass, s, &w.n1, &w.qkv, (&s.h, 0), 3 * WIDTH, rows, ACT_NONE);
                    time_attn(pass, ai);
                    ai += 1;
                    self.lin(pass, &w.proj, (&s.o, 0), WIDTH, (&s.f, 0), WIDTH, rows, ACT_NONE, Some((&s.f, 0, WIDTH)));
                    self.ffn(pass, s, rows, &w.n2, &w.f1, &w.f2);
                    // across bands
                    self.norm_lin(pass, s, &w.bn1, &w.b_in, (&s.h, 0), 3 * WIDTH, rows, ACT_NONE);
                    let bp = BandP { t: t as u32, bands: self.bands.n as u32, heads: HEADS as u32, scale: 0.125 };
                    pass.kernel("band_attn")
                        .buf(0, &s.h, 0)
                        .buf(1, &s.o, 0)
                        .val(2, &bp)
                        .groups([self.bands.n, t, HEADS], [32, 1, 1]);
                    self.lin(
                        pass,
                        &w.b_out,
                        (&s.o, 0),
                        WIDTH,
                        (&s.f, 0),
                        WIDTH,
                        rows,
                        ACT_NONE,
                        Some((&s.f, 0, WIDTH)),
                    );
                    self.ffn(pass, s, rows, &w.bn2, &w.b1, &w.b2);
                }
                Block::Mamba(w) => {
                    let time = SeqView { s: self.bands.n, l: t, seq_stride: t, elem_stride: 1 };
                    match &w.tb {
                        None => {
                            let state = carry.map(|c| &c[mi]);
                            self.mamba(pass, s, &w.t, time, false, state, 0);
                            self.lin(pass, &w.t_out, (&s.gab, 0), 2 * WIDTH, (&s.n, 0), WIDTH, rows, ACT_NONE, None);
                        }
                        Some(tb) => {
                            self.mamba(pass, s, &w.t, time, false, None, 0);
                            self.mamba(pass, s, tb, time, true, None, WIDTH);
                            self.pair_out(pass, s, &w.t_out, rows);
                        }
                    }
                    self.ln(pass, &s.n, &s.f, rows, Some(&w.t_norm), true);
                    let bands = SeqView { s: t, l: self.bands.n, seq_stride: 1, elem_stride: t };
                    self.mamba(pass, s, &w.ff, bands, false, None, 0);
                    self.mamba(pass, s, &w.fb, bands, true, None, WIDTH);
                    self.pair_out(pass, s, &w.f_out, rows);
                    self.ln(pass, &s.n, &s.f, rows, Some(&w.f_norm), true);
                    mi += 1;
                }
            }
        }
    }

    /// n = [forward, backward] · W + bias: both directions' outputs, side by side in `s.gab`,
    /// through the one projection.
    fn pair_out(&self, pass: &Pass, s: &Scratch, l: &Lin, rows: usize) {
        self.lin(pass, l, (&s.gab, 0), 2 * WIDTH, (&s.n, 0), WIDTH, rows, ACT_NONE, None);
    }

    /// out = act(W · norm(f) + bias).
    #[allow(clippy::too_many_arguments)]
    fn norm_lin(
        &self,
        pass: &Pass,
        s: &Scratch,
        norm: &Ln,
        l: &Lin,
        out: (&Buf, usize),
        ldo: usize,
        rows: usize,
        act: u32,
    ) {
        self.ln(pass, &s.f, &s.n, rows, Some(norm), false);
        self.lin(pass, l, (&s.n, 0), WIDTH, out, ldo, rows, act, None);
    }

    /// f += W2 · gelu(W1 · norm(f)).
    fn ffn(&self, pass: &Pass, s: &Scratch, rows: usize, norm: &Ln, w1: &Lin, w2: &Lin) {
        self.norm_lin(pass, s, norm, w1, (&s.h, 0), 4 * WIDTH, rows, ACT_GELU);
        self.lin(pass, w2, (&s.h, 0), 4 * WIDTH, (&s.f, 0), WIDTH, rows, ACT_NONE, Some((&s.f, 0, WIDTH)));
    }

    /// One Mamba over the sequences `seq` of `s.f`: Mamba(f) + f, into `s.gab`'s columns from
    /// `col` (0 for the forward direction, the width for the backward one).
    #[allow(clippy::too_many_arguments)]
    fn mamba(
        &self,
        pass: &Pass,
        s: &Scratch,
        w: &MambaW,
        seq: SeqView,
        reverse: bool,
        carry: Option<&(Buf, Buf)>,
        col: usize,
    ) {
        let rows = seq.s * seq.l;
        self.lin(pass, &w.in_w, (&s.f, 0), WIDTH, (&s.h, 0), 2 * INNER, rows, ACT_NONE, None);
        let sp = SeqP {
            s: seq.s as u32,
            l: seq.l as u32,
            seq_stride: seq.seq_stride as u32,
            elem_stride: seq.elem_stride as u32,
            reverse: reverse as u32,
            c: INNER as u32,
            ld_in: (2 * INNER) as u32,
            carry: carry.is_some() as u32,
        };
        let (tail, state) = carry.map_or((&s.y, &s.y), |c| (&c.0, &c.1));
        pass.kernel("conv_silu")
            .buf(0, &s.h, 0)
            .buf(1, &w.conv_w, 0)
            .buf(2, &w.conv_b, 0)
            .buf(3, tail, 0)
            .buf(4, &s.u, 0)
            .val(5, &sp)
            .groups([INNER / 64, seq.s, 1], [64, 1, 1]);
        self.lin(pass, &w.x_w, (&s.u, 0), INNER, (&s.dbc, 0), DBC, rows, ACT_NONE, None);
        let scan = ScanP {
            s: sp.s,
            l: sp.l,
            seq_stride: sp.seq_stride,
            elem_stride: sp.elem_stride,
            reverse: sp.reverse,
            c: INNER as u32,
            ld_dbc: DBC as u32,
            ld_z: (2 * INNER) as u32,
            carry: sp.carry,
            dt_rank: DT_RANK as u32,
        };
        pass.kernel("selective_scan")
            .buf(0, &s.u, 0)
            .buf(1, &w.dt_w, 0)
            .buf(2, &s.dbc, 0)
            .buf(3, &s.h, INNER * 4)
            .buf(4, &w.a, 0)
            .buf(5, &w.d, 0)
            .buf(6, state, 0)
            .buf(7, &s.y, 0)
            .val(8, &scan)
            .buf(9, &w.dt_b, 0)
            .groups([INNER / 64, seq.s, 1], [64, 1, 1]);
        self.lin(
            pass,
            &w.out_w,
            (&s.y, 0),
            INNER,
            (&s.gab, col * 4),
            2 * WIDTH,
            rows,
            ACT_NONE,
            Some((&s.f, 0, WIDTH)),
        );
    }

    /// Fresh carried state for each causal Mamba block: (conv tail [bands, 3, C], scan state
    /// [bands, C, 16]).
    pub(crate) fn mamba_states(&self) -> Result<Vec<(Buf, Buf)>, Error> {
        let n = self.bands.n;
        self.blocks
            .iter()
            .filter(|b| matches!(b, Block::Mamba(_)))
            .map(|_| Ok((self.gpu.buffer(n * 3 * INNER * 4)?, self.gpu.buffer(n * INNER * 16 * 4)?)))
            .collect()
    }

    pub(crate) fn attention_blocks(&self) -> usize {
        self.blocks.iter().filter(|b| matches!(b, Block::Attn(_))).count()
    }

    // The scratch's buffers the attention kernels use, by role.
    pub(crate) fn qkv<'a>(&self, s: &'a Scratch) -> &'a Buf {
        &s.h
    }
    pub(crate) fn att_out<'a>(&self, s: &'a Scratch) -> &'a Buf {
        &s.o
    }
    /// Three [bands*heads, T, 64] buffers for queries, keys and values (they reuse Mamba's
    /// scratch, idle during attention).
    pub(crate) fn qkv3<'a>(&self, s: &'a Scratch) -> (&'a Buf, &'a Buf, &'a Buf) {
        (&s.u, &s.delta, &s.y)
    }
}

#[derive(Clone, Copy)]
struct SeqView {
    s: usize,
    l: usize,
    seq_stride: usize,
    elem_stride: usize,
}
