//! Development aid: times one multiply kernel on given sizes and checks a sample of its output.

use crate::Error;
use crate::gpu::Gpu;
use crate::net::GemmP;

/// (milliseconds per multiply, largest relative error on 256 sampled entries) of `kernel` over
/// [m, k] x [k, n] float32, `iters` runs in one pass.
#[doc(hidden)]
pub fn bench_gemm(kernel: &'static str, m: usize, n: usize, k: usize, iters: usize) -> Result<(f64, f64), Error> {
    let gpu = Gpu::new()?;
    let mut seed = 12345u64;
    let mut rnd = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 33) as f32 / (1u64 << 31) as f32) - 0.5
    };
    let a: Vec<f32> = (0..m * k).map(|_| rnd()).collect();
    let b: Vec<f32> = (0..k * n).map(|_| rnd()).collect();
    let (ab, bb, cb) = (gpu.upload(&a)?, gpu.upload(&b)?, gpu.buffer(m * n * 4)?);
    let p = GemmP {
        m: m as u32,
        n: n as u32,
        k: k as u32,
        lda: k as u32,
        ldb: n as u32,
        ldc: n as u32,
        alpha: 1.0,
        ..GemmP::default()
    };
    let (groups, threads) = match kernel {
        "gemm_tile_f" => ([n.div_ceil(64), m.div_ceil(64), 1], 256),
        "gemm_pipe_f" => ([n.div_ceil(64), m.div_ceil(64), 1], 128),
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
        let want: f64 = (0..k).map(|x| a[i * k + x] as f64 * b[x * n + j] as f64).sum();
        worst = worst.max((c[i * n + j] as f64 - want).abs() / want.abs().max(1e-3));
    }
    Ok((ms, worst))
}
