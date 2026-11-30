//! Development aid: times one multiply kernel on given sizes and checks a sample of its output.

use crate::Error;
use crate::gpu::Gpu;
use crate::net::GemmP;

/// (milliseconds per multiply, largest relative error on 256 sampled entries) of `kernel` over
/// [m, k] x [k, n] float32, `iters` runs in one pass.
#[doc(hidden)]
pub fn bench_gemm(kernel: &'static str, m: usize, n: usize, k: usize, iters: usize) -> Result<(f64, f64), Error> {
    let half = kernel.contains("_h");
    let gpu = Gpu::new()?;
    let mut seed = 12345u64;
    let mut rnd = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 33) as f32 / (1u64 << 31) as f32) - 0.5
    };
    let a: Vec<f32> = (0..m * k).map(|_| rnd()).collect();
    let b: Vec<f32> = (0..k * n).map(|_| rnd()).collect();
    let bb = if half {
        // the few-row kernel's 16-column panels
        let mut h = vec![0u16; k * n];
        for row in 0..k {
            for col in 0..n {
                h[((col / 16) * k + row) * 16 + col % 16] = half::f16::from_f32(b[row * n + col]).to_bits();
            }
        }
        gpu.upload(&h)?
    } else {
        gpu.upload(&b)?
    };
    let (ab, cb) = (gpu.upload(&a)?, gpu.buffer(m * n * 4)?);
    let p = GemmP {
        m: m as u32,
        n: n as u32,
        k: k as u32,
        lda: k as u32,
        ldb: if half { (k * 16) as u32 } else { n as u32 },
        ldc: n as u32,
        alpha: 1.0,
        ..GemmP::default()
    };
    let (groups, threads) = match kernel {
        "gemm_tile_f" => ([n.div_ceil(64), m.div_ceil(64), 1], 256),
        "gemm_pipe_f" => ([n.div_ceil(64), m.div_ceil(64), 1], 128),
        "gemm_sk_f6" => ([n / 16, m.div_ceil(48), 1], 256),
        "gemm_sk_h3" => ([n / 16, m.div_ceil(24), 1], 512),
        _ => return Err(Error::Gpu(format!("no grid for {kernel}"))),
    };
    let run = |times: usize| {
        gpu.run(|pass| {
            for _ in 0..times {
                pass.kernel(kernel)
                    .buf(0, &ab, 0)
                    .buf(1, &bb, 0)
                    .buf(2, &cb, 0)
                    .buf(3, &cb, 0)
                    .buf(4, &cb, 0)
                    .val(5, &p)
                    .groups(groups, [threads, 1, 1]);
            }
        })
    };
    run(2)?;
    let t = std::time::Instant::now();
    run(iters)?;
    let ms = t.elapsed().as_secs_f64() * 1000.0 / iters as f64;
    let mut c = vec![0f32; m * n];
    cb.read(0, &mut c);
    let mut worst = 0f64;
    for s in 0..256 {
        let (i, j) = ((s * 7919) % m, (s * 104729) % n);
        let bw = |x: usize| if half { half::f16::from_f32(b[x * n + j]).to_f32() as f64 } else { b[x * n + j] as f64 };
        let want: f64 = (0..k).map(|x| a[i * k + x] as f64 * bw(x)).sum();
        worst = worst.max((c[i * n + j] as f64 - want).abs() / want.abs().max(1e-3));
    }
    Ok((ms, worst))
}

/// Microseconds per dispatch of a tiny kernel (46 rows of layer norm), `iters` in one pass: the
/// fixed cost a dependent chain of dispatches pays per step.
#[doc(hidden)]
pub fn bench_dispatch(iters: usize) -> Result<f64, Error> {
    let gpu = Gpu::new()?;
    let x = gpu.upload(&vec![0.5f32; 46 * 512])?;
    let y = gpu.buffer(46 * 512 * 4)?;
    let p: [u32; 9] = [46, 512, 512, 512, 1e-5f32.to_bits(), 0, 0, 0, 0];
    let run = |n: usize| {
        gpu.run(|pass| {
            let one = || {
                pass.kernel("layernorm")
                    .buf(0, &x, 0)
                    .buf(1, &y, 0)
                    .buf(2, &x, 0)
                    .buf(3, &x, 0)
                    .buf(4, &x, 0)
                    .buf(5, &x, 0)
                    .val(6, &p)
                    .groups([46, 1, 1], [32, 1, 1]);
            };
            (0..n).for_each(|_| one());
        })
    };
    run(10)?;
    let t = std::time::Instant::now();
    run(iters)?;
    Ok(t.elapsed().as_secs_f64() * 1e6 / iters as f64)
}
