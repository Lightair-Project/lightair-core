//! The host's own storage for guests' recordings (an S3-compatible bucket: Cloudflare R2 for
//! now). Filled in with the signalling client; until it's set, guests' recordings come to this
//! computer over the call.

use std::sync::Arc;

use crate::Inner;

/// The host's bucket (set through the app; its keys never leave this computer).
#[derive(Clone)]
pub(crate) struct Storage;

/// The page has fewer than 16 upload addresses left for `rec`.
pub(crate) fn more_urls(_inner: &Arc<Inner>, _key: &str, _rec: &str, _from: u64) {}
