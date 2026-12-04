//! HEIF still images (HEIC), from ISO/IEC 23008-12 and the ISO base media file format: the
//! primary item, its HEVC tiles and grid, size, colour, rotation and mirroring. The tiles are
//! HEVC pictures; on Windows Lightair's own Direct3D 11 decoding decodes them
//! (`decode::windows::heif`), so HEIC needs neither WIC's HEIF nor the HEVC extension.
//!
//! - [`parse`]: what the file holds, without decoding.
//! - [`assemble`]: decoded tiles (NV12, P010 or planar 4:2:0/4:2:2/4:4:4) into the picture,
//!   converted to RGBA, cropped, rotated and mirrored. HEIC pictures are opaque here: an alpha
//!   auxiliary image is not read.

use bytes::Bytes;

use crate::decode::{CpuImage, PixelFormat, Plane};
use crate::packet::Colour;
use crate::{Error, Result};

/// The primary image of a HEIF file, ready to decode.
#[derive(Debug, Clone, PartialEq)]
pub struct HeifImage {
    /// The tiles' `hvcC` (box payload).
    pub hvcc: Vec<u8>,
    /// Each tile's data (length-prefixed NAL units), row by row; one for an image without a grid.
    pub tiles: Vec<Bytes>,
    pub columns: u32,
    pub rows: u32,
    /// A tile's coded size (`ispe`).
    pub tile_size: (u32, u32),
    /// The image's size before rotation (the grid's output size, or the tile's).
    pub size: (u32, u32),
    /// Quarter turns anticlockwise (`irot`), then a mirror (`imir`: `Some(0)` about a vertical
    /// axis, `Some(1)` a horizontal one).
    pub rotation: u8,
    pub mirror: Option<u8>,
    /// `colr` `nclx`, when given.
    pub colour: Option<Colour>,
}

impl HeifImage {
    /// The size it's shown at (rotation applied).
    pub fn shown_size(&self) -> (u32, u32) {
        if self.rotation % 2 == 1 { (self.size.1, self.size.0) } else { self.size }
    }
}

struct Boxes<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Iterator for Boxes<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let d = self.data.get(self.at..)?;
        if d.len() < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes(d[0..4].try_into().ok()?) as usize;
        let kind: [u8; 4] = d[4..8].try_into().ok()?;
        let (header, size) = match size32 {
            1 => (16, u64::from_be_bytes(d.get(8..16)?.try_into().ok()?) as usize),
            0 => (8, d.len()),
            n => (8, n),
        };
        if size < header || size > d.len() {
            return None;
        }
        self.at += size;
        Some((kind, &d[header..size]))
    }
}

fn boxes(data: &[u8]) -> Boxes<'_> {
    Boxes { data, at: 0 }
}

fn find<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data).find(|(k, _)| k == kind).map(|(_, b)| b)
}

/// Reads big-endian numbers from a box payload.
struct Cursor<'a> {
    d: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn uint(&mut self, bytes: usize) -> Option<u64> {
        let s = self.d.get(self.at..self.at + bytes)?;
        self.at += bytes;
        Some(s.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64))
    }

    fn u8(&mut self) -> Option<u8> {
        self.uint(1).map(|v| v as u8)
    }

    fn u16(&mut self) -> Option<u16> {
        self.uint(2).map(|v| v as u16)
    }

    fn u32(&mut self) -> Option<u32> {
        self.uint(4).map(|v| v as u32)
    }

    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.d.get(self.at..self.at + n)?;
        self.at += n;
        Some(s)
    }
}

struct Item {
    id: u32,
    kind: [u8; 4],
}

struct Location {
    id: u32,
    method: u8,
    base: u64,
    extents: Vec<(u64, u64)>,
}

/// A property of `ipco`, by kind and payload.
type Property<'a> = ([u8; 4], &'a [u8]);

fn bad(what: &str) -> Error {
    Error::Invalid(format!("HEIF: {what}"))
}

/// Reads a HEIF file's primary image: its tiles, grid and transformations.
pub fn parse(file: &[u8]) -> Result<HeifImage> {
    let meta = find(file, b"meta").ok_or_else(|| bad("no meta box"))?;
    let meta = meta.get(4..).ok_or_else(|| bad("a short meta box"))?;

    // pitm
    let pitm = find(meta, b"pitm").ok_or_else(|| bad("no primary item"))?;
    let mut c = Cursor { d: pitm, at: 0 };
    let version = c.u8().ok_or_else(|| bad("pitm"))?;
    c.uint(3);
    let primary = if version == 0 { c.u16().map(u32::from) } else { c.u32() }.ok_or_else(|| bad("pitm"))?;

    // iinf
    let iinf = find(meta, b"iinf").ok_or_else(|| bad("no item list"))?;
    let mut c = Cursor { d: iinf, at: 0 };
    let version = c.u8().ok_or_else(|| bad("iinf"))?;
    c.uint(3);
    let count = if version == 0 { c.u16().map(u32::from) } else { c.u32() }.ok_or_else(|| bad("iinf"))?;
    let mut items = Vec::new();
    for (kind, body) in boxes(&iinf[c.at..]).take(count as usize) {
        if &kind != b"infe" {
            continue;
        }
        let mut e = Cursor { d: body, at: 0 };
        let Some(v) = e.u8() else { continue };
        e.uint(3);
        if v < 2 {
            continue;
        }
        let id = if v == 2 { e.u16().map(u32::from) } else { e.u32() };
        e.u16();
        let kind = e.bytes(4).and_then(|k| <[u8; 4]>::try_from(k).ok());
        if let (Some(id), Some(kind)) = (id, kind) {
            items.push(Item { id, kind });
        }
    }

    // iloc
    let iloc = find(meta, b"iloc").ok_or_else(|| bad("no item locations"))?;
    let locations = parse_iloc(iloc).ok_or_else(|| bad("damaged item locations"))?;
    let idat = find(meta, b"idat").unwrap_or(&[]);
    let item_data = |id: u32| -> Result<Bytes> {
        let loc = locations.iter().find(|l| l.id == id).ok_or_else(|| bad("an item without a location"))?;
        let mut out = Vec::new();
        let source = match loc.method {
            0 => file,
            1 => idat,
            _ => return Err(bad("an item stored in another item")),
        };
        for &(offset, length) in &loc.extents {
            let start = (loc.base + offset) as usize;
            let len = if length == 0 { source.len().saturating_sub(start) } else { length as usize };
            out.extend_from_slice(source.get(start..start + len).ok_or_else(|| bad("an item past the end"))?);
        }
        Ok(Bytes::from(out))
    };

    // iprp: properties and their associations
    let iprp = find(meta, b"iprp").ok_or_else(|| bad("no item properties"))?;
    let ipco = find(iprp, b"ipco").ok_or_else(|| bad("no property container"))?;
    let properties: Vec<Property> = boxes(ipco).collect();
    let ipma = find(iprp, b"ipma").ok_or_else(|| bad("no property associations"))?;
    let associations = parse_ipma(ipma).ok_or_else(|| bad("damaged property associations"))?;
    let props_of = |id: u32| -> Vec<Property> {
        associations
            .iter()
            .filter(|(i, _)| *i == id)
            .flat_map(|(_, list)| list.iter())
            .filter_map(|&index| index.checked_sub(1).and_then(|i| properties.get(i as usize)).copied())
            .collect()
    };

    // iref: a grid's tiles
    let mut dimg: Vec<u32> = Vec::new();
    if let Some(iref) = find(meta, b"iref") {
        let mut c = Cursor { d: iref, at: 0 };
        let version = c.u8().unwrap_or(0);
        c.uint(3);
        for (kind, body) in boxes(&iref[4..]) {
            let mut r = Cursor { d: body, at: 0 };
            let id_size = if version == 0 { 2 } else { 4 };
            let Some(from) = r.uint(id_size) else { continue };
            let Some(count) = r.u16() else { continue };
            if &kind == b"dimg" && from as u32 == primary {
                for _ in 0..count {
                    if let Some(to) = r.uint(id_size) {
                        dimg.push(to as u32);
                    }
                }
            }
        }
    }

    let primary_item = items.iter().find(|i| i.id == primary).ok_or_else(|| bad("the primary item isn't listed"))?;
    let primary_props = props_of(primary);
    let mut image = HeifImage {
        hvcc: Vec::new(),
        tiles: Vec::new(),
        columns: 1,
        rows: 1,
        tile_size: (0, 0),
        size: (0, 0),
        rotation: 0,
        mirror: None,
        colour: None,
    };
    let tile_ids: Vec<u32> = match &primary_item.kind {
        b"hvc1" => vec![primary],
        b"grid" => {
            let g = item_data(primary)?;
            let mut c = Cursor { d: &g, at: 0 };
            c.u8();
            let flags = c.u8().ok_or_else(|| bad("grid"))?;
            image.rows = c.u8().ok_or_else(|| bad("grid"))? as u32 + 1;
            image.columns = c.u8().ok_or_else(|| bad("grid"))? as u32 + 1;
            let big = flags & 1 != 0;
            let (w, h) = if big { (c.u32(), c.u32()) } else { (c.u16().map(u32::from), c.u16().map(u32::from)) };
            image.size = (w.ok_or_else(|| bad("grid"))?, h.ok_or_else(|| bad("grid"))?);
            if dimg.len() != (image.rows * image.columns) as usize {
                return Err(bad("a grid whose tiles don't match its size"));
            }
            dimg.clone()
        }
        other => {
            return Err(Error::NoDecoder(format!("HEIF images of type {}", String::from_utf8_lossy(other))));
        }
    };
    for id in &tile_ids {
        let item = items.iter().find(|i| i.id == *id).ok_or_else(|| bad("a tile isn't listed"))?;
        if &item.kind != b"hvc1" {
            return Err(Error::NoDecoder(format!("HEIF tiles of type {}", String::from_utf8_lossy(&item.kind))));
        }
        image.tiles.push(item_data(*id)?);
    }
    let first_props = props_of(tile_ids[0]);
    for (kind, body) in &first_props {
        match kind {
            b"hvcC" => image.hvcc = body.to_vec(),
            b"ispe" if body.len() >= 12 => {
                let w = u32::from_be_bytes(body[4..8].try_into().unwrap_or_default());
                let h = u32::from_be_bytes(body[8..12].try_into().unwrap_or_default());
                image.tile_size = (w, h);
            }
            _ => {}
        }
    }
    if image.hvcc.is_empty() {
        return Err(bad("tiles without an hvcC"));
    }
    if image.size == (0, 0) {
        image.size = image.tile_size;
    }
    for (kind, body) in primary_props.iter().chain(if tile_ids[0] == primary { [].iter() } else { first_props.iter() })
    {
        match kind {
            b"irot" if !body.is_empty() => image.rotation = body[0] & 3,
            b"imir" if !body.is_empty() => image.mirror = Some(body[0] & 1),
            b"colr" if body.len() >= 11 && &body[0..4] == b"nclx" && image.colour.is_none() => {
                image.colour = Some(Colour {
                    primaries: u16::from_be_bytes([body[4], body[5]]) as u8,
                    transfer: u16::from_be_bytes([body[6], body[7]]) as u8,
                    matrix: u16::from_be_bytes([body[8], body[9]]) as u8,
                    full_range: body[10] & 0x80 != 0,
                });
            }
            _ => {}
        }
    }
    if image.size.0 == 0 || image.size.1 == 0 || image.tile_size.0 == 0 || image.tile_size.1 == 0 {
        return Err(bad("an image without a size"));
    }
    Ok(image)
}

fn parse_iloc(b: &[u8]) -> Option<Vec<Location>> {
    let mut c = Cursor { d: b, at: 0 };
    let version = c.u8()?;
    c.uint(3);
    let sizes = c.u8()?;
    let (offset_size, length_size) = ((sizes >> 4) as usize, (sizes & 15) as usize);
    let sizes2 = c.u8()?;
    let base_size = (sizes2 >> 4) as usize;
    let index_size = if version >= 1 { (sizes2 & 15) as usize } else { 0 };
    let count = if version < 2 { c.u16()? as u32 } else { c.u32()? };
    let mut out = Vec::new();
    for _ in 0..count {
        let id = if version < 2 { c.u16()? as u32 } else { c.u32()? };
        let method = if version >= 1 { (c.u16()? & 15) as u8 } else { 0 };
        c.u16()?;
        let base = c.uint(base_size)?;
        let extents = c.u16()?;
        let mut list = Vec::new();
        for _ in 0..extents {
            if index_size > 0 {
                c.uint(index_size)?;
            }
            list.push((c.uint(offset_size)?, c.uint(length_size)?));
        }
        out.push(Location { id, method, base, extents: list });
    }
    Some(out)
}

fn parse_ipma(b: &[u8]) -> Option<Vec<(u32, Vec<u16>)>> {
    let mut c = Cursor { d: b, at: 0 };
    let version = c.u8()?;
    let flags = c.uint(3)?;
    let count = c.u32()?;
    let mut out = Vec::new();
    for _ in 0..count {
        let id = if version < 1 { c.u16()? as u32 } else { c.u32()? };
        let n = c.u8()?;
        let mut list = Vec::new();
        for _ in 0..n {
            let index = if flags & 1 != 0 { c.u16()? & 0x7fff } else { (c.u8()? & 0x7f) as u16 };
            list.push(index);
        }
        out.push((id, list));
    }
    Some(out)
}

/// YCbCr to RGB coefficients (Kr, Kb) for a matrix code point (BT.601 when unspecified).
fn coefficients(matrix: u8) -> (f32, f32) {
    match matrix {
        1 => (0.2126, 0.0722),
        9 | 10 => (0.2627, 0.0593),
        4 => (0.30, 0.11),
        7 => (0.212, 0.087),
        _ => (0.299, 0.114),
    }
}

/// A decoded tile's sample at (x, y) as (Y, Cb, Cr) in 0..1.
fn sample(t: &CpuImage, x: usize, y: usize) -> (f32, f32, f32) {
    let p = &t.planes;
    match t.format {
        PixelFormat::Nv12 => {
            let yy = p[0].data[y * p[0].stride + x] as f32 / 255.0;
            let c = (y / 2) * p[1].stride + (x / 2) * 2;
            (yy, p[1].data[c] as f32 / 255.0, p[1].data[c + 1] as f32 / 255.0)
        }
        PixelFormat::P010 => {
            let at = |plane: &Plane, i: usize| u16::from_le_bytes([plane.data[i], plane.data[i + 1]]) as f32 / 65535.0;
            let c = (y / 2) * p[1].stride + (x / 2) * 4;
            (at(&p[0], y * p[0].stride + x * 2), at(&p[1], c), at(&p[1], c + 2))
        }
        PixelFormat::Yuv { depth, chroma_shift: (sx, sy) } => {
            let max = ((1u32 << depth) - 1) as f32;
            let at = |plane: &Plane, px: usize, py: usize| -> f32 {
                if depth == 8 {
                    plane.data[py * plane.stride + px] as f32 / 255.0
                } else {
                    let i = py * plane.stride + px * 2;
                    u16::from_le_bytes([plane.data[i], plane.data[i + 1]]) as f32 / max
                }
            };
            let (cx, cy) = (x >> sx, y >> sy);
            (at(&p[0], x, y), at(&p[1], cx, cy), at(&p[2], cx, cy))
        }
        _ => (0.0, 0.5, 0.5),
    }
}

/// The picture from its decoded tiles (row by row, as [`HeifImage::tiles`]): RGBA8 (opaque, so
/// premultiplied too), tightly packed, cropped to the image's size, rotated and mirrored.
/// `stream_colour` is the tiles' own (from their VUI), used where the file has no `colr`.
pub fn assemble(image: &HeifImage, tiles: &[CpuImage], stream_colour: Colour) -> Result<CpuImage> {
    if tiles.len() != image.tiles.len() {
        return Err(bad("tiles missing"));
    }
    let colour = image.colour.unwrap_or(stream_colour);
    let (kr, kb) = coefficients(colour.matrix);
    let kg = 1.0 - kr - kb;
    let full = colour.full_range;
    let (w, h) = image.size;
    let (tw, th) = image.tile_size;
    let mut rgba = vec![255u8; (w * h * 4) as usize];
    for (i, t) in tiles.iter().enumerate() {
        let (col, row) = (i as u32 % image.columns, i as u32 / image.columns);
        let (ox, oy) = (col * tw, row * th);
        for ty in 0..(t.height.min(th)) {
            let y = oy + ty;
            if y >= h {
                break;
            }
            for tx in 0..(t.width.min(tw)) {
                let x = ox + tx;
                if x >= w {
                    break;
                }
                let (yy, cb, cr) = sample(t, tx as usize, ty as usize);
                let (yy, cb, cr) = if full {
                    (yy, cb - 0.5, cr - 0.5)
                } else {
                    ((yy - 16.0 / 255.0) * 255.0 / 219.0, (cb - 0.5) * 255.0 / 224.0, (cr - 0.5) * 255.0 / 224.0)
                };
                let r = yy + 2.0 * (1.0 - kr) * cr;
                let b = yy + 2.0 * (1.0 - kb) * cb;
                let g = (yy - kr * r - kb * b) / kg;
                let at = ((y * w + x) * 4) as usize;
                for (k, v) in [r, g, b].into_iter().enumerate() {
                    rgba[at + k] = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                }
            }
        }
    }
    let (rgba, w, h) = transform(rgba, w, h, image.rotation, image.mirror);
    Ok(CpuImage {
        width: w,
        height: h,
        format: PixelFormat::Rgba8,
        planes: vec![Plane { data: Bytes::from(rgba), stride: w as usize * 4 }],
    })
}

/// `irot` (quarter turns anticlockwise), then `imir` (0: about a vertical axis, left and right
/// swapped; 1: about a horizontal axis).
fn transform(rgba: Vec<u8>, w: u32, h: u32, rotation: u8, mirror: Option<u8>) -> (Vec<u8>, u32, u32) {
    let (mut data, mut w, mut h) = (rgba, w as usize, h as usize);
    for _ in 0..rotation % 4 {
        // one quarter turn anticlockwise: (x, y) goes to (y, w - 1 - x)
        let mut out = vec![0u8; data.len()];
        for y in 0..h {
            for x in 0..w {
                let (nx, ny) = (y, w - 1 - x);
                let src = (y * w + x) * 4;
                let dst = (ny * h + nx) * 4;
                out[dst..dst + 4].copy_from_slice(&data[src..src + 4]);
            }
        }
        data = out;
        (w, h) = (h, w);
    }
    if let Some(axis) = mirror {
        let mut out = vec![0u8; data.len()];
        for y in 0..h {
            for x in 0..w {
                let (nx, ny) = if axis == 0 { (w - 1 - x, y) } else { (x, h - 1 - y) };
                let src = (y * w + x) * 4;
                let dst = (ny * w + nx) * 4;
                out[dst..dst + 4].copy_from_slice(&data[src..src + 4]);
            }
        }
        data = out;
    }
    (data, w as u32, h as u32)
}
