//! Where there's no Metal: the same types, which never load.

use std::path::Path;
use std::sync::Arc;

use crate::Error;

pub struct Realtime;

impl Realtime {
    pub fn load(_path: &Path, _lookahead: usize) -> Result<Arc<Realtime>, Error> {
        Err(Error::Unsupported)
    }
    pub fn latency(&self) -> usize {
        0
    }
    pub fn stream(self: &Arc<Self>) -> Result<Stream, Error> {
        Err(Error::Unsupported)
    }
}

pub struct Stream;

impl Stream {
    pub fn push(&mut self, _input: &[f32], _out: &mut Vec<f32>) -> Result<(), Error> {
        Err(Error::Unsupported)
    }
}

pub struct Offline;

impl Offline {
    pub fn load(_path: &Path) -> Result<Offline, Error> {
        Err(Error::Unsupported)
    }
    pub fn isolate(&self, _audio: &[f32], _progress: impl FnMut(f32)) -> Result<Vec<f32>, Error> {
        Err(Error::Unsupported)
    }
}
