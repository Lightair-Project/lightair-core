//! A medium's speech dubbed into other languages (docs/plans/editor-connections.md, 4): each
//! language's sound is a file as long as the medium, kept with it (`Media::extra["dubs"]`), so
//! every clip of the medium plays its own stretch of it: a language follows the edit. The canvas
//! plays (and exports) one language at a time (`Sequence::language`; none: the original).

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::sequence::Media;

/// One language's dub of a medium.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dub {
    pub file: PathBuf,
    /// The medium's words when it was dubbed ([`words_of`]): other words since, it's out of date.
    #[serde(default)]
    pub words: u64,
}

/// A medium's dubs, by language code.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Dubs {
    pub languages: BTreeMap<String, Dub>,
}

impl Dubs {
    const KEY: &'static str = "dubs";

    pub fn of(m: &Media) -> Dubs {
        m.extra.get(Self::KEY).and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
    }

    pub fn set(m: &mut Media, d: Dubs) {
        if d.languages.is_empty() {
            m.extra.remove(Self::KEY);
        } else if let Ok(v) = serde_json::to_value(d) {
            m.extra.insert(Self::KEY.into(), v);
        }
    }

    /// The file `language` plays from, when the medium has it.
    pub fn file(m: &Media, language: &str) -> Option<PathBuf> {
        Self::of(m).languages.get(language).map(|d| d.file.clone())
    }

    /// Whether `language`'s dub was made from other words than the medium's now.
    pub fn out_of_date(m: &Media, language: &str) -> bool {
        Self::of(m).languages.get(language).is_some_and(|d| d.words != words_of(m))
    }
}

/// The medium's words, as a number that changes when they do (0: no transcript).
pub fn words_of(m: &Media) -> u64 {
    let Some(t) = &m.transcript else { return 0 };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for w in &t.words {
        w.text.hash(&mut h);
    }
    h.finish()
}

/// The languages any of `media` is dubbed into, in order.
pub fn languages<'a>(media: impl IntoIterator<Item = &'a Media>) -> Vec<String> {
    let mut all: Vec<String> = media.into_iter().flat_map(|m| Dubs::of(m).languages.into_keys()).collect();
    all.sort();
    all.dedup();
    all
}
