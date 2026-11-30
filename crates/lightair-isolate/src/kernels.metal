// The voice isolator's GPU kernels. Activations are float32 rows; the realtime model's weights
// are half, the offline model's float. Activations of a block are laid out [bands, frames, width]
// (row = band * frames + frame), so the across-bands layers read the same rows with a stride.

#include <metal_stdlib>
using namespace metal;

// ---------------------------------------------------------------------------------------------
// Matrix multiply with a fused epilogue: C = R + act(alpha * A·B + bias)
// A [M, K] float (row stride lda), B [K, N] (or [N, K] when trans_b), C [M, N]; a batch index in
// the grid's z picks each operand by its batch stride.

struct GemmP {
    uint M, N, K;
    uint lda, ldb, ldc, ldr;
    uint sa, sb, sc, sr, sbias;
    uint act;       // 0 none, 1 GELU (erf), 2 softplus
    uint has_bias;
    uint has_res;   // add R (which may be C itself)
    uint trans_b;
    float alpha;
};

// erf to within 1.5e-7 (Metal has none): a rational fit times exp(-x^2).
inline float erf_(float x) {
    const float s = sign(x), a = fabs(x);
    const float t = 1.0f / (1.0f + 0.3275911f * a);
    const float y = ((((1.061405429f * t - 1.453152027f) * t + 1.421413741f) * t - 0.284496736f) * t + 0.254829592f) * t;
    return s * (1.0f - y * precise::exp(-a * a));
}
inline float gelu(float x) { return 0.5f * x * (1.0f + erf_(x * 0.70710678118654752f)); }
inline float softplus(float x) { return x > 20.0f ? x : precise::log(1.0f + precise::exp(x)); }

// For many rows (a recording's 37 000): 64 x 64 tiles of C, A and B staged through threadgroup
// memory 16 deep, eight simdgroups each owning a 32 x 16 part. Any shape; B may be transposed.

template <typename WT>
kernel void gemm_tile(device const float* A [[buffer(0)]],
                      device const WT* B [[buffer(1)]],
                      device float* C [[buffer(2)]],
                      device const float* bias [[buffer(3)]],
                      device const float* R [[buffer(4)]],
                      constant GemmP& p [[buffer(5)]],
                      uint3 tg [[threadgroup_position_in_grid]],
                      uint sg [[simdgroup_index_in_threadgroup]],
                      uint lane [[thread_index_in_simdgroup]],
                      uint tid [[thread_index_in_threadgroup]]) {
    constexpr uint BM = 64, BN = 64, BK = 16, AS = BK + 4, BS = BN + 4;
    threadgroup float As[BM * AS];
    threadgroup float Bs[BK * BS];
    const uint b = tg.z;
    A += b * p.sa;
    B += b * p.sb;
    C += b * p.sc;
    R += b * p.sr;
    bias += b * p.sbias;
    const uint m0 = tg.y * BM, n0 = tg.x * BN;
    const uint wm = (sg / 4) * 32, wn = (sg % 4) * 16;
    simdgroup_float8x8 acc[4][2];
    _Pragma("unroll") for (int i = 0; i < 4; ++i) {
        acc[i][0] = simdgroup_float8x8(0.0f);
        acc[i][1] = simdgroup_float8x8(0.0f);
    }
    // 256 threads each stage 4 values of A (a row's 4 consecutive k) and 4 of B
    const uint ar = tid / 4, ac = (tid % 4) * 4;
    const bool row_ok = m0 + ar < p.M;
    device const float* ap = A + min(m0 + ar, p.M - 1) * p.lda;
    const uint br = tid / 16, bc = (tid % 16) * 4;   // B as [K, N]: row k, 4 consecutive n
    const uint tn = tid / 4, tk = (tid % 4) * 4;     // B as [N, K]: row n, 4 consecutive k
    for (uint k0 = 0; k0 < p.K; k0 += BK) {
        threadgroup float* ad = As + ar * AS + ac;
        _Pragma("unroll") for (int e = 0; e < 4; ++e) {
            const uint k = k0 + ac + e;
            ad[e] = (row_ok && k < p.K) ? ap[k] : 0.0f;
        }
        if (p.trans_b) {
            const uint n = n0 + tn;
            _Pragma("unroll") for (int e = 0; e < 4; ++e) {
                const uint k = k0 + tk + e;
                Bs[(tk + e) * BS + tn] = (k < p.K && n < p.N) ? float(B[n * p.ldb + k]) : 0.0f;
            }
        } else {
            const uint k = k0 + br;
            _Pragma("unroll") for (int e = 0; e < 4; ++e) {
                const uint n = n0 + bc + e;
                Bs[br * BS + bc + e] = (k < p.K && n < p.N) ? float(B[k * p.ldb + n]) : 0.0f;
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        _Pragma("unroll") for (uint kk = 0; kk < BK; kk += 8) {
            simdgroup_float8x8 a[4], bf[2];
            _Pragma("unroll") for (int i = 0; i < 4; ++i) {
                simdgroup_load(a[i], As + (wm + i * 8) * AS + kk, AS);
            }
            simdgroup_load(bf[0], Bs + kk * BS + wn, BS);
            simdgroup_load(bf[1], Bs + kk * BS + wn + 8, BS);
            _Pragma("unroll") for (int i = 0; i < 4; ++i) {
                simdgroup_multiply_accumulate(acc[i][0], a[i], bf[0], acc[i][0]);
                simdgroup_multiply_accumulate(acc[i][1], a[i], bf[1], acc[i][1]);
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
    const uint qid = lane / 4;
    const uint sm = (qid & 4) + (lane / 2) % 4;
    const uint sn = (qid & 2) * 2 + (lane % 2) * 2;
    _Pragma("unroll") for (int i = 0; i < 4; ++i) {
        const uint row = m0 + wm + i * 8 + sm;
        if (row >= p.M) {
            continue;
        }
        _Pragma("unroll") for (int j = 0; j < 2; ++j) {
            _Pragma("unroll") for (int e = 0; e < 2; ++e) {
                const uint col = n0 + wn + j * 8 + sn + e;
                if (col >= p.N) {
                    continue;
                }
                float v = p.alpha * acc[i][j].thread_elements()[e];
                if (p.has_bias) {
                    v += bias[col];
                }
                if (p.act == 1) {
                    v = gelu(v);
                } else if (p.act == 2) {
                    v = softplus(v);
                }
                if (p.has_res) {
                    v += R[row * p.ldr + col];
                }
                C[row * p.ldc + col] = v;
            }
        }
    }
}

template [[host_name("gemm_tile_f")]] kernel void gemm_tile<float>(
    device const float*, device const float*, device float*, device const float*, device const float*,
    constant GemmP&, uint3, uint, uint, uint);

// For many rows (K a multiple of BK, N of 32 WN, A's rows 16-byte aligned): simdgroups in a WM x WN grid
// each own a 32 x 32 block of C, kept as per-lane pairs and multiplied 8 x 8 at a time. A and B
// are staged through threadgroup memory BK deep, the next tile's loads issued before this tile's
// multiplies so they land in registers while the simdgroups work.
template <typename WT, int WM, int WN, int BK>
kernel void gemm_pipe(device const float* A [[buffer(0)]],
                      device const WT* B [[buffer(1)]],
                      device float* C [[buffer(2)]],
                      device const float* bias [[buffer(3)]],
                      device const float* R [[buffer(4)]],
                      constant GemmP& p [[buffer(5)]],
                      uint3 tg [[threadgroup_position_in_grid]],
                      uint sg [[simdgroup_index_in_threadgroup]],
                      uint lane [[thread_index_in_simdgroup]],
                      uint tid [[thread_index_in_threadgroup]]) {
    constexpr uint BM = 32 * WM, BN = 32 * WN, NT = 32 * WM * WN;
    constexpr uint AS = BK + 4, BS = BN + 4;
    constexpr uint NA = BM * BK / 4 / NT, NB = BK * BN / 4 / NT;   // vectors of 4 per thread
    threadgroup float As[BM * AS];
    threadgroup float Bs[BK * BS];
    const uint b = tg.z;
    A += b * p.sa;
    B += b * p.sb;
    C += b * p.sc;
    R += b * p.sr;
    bias += b * p.sbias;
    const uint m0 = tg.y * BM, n0 = tg.x * BN;
    const uint wm = (sg / WN) * 32, wn = (sg % WN) * 32;
    const uint qid = lane / 4;
    const uint sm = (qid & 4) + (lane / 2) % 4;
    const uint sn = (qid & 2) * 2 + (lane % 2) * 2;
    // where each thread's vectors come from and go to
    device const float* asrc[NA];
    uint adst[NA];
    _Pragma("unroll") for (uint v = 0; v < NA; ++v) {
        const uint e = tid + v * NT, r = e / (BK / 4), q = (e % (BK / 4)) * 4;
        asrc[v] = A + min(m0 + r, p.M - 1) * p.lda + q;
        adst[v] = r * AS + q;
    }
    // B: a row k and 4 consecutive n per vector
    uint brow[NB], bcol[NB];
    _Pragma("unroll") for (uint v = 0; v < NB; ++v) {
        const uint e = tid + v * NT;
        brow[v] = e / (BN / 4);
        bcol[v] = (e % (BN / 4)) * 4;
    }
    float4 ra[NA], rb[NB];
    auto fetch = [&](uint k0) {
        _Pragma("unroll") for (uint v = 0; v < NA; ++v) {
            ra[v] = *(device const float4*)(asrc[v] + k0);
        }
        _Pragma("unroll") for (uint v = 0; v < NB; ++v) {
            device const WT* src = B + (k0 + brow[v]) * p.ldb + n0 + bcol[v];
            rb[v] = float4(float(src[0]), float(src[1]), float(src[2]), float(src[3]));
        }
    };
    float2 c[4][4];
    _Pragma("unroll") for (int i = 0; i < 4; ++i) {
        _Pragma("unroll") for (int j = 0; j < 4; ++j) {
            c[i][j] = float2(0.0f);
        }
    }
    fetch(0);
    for (uint k0 = 0; k0 < p.K; k0 += BK) {
        _Pragma("unroll") for (uint v = 0; v < NA; ++v) {
            threadgroup float* d = As + adst[v];
            d[0] = ra[v].x;
            d[1] = ra[v].y;
            d[2] = ra[v].z;
            d[3] = ra[v].w;
        }
        _Pragma("unroll") for (uint v = 0; v < NB; ++v) {
            threadgroup float* d = Bs + brow[v] * BS + bcol[v];
            d[0] = rb[v].x;
            d[1] = rb[v].y;
            d[2] = rb[v].z;
            d[3] = rb[v].w;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        if (k0 + BK < p.K) {
            fetch(k0 + BK);
        }
        _Pragma("unroll") for (uint kk = 0; kk < BK; kk += 8) {
            float2 af[4], bf[4];
            _Pragma("unroll") for (int i = 0; i < 4; ++i) {
                af[i] = *(threadgroup const float2*)(As + (wm + i * 8 + sm) * AS + kk + sn);
            }
            _Pragma("unroll") for (int j = 0; j < 4; ++j) {
                const threadgroup float* q = Bs + (kk + sm) * BS + wn + j * 8 + sn;
                bf[j] = float2(q[0], q[1]);
            }
            _Pragma("unroll") for (int i = 0; i < 4; ++i) {
                _Pragma("unroll") for (int j = 0; j < 4; ++j) {
                    simdgroup_float8x8 am, bm, cm;
                    am.thread_elements()[0] = af[i].x;
                    am.thread_elements()[1] = af[i].y;
                    bm.thread_elements()[0] = bf[j].x;
                    bm.thread_elements()[1] = bf[j].y;
                    cm.thread_elements()[0] = c[i][j].x;
                    cm.thread_elements()[1] = c[i][j].y;
                    simdgroup_multiply_accumulate(cm, am, bm, cm);
                    c[i][j] = float2(cm.thread_elements()[0], cm.thread_elements()[1]);
                }
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
    _Pragma("unroll") for (int i = 0; i < 4; ++i) {
        const uint row = m0 + wm + i * 8 + sm;
        if (row >= p.M) {
            continue;
        }
        _Pragma("unroll") for (int j = 0; j < 4; ++j) {
            _Pragma("unroll") for (int e = 0; e < 2; ++e) {
                const uint col = n0 + wn + j * 8 + sn + e;
                if (col >= p.N) {
                    continue;
                }
                float v = p.alpha * (e == 0 ? c[i][j].x : c[i][j].y);
                if (p.has_bias) {
                    v += bias[col];
                }
                if (p.act == 1) {
                    v = gelu(v);
                } else if (p.act == 2) {
                    v = softplus(v);
                }
                if (p.has_res) {
                    v += R[row * p.ldr + col];
                }
                C[row * p.ldc + col] = v;
            }
        }
    }
}

#define GEMM_PIPE(WT, NAME, WM, WN, BK)                                                            \
    template [[host_name(NAME)]] kernel void gemm_pipe<WT, WM, WN, BK>(                            \
        device const float*, device const WT*, device float*, device const float*,                \
        device const float*, constant GemmP&, uint3, uint, uint, uint);
GEMM_PIPE(float, "gemm_pipe_f", 2, 2, 16)

// For few rows (a frame or a few of 46 bands): the same register blocks, the K loop split between
// the 8 simdgroups of a threadgroup, which all work on one (8 MF) x 16 block and add their partial
// sums in threadgroup memory. Every weight is read once and the GPU still has enough simdgroups.

template <typename WT, int MF, bool PANEL, int NF, int SK>
kernel void gemm_sk(device const float* A [[buffer(0)]],
                    device const WT* B [[buffer(1)]],
                    device float* C [[buffer(2)]],
                    device const float* bias [[buffer(3)]],
                    device const float* R [[buffer(4)]],
                    constant GemmP& p [[buffer(5)]],
                    uint3 tg [[threadgroup_position_in_grid]],
                    uint sg [[simdgroup_index_in_threadgroup]],
                    uint lane [[thread_index_in_simdgroup]],
                    uint tid [[thread_index_in_threadgroup]]) {
    threadgroup float part[SK][8 * MF][8 * NF];
    const uint b = tg.z;
    A += b * p.sa;
    B += b * p.sb;
    C += b * p.sc;
    R += b * p.sr;
    bias += b * p.sbias;
    const uint m0 = tg.y * (8 * MF);
    const uint n0 = tg.x * (8 * NF);
    const uint qid = lane / 4;
    const uint sm = (qid & 4) + (lane / 2) % 4;
    const uint sn = (qid & 2) * 2 + (lane % 2) * 2;
    float2 acc[MF][NF];
    _Pragma("unroll") for (int i = 0; i < MF; ++i) {
        _Pragma("unroll") for (int j = 0; j < NF; ++j) {
            acc[i][j] = float2(0.0f);
        }
    }
    device const float* arow[MF];
    for (int i = 0; i < MF; ++i) {
        arow[i] = A + min(m0 + i * 8 + sm, p.M - 1) * p.lda + sn;
    }
    // PANEL: B in 16-column panels [N / 16][K][16] (ldb = K * 16), a step's 8 rows contiguous
    device const WT* brow = PANEL ? B + (n0 / 16) * p.ldb + n0 % 16 + sm * 16 + sn : B + sm * p.ldb + n0 + sn;
    const uint bstep = PANEL ? 16 : p.ldb;
    for (uint k = sg * 8; k < p.K; k += SK * 8) {
        float2 a[MF], bf[NF];
        _Pragma("unroll") for (int i = 0; i < MF; ++i) {
            a[i] = *(device const float2*)(arow[i] + k);
        }
        device const WT* bp = brow + k * bstep;
        _Pragma("unroll") for (int j = 0; j < NF; ++j) {
            // a panel is 16 columns: blocks 2q and 2q + 1 share panel q
            const vec<WT, 2> w = *(device const vec<WT, 2>*)(bp + (PANEL ? (j / 2) * p.ldb + (j % 2) * 8 : j * 8));
            bf[j] = float2(w.x, w.y);
        }
        _Pragma("unroll") for (int i = 0; i < MF; ++i) {
            _Pragma("unroll") for (int j = 0; j < NF; ++j) {
                simdgroup_float8x8 am, bm, cm;
                am.thread_elements()[0] = a[i].x;
                am.thread_elements()[1] = a[i].y;
                bm.thread_elements()[0] = bf[j].x;
                bm.thread_elements()[1] = bf[j].y;
                cm.thread_elements()[0] = acc[i][j].x;
                cm.thread_elements()[1] = acc[i][j].y;
                simdgroup_multiply_accumulate(cm, am, bm, cm);
                acc[i][j] = float2(cm.thread_elements()[0], cm.thread_elements()[1]);
            }
        }
    }
    _Pragma("unroll") for (int i = 0; i < MF; ++i) {
        _Pragma("unroll") for (int j = 0; j < NF; ++j) {
            *(threadgroup float2*)&part[sg][i * 8 + sm][j * 8 + sn] = acc[i][j];
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    for (uint e = tid; e < 8 * MF * 8 * NF; e += SK * 32) {
        const uint r = e / (8 * NF), c = e % (8 * NF);
        const uint row = m0 + r, col = n0 + c;
        if (row >= p.M || col >= p.N) {
            continue;
        }
        float v = 0.0f;
        for (uint q = 0; q < SK; ++q) {
            v += part[q][r][c];
        }
        v *= p.alpha;
        if (p.has_bias) {
            v += bias[col];
        }
        if (p.act == 1) {
            v = gelu(v);
        } else if (p.act == 2) {
            v = softplus(v);
        }
        if (p.has_res) {
            v += R[row * p.ldr + col];
        }
        C[row * p.ldc + col] = v;
    }
}

#define GEMM_SK(WT, NAME, MF, PANEL, NF, SK)                                                       \
    template [[host_name(NAME)]] kernel void gemm_sk<WT, MF, PANEL, NF, SK>(                       \
        device const float*, device const WT*, device float*, device const float*,                \
        device const float*, constant GemmP&, uint3, uint, uint, uint);
GEMM_SK(half, "gemm_sk_h1", 1, true, 2, 8)
GEMM_SK(half, "gemm_sk_h3", 3, true, 2, 16)
GEMM_SK(float, "gemm_sk_f1", 1, false, 2, 8)
GEMM_SK(float, "gemm_sk_f6", 6, false, 2, 8)

// ---------------------------------------------------------------------------------------------
// Layer norm over D values per row, one simdgroup per row. Optional: an affine before the norm
// (pre_w, pre_b), the norm's own affine (w, b; one set per `group_rows` rows when that's set), and
// adding the result into Y instead of writing it.

struct LnP {
    uint rows, D, ldx, ldy;
    float eps;
    uint has_pre, has_affine, group_rows, accumulate;
};

kernel void layernorm(device const float* X [[buffer(0)]],
                      device float* Y [[buffer(1)]],
                      device const float* w [[buffer(2)]],
                      device const float* b [[buffer(3)]],
                      device const float* pre_w [[buffer(4)]],
                      device const float* pre_b [[buffer(5)]],
                      constant LnP& p [[buffer(6)]],
                      uint row [[threadgroup_position_in_grid]],
                      uint lane [[thread_index_in_simdgroup]]) {
    if (row >= p.rows) {
        return;
    }
    device const float* x = X + row * p.ldx;
    float sum = 0.0f;
    for (uint i = lane; i < p.D; i += 32) {
        float v = x[i];
        if (p.has_pre) {
            v = v * pre_w[i] + pre_b[i];
        }
        sum += v;
    }
    const float mean = simd_sum(sum) / float(p.D);
    float sq = 0.0f;
    for (uint i = lane; i < p.D; i += 32) {
        float v = x[i];
        if (p.has_pre) {
            v = v * pre_w[i] + pre_b[i];
        }
        v -= mean;
        sq += v * v;
    }
    const float inv = rsqrt(simd_sum(sq) / float(p.D) + p.eps);
    const uint g = p.group_rows ? row / p.group_rows : 0;
    device float* y = Y + row * p.ldy;
    for (uint i = lane; i < p.D; i += 32) {
        float v = x[i];
        if (p.has_pre) {
            v = v * pre_w[i] + pre_b[i];
        }
        v = (v - mean) * inv;
        if (p.has_affine) {
            v = v * w[g * p.D + i] + b[g * p.D + i];
        }
        if (p.accumulate) {
            y[i] += v;
        } else {
            y[i] = v;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Band encoders, first half: each band's bins gathered (interleaved re/im, zero-padded to the
// widest band) and layer-normed over its own width. Out [bands, T, inputs].

struct EncP {
    uint T, inputs;
    float eps;
};

kernel void encode_norm(device const float* comps [[buffer(0)]],   // [T, 2*bins + 1], last is 0
                        device const int* gather [[buffer(1)]],     // [bands, inputs]
                        device const float* counts [[buffer(2)]],   // [bands]
                        device const float* nw [[buffer(3)]],       // [bands, inputs]
                        device const float* nb [[buffer(4)]],
                        device float* out [[buffer(5)]],
                        constant EncP& p [[buffer(6)]],
                        constant uint& row_len [[buffer(7)]],
                        uint2 g [[threadgroup_position_in_grid]],
                        uint lane [[thread_index_in_simdgroup]]) {
    const uint t = g.x, band = g.y;
    if (t >= p.T) {
        return;
    }
    device const int* idx = gather + band * p.inputs;
    device const float* row = comps + t * row_len;
    const float count = counts[band];
    float sum = 0.0f;
    for (uint i = lane; i < p.inputs; i += 32) {
        sum += row[idx[i]];
    }
    const float mean = simd_sum(sum) / count;
    float sq = 0.0f;
    for (uint i = lane; i < p.inputs; i += 32) {
        const float v = (row[idx[i]] - mean) * (uint(idx[i]) < row_len - 1 ? 1.0f : 0.0f);
        sq += v * v;
    }
    const float inv = rsqrt(simd_sum(sq) / count + p.eps);
    device float* o = out + (band * p.T + t) * p.inputs;
    for (uint i = lane; i < p.inputs; i += 32) {
        const float valid = uint(idx[i]) < row_len - 1 ? 1.0f : 0.0f;
        o[i] = (row[idx[i]] - mean) * valid * inv * nw[band * p.inputs + i] + nb[band * p.inputs + i];
    }
}

// Band heads' outputs [bands, T, outputs] to the decoder's [T, bins, 4].
kernel void decode_gather(device const float* heads [[buffer(0)]],
                          device const int* bin_band [[buffer(1)]],
                          device const int* bin_start [[buffer(2)]],
                          device float* raw [[buffer(3)]],
                          constant uint4& p [[buffer(4)]],   // T, bins, outputs, unused
                          uint2 gid [[thread_position_in_grid]]) {
    const uint e = gid.x, t = gid.y;
    const uint T = p.x, bins = p.y, outputs = p.z;
    if (e >= bins * 4 || t >= T) {
        return;
    }
    const uint bin = e / 4, c = e % 4;
    const uint band = uint(bin_band[bin]);
    const uint j = bin - uint(bin_start[bin]);
    raw[(t * bins + bin) * 4 + c] = heads[(band * T + t) * outputs + 4 * j + c];
}

// ---------------------------------------------------------------------------------------------
// Time attention. Q, K, V come from one projection: row band*T + t, columns [3][heads][64].
// Rotary positions rotate halves (d, d + 32) by angles given per frame ([T, 32] cos and sin).

struct RopeP {
    uint T, heads, R;   // R: cache slots (realtime)
    uint kv_f32;        // the cache holds float32 vectors instead of 8-bit ones
};

// Realtime: rotates the new frames' queries and keys, writes the keys and values into the ring at
// their slots, 8-bit per vector (one scale and offset each), and keeps the new values in float for
// the exclusive projection. One simdgroup per (band, head, frame); lane handles d and d + 32.
kernel void rope_cache_q8(device const float* qkv [[buffer(0)]],
                          device const float* cosv [[buffer(1)]],
                          device const float* sinv [[buffer(2)]],
                          device const int* slots [[buffer(3)]],
                          device float* q_out [[buffer(4)]],        // [bh, T, 64]
                          device float* v_out [[buffer(5)]],        // [bh, T, 64]
                          device uchar* kq [[buffer(6)]],           // [bh, R, 64]
                          device float2* ks [[buffer(7)]],          // [bh, R] scale, offset
                          device uchar* vq [[buffer(8)]],
                          device float2* vs [[buffer(9)]],
                          constant RopeP& p [[buffer(10)]],
                          uint3 g [[threadgroup_position_in_grid]],   // x = t, y = head, z = band
                          uint lane [[thread_index_in_simdgroup]]) {
    const uint t = g.x, head = g.y, band = g.z;
    const uint width = p.heads * 64;
    device const float* row = qkv + (band * p.T + t) * 3 * width;
    const float c = cosv[t * 32 + lane], s = sinv[t * 32 + lane];
    const uint o = head * 64;
    const float q1 = row[o + lane], q2 = row[o + lane + 32];
    const float k1 = row[width + o + lane], k2 = row[width + o + lane + 32];
    const float v1 = row[2 * width + o + lane], v2 = row[2 * width + o + lane + 32];
    const uint bh = band * p.heads + head;
    device float* qo = q_out + (bh * p.T + t) * 64;
    qo[lane] = q1 * c - q2 * s;
    qo[lane + 32] = q1 * s + q2 * c;
    device float* vo = v_out + (bh * p.T + t) * 64;
    vo[lane] = v1;
    vo[lane + 32] = v2;
    const float kr1 = k1 * c - k2 * s, kr2 = k1 * s + k2 * c;
    const uint slot = uint(slots[t]);
    if (p.kv_f32) {
        device float* kf = (device float*)kq + (bh * p.R + slot) * 64;
        device float* vf = (device float*)vq + (bh * p.R + slot) * 64;
        kf[lane] = kr1;
        kf[lane + 32] = kr2;
        vf[lane] = v1;
        vf[lane + 32] = v2;
        return;
    }
    // keys
    {
        const float lo = simd_min(min(kr1, kr2)), hi = simd_max(max(kr1, kr2));
        const float scale = max((hi - lo) / 255.0f, 1e-12f);
        device uchar* dst = kq + (bh * p.R + slot) * 64;
        dst[lane] = uchar(clamp(rint((kr1 - lo) / scale), 0.0f, 255.0f));
        dst[lane + 32] = uchar(clamp(rint((kr2 - lo) / scale), 0.0f, 255.0f));
        if (lane == 0) {
            ks[bh * p.R + slot] = float2(scale, lo);
        }
    }
    // values
    {
        const float lo = simd_min(min(v1, v2)), hi = simd_max(max(v1, v2));
        const float scale = max((hi - lo) / 255.0f, 1e-12f);
        device uchar* dst = vq + (bh * p.R + slot) * 64;
        dst[lane] = uchar(clamp(rint((v1 - lo) / scale), 0.0f, 255.0f));
        dst[lane + 32] = uchar(clamp(rint((v2 - lo) / scale), 0.0f, 255.0f));
        if (lane == 0) {
            vs[bh * p.R + slot] = float2(scale, lo);
        }
    }
}

// Offline: rotates queries and keys at positions 0..T-1 into [bh, T, 64]; values copied likewise.
kernel void rope_split(device const float* qkv [[buffer(0)]],
                       device const float* cosv [[buffer(1)]],
                       device const float* sinv [[buffer(2)]],
                       device float* q_out [[buffer(3)]],
                       device float* k_out [[buffer(4)]],
                       device float* v_out [[buffer(5)]],
                       constant RopeP& p [[buffer(6)]],
                       uint3 g [[threadgroup_position_in_grid]],
                       uint lane [[thread_index_in_simdgroup]]) {
    const uint t = g.x, head = g.y, band = g.z;
    const uint width = p.heads * 64;
    device const float* row = qkv + (band * p.T + t) * 3 * width;
    const float c = cosv[t * 32 + lane], s = sinv[t * 32 + lane];
    const uint o = head * 64;
    const uint at = ((band * p.heads + head) * p.T + t) * 64;
    const float q1 = row[o + lane], q2 = row[o + lane + 32];
    const float k1 = row[width + o + lane], k2 = row[width + o + lane + 32];
    q_out[at + lane] = q1 * c - q2 * s;
    q_out[at + lane + 32] = q1 * s + q2 * c;
    k_out[at + lane] = k1 * c - k2 * s;
    k_out[at + lane + 32] = k1 * s + k2 * c;
    v_out[at + lane] = row[2 * width + o + lane];
    v_out[at + lane + 32] = row[2 * width + o + lane + 32];
}

// Realtime attention of the new frames over the ring, then the exclusive projection (each output
// loses its component along its own value). One threadgroup of 8 simdgroups per (band, head); the
// simdgroups split the slots, each keeping an online softmax per query, and are merged at the end.
// A slot counts for query t when the frame it holds lies in (qpos - window, qpos].

struct AttnP {
    uint T, R, window, heads;
    float scale;
    uint kv_f32;
};

constant constexpr uint MAXT = 4;

kernel void attn_ring_q8(device const float* Q [[buffer(0)]],         // [bh, T, 64]
                         device const uchar* kq [[buffer(1)]],
                         device const float2* ks [[buffer(2)]],
                         device const uchar* vq [[buffer(3)]],
                         device const float2* vs [[buffer(4)]],
                         device const int* slot_pos [[buffer(5)]],    // [R]: frame held, or < 0
                         device const int* qpos [[buffer(6)]],        // [T]
                         device const float* Vcur [[buffer(7)]],      // [bh, T, 64]
                         device float* O [[buffer(8)]],               // [band*T + t, heads*64]
                         constant AttnP& p [[buffer(9)]],
                         uint bh [[threadgroup_position_in_grid]],
                         uint sg [[simdgroup_index_in_threadgroup]],
                         uint lane [[thread_index_in_simdgroup]]) {
    threadgroup float tm[8][MAXT], tl[8][MAXT];
    threadgroup float tacc[8][MAXT][64];
    const uint T = p.T;
    float q1[MAXT], q2[MAXT], m[MAXT], l[MAXT], a1[MAXT], a2[MAXT];
    int lo[MAXT], hi[MAXT];
    for (uint t = 0; t < MAXT; ++t) {
        m[t] = -INFINITY;
        l[t] = 0.0f;
        a1[t] = 0.0f;
        a2[t] = 0.0f;
        if (t < T) {
            q1[t] = Q[(bh * T + t) * 64 + lane] * p.scale;
            q2[t] = Q[(bh * T + t) * 64 + lane + 32] * p.scale;
            hi[t] = qpos[t];
            lo[t] = qpos[t] - int(p.window);
        }
    }
    device const uchar* kb = kq + bh * p.R * 64;
    device const uchar* vb = vq + bh * p.R * 64;
    device const float2* ksb = ks + bh * p.R;
    device const float2* vsb = vs + bh * p.R;
    for (uint j = sg; j < p.R; j += 8) {
        const int pos = slot_pos[j];
        bool any = false;
        for (uint t = 0; t < T; ++t) {
            any = any || (pos <= hi[t] && pos > lo[t]);
        }
        if (!any) {
            continue;
        }
        float k1, k2, v1, v2;
        if (p.kv_f32) {
            device const float* kf = (device const float*)kq + (bh * p.R + j) * 64;
            device const float* vf = (device const float*)vq + (bh * p.R + j) * 64;
            k1 = kf[lane];
            k2 = kf[lane + 32];
            v1 = vf[lane];
            v2 = vf[lane + 32];
        } else {
            const float2 kss = ksb[j], vss = vsb[j];
            k1 = float(kb[j * 64 + lane]) * kss.x + kss.y;
            k2 = float(kb[j * 64 + lane + 32]) * kss.x + kss.y;
            v1 = float(vb[j * 64 + lane]) * vss.x + vss.y;
            v2 = float(vb[j * 64 + lane + 32]) * vss.x + vss.y;
        }
        for (uint t = 0; t < T; ++t) {
            if (!(pos <= hi[t] && pos > lo[t])) {
                continue;
            }
            const float sc = simd_sum(q1[t] * k1 + q2[t] * k2);
            const float mn = max(m[t], sc);
            const float corr = (m[t] == -INFINITY) ? 0.0f : exp(m[t] - mn);
            const float e = exp(sc - mn);
            l[t] = l[t] * corr + e;
            a1[t] = a1[t] * corr + e * v1;
            a2[t] = a2[t] * corr + e * v2;
            m[t] = mn;
        }
    }
    for (uint t = 0; t < T; ++t) {
        if (lane == 0) {
            tm[sg][t] = m[t];
            tl[sg][t] = l[t];
        }
        tacc[sg][t][lane] = a1[t];
        tacc[sg][t][lane + 32] = a2[t];
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg >= T) {
        return;
    }
    const uint t = sg;
    float M = -INFINITY;
    for (uint i = 0; i < 8; ++i) {
        M = max(M, tm[i][t]);
    }
    float L = 0.0f, o1 = 0.0f, o2 = 0.0f;
    for (uint i = 0; i < 8; ++i) {
        if (tm[i][t] == -INFINITY) {
            continue;
        }
        const float w = exp(tm[i][t] - M);
        L += tl[i][t] * w;
        o1 += tacc[i][t][lane] * w;
        o2 += tacc[i][t][lane + 32] * w;
    }
    o1 /= L;
    o2 /= L;
    // exclusive: remove the component along the frame's own value
    const float c1 = Vcur[(bh * T + t) * 64 + lane], c2 = Vcur[(bh * T + t) * 64 + lane + 32];
    const float dot = simd_sum(o1 * c1 + o2 * c2);
    const float vv = simd_sum(c1 * c1 + c2 * c2);
    const float coef = dot / max(vv, 1e-6f);
    const uint band = bh / p.heads, head = bh % p.heads;
    device float* o = O + (band * T + t) * (p.heads * 64) + head * 64;
    o[lane] = o1 - coef * c1;
    o[lane + 32] = o2 - coef * c2;
}

// The same attention with each lane owning whole keys: a lane reads its key's 64 bytes in one run
// (a simdgroup reads 32 neighbouring keys together), takes the dot product with the query on its
// own, and dequantizes through it (scale * sum(q * byte) + offset * sum(q)); the value side keeps
// a 64-wide sum per lane the same way. The 256 lanes are combined once, at the end.
kernel void attn_ring_lanes(device const float* Q [[buffer(0)]],
                            device const uchar* kq [[buffer(1)]],
                            device const float2* ks [[buffer(2)]],
                            device const uchar* vq [[buffer(3)]],
                            device const float2* vs [[buffer(4)]],
                            device const int* slot_pos [[buffer(5)]],
                            device const int* qpos [[buffer(6)]],
                            device const float* Vcur [[buffer(7)]],
                            device float* O [[buffer(8)]],
                            constant AttnP& p [[buffer(9)]],
                            uint bh [[threadgroup_position_in_grid]],
                            uint sg [[simdgroup_index_in_threadgroup]],
                            uint lane [[thread_index_in_simdgroup]],
                            uint tid [[thread_index_in_threadgroup]]) {
    threadgroup float qs[64];
    threadgroup float red_m[8], red_l[8], red_c[8];
    threadgroup float red_acc[8][64];
    const uint T = p.T;
    device const uchar4* kb = (device const uchar4*)(kq + bh * p.R * 64);
    device const uchar4* vb = (device const uchar4*)(vq + bh * p.R * 64);
    device const float2* ksb = ks + bh * p.R;
    device const float2* vsb = vs + bh * p.R;
    for (uint t = 0; t < T; ++t) {
        if (tid < 64) {
            qs[tid] = Q[(bh * T + t) * 64 + tid] * p.scale;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        float qsum = 0.0f;
        for (uint d = 0; d < 64; ++d) {
            qsum += qs[d];
        }
        const int hi = qpos[t], lo = qpos[t] - int(p.window);
        float m = -INFINITY, l = 0.0f, cvo = 0.0f;
        float acc[64];
        for (uint d = 0; d < 64; ++d) {
            acc[d] = 0.0f;
        }
        for (uint j = tid; j < p.R; j += 256) {
            const int pos = slot_pos[j];
            if (!(pos <= hi && pos > lo)) {
                continue;
            }
            float dot = 0.0f;
            _Pragma("unroll") for (uint v = 0; v < 16; ++v) {
                const uchar4 b = kb[j * 16 + v];
                dot += qs[4 * v] * float(b.x) + qs[4 * v + 1] * float(b.y) + qs[4 * v + 2] * float(b.z) +
                       qs[4 * v + 3] * float(b.w);
            }
            const float2 kss = ksb[j], vss = vsb[j];
            const float sc = kss.x * dot + kss.y * qsum;
            const float mn = max(m, sc);
            const float corr = m == -INFINITY ? 0.0f : exp(m - mn);
            const float e = exp(sc - mn);
            l = l * corr + e;
            cvo = cvo * corr + e * vss.y;
            const float w = e * vss.x;
            _Pragma("unroll") for (uint v = 0; v < 16; ++v) {
                const uchar4 b = vb[j * 16 + v];
                acc[4 * v] = acc[4 * v] * corr + w * float(b.x);
                acc[4 * v + 1] = acc[4 * v + 1] * corr + w * float(b.y);
                acc[4 * v + 2] = acc[4 * v + 2] * corr + w * float(b.z);
                acc[4 * v + 3] = acc[4 * v + 3] * corr + w * float(b.w);
            }
            m = mn;
        }
        // this simdgroup's lanes onto one maximum, then summed
        const float M = simd_max(m);
        const float f = m == -INFINITY ? 0.0f : exp(m - M);
        const float L = simd_sum(l * f), C = simd_sum(cvo * f);
        for (uint d = 0; d < 64; ++d) {
            const float a = simd_sum(acc[d] * f);
            if (lane == 0) {
                red_acc[sg][d] = a;
            }
        }
        if (lane == 0) {
            red_m[sg] = M;
            red_l[sg] = L;
            red_c[sg] = C;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        if (sg == 0) {
            float MM = -INFINITY;
            for (uint i = 0; i < 8; ++i) {
                MM = max(MM, red_m[i]);
            }
            float LL = 0.0f, CC = 0.0f, o1 = 0.0f, o2 = 0.0f;
            for (uint i = 0; i < 8; ++i) {
                if (red_m[i] == -INFINITY) {
                    continue;
                }
                const float w = exp(red_m[i] - MM);
                LL += red_l[i] * w;
                CC += red_c[i] * w;
                o1 += red_acc[i][lane] * w;
                o2 += red_acc[i][lane + 32] * w;
            }
            o1 = (o1 + CC) / LL;
            o2 = (o2 + CC) / LL;
            const float c1 = Vcur[(bh * T + t) * 64 + lane], c2 = Vcur[(bh * T + t) * 64 + lane + 32];
            const float dt = simd_sum(o1 * c1 + o2 * c2);
            const float vv = simd_sum(c1 * c1 + c2 * c2);
            const float coef = dt / max(vv, 1e-6f);
            const uint band = bh / p.heads, head = bh % p.heads;
            device float* o = O + (band * T + t) * (p.heads * 64) + head * 64;
            o[lane] = o1 - coef * c1;
            o[lane + 32] = o2 - coef * c2;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
}

// Offline attention along time, fused: for each (band, head) and block of 32 queries, the keys and
// values pass through threadgroup memory 32 at a time, the scores stay in registers with an
// online softmax, and the output gets the exclusive projection before it's written to rows
// band*T + t, columns head*64 + d. Q, K, V are [bh, T, 64], Q and K already rotated. Four
// simdgroups each own 8 queries; within an 8 x 8 tile lane l holds row sm, columns sn and sn + 1,
// so a row's values sit in the lanes that differ in bits 0 and 3.

struct FlashP {
    uint T, heads;
    float scale;
};

kernel void flash_attn(device const float* Q [[buffer(0)]],
                       device const float* K [[buffer(1)]],
                       device const float* V [[buffer(2)]],
                       device float* O [[buffer(3)]],
                       constant FlashP& p [[buffer(4)]],
                       uint2 tg [[threadgroup_position_in_grid]],   // x = query block, y = bh
                       uint sg [[simdgroup_index_in_threadgroup]],
                       uint lane [[thread_index_in_simdgroup]],
                       uint tid [[thread_index_in_threadgroup]]) {
    constexpr uint KS = 68;
    threadgroup float Kt[32 * KS];
    threadgroup float Vt[32 * KS];
    const uint T = p.T, bh = tg.y, q0 = tg.x * 32 + sg * 8;
    device const float* Qb = Q + bh * T * 64;
    device const float* Kb = K + bh * T * 64;
    device const float* Vb = V + bh * T * 64;
    const uint qid = lane / 4;
    const uint sm = (qid & 4) + (lane / 2) % 4;
    const uint sn = (qid & 2) * 2 + (lane % 2) * 2;
    const uint qrow = min(q0 + sm, T - 1);
    float2 qf[8];
    _Pragma("unroll") for (uint d = 0; d < 8; ++d) {
        qf[d] = *(device const float2*)(Qb + qrow * 64 + d * 8 + sn) * p.scale;
    }
    float2 o[8];
    _Pragma("unroll") for (uint d = 0; d < 8; ++d) {
        o[d] = float2(0.0f);
    }
    float m = -INFINITY, l = 0.0f;
    for (uint k0 = 0; k0 < T; k0 += 32) {
        for (uint e = tid; e < 32 * 16; e += 128) {
            const uint r = e / 16, c = (e % 16) * 4, key = k0 + r;
            const float4 kv = key < T ? *(device const float4*)(Kb + key * 64 + c) : float4(0.0f);
            const float4 vv = key < T ? *(device const float4*)(Vb + key * 64 + c) : float4(0.0f);
            threadgroup float* kd = Kt + r * KS + c;
            threadgroup float* vd = Vt + r * KS + c;
            kd[0] = kv.x; kd[1] = kv.y; kd[2] = kv.z; kd[3] = kv.w;
            vd[0] = vv.x; vd[1] = vv.y; vd[2] = vv.z; vd[3] = vv.w;
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
        // scores of this simdgroup's 8 queries against the 32 keys
        float2 sc[4];
        _Pragma("unroll") for (uint kb = 0; kb < 4; ++kb) {
            simdgroup_float8x8 acc = simdgroup_float8x8(0.0f);
            _Pragma("unroll") for (uint d = 0; d < 8; ++d) {
                simdgroup_float8x8 am, bm;
                am.thread_elements()[0] = qf[d].x;
                am.thread_elements()[1] = qf[d].y;
                bm.thread_elements()[0] = Kt[(kb * 8 + sn) * KS + d * 8 + sm];
                bm.thread_elements()[1] = Kt[(kb * 8 + sn + 1) * KS + d * 8 + sm];
                simdgroup_multiply_accumulate(acc, am, bm, acc);
            }
            sc[kb] = float2(acc.thread_elements()[0], acc.thread_elements()[1]);
            if (k0 + kb * 8 + sn >= T) {
                sc[kb].x = -INFINITY;
            }
            if (k0 + kb * 8 + sn + 1 >= T) {
                sc[kb].y = -INFINITY;
            }
        }
        float mx = -INFINITY;
        _Pragma("unroll") for (uint kb = 0; kb < 4; ++kb) {
            mx = max(mx, max(sc[kb].x, sc[kb].y));
        }
        mx = max(mx, simd_shuffle_xor(mx, 1));
        mx = max(mx, simd_shuffle_xor(mx, 8));
        const float mn = max(m, mx);
        const float corr = m == -INFINITY ? 0.0f : exp(m - mn);
        float rs = 0.0f;
        _Pragma("unroll") for (uint kb = 0; kb < 4; ++kb) {
            sc[kb] = float2(exp(sc[kb].x - mn), exp(sc[kb].y - mn));
            rs += sc[kb].x + sc[kb].y;
        }
        rs += simd_shuffle_xor(rs, 1);
        rs += simd_shuffle_xor(rs, 8);
        l = l * corr + rs;
        m = mn;
        // the output: rescaled, plus these keys' values weighted by the scores
        _Pragma("unroll") for (uint dc = 0; dc < 8; ++dc) {
            simdgroup_float8x8 acc;
            acc.thread_elements()[0] = o[dc].x * corr;
            acc.thread_elements()[1] = o[dc].y * corr;
            _Pragma("unroll") for (uint kb = 0; kb < 4; ++kb) {
                simdgroup_float8x8 am, bm;
                am.thread_elements()[0] = sc[kb].x;
                am.thread_elements()[1] = sc[kb].y;
                bm.thread_elements()[0] = Vt[(kb * 8 + sm) * KS + dc * 8 + sn];
                bm.thread_elements()[1] = Vt[(kb * 8 + sm) * KS + dc * 8 + sn + 1];
                simdgroup_multiply_accumulate(acc, am, bm, acc);
            }
            o[dc] = float2(acc.thread_elements()[0], acc.thread_elements()[1]);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }
    // normalise, then take out each output's component along its own query's value
    const float inv = 1.0f / l;
    float dot = 0.0f, vv = 0.0f;
    float2 own[8];
    _Pragma("unroll") for (uint dc = 0; dc < 8; ++dc) {
        o[dc] *= inv;
        own[dc] = *(device const float2*)(Vb + qrow * 64 + dc * 8 + sn);
        dot += o[dc].x * own[dc].x + o[dc].y * own[dc].y;
        vv += own[dc].x * own[dc].x + own[dc].y * own[dc].y;
    }
    dot += simd_shuffle_xor(dot, 1);
    dot += simd_shuffle_xor(dot, 8);
    vv += simd_shuffle_xor(vv, 1);
    vv += simd_shuffle_xor(vv, 8);
    const float coef = dot / max(vv, 1e-6f);
    if (q0 + sm < T) {
        const uint band = bh / p.heads, head = bh % p.heads;
        device float* out = O + (band * T + q0 + sm) * (p.heads * 64) + head * 64;
        _Pragma("unroll") for (uint dc = 0; dc < 8; ++dc) {
            *(device float2*)(out + dc * 8 + sn) = o[dc] - coef * own[dc];
        }
    }
}

// Attention across the bands of each frame (no rotary positions, no exclusive projection).
// One simdgroup per (query band, frame, head); a lane holds dimensions d and d + 32. The keys and
// values are read from memory (the frame's 46 rows stay in cache across its simdgroups).

struct BandP {
    uint T, bands, heads;
    float scale;
};

kernel void band_attn(device const float* qkv [[buffer(0)]],
                      device float* O [[buffer(1)]],
                      constant BandP& p [[buffer(2)]],
                      uint3 g [[threadgroup_position_in_grid]],   // x = query band, y = t, z = head
                      uint lane [[thread_index_in_simdgroup]]) {
    const uint qb = g.x, t = g.y, head = g.z, T = p.T, width = p.heads * 64;
    device const float* qrow = qkv + (qb * T + t) * 3 * width + head * 64;
    const float q1 = qrow[lane] * p.scale, q2 = qrow[lane + 32] * p.scale;
    float m = -INFINITY, l = 0.0f, o1 = 0.0f, o2 = 0.0f;
    for (uint j = 0; j < p.bands; ++j) {
        device const float* row = qkv + (j * T + t) * 3 * width + head * 64;
        const float s = simd_sum(q1 * row[width + lane] + q2 * row[width + lane + 32]);
        const float mn = max(m, s);
        const float corr = exp(m - mn);
        const float e = exp(s - mn);
        l = l * corr + e;
        o1 = o1 * corr + e * row[2 * width + lane];
        o2 = o2 * corr + e * row[2 * width + lane + 32];
        m = mn;
    }
    device float* o = O + (qb * T + t) * width + head * 64;
    o[lane] = o1 / l;
    o[lane + 32] = o2 / l;
}

// ---------------------------------------------------------------------------------------------
// Mamba. A sequence view walks rows: row(s, i) = s * seq_stride + i' * elem_stride, where i' = i
// or L - 1 - i when reversed. Time sequences of [bands, T] are (stride T, 1); band sequences are
// (1, T).

struct SeqP {
    uint S, L, seq_stride, elem_stride, reverse, C, ld_in, carry;
};

inline uint seq_row(constant SeqP& p, uint s, uint i) {
    return s * p.seq_stride + (p.reverse ? p.L - 1 - i : i) * p.elem_stride;
}

// The causal depthwise convolution (width 4) and SiLU; with `carry`, the last three inputs of the
// previous call come from `tail` [S, 3, C] and the last three of this one go back.
kernel void conv_silu(device const float* X [[buffer(0)]],
                      device const float* w [[buffer(1)]],      // [4, C]
                      device const float* bias [[buffer(2)]],   // [C]
                      device float* tail [[buffer(3)]],
                      device float* Y [[buffer(4)]],            // rows x C
                      constant SeqP& p [[buffer(5)]],
                      uint2 gid [[thread_position_in_grid]]) {
    const uint c = gid.x, s = gid.y;
    if (c >= p.C || s >= p.S) {
        return;
    }
    float h0 = 0.0f, h1 = 0.0f, h2 = 0.0f;
    if (p.carry) {
        h0 = tail[(s * 3 + 0) * p.C + c];
        h1 = tail[(s * 3 + 1) * p.C + c];
        h2 = tail[(s * 3 + 2) * p.C + c];
    }
    const float w0 = w[c], w1 = w[p.C + c], w2 = w[2 * p.C + c], w3 = w[3 * p.C + c], b = bias[c];
    for (uint i = 0; i < p.L; ++i) {
        const uint row = seq_row(p, s, i);
        const float x = X[row * p.ld_in + c];
        float y = b + w0 * h0 + w1 * h1 + w2 * h2 + w3 * x;
        y = y / (1.0f + exp(-y));
        Y[row * p.C + c] = y;
        h0 = h1;
        h1 = h2;
        h2 = x;
    }
    if (p.carry) {
        tail[(s * 3 + 0) * p.C + c] = h0;
        tail[(s * 3 + 1) * p.C + c] = h1;
        tail[(s * 3 + 2) * p.C + c] = h2;
    }
}

// The selective scan: h = exp(delta * a) h + delta * u * b; y = (c . h + d u) * silu(z), with
// delta = softplus(dt . w + bias) taken here from the projection's first 32 values (dt_w [C, 32]).
// One thread per (sequence, channel), the state in registers; `carry` reads and writes `state`.
struct ScanP {
    uint S, L, seq_stride, elem_stride, reverse, C, ld_dbc, ld_z, carry, dt_rank;
};

kernel void selective_scan(device const float* U [[buffer(0)]],       // rows x C
                           device const float* dt_w [[buffer(1)]],    // [C, 32]
                           device const float* DBC [[buffer(2)]],     // rows x ld_dbc
                           device const float* Z [[buffer(3)]],       // rows x ld_z (z part)
                           device const float* Aneg [[buffer(4)]],    // [C, 16]
                           device const float* Dskip [[buffer(5)]],   // [C]
                           device float* state [[buffer(6)]],         // [S, C, 16]
                           device float* Y [[buffer(7)]],             // rows x C
                           constant ScanP& p [[buffer(8)]],
                           device const float* dt_b [[buffer(9)]],    // [C]
                           uint2 gid [[thread_position_in_grid]]) {
    const uint c = gid.x, s = gid.y;
    if (c >= p.C || s >= p.S) {
        return;
    }
    float h[16], a[16], w[32];
    for (uint n = 0; n < 16; ++n) {
        a[n] = Aneg[c * 16 + n];
        h[n] = p.carry ? state[(s * p.C + c) * 16 + n] : 0.0f;
    }
    for (uint r = 0; r < 32; ++r) {
        w[r] = dt_w[c * 32 + r];
    }
    const float wb = dt_b[c];
    const float dsk = Dskip[c];
    for (uint i = 0; i < p.L; ++i) {
        const uint row = s * p.seq_stride + (p.reverse ? p.L - 1 - i : i) * p.elem_stride;
        device const float* dbc = DBC + row * p.ld_dbc;
        float dt = wb;
        for (uint r = 0; r < 32; ++r) {
            dt += dbc[r] * w[r];
        }
        const float step = softplus(dt);
        const float u = U[row * p.C + c];
        const float drive = step * u;
        device const float* bc = dbc + p.dt_rank;
        float out = 0.0f;
        for (uint n = 0; n < 16; ++n) {
            h[n] = precise::exp(step * a[n]) * h[n] + drive * bc[n];
            out += h[n] * bc[16 + n];
        }
        out += u * dsk;
        const float g = Z[row * p.ld_z + c];
        out *= g / (1.0f + precise::exp(-g));
        Y[row * p.C + c] = out;
    }
    if (p.carry) {
        for (uint n = 0; n < 16; ++n) {
            state[(s * p.C + c) * 16 + n] = h[n];
        }
    }
}
