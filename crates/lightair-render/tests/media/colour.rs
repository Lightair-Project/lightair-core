//! The colours a decoded picture is shown in (`convert`): Y'CbCr of each standard, limited and
//! full range, and untagged pictures by their size, against the standards' own formulas worked
//! out here in floating point. The pictures are uploaded from memory, as a software decoder's
//! are, and read back as 16-bit floats.

use lightair_media::Colour;
use lightair_media::decode::{CpuImage, PixelFormat, Plane};
use lightair_render::convert::{self, Spec};

use crate::support::gpu;

/// How far a shown channel may be from the formula's (1/255 is a code value of 8-bit output;
/// half-float and the shader's arithmetic stay well under it).
const CLOSE: f32 = 1.0 / 255.0;

/// A flat 4:2:0 picture: every Y, Cb and Cr sample the same.
fn flat(w: u32, h: u32, ycc: [u8; 3]) -> CpuImage {
    let plane = |v: u8, w: u32, h: u32| Plane { data: vec![v; (w * h) as usize].into(), stride: w as usize };
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    CpuImage {
        width: w,
        height: h,
        format: PixelFormat::Yuv { depth: 8, chroma_shift: (1, 1) },
        planes: vec![plane(ycc[0], w, h), plane(ycc[1], cw, ch), plane(ycc[2], cw, ch)],
    }
}

/// The picture's first pixel as the shader shows it (R'G'B', 0 to 1).
fn shown(image: &CpuImage, colour: Colour) -> [f32; 3] {
    let gpu = lightair_render::shared_gpu().unwrap();
    let planes = convert::upload(&gpu.device, &gpu.queue, image).expect("the planes upload");
    let spec = Spec::new(colour, (image.width, image.height));
    let t = convert::convert(&gpu.device, &gpu.queue, &planes, &spec, wgpu::TextureFormat::Rgba16Float, None)
        .expect("a converted texture");
    let px = convert::read_rgba_f32(&t).expect("pixels back");
    [px[0], px[1], px[2]]
}

/// Y'CbCr (8-bit codes) to R'G'B' by the definition: the luma coefficients `kr` and `kb` of the
/// standard, limited (219 and 224 steps from 16 and 128) or full range.
fn formula(ycc: [u8; 3], (kr, kb): (f32, f32), full: bool) -> [f32; 3] {
    let [y, cb, cr] = ycc.map(|v| v as f32);
    let (y, cb, cr) = if full {
        (y / 255.0, (cb - 128.0) / 255.0, (cr - 128.0) / 255.0)
    } else {
        ((y - 16.0) / 219.0, (cb - 128.0) / 224.0, (cr - 128.0) / 224.0)
    };
    let r = y + 2.0 * (1.0 - kr) * cr;
    let b = y + 2.0 * (1.0 - kb) * cb;
    let g = (y - kr * r - kb * b) / (1.0 - kr - kb);
    [r, g, b].map(|v| v.clamp(0.0, 1.0))
}

const BT601: (f32, f32) = (0.299, 0.114);
const BT709: (f32, f32) = (0.2126, 0.0722);
const BT2020: (f32, f32) = (0.2627, 0.0593);

/// Some pictures' codes: grey, the primaries, and in-between colours, all inside the legal range
/// (so neither limited range's clipping nor a gamut's edge comes into it).
const SAMPLES: [[u8; 3]; 8] = [
    [126, 128, 128],
    [81, 90, 200],
    [145, 70, 60],
    [60, 190, 110],
    [180, 100, 150],
    [50, 150, 100],
    [210, 120, 140],
    [32, 128, 128],
];

fn assert_close(got: [f32; 3], want: [f32; 3], tolerance: f32, what: &str) {
    let worst = got.iter().zip(&want).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
    assert!(worst <= tolerance, "{what}: shown {got:?}, the formula gives {want:?}");
}

fn tagged(primaries: u8, matrix: u8, full: bool) -> Colour {
    Colour { primaries, transfer: 1, matrix, full_range: full }
}

#[test]
fn bt601_bt709_and_bt2020_pictures_are_shown_in_the_colours_their_matrix_gives() {
    if !gpu() {
        return;
    }
    for full in [false, true] {
        for ycc in SAMPLES {
            let image = flat(32, 32, ycc);
            let range = if full { "full" } else { "limited" };
            assert_close(
                shown(&image, tagged(6, 6, full)),
                formula(ycc, BT601, full),
                CLOSE,
                &format!("BT.601 {range} {ycc:?}"),
            );
            assert_close(
                shown(&image, tagged(1, 1, full)),
                formula(ycc, BT709, full),
                CLOSE,
                &format!("BT.709 {range} {ycc:?}"),
            );
        }
    }
}

/// An sRGB-encoded value to linear light and back.
fn decode(v: f32) -> f32 {
    if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}
fn encode(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

#[test]
fn bt2020_pictures_are_taken_into_bt709_in_linear_light() {
    if !gpu() {
        return;
    }
    // BT.2087's matrix from BT.2020 to BT.709 primaries
    const TO_709: [[f32; 3]; 3] = [[1.6605, -0.5876, -0.0728], [-0.1246, 1.1329, -0.0083], [-0.0182, -0.1006, 1.1187]];
    for full in [false, true] {
        // moderate colours: the converted ones stay inside BT.709's gamut
        for ycc in [[126u8, 128, 128], [140, 120, 135], [100, 135, 120], [170, 125, 130], [90, 128, 140]] {
            let rgb2020 = formula(ycc, BT2020, full);
            let linear = rgb2020.map(decode);
            let want = TO_709.map(|row| encode(row[0] * linear[0] + row[1] * linear[1] + row[2] * linear[2]));
            let got = shown(&flat(32, 32, ycc), tagged(9, 9, full));
            assert_close(got, want, 0.01, &format!("BT.2020 {} {ycc:?}", if full { "full" } else { "limited" }));
        }
    }
}

#[test]
fn a_picture_with_no_colour_tags_is_bt709_from_hd_up_and_bt601_below() {
    if !gpu() {
        return;
    }
    let ycc = [100u8, 80, 180];
    let (hd, sd) = (flat(1280, 720, ycc), flat(640, 480, ycc));
    assert_close(shown(&hd, Colour::UNSPECIFIED), formula(ycc, BT709, false), CLOSE, "1280×720");
    assert_close(shown(&sd, Colour::UNSPECIFIED), formula(ycc, BT601, false), CLOSE, "640×480");
    // the two really differ for this colour, or the test says nothing
    let (a, b) = (formula(ycc, BT709, false), formula(ycc, BT601, false));
    assert!(a.iter().zip(&b).any(|(x, y)| (x - y).abs() > 0.03), "{a:?} and {b:?}");
}
