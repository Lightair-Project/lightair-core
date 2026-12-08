//! Colours as Lightair keeps them (lightair/docs/plans/colours.md): `"#RRGGBB"` when opaque,
//! `"#RRGGBBAA"` otherwise, in source and effect settings and in the model's own fields.
//!
//! Workspaces from before format 3, OBS scene collections and OBS tools keep a colour as a number
//! in OBS's order, 0xAABBGGRR (the bytes R, G, B, A in memory, read as a little-endian number).
//! Those are read too, and [`settings_to_hex`] turns them into hex where they come in;
//! [`settings_to_obs`] turns hex back into numbers for OBS tools.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

/// A colour, 8 bits a channel, straight (not premultiplied) alpha.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Colour {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Colour {
    pub const WHITE: Colour = Colour::rgb(0xFF_FFFF);
    pub const BLACK: Colour = Colour::rgb(0x00_0000);

    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Opaque, from 0xRRGGBB.
    pub const fn rgb(rgb: u32) -> Self {
        Self::rgba((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, 0xFF)
    }

    /// From 0xAARRGGBB.
    pub const fn from_argb(v: u32) -> Self {
        Self::rgba((v >> 16) as u8, (v >> 8) as u8, v as u8, (v >> 24) as u8)
    }

    /// From OBS's order, 0xAABBGGRR.
    pub const fn from_obs(v: u32) -> Self {
        Self::rgba(v as u8, (v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8)
    }

    /// 0xAARRGGBB.
    pub const fn argb(self) -> u32 {
        (self.a as u32) << 24 | (self.r as u32) << 16 | (self.g as u32) << 8 | self.b as u32
    }

    /// 0xRRGGBB (alpha left out).
    pub const fn rgb_u32(self) -> u32 {
        self.argb() & 0xFF_FFFF
    }

    /// OBS's order, 0xAABBGGRR.
    pub const fn obs(self) -> u32 {
        (self.a as u32) << 24 | (self.b as u32) << 16 | (self.g as u32) << 8 | self.r as u32
    }

    /// The same colour with alpha `a`.
    pub const fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Red, green, blue and alpha, each 0–1 (sRGB-encoded, straight alpha).
    pub fn unit(self) -> [f32; 4] {
        [self.r, self.g, self.b, self.a].map(|c| c as f32 / 255.0)
    }

    /// "#RRGGBB" or "#RRGGBBAA" (any case); nothing else.
    pub fn parse(s: &str) -> Option<Self> {
        let h = s.trim().strip_prefix('#')?;
        if !h.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let byte = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
        match h.len() {
            6 => Some(Self::rgba(byte(0)?, byte(2)?, byte(4)?, 0xFF)),
            8 => Some(Self::rgba(byte(0)?, byte(2)?, byte(4)?, byte(6)?)),
            _ => None,
        }
    }

    /// "#RRGGBB" when opaque, "#RRGGBBAA" otherwise.
    pub fn hex(self) -> String {
        if self.a == 0xFF {
            format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
        } else {
            format!("#{:02X}{:02X}{:02X}{:02X}", self.r, self.g, self.b, self.a)
        }
    }

    /// A setting's colour: "#RRGGBB(AA)", or a number in OBS's order (older workspaces, OBS).
    pub fn of(v: &Value) -> Option<Self> {
        match v {
            Value::String(s) => Self::parse(s),
            Value::Number(n) => n.as_u64().filter(|n| *n <= u32::MAX as u64).map(|n| Self::from_obs(n as u32)),
            _ => None,
        }
    }

    /// `settings[key]` as a colour, or `default` when it's missing or not a colour.
    pub fn get(settings: &Value, key: &str, default: Colour) -> Self {
        settings.get(key).and_then(Self::of).unwrap_or(default)
    }

    /// As a setting's value: "#RRGGBB(AA)".
    pub fn value(self) -> Value {
        Value::String(self.hex())
    }
}

impl fmt::Display for Colour {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

impl Serialize for Colour {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.hex())
    }
}

impl<'de> Deserialize<'de> for Colour {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Colour;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a colour: \"#RRGGBB\", \"#RRGGBBAA\" or a 0xAABBGGRR number")
            }
            fn visit_str<E: de::Error>(self, s: &str) -> Result<Colour, E> {
                Colour::parse(s).ok_or_else(|| E::custom(format!("not a colour: {s}")))
            }
            fn visit_u64<E: de::Error>(self, n: u64) -> Result<Colour, E> {
                u32::try_from(n).map(Colour::from_obs).map_err(|_| E::custom("a colour number above 0xFFFFFFFF"))
            }
            fn visit_i64<E: de::Error>(self, n: i64) -> Result<Colour, E> {
                u64::try_from(n).map_err(|_| E::custom("a negative colour number")).and_then(|n| self.visit_u64(n))
            }
            fn visit_f64<E: de::Error>(self, n: f64) -> Result<Colour, E> {
                if n >= 0.0 && n.fract() == 0.0 {
                    self.visit_u64(n as u64)
                } else {
                    Err(E::custom("not a colour number"))
                }
            }
        }
        d.deserialize_any(V)
    }
}

/// The settings of a source of `kind` that are colours.
pub fn source_keys(kind: &str) -> &'static [&'static str] {
    match kind {
        // a colour layer (and Studio's shapes, which are colour layers)
        "color_source_v3" | "color_source" | "color_source_v2" => &["color"],
        // text and timers (OBS's text_ft2 format: fill, gradient end, outline, box behind)
        "text_ft2_source_v2" | "text_ft2_source" | "lightair_timer" => {
            &["color1", "color2", "outline_color", "background"]
        }
        // OBS's Windows text source, kept as it came from an OBS scene collection
        "text_gdiplus_v3" | "text_gdiplus_v2" | "text_gdiplus" => {
            &["color", "gradient_color", "bk_color", "outline_color", "color1", "color2"]
        }
        // a screen recording's backdrop (its own colours when `preset` is -1)
        "lightair_backdrop" => &["color_a", "color_b", "color_c"],
        _ => &[],
    }
}

/// The settings of an effect of `kind` that are colours (its catalog's colour controls).
pub fn effect_keys(kind: &str) -> Vec<&'static str> {
    crate::catalog::def(kind)
        .map(|d| {
            d.controls
                .iter()
                .filter_map(|c| match c {
                    crate::catalog::Control::Colour { key, .. } => Some(*key),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `settings`' colours at `keys`, given as hex or as OBS numbers, made "#RRGGBB(AA)". Returns
/// whether any changed. Values that aren't colours stay as they are.
pub fn settings_to_hex(settings: &mut Value, keys: &[&str]) -> bool {
    let mut changed = false;
    if let Some(o) = settings.as_object_mut() {
        for key in keys {
            if let Some(v) = o.get_mut(*key)
                && let Some(c) = Colour::of(v)
            {
                let hex = c.value();
                if *v != hex {
                    *v = hex;
                    changed = true;
                }
            }
        }
    }
    changed
}

/// `settings`' colours at `keys` as OBS keeps them, 0xAABBGGRR numbers (for OBS tools).
pub fn settings_to_obs(settings: &mut Value, keys: &[&str]) {
    if let Some(o) = settings.as_object_mut() {
        for key in keys {
            if let Some(v) = o.get_mut(*key)
                && let Some(c) = Colour::of(v)
            {
                *v = Value::from(c.obs());
            }
        }
    }
}

/// A source with its colours, and its effects', made "#RRGGBB(AA)". Returns whether any changed.
pub fn source_to_hex(source: &mut crate::Source) -> bool {
    let mut changed = settings_to_hex(&mut source.settings, source_keys(&source.kind));
    for e in &mut source.effects {
        changed |= effect_to_hex(e);
    }
    changed
}

/// An effect with its colours made "#RRGGBB(AA)". Returns whether any changed.
pub fn effect_to_hex(effect: &mut crate::Effect) -> bool {
    settings_to_hex(&mut effect.settings, &effect_keys(&effect.kind))
}

/// `settings` of an effect of `kind`, its colours made "#RRGGBB(AA)".
fn effect_settings_hex(kind: &str, settings: &Value) -> Value {
    let mut s = settings.clone();
    settings_to_hex(&mut s, &effect_keys(kind));
    s
}

/// `effect` as kept: its colours "#RRGGBB(AA)".
pub(crate) fn effect_hex(effect: &crate::Effect) -> crate::Effect {
    let mut e = effect.clone();
    effect_to_hex(&mut e);
    e
}

/// `settings` for an effect already in the workspace (`effect`), its colours made hex.
pub(crate) fn effect_settings_for(effect: &crate::Effect, settings: &Value) -> Value {
    effect_settings_hex(&effect.kind, settings)
}

/// Every colour in `workspace`'s sources and effects made "#RRGGBB(AA)" (workspaces from before
/// format 3 kept OBS's numbers). Returns whether any changed.
pub fn workspace_to_hex(workspace: &mut crate::Workspace) -> bool {
    let mut changed = false;
    for source in workspace.sources.values_mut() {
        let mut s = (**source).clone();
        if source_to_hex(&mut s) {
            *source = std::sync::Arc::new(s);
            changed = true;
        }
    }
    let mut each = |effects: &mut Vec<crate::Effect>| {
        for e in effects {
            changed |= effect_to_hex(e);
        }
    };
    for track in &mut workspace.tracks {
        if track.effects.iter().any(|e| !effect_keys(&e.kind).is_empty()) {
            each(&mut std::sync::Arc::make_mut(track).effects);
        }
    }
    for bus in &mut workspace.audio.buses {
        each(&mut bus.effects);
    }
    for mix in &mut workspace.audio.mixes {
        each(&mut mix.effects);
    }
    each(&mut workspace.audio.master.effects);
    changed
}
