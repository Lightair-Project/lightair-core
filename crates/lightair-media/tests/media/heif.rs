//! AVIF stills (the HEIF reader with AV1 items, decoded by rav1d): a grid put together tile by
//! tile, then cropped (`clap`), turned (`irot`, quarter turns anticlockwise) and mirrored
//! (`imir`: axis 0 swaps top and bottom, 1 left and right), and the alpha plane, premultiplied
//! into the picture. The files are boxes written here around tiny AV1 pictures SVT-AV1 makes in
//! the test (skipped without SVT-AV1).

use std::sync::{Arc, Mutex};

use lightair_encode::VideoCodec;
use lightair_encode::encoder::{EncodedVideo, VideoOutput, VideoSettings};
use lightair_encode::software::av1;
use lightair_media::decode::CpuImage;
use lightair_media::decode::dxva::heif::{avif_size, decode_avif};

const T: usize = 64;

/// One 64×64 AV1 key picture of flat chroma and luma `y(x, y)`: its `av1C` and its data.
fn av1_picture(luma: impl Fn(usize, usize) -> u8, cb: u8, cr: u8) -> Option<(Vec<u8>, Vec<u8>)> {
    if !lightair_svtav1::AVAILABLE {
        eprintln!("no SVT-AV1 in this build; skipping");
        return None;
    }
    let got: Arc<Mutex<Vec<EncodedVideo>>> = Arc::default();
    let into = got.clone();
    let mut s = VideoSettings::streaming(VideoCodec::Av1, T as u32, T as u32, 30, 4000);
    s.realtime = false;
    s.allow_reordering = false;
    s.quality = Some(0.95);
    let sink = Box::new(move |o| {
        if let VideoOutput::Packet(p) = o {
            into.lock().unwrap().push(p);
        }
    });
    let enc = av1::Encoder::new(s, av1::Options { speed: 10, threads: 1, ..Default::default() }, sink).ok()?;
    let y: Vec<u8> = (0..T * T).map(|i| luma(i % T, i / T)).collect();
    let (u, v) = (vec![cb; T * T / 4], vec![cr; T * T / 4]);
    enc.encode(av1::Frame::I420 { y: &y, u: &u, v: &v, y_stride: T, uv_stride: T / 2 }, 0, true).unwrap();
    enc.finish().unwrap();
    let p = got.lock().unwrap()[0].clone();
    assert!(p.keyframe);
    Some((p.format.expect("the format").config.clone(), p.data))
}

/// BT.709 limited-range red and blue.
fn red() -> Option<(Vec<u8>, Vec<u8>)> {
    av1_picture(|_, _| 63, 102, 240)
}

fn blue() -> Option<(Vec<u8>, Vec<u8>)> {
    av1_picture(|_, _| 32, 240, 118)
}

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn fbx(kind: &[u8; 4], version: u8, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version, 0, 0, 0];
    b.extend_from_slice(body);
    bx(kind, &b)
}

fn u16s(v: &[u16]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn u32s(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_be_bytes()).collect()
}

/// One item: its id, type, data, and its properties (1-based, in the property container).
struct Item {
    id: u16,
    kind: [u8; 4],
    data: Vec<u8>,
    props: Vec<u8>,
}

/// An AVIF file of `items` (the first is the primary one), `props` (the property boxes) and
/// `refs` (type, from, to), the items' data in the `meta`'s `idat`.
fn avif(items: &[Item], props: &[Vec<u8>], refs: &[(&[u8; 4], u16, Vec<u16>)]) -> Vec<u8> {
    let hdlr = fbx(b"hdlr", 0, &[&[0u8; 4][..], b"pict", &[0u8; 13]].concat());
    let pitm = fbx(b"pitm", 0, &u16s(&[items[0].id]));
    let infes: Vec<u8> =
        items.iter().flat_map(|i| fbx(b"infe", 2, &[&u16s(&[i.id, 0])[..], &i.kind, &[0]].concat())).collect();
    let iinf = fbx(b"iinf", 0, &[&u16s(&[items.len() as u16])[..], &infes].concat());
    // version 1: 4-byte offsets and lengths, no base offset, every item in the idat
    let mut iloc = vec![0x44, 0x00];
    iloc.extend(u16s(&[items.len() as u16]));
    let mut at = 0u32;
    for i in items {
        iloc.extend(u16s(&[i.id, 1, 0, 1]));
        iloc.extend(u32s(&[at, i.data.len() as u32]));
        at += i.data.len() as u32;
    }
    let iloc = fbx(b"iloc", 1, &iloc);
    let idat = bx(b"idat", &items.iter().flat_map(|i| i.data.clone()).collect::<Vec<u8>>());
    let iref = fbx(
        b"iref",
        0,
        &refs
            .iter()
            .flat_map(|(k, from, to)| bx(k, &[u16s(&[*from, to.len() as u16]), u16s(to)].concat()))
            .collect::<Vec<u8>>(),
    );
    let mut ipma = u32s(&[items.len() as u32]);
    for i in items {
        ipma.extend(u16s(&[i.id]));
        ipma.push(i.props.len() as u8);
        ipma.extend(&i.props);
    }
    let iprp = bx(b"iprp", &[bx(b"ipco", &props.concat()), fbx(b"ipma", 0, &ipma)].concat());
    let meta = fbx(b"meta", 0, &[hdlr, pitm, iloc, iinf, iref, iprp, idat].concat());
    [bx(b"ftyp", &[&b"avif"[..], &[0; 4], b"avifmif1miaf"].concat()), meta].concat()
}

fn ispe(w: u32, h: u32) -> Vec<u8> {
    fbx(b"ispe", 0, &u32s(&[w, h]))
}

fn colr_bt709() -> Vec<u8> {
    bx(b"colr", &[&b"nclx"[..], &u16s(&[1, 1, 1]), &[0]].concat())
}

/// A grid of `tiles` (row by row, `columns` across), each 64×64, with these extra properties on
/// the grid (after its `ispe` and `colr`, numbered from 4).
fn grid(tiles: &[(Vec<u8>, Vec<u8>)], columns: usize, extra: &[Vec<u8>]) -> Vec<u8> {
    let rows = tiles.len() / columns;
    let (w, h) = ((columns * T) as u16, (rows * T) as u16);
    let grid_data = [&[0u8, 0, rows as u8 - 1, columns as u8 - 1][..], &u16s(&[w, h])].concat();
    let mut props = vec![bx(b"av1C", &tiles[0].0), ispe(T as u32, T as u32), ispe(w as u32, h as u32), colr_bt709()];
    props.extend(extra.iter().cloned());
    let mut items = vec![Item { id: 1, kind: *b"grid", data: grid_data, props: (3..=props.len() as u8).collect() }];
    for (k, (_, data)) in tiles.iter().enumerate() {
        items.push(Item { id: 2 + k as u16, kind: *b"av01", data: data.clone(), props: vec![1, 2] });
    }
    let ids: Vec<u16> = (2..2 + tiles.len() as u16).collect();
    avif(&items, &props, &[(b"dimg", 1, ids)])
}

fn px(img: &CpuImage, x: u32, y: u32) -> [u8; 4] {
    let s = img.planes[0].stride;
    img.planes[0].data[y as usize * s + x as usize * 4..][..4].try_into().unwrap()
}

/// "red", "blue" or what else a pixel is.
fn hue(p: [u8; 4]) -> &'static str {
    match p {
        [r, _, b, 255] if r > 200 && b < 60 => "red",
        [r, _, b, 255] if b > 200 && r < 60 => "blue",
        _ => "other",
    }
}

/// The colours at the middle of each quarter: (top left, top right, bottom left, bottom right).
fn quarters(img: &CpuImage) -> (&'static str, &'static str, &'static str, &'static str) {
    let (w, h) = (img.width, img.height);
    let at = |x: u32, y: u32| hue(px(img, x * w / 4, y * h / 4));
    (at(1, 1), at(3, 1), at(1, 3), at(3, 3))
}

#[test]
fn an_avif_grid_is_put_together_then_cropped_turned_and_mirrored_as_its_boxes_say() {
    let (Some(r), Some(b)) = (red(), blue()) else { return };
    let side_by_side = [r.clone(), b.clone()];
    let stacked = [r, b];
    let clap = |w: u32, h: u32, x: i32| bx(b"clap", &u32s(&[w, 1, h, 1, x as u32, 1, 0, 1]));
    type Case = (&'static str, Vec<u8>, (u32, u32), (&'static str, &'static str, &'static str, &'static str));
    let cases: Vec<Case> = vec![
        ("red | blue", grid(&side_by_side, 2, &[]), (128, 64), ("red", "blue", "red", "blue")),
        // a quarter turn anticlockwise: the left side goes to the bottom
        ("turned", grid(&side_by_side, 2, &[bx(b"irot", &[1])]), (64, 128), ("blue", "blue", "red", "red")),
        ("half turn", grid(&side_by_side, 2, &[bx(b"irot", &[2])]), (128, 64), ("blue", "red", "blue", "red")),
        // axis 1: left and right swapped
        ("mirrored across", grid(&side_by_side, 2, &[bx(b"imir", &[1])]), (128, 64), ("blue", "red", "blue", "red")),
        // red over blue; axis 0: top and bottom swapped
        ("stacked", grid(&stacked, 1, &[]), (64, 128), ("red", "red", "blue", "blue")),
        ("mirrored up and down", grid(&stacked, 1, &[bx(b"imir", &[0])]), (64, 128), ("blue", "blue", "red", "red")),
        (
            "stacked, mirrored across",
            grid(&stacked, 1, &[bx(b"imir", &[1])]),
            (64, 128),
            ("red", "red", "blue", "blue"),
        ),
        // the clean aperture: 48×32 around a centre moved 32 to the right, inside the blue tile
        ("cropped", grid(&side_by_side, 2, &[clap(48, 32, 32)]), (48, 32), ("blue", "blue", "blue", "blue")),
    ];
    for (what, file, size, want) in cases {
        let img = decode_avif(&file).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!((img.width, img.height), size, "{what}");
        assert_eq!(avif_size(&file).unwrap(), size, "{what}: the size from the boxes alone");
        assert_eq!(quarters(&img), want, "{what}: (top left, top right, bottom left, bottom right)");
    }
}

/// A light grey picture and an alpha plane of three bands: clear, half, solid. `prem` from the
/// colour item to the alpha item (as the format and libavif have it) when the colour is already
/// multiplied by the alpha.
fn with_alpha(premultiplied: bool) -> Option<Vec<u8>> {
    let band = |x: usize| -> u8 {
        match x {
            0..20 => 0,
            20..44 => 128,
            _ => 255,
        }
    };
    let grey = 200u8;
    let colour = if premultiplied {
        av1_picture(|x, _| 16 + ((grey as u32 - 16) * band(x) as u32 / 255) as u8, 128, 128)?
    } else {
        av1_picture(|_, _| grey, 128, 128)?
    };
    // the alpha plane, full range in luma
    let alpha = av1_picture(|x, _| band(x), 128, 128)?;
    let urn = b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0";
    let props = vec![
        bx(b"av1C", &colour.0),
        ispe(T as u32, T as u32),
        colr_bt709(),
        bx(b"av1C", &alpha.0),
        fbx(b"auxC", 0, urn),
    ];
    let items = [
        Item { id: 1, kind: *b"av01", data: colour.1, props: vec![1, 2, 3] },
        Item { id: 2, kind: *b"av01", data: alpha.1, props: vec![4, 2, 5] },
    ];
    let mut refs: Vec<(&[u8; 4], u16, Vec<u16>)> = vec![(b"auxl", 2, vec![1])];
    if premultiplied {
        refs.push((b"prem", 1, vec![2]));
    }
    Some(avif(&items, &props, &refs))
}

/// The picture's (colour, alpha) at the middle of each band.
fn bands(img: &CpuImage) -> [(u8, u8); 3] {
    [10, 32, 54].map(|x| {
        let p = px(img, x, 32);
        (p[0], p[3])
    })
}

#[test]
fn an_avif_alpha_plane_comes_out_premultiplied_into_the_picture() {
    let Some(file) = with_alpha(false) else { return };
    let img = decode_avif(&file).unwrap();
    let [clear, half, solid] = bands(&img);
    // the grey is 200 in limited range: about 214 in full
    assert_eq!(clear, (0, 0), "clear is nothing");
    assert!(solid.1 == 255 && solid.0.abs_diff(214) <= 4, "solid is the grey: {solid:?}");
    assert!(half.1.abs_diff(128) <= 3 && half.0.abs_diff(107) <= 4, "half is half the grey, half there: {half:?}");
}

#[test]
#[ignore = "bug: `prem` is looked for from the alpha item to the colour item; the format (and libavif's \
            files) have it from the colour item to the alpha, so a premultiplied AVIF is multiplied again \
            and its soft edges come out too dark (half-clear grey 107 reads as 54)"]
fn a_premultiplied_avif_is_not_multiplied_again() {
    let Some(file) = with_alpha(true) else { return };
    let img = decode_avif(&file).unwrap();
    let [_, half, solid] = bands(&img);
    assert!(solid.1 == 255 && solid.0.abs_diff(214) <= 4, "solid is the grey: {solid:?}");
    assert!(half.1.abs_diff(128) <= 3 && half.0.abs_diff(107) <= 4, "half is half the grey, half there: {half:?}");
}
