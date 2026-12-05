//! Lightair's own media reading as the renderer uses it: the colour of a decoded picture
//! (`convert`, against the standards' formulas) and what [`NativeBackend`] answers about a
//! file, in the sizes, frames and thumbnails the Editor shows. The media are made here (VP9
//! clips from lightair-encode, PNGs, WAVs). Tests that draw skip themselves without a GPU.

mod colour;
mod native;
mod support;
