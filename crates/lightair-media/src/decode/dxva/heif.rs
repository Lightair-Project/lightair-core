//! HEIF still images (HEIC) and AVIF, from ISO/IEC 23008-12, the ISO base media file format and
//! the AV1 Image File Format: the primary item, its tiles and grid, size, colour, clean aperture,
//! rotation and mirroring, and for AVIF the alpha auxiliary image. HEIC tiles are HEVC pictures;
//! on Windows Lightair's own Direct3D 11 decoding decodes them (`decode::windows::heif`), so HEIC
//! needs neither WIC's HEIF nor the HEVC extension. AVIF items are AV1 pictures, which rav1d
//! decodes ([`decode_avif`]).
//!
//! - [`parse`]: what the file holds, without decoding.
//! - [`assemble`], [`assemble_with_alpha`]: decoded tiles (NV12, P010 or planar
//!   4:0:0/4:2:0/4:2:2/4:4:4) into the picture, converted to RGBA, cropped, rotated and
//!   mirrored. HEIC pictures are opaque here: an alpha auxiliary image is read for AVIF only.
//! - [`decode_avif`], [`avif_size`]: an AVIF file to its picture (premultiplied RGBA8), and its size.

use bytes::Bytes;

use crate::decode::{CpuImage, PixelFormat, Plane};
use crate::packet::Colour;
use crate::{Error, Result};

/// What an image's tiles are coded in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileCodec {
    Hevc,
    Av1,
}

/// An AVIF picture's alpha plane: a monochrome AV1 image of the same size, as tiles like the
/// colour image's.
#[derive(Debug, Clone, PartialEq)]
pub struct AlphaImage {
    /// The tiles' `av1C` (box payload).
    pub config: Vec<u8>,
    pub tiles: Vec<Bytes>,
    pub columns: u32,
    pub rows: u32,
    pub tile_size: (u32, u32),
    pub size: (u32, u32),
    /// The colour image's samples already carry the alpha (`prem`).
    pub premultiplied: bool,
}

/// The primary image of a HEIF file, ready to decode.
#[derive(Debug, Clone, PartialEq)]
pub struct HeifImage {
    pub codec: TileCodec,
    /// The tiles' `av1C` (box payload), for AV1 tiles.
    pub av1c: Vec<u8>,
    /// The alpha plane (AV1 only), when the file has one.
    pub alpha: Option<AlphaImage>,
    /// Bits per channel of the coded image (`pixi`), when given.
    pub depth: Option<u8>,
    /// The clean aperture (`clap`) as (x, y, width, height) of the image before rotation.
    pub crop: Option<(u32, u32, u32, u32)>,
    /// The tiles' `hvcC` (box payload), for HEVC tiles.
    pub hvcc: Vec<u8>,
    /// Each tile's data (length-prefixed NAL units), row by row; one for an image without a grid.
    pub tiles: Vec<Bytes>,
    pub columns: u32,
    pub rows: u32,
    /// A tile's coded size (`ispe`).
    pub tile_size: (u32, u32),
    /// The image's size before rotation (the grid's output size, or the tile's).
    pub size: (u32, u32),
    /// Quarter turns anticlockwise (`irot`), then a mirror (`imir`: `Some(0)` swaps top and
    /// bottom, `Some(1)` left and right).
    pub rotation: u8,
    pub mirror: Option<u8>,
    /// `colr` `nclx`, when given.
    pub colour: Option<Colour>,
}

impl HeifImage {
    /// The size it's shown at (rotation applied).
    pub fn shown_size(&self) -> (u32, u32) {
        let size = self.crop.map_or(self.size, |c| (c.2, c.3));
        if self.rotation % 2 == 1 { (size.1, size.0) } else { size }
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

    // iref: a grid's tiles, an alpha image's link to its picture
    let mut refs: Vec<([u8; 4], u32, Vec<u32>)> = Vec::new();
    if let Some(iref) = find(meta, b"iref") {
        let mut c = Cursor { d: iref, at: 0 };
        let version = c.u8().unwrap_or(0);
        c.uint(3);
        for (kind, body) in boxes(iref.get(4..).unwrap_or(&[])) {
            let mut r = Cursor { d: body, at: 0 };
            let id_size = if version == 0 { 2 } else { 4 };
            let Some(from) = r.uint(id_size) else { continue };
            let Some(count) = r.u16() else { continue };
            let to: Vec<u32> = (0..count).filter_map(|_| r.uint(id_size).map(|t| t as u32)).collect();
            refs.push((kind, from as u32, to));
        }
    }
    let refs_of = |kind: &[u8; 4], from: u32| -> Vec<u32> {
        refs.iter().filter(|r| &r.0 == kind && r.1 == from).flat_map(|r| r.2.iter().copied()).collect()
    };

    let primary_item = items.iter().find(|i| i.id == primary).ok_or_else(|| bad("the primary item isn't listed"))?;
    let primary_props = props_of(primary);

    // an item's tiles and grid: a coded picture is its own only tile
    let layout = |id: u32, kind: &[u8; 4]| -> Result<Layout> {
        match kind {
            b"hvc1" | b"av01" => Ok(Layout { tile_ids: vec![id], columns: 1, rows: 1, size: (0, 0) }),
            b"grid" => {
                let g = item_data(id)?;
                let mut c = Cursor { d: &g, at: 0 };
                c.u8();
                let flags = c.u8().ok_or_else(|| bad("grid"))?;
                let rows = c.u8().ok_or_else(|| bad("grid"))? as u32 + 1;
                let columns = c.u8().ok_or_else(|| bad("grid"))? as u32 + 1;
                let big = flags & 1 != 0;
                let (w, h) = if big { (c.u32(), c.u32()) } else { (c.u16().map(u32::from), c.u16().map(u32::from)) };
                let size = (w.ok_or_else(|| bad("grid"))?, h.ok_or_else(|| bad("grid"))?);
                let tile_ids = refs_of(b"dimg", id);
                if tile_ids.len() != (rows * columns) as usize {
                    return Err(bad("a grid whose tiles don't match its size"));
                }
                Ok(Layout { tile_ids, columns, rows, size })
            }
            other => Err(Error::NoDecoder(format!("HEIF images of type {}", String::from_utf8_lossy(other)))),
        }
    };
    // the tiles' data, their kind and their properties (`ispe`, the codec configuration)
    let load_tiles = |ids: &[u32]| -> Result<(Vec<Bytes>, [u8; 4], Vec<Property>)> {
        let mut kind = [0u8; 4];
        let mut tiles = Vec::new();
        for (n, id) in ids.iter().enumerate() {
            let item = items.iter().find(|i| i.id == *id).ok_or_else(|| bad("a tile isn't listed"))?;
            if n == 0 {
                kind = item.kind;
            }
            if item.kind != kind || !matches!(&item.kind, b"hvc1" | b"av01") {
                return Err(Error::NoDecoder(format!("HEIF tiles of type {}", String::from_utf8_lossy(&item.kind))));
            }
            tiles.push(item_data(*id)?);
        }
        Ok((tiles, kind, props_of(ids[0])))
    };
    let ispe = |props: &[Property]| -> (u32, u32) {
        props
            .iter()
            .find(|(k, b)| k == b"ispe" && b.len() >= 12)
            .map(|(_, b)| {
                (
                    u32::from_be_bytes(b[4..8].try_into().unwrap_or_default()),
                    u32::from_be_bytes(b[8..12].try_into().unwrap_or_default()),
                )
            })
            .unwrap_or((0, 0))
    };

    let main = layout(primary, &primary_item.kind)?;
    let (tiles, tile_kind, first_props) = load_tiles(&main.tile_ids)?;
    let mut image = HeifImage {
        codec: if &tile_kind == b"av01" { TileCodec::Av1 } else { TileCodec::Hevc },
        av1c: Vec::new(),
        alpha: None,
        depth: None,
        crop: None,
        hvcc: Vec::new(),
        tiles,
        columns: main.columns,
        rows: main.rows,
        tile_size: ispe(&first_props),
        size: main.size,
        rotation: 0,
        mirror: None,
        colour: None,
    };
    for (kind, body) in &first_props {
        match kind {
            b"hvcC" => image.hvcc = body.to_vec(),
            b"av1C" => image.av1c = body.to_vec(),
            _ => {}
        }
    }
    if image.codec == TileCodec::Hevc && image.hvcc.is_empty() {
        return Err(bad("tiles without an hvcC"));
    }
    if image.codec == TileCodec::Av1 && image.av1c.len() < 4 {
        return Err(bad("tiles without an av1C"));
    }
    if image.size == (0, 0) {
        image.size = image.tile_size;
    }
    for (kind, body) in
        primary_props.iter().chain(if main.tile_ids[0] == primary { [].iter() } else { first_props.iter() })
    {
        match kind {
            b"irot" if !body.is_empty() => image.rotation = body[0] & 3,
            b"imir" if !body.is_empty() => image.mirror = Some(body[0] & 1),
            b"pixi" if body.len() >= 6 && image.depth.is_none() => image.depth = Some(body[5]),
            b"clap" if body.len() >= 32 && image.crop.is_none() => {
                let n = |at: usize| u32::from_be_bytes(body[at..at + 4].try_into().unwrap_or_default());
                let (wn, wd, hn, hd) = (n(0) as i64, n(4) as i64, n(8) as i64, n(12) as i64);
                // the offsets are signed
                let (xn, xd, yn, yd) = (n(16) as i32 as i64, n(20) as i64, n(24) as i32 as i64, n(28) as i64);
                if wd > 0 && hd > 0 && xd > 0 && yd > 0 {
                    let (cw, ch) = (wn / wd, hn / hd);
                    let (iw, ih) = (image.size.0 as i64, image.size.1 as i64);
                    // the aperture's centre is the picture's centre moved by the offset
                    let x = (iw - cw) / 2 + xn / xd;
                    let y = (ih - ch) / 2 + yn / yd;
                    if cw > 0 && ch > 0 && x >= 0 && y >= 0 && x + cw <= iw && y + ch <= ih {
                        image.crop = Some((x as u32, y as u32, cw as u32, ch as u32));
                    }
                }
            }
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

    // an AVIF picture's alpha: an item that is an auxiliary image (`auxl`) of the primary one, of
    // the alpha type
    if image.codec == TileCodec::Av1 {
        let alpha_item = refs.iter().filter(|r| &r.0 == b"auxl" && r.2.contains(&primary)).map(|r| r.1).find(|&id| {
            props_of(id).iter().any(|(k, b)| {
                k == b"auxC" && b.len() > 4 && {
                    let urn = String::from_utf8_lossy(&b[4..]);
                    urn.contains(":auxiliary:alpha") || urn.contains(":auxid:1")
                }
            })
        });
        if let Some(id) = alpha_item {
            let item = items.iter().find(|i| i.id == id).ok_or_else(|| bad("the alpha image isn't listed"))?;
            let lay = layout(id, &item.kind)?;
            let (tiles, kind, props) = load_tiles(&lay.tile_ids)?;
            if &kind != b"av01" {
                return Err(Error::NoDecoder("HEIF alpha that isn't AV1".into()));
            }
            let config = props.iter().find(|(k, _)| k == b"av1C").map(|(_, b)| b.to_vec()).unwrap_or_default();
            let tile_size = ispe(&props);
            let size = if lay.size == (0, 0) { tile_size } else { lay.size };
            if config.len() < 4 || tile_size.0 == 0 || tile_size.1 == 0 {
                return Err(bad("an alpha image without a configuration or size"));
            }
            image.alpha = Some(AlphaImage {
                config,
                tiles,
                columns: lay.columns,
                rows: lay.rows,
                tile_size,
                size,
                // `prem` runs from the colour item to the alpha item; files that put it the other
                // way round are read the same
                premultiplied: refs_of(b"prem", primary).contains(&id) || refs_of(b"prem", id).contains(&primary),
            });
        }
    }
    Ok(image)
}

/// How an item's picture is cut into coded tiles.
struct Layout {
    tile_ids: Vec<u32>,
    columns: u32,
    rows: u32,
    /// The grid's output size; zero for a picture that's its own tile.
    size: (u32, u32),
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
    assemble_with_alpha(image, tiles, &[], stream_colour)
}

/// [`assemble`] with the alpha plane's decoded tiles (the same grid as the alpha image's own):
/// the result is premultiplied RGBA8. With no alpha tiles the picture is opaque.
pub fn assemble_with_alpha(
    image: &HeifImage,
    tiles: &[CpuImage],
    alpha: &[CpuImage],
    stream_colour: Colour,
) -> Result<CpuImage> {
    if tiles.len() != image.tiles.len() {
        return Err(bad("tiles missing"));
    }
    let alpha_plane = match (&image.alpha, alpha.is_empty()) {
        (Some(a), false) => {
            if alpha.len() != a.tiles.len() {
                return Err(bad("alpha tiles missing"));
            }
            Some(assemble_alpha(a, alpha, image.size))
        }
        _ => None,
    };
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
                let at = ((y * w + x) * 4) as usize;
                let (r, g, b) = if colour.matrix == 0 {
                    // identity: green, blue and red are coded as Y, Cb and Cr
                    let range = |v: f32| if full { v } else { (v - 16.0 / 255.0) * 255.0 / 219.0 };
                    (range(cr), range(yy), range(cb))
                } else {
                    let (yy, cb, cr) = if full {
                        (yy, cb - 0.5, cr - 0.5)
                    } else {
                        ((yy - 16.0 / 255.0) * 255.0 / 219.0, (cb - 0.5) * 255.0 / 224.0, (cr - 0.5) * 255.0 / 224.0)
                    };
                    let r = yy + 2.0 * (1.0 - kr) * cr;
                    let b = yy + 2.0 * (1.0 - kb) * cb;
                    ((r), (yy - kr * r - kb * b) / kg, b)
                };
                for (k, v) in [r, g, b].into_iter().enumerate() {
                    rgba[at + k] = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                }
            }
        }
    }
    if let (Some(plane), Some(a)) = (&alpha_plane, &image.alpha) {
        for (px, &al) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(plane) {
            px[3] = al;
            if !a.premultiplied && al != 255 {
                for c in &mut px[..3] {
                    *c = ((*c as u32 * al as u32 + 127) / 255) as u8;
                }
            }
        }
    }
    let (rgba, w, h) = match image.crop {
        Some((x, y, cw, ch)) => {
            let mut out = Vec::with_capacity((cw * ch * 4) as usize);
            for row in y..y + ch {
                let at = ((row * w + x) * 4) as usize;
                out.extend_from_slice(&rgba[at..at + cw as usize * 4]);
            }
            (out, cw, ch)
        }
        None => (rgba, w, h),
    };
    let (rgba, w, h) = transform(rgba, w, h, image.rotation, image.mirror);
    Ok(CpuImage {
        width: w,
        height: h,
        format: PixelFormat::Rgba8,
        planes: vec![Plane { data: Bytes::from(rgba), stride: w as usize * 4 }],
    })
}

/// The alpha plane (8-bit, `size` of the colour image) from its decoded tiles: the luma of each,
/// full range as the AVIF alpha is.
fn assemble_alpha(a: &AlphaImage, tiles: &[CpuImage], size: (u32, u32)) -> Vec<u8> {
    let (w, h) = size;
    let (tw, th) = a.tile_size;
    let mut out = vec![255u8; (w * h) as usize];
    for (i, t) in tiles.iter().enumerate() {
        let (col, row) = (i as u32 % a.columns, i as u32 / a.columns);
        let (ox, oy) = (col * tw, row * th);
        for ty in 0..t.height.min(th) {
            let y = oy + ty;
            if y >= h {
                break;
            }
            for tx in 0..t.width.min(tw) {
                let x = ox + tx;
                if x >= w {
                    break;
                }
                let (v, _, _) = sample(t, tx as usize, ty as usize);
                out[(y * w + x) as usize] = (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        }
    }
    out
}

/// An AVIF file's picture as premultiplied RGBA8, upright. The AV1 items (tiles, and the alpha
/// plane's) are decoded by rav1d.
#[cfg(feature = "av1")]
pub fn decode_avif(file: &[u8]) -> Result<CpuImage> {
    let image = parse(file)?;
    if image.codec != TileCodec::Av1 {
        return Err(Error::NoDecoder("AVIF with tiles that aren't AV1".into()));
    }
    let (tiles, colour) = decode_av1_items(&image.av1c, &image.tiles, image.tile_size)?;
    let alpha = match &image.alpha {
        Some(a) => decode_av1_items(&a.config, &a.tiles, a.tile_size)?.0,
        None => Vec::new(),
    };
    assemble_with_alpha(&image, &tiles, &alpha, colour)
}

/// The size an AVIF file's picture is shown at (rotation applied), from its boxes alone.
pub fn avif_size(file: &[u8]) -> Result<(u32, u32)> {
    Ok(parse(file)?.shown_size())
}

/// Decodes AV1 items (each a keyframe with the shared `av1C`), and the colour the first picture's
/// sequence header gives.
#[cfg(feature = "av1")]
fn decode_av1_items(av1c: &[u8], items: &[Bytes], size: (u32, u32)) -> Result<(Vec<CpuImage>, Colour)> {
    use crate::decode::{Pixels, VideoDecoder, VideoOptions};
    use crate::packet::{Codec, Packet, Rotation, Track, TrackKind, VideoInfo};
    use crate::time::{Rational, Timebase};

    let track = Track {
        index: 0,
        id: 1,
        kind: TrackKind::Video,
        codec: Codec::Av1,
        config: Bytes::from(av1c.to_vec()),
        alpha_config: None,
        timebase: Timebase::new(1, 1),
        duration: Some(items.len() as i64),
        samples: Some(items.len() as u64),
        video: Some(VideoInfo {
            width: size.0,
            height: size.1,
            rotation: Rotation::None,
            flip: false,
            pixel_aspect: Rational::new(1, 1),
            colour: Colour::UNSPECIFIED,
            frame_rate: None,
            bit_depth: 8,
            chroma_shift: (1, 1),
            alpha: false,
        }),
        audio: None,
        language: None,
        title: None,
        default: true,
    };
    let mut decoder = crate::decode::soft::av1::decoder(&track, VideoOptions { gpu: false, keep_depth: true })?;
    let mut out: Vec<Option<CpuImage>> = vec![None; items.len()];
    let mut colour = None;
    let mut take = |decoder: &mut Box<dyn VideoDecoder>, out: &mut Vec<Option<CpuImage>>| -> Result<()> {
        while let Some(f) = decoder.receive()? {
            colour.get_or_insert(f.image.colour);
            if let (Pixels::Cpu(c), Some(slot)) = (f.image.pixels, out.get_mut(f.pts as usize)) {
                *slot = Some(c);
            }
        }
        Ok(())
    };
    for (i, data) in items.iter().enumerate() {
        let packet = Packet {
            track: 0,
            pts: i as i64,
            dts: i as i64,
            duration: 1,
            keyframe: true,
            data: data.clone(),
            alpha: None,
        };
        decoder.send(&packet)?;
        take(&mut decoder, &mut out)?;
    }
    decoder.flush()?;
    take(&mut decoder, &mut out)?;
    let tiles = out
        .into_iter()
        .enumerate()
        .map(|(i, t)| t.ok_or_else(|| bad(&format!("AV1 item {i} didn't decode"))))
        .collect::<Result<Vec<_>>>()?;
    Ok((tiles, colour.unwrap_or(Colour::UNSPECIFIED)))
}

/// `irot` (quarter turns anticlockwise), then `imir` (0: top and bottom swapped; 1: left and
/// right swapped, as ImageIO and libavif read it).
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
                let (nx, ny) = if axis == 1 { (w - 1 - x, y) } else { (x, h - 1 - y) };
                let src = (y * w + x) * 4;
                let dst = (ny * w + nx) * 4;
                out[dst..dst + 4].copy_from_slice(&data[src..src + 4]);
            }
        }
        data = out;
    }
    (data, w as u32, h as u32)
}
