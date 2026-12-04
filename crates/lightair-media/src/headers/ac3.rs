//! AC-3 and E-AC-3: the `dac3` and `dec3` boxes (ETSI TS 102 366 Annex F).

/// What a `dac3` or `dec3` box says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ac3Config {
    pub rate: u32,
    pub channels: u16,
    pub lfe: bool,
    /// kbit/s (AC-3's nominal rate; E-AC-3's data rate).
    pub bitrate: u32,
}

const RATES: [u32; 3] = [48000, 44100, 32000];
/// Full-bandwidth channels by `acmod`.
const ACMOD_CHANNELS: [u16; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
/// AC-3 nominal bit rates by `bit_rate_code`, kbit/s.
const BITRATES: [u32; 19] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640];

/// Parses a `dac3` payload.
pub fn parse_dac3(d: &[u8]) -> Option<Ac3Config> {
    if d.len() < 3 {
        return None;
    }
    let v = u32::from_be_bytes([0, d[0], d[1], d[2]]);
    let fscod = (v >> 22) & 3;
    let acmod = (v >> 11) & 7;
    let lfe = (v >> 10) & 1 == 1;
    let rate_code = (v >> 5) & 31;
    Some(Ac3Config {
        rate: *RATES.get(fscod as usize)?,
        channels: ACMOD_CHANNELS[acmod as usize] + lfe as u16,
        lfe,
        bitrate: BITRATES.get(rate_code as usize).copied().unwrap_or(0),
    })
}

/// Parses a `dec3` payload (the first independent substream and its dependents).
pub fn parse_dec3(d: &[u8]) -> Option<Ac3Config> {
    if d.len() < 5 {
        return None;
    }
    let bitrate = (u16::from_be_bytes([d[0], d[1]]) >> 3) as u32;
    let fscod = d[2] >> 6;
    let acmod = (d[3] >> 1) & 7;
    let lfe = d[3] & 1 == 1;
    let num_dep = (d[4] >> 1) & 0xf;
    let mut channels = ACMOD_CHANNELS[acmod as usize] + lfe as u16;
    if num_dep > 0 && d.len() >= 6 {
        // chan_loc: Lc/Rc pair, Lrs/Rrs pair, Cs, Ts, Lsd/Rsd pair, Lw/Rw pair, Lvh/Rvh pair,
        // Cvh, LFE2.
        let loc = (((d[4] & 1) as u16) << 8) | d[5] as u16;
        const PAIRS: [u16; 9] = [2, 2, 1, 1, 2, 2, 2, 1, 1];
        for (bit, n) in PAIRS.iter().enumerate() {
            if loc & (0x100 >> bit) != 0 {
                channels += n;
            }
        }
    }
    Some(Ac3Config { rate: *RATES.get(fscod as usize)?, channels, lfe, bitrate })
}
