//! What a mixer strip does to a track's sound before its effects and after them, in one place
//! for the live graph and the Editor's mix (`lightair-render::mix`), so a track set the same way
//! sounds the same in both: its trim with its polarity, mono, and its pan.

/// The trim's factor, negative when the polarity is inverted.
pub fn trim_gain(trim_db: f32, invert: bool) -> f32 {
    crate::db_to_gain(trim_db) * if invert { -1.0 } else { 1.0 }
}

/// Balance pan: unity on both sides at the centre; the far side fades on a cosine, to silence
/// (exactly) when hard over.
pub fn pan_gains(pan: f32) -> (f32, f32) {
    let p = pan.clamp(-1.0, 1.0);
    let fade = |x: f32| if x >= 1.0 { 0.0 } else { (x * std::f32::consts::FRAC_PI_2).cos() };
    (if p > 0.0 { fade(p) } else { 1.0 }, if p < 0.0 { fade(-p) } else { 1.0 })
}

/// Both sides as their average (a track made mono).
pub fn mono(l: f32, r: f32) -> (f32, f32) {
    let m = (l + r) * 0.5;
    (m, m)
}
