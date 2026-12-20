//! Every transition by its look (lightair-docs/lightair/docs/plans/transitions.md): the one list
//! the Editor's cuts and Live's scene changes pick from. `lightair_render::transitions` draws
//! them.

use serde::{Deserialize, Deserializer, Serialize};

/// How a clip arrives from the clip before it on its track: the one set of transitions Live's
/// scene changes and the Editor's cuts share (`lightair_render::transitions` draws them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionLook {
    #[default]
    Crossfade,
    DipToBlack,
    DipToWhite,
    DipToColour,
    FilmDissolve,
    AdditiveDissolve,
    LumaFade,
    BrighterWins,
    Slide,
    SlideRight,
    SlideUp,
    SlideDown,
    Push,
    Cover,
    Uncover,
    Split,
    Swap,
    WhipPan,
    Wipe,
    DiagonalWipe,
    BarnDoor,
    Clock,
    Iris,
    Blinds,
    Checkerboard,
    ZigZag,
    Radial,
    Spiral,
    GradientWipe,
    ShapeWipe,
    Zoom,
    ZoomOut,
    ZoomThrough,
    CrossZoom,
    PunchIn,
    Move,
    SmartZoom,
    Spin,
    SpinBlur,
    Flip,
    Cube,
    PageTurn,
    PageCurl,
    Fold,
    Door,
    Tumble,
    Blur,
    DirectionalBlur,
    LightLeak,
    Flash,
    FlareSweep,
    Glow,
    Glitch,
    DataMosh,
    Pixelate,
    RgbSplit,
    TapeStop,
    Scanlines,
    InkBleed,
    Burn,
    Ripple,
    Shatter,
    Halftone,
    MorphCut,
    Stinger,
    Scene,
    LumaMatte,
    Composition,
}

impl TransitionLook {
    /// Every transition, by name, kind by kind.
    pub const ALL: [(&'static str, TransitionLook); 68] = [
        ("Crossfade", Self::Crossfade),
        ("Dip to black", Self::DipToBlack),
        ("Dip to white", Self::DipToWhite),
        ("Dip to colour", Self::DipToColour),
        ("Film dissolve", Self::FilmDissolve),
        ("Additive dissolve", Self::AdditiveDissolve),
        ("Luma fade", Self::LumaFade),
        ("Brighter wins", Self::BrighterWins),
        ("Slide left", Self::Slide),
        ("Slide right", Self::SlideRight),
        ("Slide up", Self::SlideUp),
        ("Slide down", Self::SlideDown),
        ("Push", Self::Push),
        ("Cover", Self::Cover),
        ("Uncover", Self::Uncover),
        ("Split", Self::Split),
        ("Swap", Self::Swap),
        ("Whip pan", Self::WhipPan),
        ("Wipe", Self::Wipe),
        ("Diagonal wipe", Self::DiagonalWipe),
        ("Barn door", Self::BarnDoor),
        ("Clock", Self::Clock),
        ("Iris", Self::Iris),
        ("Blinds", Self::Blinds),
        ("Checkerboard", Self::Checkerboard),
        ("Zig-zag", Self::ZigZag),
        ("Radial", Self::Radial),
        ("Spiral", Self::Spiral),
        ("Gradient wipe", Self::GradientWipe),
        ("Shape wipe", Self::ShapeWipe),
        ("Zoom in", Self::Zoom),
        ("Zoom out", Self::ZoomOut),
        ("Zoom through", Self::ZoomThrough),
        ("Cross zoom", Self::CrossZoom),
        ("Punch-in", Self::PunchIn),
        ("Move", Self::Move),
        ("Smart zoom", Self::SmartZoom),
        ("Spin", Self::Spin),
        ("Spin blur", Self::SpinBlur),
        ("Flip", Self::Flip),
        ("Cube", Self::Cube),
        ("Page turn", Self::PageTurn),
        ("Page curl", Self::PageCurl),
        ("Fold", Self::Fold),
        ("Door", Self::Door),
        ("Tumble", Self::Tumble),
        ("Blur", Self::Blur),
        ("Directional blur", Self::DirectionalBlur),
        ("Light leak", Self::LightLeak),
        ("Flash", Self::Flash),
        ("Flare sweep", Self::FlareSweep),
        ("Glow", Self::Glow),
        ("Glitch", Self::Glitch),
        ("Data mosh", Self::DataMosh),
        ("Pixelate", Self::Pixelate),
        ("RGB split", Self::RgbSplit),
        ("Tape stop", Self::TapeStop),
        ("Scanlines", Self::Scanlines),
        ("Ink bleed", Self::InkBleed),
        ("Burn", Self::Burn),
        ("Ripple", Self::Ripple),
        ("Shatter", Self::Shatter),
        ("Halftone", Self::Halftone),
        ("Morph cut", Self::MorphCut),
        ("Stinger", Self::Stinger),
        ("Scene", Self::Scene),
        ("Luma matte", Self::LumaMatte),
        ("Composition", Self::Composition),
    ];

    /// The kinds, in the order the Transitions panel shows them.
    pub const SECTIONS: [&'static str; 9] = [
        "Dissolves",
        "Slides and pushes",
        "Wipes",
        "Zooms and moves",
        "Turns and 3D",
        "Light and lens",
        "Glitch",
        "Stylised",
        "Overlays and your own",
    ];

    pub fn name(self) -> &'static str {
        Self::ALL.iter().find(|(_, k)| *k == self).map_or("Transition", |(n, _)| n)
    }

    /// The kind it's listed under.
    pub fn section(self) -> &'static str {
        match self {
            Self::Crossfade
            | Self::DipToBlack
            | Self::DipToWhite
            | Self::DipToColour
            | Self::FilmDissolve
            | Self::AdditiveDissolve
            | Self::LumaFade
            | Self::BrighterWins => "Dissolves",
            Self::Slide
            | Self::SlideRight
            | Self::SlideUp
            | Self::SlideDown
            | Self::Push
            | Self::Cover
            | Self::Uncover
            | Self::Split
            | Self::Swap
            | Self::WhipPan => "Slides and pushes",
            Self::Wipe
            | Self::DiagonalWipe
            | Self::BarnDoor
            | Self::Clock
            | Self::Iris
            | Self::Blinds
            | Self::Checkerboard
            | Self::ZigZag
            | Self::Radial
            | Self::Spiral
            | Self::GradientWipe
            | Self::ShapeWipe => "Wipes",
            Self::Zoom
            | Self::ZoomOut
            | Self::ZoomThrough
            | Self::CrossZoom
            | Self::PunchIn
            | Self::Move
            | Self::SmartZoom => "Zooms and moves",
            Self::Spin
            | Self::SpinBlur
            | Self::Flip
            | Self::Cube
            | Self::PageTurn
            | Self::PageCurl
            | Self::Fold
            | Self::Door
            | Self::Tumble => "Turns and 3D",
            Self::Blur | Self::DirectionalBlur | Self::LightLeak | Self::Flash | Self::FlareSweep | Self::Glow => {
                "Light and lens"
            }
            Self::Glitch | Self::DataMosh | Self::Pixelate | Self::RgbSplit | Self::TapeStop | Self::Scanlines => {
                "Glitch"
            }
            Self::InkBleed | Self::Burn | Self::Ripple | Self::Shatter | Self::Halftone | Self::MorphCut => "Stylised",
            Self::Stinger | Self::Scene | Self::LumaMatte | Self::Composition => "Overlays and your own",
        }
    }

    /// One of the transitions added with the catalogue (20 December 2026).
    pub fn is_new(self) -> bool {
        matches!(
            self,
            Self::DipToColour
                | Self::FilmDissolve
                | Self::AdditiveDissolve
                | Self::LumaFade
                | Self::BrighterWins
                | Self::Push
                | Self::Cover
                | Self::Uncover
                | Self::Split
                | Self::Swap
                | Self::WhipPan
                | Self::DiagonalWipe
                | Self::BarnDoor
                | Self::Clock
                | Self::Iris
                | Self::Blinds
                | Self::Checkerboard
                | Self::ZigZag
                | Self::Radial
                | Self::Spiral
                | Self::GradientWipe
                | Self::ShapeWipe
                | Self::ZoomThrough
                | Self::CrossZoom
                | Self::PunchIn
                | Self::SmartZoom
                | Self::SpinBlur
                | Self::Flip
                | Self::Cube
                | Self::PageTurn
                | Self::PageCurl
                | Self::Fold
                | Self::Door
                | Self::Tumble
                | Self::DirectionalBlur
                | Self::LightLeak
                | Self::Flash
                | Self::FlareSweep
                | Self::Glow
                | Self::Glitch
                | Self::DataMosh
                | Self::Pixelate
                | Self::RgbSplit
                | Self::TapeStop
                | Self::Scanlines
                | Self::InkBleed
                | Self::Burn
                | Self::Ripple
                | Self::Shatter
                | Self::Halftone
                | Self::MorphCut
                | Self::LumaMatte
                | Self::Composition
        )
    }

    /// One of Live's own (its scene changes had it first).
    pub fn from_live(self) -> bool {
        matches!(self, Self::Move | Self::Stinger | Self::Scene)
    }

    /// Offered for Live's scene changes as well as its own: not the ones Live has its own way
    /// of (its Fade, Dip, Slide, Wipe, Move, Stinger and Scene), nor those that need what a scene
    /// change hasn't got (a medium, the frames either side of a jump, a recording's pointer).
    pub fn for_live(self) -> bool {
        !self.from_live()
            && !self.needs_source()
            && !matches!(
                self,
                Self::Crossfade
                    | Self::DipToBlack
                    | Self::Wipe
                    | Self::Slide
                    | Self::SlideRight
                    | Self::SlideUp
                    | Self::SlideDown
                    | Self::MorphCut
                    | Self::SmartZoom
            )
    }

    /// It plays a medium of its own (a stinger's video, a composition or scene, a matte).
    pub fn needs_source(self) -> bool {
        matches!(self, Self::Stinger | Self::Scene | Self::LumaMatte | Self::Composition)
    }
}

/// Read by its name; one this version doesn't know (a file from a newer one) reads as a
/// crossfade, so the file still opens.
impl<'de> Deserialize<'de> for TransitionLook {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let name = String::deserialize(d)?;
        Ok(Self::ALL
            .iter()
            .map(|(_, k)| *k)
            .find(|k| serde_json::to_value(k).ok().and_then(|v| v.as_str().map(|n| n == name)).unwrap_or(false))
            .unwrap_or_default())
    }
}
