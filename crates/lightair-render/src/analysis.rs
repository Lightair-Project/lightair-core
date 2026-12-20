//! What the per-clip studies (stabilise, reframe, scenes, mattes) share: where each keeps what it
//! found, beside the sound and proxy caches.

use std::path::PathBuf;

use crate::sequence::Media;

/// The cache file of a `kind` study of `media` from `from` to `to` ms:
/// `<cache>/<kind>/<content>-<from>-<to><rest>`, the content named by its bytes
/// (`sequence::content_name`, so a moved or renamed file keeps its study), else by its path.
pub fn cache_file(kind: &str, media: &Media, (from, to): (u64, u64), rest: &str) -> PathBuf {
    let name = crate::sequence::content_name(&media.path).unwrap_or_else(|| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        media.path.hash(&mut h);
        format!("{:016x}", h.finish())
    });
    crate::sound::cache().join(kind).join(format!("{name}-{from}-{to}{rest}"))
}
