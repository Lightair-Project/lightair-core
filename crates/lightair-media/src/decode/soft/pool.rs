//! The buffers behind a software decoder's planes. A 1080p60 stream makes about 300 MB of planes
//! a second (a 4K ProRes frame alone 33 MB); allocating each afresh left the allocator's free
//! lists holding dozens of megabytes and paid for every new page as it was first touched, so a
//! plane's buffer goes back to its decoder's pool when its last picture is let go.

use std::sync::{Arc, Mutex};

use bytes::Bytes;

#[derive(Clone, Default)]
pub(super) struct PlanePool(Arc<Mutex<Vec<Vec<u8>>>>);

/// The most idle buffers kept (a picture has up to four planes, and a few are in flight).
const POOL_KEEPS: usize = 24;

impl PlanePool {
    /// An empty buffer with room for `len` bytes.
    pub(super) fn take(&self, len: usize) -> Vec<u8> {
        let mut idle = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match idle.iter().position(|b| b.capacity() == len) {
            Some(i) => {
                let mut b = idle.swap_remove(i);
                b.clear();
                b
            }
            None => Vec::with_capacity(len),
        }
    }

    /// `len` bytes, each `value`.
    #[cfg_attr(not(feature = "prores"), allow(dead_code))]
    pub(super) fn filled(&self, len: usize, value: u8) -> Vec<u8> {
        let mut b = self.take(len);
        b.resize(len, value);
        b
    }

    /// `buffer` as plane data that comes back to the pool when it's let go.
    pub(super) fn share(&self, buffer: Vec<u8>) -> Bytes {
        Bytes::from_owner(Pooled { data: buffer, pool: self.0.clone() })
    }
}

struct Pooled {
    data: Vec<u8>,
    pool: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl AsRef<[u8]> for Pooled {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for Pooled {
    fn drop(&mut self) {
        let data = std::mem::take(&mut self.data);
        let mut idle = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < POOL_KEEPS {
            idle.push(data);
        }
    }
}
