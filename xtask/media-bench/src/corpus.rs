//! The corpus (plan §12): short files made with FFmpeg run as a program, and by this tool's own
//! code where a file needs exact content (colour bars, EXIF rotation, truncation). Lives in
//! `~/Library/Caches/lightair-media-corpus/` on macOS and `%LOCALAPPDATA%\lightair-media-corpus\`
//! on Windows, never in a repo.
//!
//! The same files on both: what macOS encodes with VideoToolbox, Windows encodes in software
//! (`libx265` for HEVC, `prores_ks` for ProRes) with the same names, sizes, lengths, rates and
//! tags. HEVC with alpha and the HEIC still have no encoder on Windows: they're left out there,
//! and the rows that use them say the file is missing.

use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Command;

use anyhow::Result;
use serde_json::json;

use crate::proc::{self, ffmpeg_owned, run_ok};

#[cfg(not(windows))]
pub fn dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Library/Caches/lightair-media-corpus")
}

#[cfg(windows)]
pub fn dir() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA").unwrap_or_else(|| ".".into());
    PathBuf::from(local).join("lightair-media-corpus")
}

/// The HEVC encoder arguments for an 8-bit (`main`) or 10-bit (`main10`) file at a bitrate:
/// VideoToolbox on macOS.
#[cfg(not(windows))]
fn hevc(bitrate: &str, ten_bit: bool) -> Vec<String> {
    if ten_bit {
        s(&["-c:v", "hevc_videotoolbox", "-b:v", bitrate, "-pix_fmt", "p010le", "-profile:v", "main10"])
    } else {
        s(&["-c:v", "hevc_videotoolbox", "-b:v", bitrate, "-pix_fmt", "yuv420p"])
    }
}

/// The HEVC encoder arguments: `libx265` on Windows (its quick preset; 10-bit as planar
/// `yuv420p10le`, the software form of `p010le`).
#[cfg(windows)]
fn hevc(bitrate: &str, ten_bit: bool) -> Vec<String> {
    let base = s(&["-c:v", "libx265", "-preset", "veryfast", "-x265-params", "log-level=error", "-b:v", bitrate]);
    if ten_bit {
        cat(&[base, s(&["-pix_fmt", "yuv420p10le", "-profile:v", "main10"])])
    } else {
        cat(&[base, s(&["-pix_fmt", "yuv420p"])])
    }
}

type Make = Box<dyn Fn(&Path, &Path) -> Result<()>>;

struct Item {
    name: &'static str,
    purpose: &'static str,
    tags: &'static [&'static str],
    /// In the `--quick` corpus.
    quick: bool,
    make: Make,
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// `ffmpeg <args> out`
fn ff(args: Vec<String>, out: &Path) -> Result<()> {
    let mut a = vec!["-y".to_string()];
    a.extend(args);
    a.push(out.to_string_lossy().into_owned());
    run_ok(ffmpeg_owned(&a))
}

/// A moving test picture with noise, so decoders have real work to do.
fn video(size: &str, rate: u32, dur: u32) -> Vec<String> {
    s(&["-f", "lavfi", "-i", &format!("testsrc2=size={size}:rate={rate}:duration={dur},noise=alls=8:allf=t")])
}

fn pink(dur: u32, amp: f32) -> Vec<String> {
    s(&["-f", "lavfi", "-i", &format!("anoisesrc=color=pink:amplitude={amp}:sample_rate=48000:duration={dur}:seed=1")])
}

fn cat(parts: &[Vec<String>]) -> Vec<String> {
    parts.iter().flatten().cloned().collect()
}

fn item(
    name: &'static str,
    purpose: &'static str,
    tags: &'static [&'static str],
    quick: bool,
    make: impl Fn(&Path, &Path) -> Result<()> + 'static,
) -> Item {
    Item { name, purpose, tags, quick, make: Box::new(make) }
}

/// A simple one-command item.
fn simple(
    name: &'static str,
    purpose: &'static str,
    tags: &'static [&'static str],
    quick: bool,
    args: impl Fn() -> Vec<String> + 'static,
) -> Item {
    item(name, purpose, tags, quick, move |_, out| ff(args(), out))
}

const BAR_RGB: [[u8; 3]; 8] =
    [[191, 191, 191], [191, 191, 0], [0, 191, 191], [0, 191, 0], [191, 0, 191], [191, 0, 0], [0, 0, 191], [16, 16, 16]];

/// The HDR bars' signal values: BT.2020 primaries and secondaries at 148 (PQ 0.58, 203 nits,
/// BT.2408's reference white), a mid grey and a 180 grey that the tone mapping has to roll off.
const BAR_HDR: [[u8; 3]; 8] = [
    [148, 148, 148],
    [148, 148, 0],
    [0, 148, 148],
    [0, 148, 0],
    [148, 0, 148],
    [148, 0, 0],
    [0, 0, 148],
    [180, 180, 180],
];

fn write_bars_ppm(path: &Path, w: usize, h: usize) -> Result<()> {
    write_bars(path, w, h, &BAR_RGB)
}

fn write_bars(path: &Path, w: usize, h: usize, bars: &[[u8; 3]; 8]) -> Result<()> {
    let mut data = format!("P6\n{w} {h}\n255\n").into_bytes();
    for _ in 0..h {
        for x in 0..w {
            data.extend_from_slice(&bars[x * 8 / w]);
        }
    }
    std::fs::write(path, data)?;
    Ok(())
}

/// A JPEG with an EXIF orientation tag (6: rotate 90 clockwise) inserted after its SOI.
fn jpeg_with_orientation(src: &Path, out: &Path, orientation: u16) -> Result<()> {
    let jpg = std::fs::read(src)?;
    anyhow::ensure!(jpg.starts_with(&[0xFF, 0xD8]), "not a JPEG");
    let mut app1 = vec![0xFF, 0xE1, 0, 0];
    app1.extend_from_slice(b"Exif\0\0");
    app1.extend_from_slice(b"MM\0\x2A\0\0\0\x08");
    app1.extend_from_slice(&[0, 1]); // one entry
    app1.extend_from_slice(&[0x01, 0x12, 0, 3, 0, 0, 0, 1]);
    app1.extend_from_slice(&orientation.to_be_bytes());
    app1.extend_from_slice(&[0, 0]);
    app1.extend_from_slice(&[0, 0, 0, 0]); // no next IFD
    let len = (app1.len() - 2) as u16;
    app1[2..4].copy_from_slice(&len.to_be_bytes());
    let mut file = vec![0xFF, 0xD8];
    file.extend_from_slice(&app1);
    file.extend_from_slice(&jpg[2..]);
    std::fs::write(out, file)?;
    Ok(())
}

fn items() -> Vec<Item> {
    let mut v = Vec::new();
    let h264_pix = ["-pix_fmt", "yuv420p"];
    // --- video ---
    v.push(simple(
        "h264_1080p30_bf.mp4",
        "H.264 8-bit 1080p30 with B-frames, moov first, AAC audio: probe, decode, playback, scrub, filmstrip, proxy",
        &["probe", "decode", "playback", "scrub", "filmstrip", "proxy", "export-src"],
        true,
        move || {
            cat(&[
                video("1920x1080", 30, 5),
                pink(5, 0.25),
                s(&[
                    "-c:v",
                    "libx264",
                    "-preset",
                    "veryfast",
                    "-bf",
                    "3",
                    "-b-pyramid",
                    "normal",
                    "-crf",
                    "20",
                    "-g",
                    "60",
                ]),
                s(&h264_pix),
                s(&["-c:a", "aac", "-b:a", "160k", "-ac", "2", "-shortest", "-movflags", "+faststart"]),
            ])
        },
    ));
    v.push(simple(
        "h264_4k60_bf.mp4",
        "H.264 8-bit 4K60 with B-frames: decode throughput and playback at the hardest rate",
        &["probe", "decode", "playback", "scrub", "filmstrip", "proxy"],
        false,
        move || {
            cat(&[
                video("3840x2160", 60, 3),
                s(&[
                    "-c:v", "libx264", "-preset", "veryfast", "-bf", "3", "-crf", "24", "-maxrate", "60M", "-bufsize",
                    "60M", "-g", "120",
                ]),
                s(&h264_pix),
                s(&["-an", "-movflags", "+faststart"]),
            ])
        },
    ));
    v.push(simple(
        "hevc_4k60_8bit.mp4",
        "HEVC Main 8-bit 4K60",
        &["probe", "decode", "playback", "scrub"],
        false,
        || {
            cat(&[
                video("3840x2160", 60, 3),
                hevc("40M", false),
                s(&["-tag:v", "hvc1", "-an", "-movflags", "+faststart"]),
            ])
        },
    ));
    v.push(simple(
        "hevc_4k60_10bit.mp4",
        "HEVC Main10 4K60 (precision: 10-bit must stay 10-bit)",
        &["probe", "decode", "playback", "scrub", "precision"],
        false,
        || {
            cat(&[
                video("3840x2160", 60, 3),
                hevc("50M", true),
                s(&["-tag:v", "hvc1", "-an", "-movflags", "+faststart"]),
            ])
        },
    ));
    v.push(simple(
        "prores_422hq_1080p30.mov",
        "ProRes 422 HQ 1080p30 with PCM audio",
        &["probe", "decode", "playback", "scrub", "precision"],
        false,
        || {
            cat(&[
                video("1920x1080", 30, 4),
                pink(4, 0.25),
                s(&[
                    "-c:v",
                    "prores_ks",
                    "-profile:v",
                    "3",
                    "-pix_fmt",
                    "yuv422p10le",
                    "-c:a",
                    "pcm_s16le",
                    "-ac",
                    "2",
                    "-shortest",
                ]),
            ])
        },
    ));
    v.push(item(
        "prores_422hq_4k60.mov",
        "ProRes 422 HQ 4K60: the Editor playback target",
        &["probe", "decode", "playback", "scrub", "precision"],
        false,
        |_, out| {
            let base = cat(&[video("3840x2160", 60, 2)]);
            let soft =
                || cat(&[base.clone(), s(&["-c:v", "prores_ks", "-profile:v", "3", "-pix_fmt", "yuv422p10le", "-an"])]);
            // VideoToolbox's ProRes encoder where there is one, else the software encoder
            #[cfg(not(windows))]
            {
                let hw = cat(&[
                    base.clone(),
                    s(&["-c:v", "prores_videotoolbox", "-profile:v", "3", "-pix_fmt", "p210le", "-an"]),
                ]);
                ff(hw, out).or_else(|_| ff(soft(), out))
            }
            #[cfg(windows)]
            ff(soft(), out)
        },
    ));
    let alpha_src = || {
        s(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=25:duration=3,format=yuva444p,geq=lum='lum(X,Y)':cb='cb(X,Y)':cr='cr(X,Y)':a='if(lt(hypot(X-W/2,Y-H/2),H/3),255,if(lt(hypot(X-W/2,Y-H/2),H/2.5),255*(H/2.5-hypot(X-W/2,Y-H/2))/(H/2.5-H/3),0))'",
        ])
    };
    v.push(simple(
        "prores_4444_alpha.mov",
        "ProRes 4444 with alpha (soft-edged disc)",
        &["probe", "decode", "alpha", "precision"],
        false,
        move || {
            cat(&[
                alpha_src(),
                s(&["-c:v", "prores_ks", "-profile:v", "4", "-pix_fmt", "yuva444p10le", "-alpha_bits", "16", "-an"]),
            ])
        },
    ));
    // VideoToolbox's alpha HEVC encoder has no counterpart on Windows
    #[cfg(not(windows))]
    v.push(simple(
        "hevc_alpha.mov",
        "HEVC with alpha (VideoToolbox)",
        &["probe", "decode", "alpha"],
        false,
        move || {
            cat(&[
                alpha_src(),
                s(&[
                    "-c:v",
                    "hevc_videotoolbox",
                    "-pix_fmt",
                    "bgra",
                    "-alpha_quality",
                    "0.75",
                    "-b:v",
                    "6M",
                    "-tag:v",
                    "hvc1",
                    "-an",
                ]),
            ])
        },
    ));
    v.push(simple("vp9_720p25.webm", "VP9 WebM with Opus audio", &["probe", "decode", "playback"], false, || {
        cat(&[
            video("1280x720", 25, 4),
            pink(4, 0.25),
            s(&[
                "-c:v",
                "libvpx-vp9",
                "-deadline",
                "realtime",
                "-cpu-used",
                "6",
                "-b:v",
                "2M",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "libopus",
                "-b:a",
                "96k",
                "-shortest",
            ]),
        ])
    }));
    v.push(simple(
        "vp9_alpha.webm",
        "VP9 with alpha (stinger case)",
        &["probe", "decode", "alpha"],
        false,
        move || {
            cat(&[
                alpha_src(),
                s(&[
                    "-c:v",
                    "libvpx-vp9",
                    "-deadline",
                    "realtime",
                    "-cpu-used",
                    "6",
                    "-b:v",
                    "3M",
                    "-pix_fmt",
                    "yuva420p",
                    "-auto-alt-ref",
                    "0",
                    "-an",
                ]),
            ])
        },
    ));
    let av1 = || {
        cat(&[
            video("1920x1080", 30, 3),
            s(&["-c:v", "libsvtav1", "-preset", "10", "-crf", "36", "-pix_fmt", "yuv420p", "-an"]),
        ])
    };
    v.push(simple("av1_1080p30.mkv", "AV1 in Matroska", &["probe", "decode", "playback"], false, av1));
    v.push(simple("av1_1080p30.mp4", "AV1 in MP4", &["probe", "decode", "playback"], false, move || {
        cat(&[av1(), s(&["-movflags", "+faststart"])])
    }));
    v.push(simple(
        "mpeg2_720p25.ts",
        "MPEG-2 video and MP2 audio in a transport stream",
        &["probe", "decode"],
        false,
        || {
            cat(&[
                video("1280x720", 25, 4),
                pink(4, 0.25),
                s(&["-c:v", "mpeg2video", "-b:v", "8M", "-c:a", "mp2", "-b:a", "192k", "-shortest", "-f", "mpegts"]),
            ])
        },
    ));
    v.push(simple("mjpeg_1080p30.mov", "Motion JPEG 1080p30", &["probe", "decode", "scrub"], false, || {
        cat(&[video("1920x1080", 30, 3), s(&["-c:v", "mjpeg", "-q:v", "4", "-pix_fmt", "yuvj422p", "-an"])])
    }));
    v.push(item(
        "vfr_phone_rot90.mp4",
        "Variable frame rate like a phone, display rotation 90, edit-list-free",
        &["probe", "decode", "scrub", "vfr", "rotation"],
        true,
        |dir, out| {
            let tmp = dir.join(".vfr_tmp.mp4");
            ff(
                cat(&[
                    video("1920x1080", 30, 6),
                    s(&[
                        "-vf",
                        "select='not(mod(n,9))+gt(random(1),0.45)'",
                        "-fps_mode",
                        "vfr",
                        "-c:v",
                        "libx264",
                        "-preset",
                        "veryfast",
                        "-crf",
                        "22",
                        "-pix_fmt",
                        "yuv420p",
                        "-an",
                    ]),
                ]),
                &tmp,
            )?;
            let r = ff(
                s(&["-display_rotation", "90", "-i", &tmp.to_string_lossy(), "-c", "copy", "-movflags", "+faststart"]),
                out,
            );
            let _ = std::fs::remove_file(&tmp);
            r
        },
    ));
    v.push(item(
        "editlist_trim.mp4",
        "Stream-copy cut (`-ss`) from a mid-GOP point: an edit list with a negative start, audio included",
        &["probe", "decode", "scrub", "editlist"],
        true,
        |dir, out| {
            ff(
                s(&[
                    "-ss",
                    "1.2345",
                    "-i",
                    &dir.join("h264_1080p30_bf.mp4").to_string_lossy(),
                    "-c",
                    "copy",
                    "-movflags",
                    "+faststart",
                ]),
                out,
            )
        },
    ));
    v.push(item(
        "fragmented.mp4",
        "Fragmented MP4 (empty moov, a moof per keyframe)",
        &["probe", "decode", "scrub", "fragmented"],
        true,
        |dir, out| {
            ff(
                s(&[
                    "-i",
                    &dir.join("h264_1080p30_bf.mp4").to_string_lossy(),
                    "-c",
                    "copy",
                    "-movflags",
                    "frag_keyframe+empty_moov+default_base_moof",
                ]),
                out,
            )
        },
    ));
    v.push(item(
        "moov_at_end.mp4",
        "moov after mdat (a recording, not faststart)",
        &["probe", "decode", "scrub"],
        true,
        |dir, out| ff(s(&["-i", &dir.join("h264_1080p30_bf.mp4").to_string_lossy(), "-c", "copy"]), out),
    ));
    v.push(item(
        "truncated.mp4",
        "A recording cut off at 60% (no moov): must open with a warning or fail cleanly",
        &["probe", "damaged"],
        true,
        |dir, out| {
            let b = std::fs::read(dir.join("moov_at_end.mp4"))?;
            std::fs::write(out, &b[..b.len() * 6 / 10])?;
            Ok(())
        },
    ));
    v.push(simple(
        "multi_audio_named.mp4",
        "Video and three named audio tracks (Main, Commentary, Music)",
        &["probe", "audio-tracks"],
        true,
        || {
            cat(&[
                video("1280x720", 30, 4),
                pink(4, 0.2),
                s(&["-f", "lavfi", "-i", "sine=frequency=330:sample_rate=48000:duration=4"]),
                s(&["-f", "lavfi", "-i", "sine=frequency=550:sample_rate=44100:duration=4"]),
                s(&[
                    "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:a", "-c:v", "libx264", "-preset",
                    "veryfast", "-crf", "24", "-pix_fmt", "yuv420p",
                ]),
                s(&[
                    "-c:a",
                    "aac",
                    "-b:a",
                    "128k",
                    "-metadata:s:a:0",
                    "title=Main",
                    "-metadata:s:a:1",
                    "title=Commentary",
                    "-metadata:s:a:2",
                    "title=Music",
                    "-metadata:s:a:0",
                    "language=eng",
                    "-shortest",
                    "-movflags",
                    "+faststart",
                ]),
            ])
        },
    ));
    for (name, trc, prim, tag) in
        [("hdr_pq_hevc10.mp4", "smpte2084", "bt2020", "PQ"), ("hdr_hlg_hevc10.mp4", "arib-std-b67", "bt2020", "HLG")]
    {
        let _ = tag;
        v.push(simple(name, if trc == "smpte2084" { "HDR10 (PQ, BT.2020) HEVC Main10 1080p30" } else { "HLG (BT.2020) HEVC Main10 1080p30" }, &["probe", "decode", "colour", "hdr"], false, move || {
            cat(&[
                video("1920x1080", 30, 3),
                s(&["-vf", &format!("format=yuv420p10le,setparams=range=tv:color_primaries={prim}:color_trc={trc}:colorspace=bt2020nc")]), hevc("20M", true), s(&["-tag:v", "hvc1"]),
                s(&["-color_primaries", prim, "-color_trc", trc, "-colorspace", "bt2020nc", "-color_range", "tv", "-an", "-movflags", "+faststart"]),
            ])
        }));
    }
    // HDR colour bars from known signal values: the 8-bit bars read as PQ or HLG signal, BT.2020
    // narrow range, 10-bit 4:2:0 (what `colour_ref` computes the display colours of)
    for (name, trc) in [("bars_pq_hevc10.mp4", "smpte2084"), ("bars_hlg_hevc10.mp4", "arib-std-b67")] {
        v.push(item(
            name,
            "HDR colour bars from known signal values (PQ or HLG, BT.2020 narrow range, HEVC Main 10): tone mapping and gamut (dE2000)",
            &["colour", "hdr", "decode"],
            false,
            move |dir, out| {
                let ppm = dir.join(".bars_hdr.ppm");
                write_bars(&ppm, 640, 360, &BAR_HDR)?;
                let params = format!("colorprim=bt2020:transfer={trc}:colormatrix=bt2020nc:range=limited:log-level=error");
                let r = ff(
                    s(&[
                        "-loop", "1", "-framerate", "30", "-i", &ppm.to_string_lossy(), "-t", "2",
                        "-vf", &format!("scale=out_color_matrix=bt2020:out_range=tv:flags=accurate_rnd+full_chroma_int,format=yuv420p10le,setparams=range=tv:color_primaries=bt2020:color_trc={trc}:colorspace=bt2020nc"),
                        "-c:v", "libx265", "-preset", "veryfast", "-crf", "6", "-pix_fmt", "yuv420p10le", "-profile:v", "main10",
                        "-tag:v", "hvc1", "-x265-params", &params,
                        "-color_primaries", "bt2020", "-color_trc", trc, "-colorspace", "bt2020nc", "-color_range", "tv", "-an", "-movflags", "+faststart",
                    ]),
                    out,
                );
                let _ = std::fs::remove_file(&ppm);
                r
            },
        ));
    }
    for (m, tag_cs, tag_trc, tag_prim) in [
        ("bt601", "smpte170m", "smpte170m", "smpte170m"),
        ("bt709", "bt709", "bt709", "bt709"),
        ("bt2020", "bt2020nc", "bt2020-10", "bt2020"),
    ] {
        for (range, pc) in [("limited", "tv"), ("full", "pc")] {
            let name: &'static str = Box::leak(format!("bars_{m}_{range}.mp4").into_boxed_str());
            let purpose: &'static str = Box::leak(
                format!(
                    "Colour bars from known RGB, {m} matrix, {range} range, explicit tags: colour accuracy (dE2000)"
                )
                .into_boxed_str(),
            );
            v.push(item(name, purpose, &["colour", "probe", "decode"], true, move |dir, out| {
                let ppm = dir.join(".bars.ppm");
                write_bars_ppm(&ppm, 640, 360)?;
                let r = ff(
                    s(&[
                        "-loop", "1", "-framerate", "30", "-i", &ppm.to_string_lossy(), "-t", "2",
                        "-vf", &format!("scale=out_color_matrix={m}:out_range={pc}:flags=accurate_rnd+full_chroma_int,format=yuv420p,setparams=range={pc}:color_primaries={tag_prim}:color_trc={tag_trc}:colorspace={tag_cs}"),
                        "-c:v", "libx264", "-preset", "veryfast", "-crf", "8", "-colorspace", tag_cs, "-color_primaries", tag_prim,
                        "-color_trc", tag_trc, "-color_range", pc, "-an", "-movflags", "+faststart",
                    ]),
                    out,
                );
                let _ = std::fs::remove_file(&ppm);
                r
            }));
        }
    }
    v.push(item("bars_bt709_limited_untagged_720p.mp4", "BT.709 limited colour bars at 720p with no colour tags: a player has to guess the matrix", &["colour", "probe", "decode"], true, |dir, out| {
        let ppm = dir.join(".bars720.ppm");
        write_bars_ppm(&ppm, 1280, 720)?;
        let r = ff(
            s(&[
                "-loop", "1", "-framerate", "30", "-i", &ppm.to_string_lossy(), "-t", "2",
                "-vf", "scale=out_color_matrix=bt709:out_range=tv:flags=accurate_rnd+full_chroma_int,format=yuv420p,setparams=colorspace=bt709",
                "-c:v", "libx264", "-preset", "veryfast", "-crf", "8", "-bsf:v", "h264_metadata=colour_primaries=2:transfer_characteristics=2:matrix_coefficients=2:video_full_range_flag=0", "-an", "-movflags", "+faststart",
            ]),
            out,
        );
        let _ = std::fs::remove_file(&ppm);
        r
    }));
    let flash = "color=black:size=640x360:rate=30:duration=6,drawbox=x=0:y=0:w=iw:h=ih:color=white:t=fill:enable='lt(mod(n,30),1)'";
    let click = "aevalsrc='if(lt(mod(t,1),0.005),0.9*sin(2*PI*1000*t),0)':sample_rate=48000:duration=6";
    v.push(simple(
        "avsync_flash_click.mp4",
        "A white frame and a 5 ms 1 kHz click every second, both at exact seconds (H.264 + AAC): A/V offset",
        &["avsync", "probe", "decode"],
        true,
        move || {
            s(&[
                "-f",
                "lavfi",
                "-i",
                flash,
                "-f",
                "lavfi",
                "-i",
                click,
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "18",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "192k",
                "-ac",
                "1",
                "-movflags",
                "+faststart",
            ])
        },
    ));
    v.push(simple(
        "avsync_flash_click_pcm.mov",
        "The same with PCM audio (no priming): the reference for the offset",
        &["avsync", "probe", "decode"],
        true,
        move || {
            s(&[
                "-f",
                "lavfi",
                "-i",
                flash,
                "-f",
                "lavfi",
                "-i",
                click,
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "18",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "pcm_s16le",
                "-ac",
                "1",
            ])
        },
    ));
    // --- audio ---
    let a = |codec: &'static [&'static str], extra: &'static [&'static str]| {
        move || cat(&[pink(6, 0.25), s(&["-ac", "2"]), s(codec), s(extra)])
    };
    v.push(simple(
        "aac_priming.m4a",
        "AAC-LC 48 kHz with encoder priming",
        &["probe", "decode", "waveform", "priming"],
        true,
        a(&["-c:a", "aac", "-b:a", "192k"], &["-movflags", "+faststart"]),
    ));
    v.push(simple(
        "adts.aac",
        "AAC in ADTS",
        &["probe", "decode"],
        false,
        a(&["-c:a", "aac", "-b:a", "128k"], &["-f", "adts"]),
    ));
    v.push(simple(
        "music.mp3",
        "MP3 (LAME) with its encoder delay",
        &["probe", "decode", "waveform"],
        true,
        a(&["-c:a", "libmp3lame", "-b:a", "192k"], &[]),
    ));
    v.push(simple("music.flac", "FLAC 16-bit", &["probe", "decode", "waveform"], true, a(&["-c:a", "flac"], &[])));
    v.push(simple(
        "music_s16.wav",
        "WAV PCM 16-bit",
        &["probe", "decode", "waveform"],
        true,
        a(&["-c:a", "pcm_s16le"], &[]),
    ));
    v.push(simple("music_s24.wav", "WAV PCM 24-bit", &["probe", "decode"], false, a(&["-c:a", "pcm_s24le"], &[])));
    v.push(simple(
        "music.aiff",
        "AIFF PCM 16-bit big-endian",
        &["probe", "decode"],
        false,
        a(&["-c:a", "pcm_s16be"], &["-f", "aiff"]),
    ));
    v.push(simple(
        "music.caf",
        "CAF PCM 16-bit",
        &["probe", "decode"],
        false,
        a(&["-c:a", "pcm_s16le"], &["-f", "caf"]),
    ));
    v.push(simple(
        "music_opus.ogg",
        "Ogg Opus",
        &["probe", "decode"],
        false,
        a(&["-c:a", "libopus", "-b:a", "96k"], &[]),
    ));
    v.push(simple(
        "music_vorbis.ogg",
        "Ogg Vorbis",
        &["probe", "decode"],
        false,
        a(&["-c:a", "vorbis", "-strict", "-2", "-b:a", "128k"], &[]),
    ));
    let sweep = |rate: u32, secs: u32, f1: u32| {
        let ratio = f1 as f64 / 20.0;
        move || {
            s(&[
                "-f",
                "lavfi",
                "-i",
                &format!(
                    "aevalsrc='0.5*sin(2*PI*20*{secs}/log({ratio})*(pow({ratio},t/{secs})-1))':sample_rate={rate}:duration={secs}"
                ),
                "-c:a",
                "pcm_f32le",
            ])
        }
    };
    v.push(simple(
        "sweep_96k.wav",
        "Log sine sweep 20 Hz to 40 kHz at 96 kHz, 10 s, float: resampler aliasing",
        &["resample"],
        true,
        sweep(96_000, 10, 40_000),
    ));
    v.push(simple(
        "tone1k_96k.wav",
        "1 kHz sine at 96 kHz, 4 s, -6 dBFS, float: resampler THD+N",
        &["resample"],
        true,
        || {
            s(&[
                "-f",
                "lavfi",
                "-i",
                "aevalsrc='0.5*sin(2*PI*1000*t)':sample_rate=96000:duration=4",
                "-c:a",
                "pcm_f32le",
            ])
        },
    ));
    v.push(simple(
        "noise_loudness.wav",
        "Pink noise and tone program, 8 s stereo 48 kHz float: loudness and true peak",
        &["loudness"],
        true,
        || {
            s(&[
                "-f",
                "lavfi",
                "-i",
                "anoisesrc=color=pink:amplitude=0.5:sample_rate=48000:duration=8:seed=3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=997:sample_rate=48000:duration=8",
                "-filter_complex",
                "[0][1]amix=inputs=2:normalize=0,pan=stereo|c0=c0|c1=c0",
                "-c:a",
                "pcm_f32le",
            ])
        },
    ));
    // --- stills ---
    v.push(simple("still.png", "PNG still 1280x720", &["still"], true, || {
        s(&["-f", "lavfi", "-i", "testsrc2=size=1280x720", "-frames:v", "1"])
    }));
    v.push(item(
        "still_exif_rot90.jpg",
        "JPEG with EXIF orientation 6 (rotate 90 clockwise)",
        &["still", "rotation"],
        true,
        |dir, out| {
            let tmp = dir.join(".still_tmp.jpg");
            ff(s(&["-f", "lavfi", "-i", "testsrc2=size=1280x720", "-frames:v", "1", "-q:v", "2"]), &tmp)?;
            let r = jpeg_with_orientation(&tmp, out, 6);
            let _ = std::fs::remove_file(&tmp);
            r
        },
    ));
    v.push(simple("anim.gif", "Animated GIF 320x180, 20 frames", &["still", "gif"], true, || {
        s(&["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=10:duration=2", "-frames:v", "20"])
    }));
    // made with macOS's image tool; Windows has no HEIC encoder to make it with
    #[cfg(not(windows))]
    v.push(item("still.heic", "HEIC still (made with sips)", &["still"], true, |dir, out| {
        let png = dir.join("still.png");
        let mut c = Command::new("/usr/bin/sips");
        c.args(["-s", "format", "heic"]).arg(&png).arg("--out").arg(out);
        run_ok(c)
    }));
    v
}

fn kind_of(name: &str) -> &'static str {
    match Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("") {
        "png" | "jpg" | "gif" | "webp" | "heic" => "still",
        "m4a" | "aac" | "mp3" | "flac" | "wav" | "aiff" | "caf" | "ogg" => "audio",
        _ => "video",
    }
}

pub fn make(quick: bool, force: bool) -> Result<()> {
    let dir = dir();
    std::fs::create_dir_all(&dir)?;
    std::fs::create_dir_all(dir.join("fuzz-seeds"))?;
    let mut manifest = Vec::new();
    for it in items() {
        if quick && !it.quick {
            continue;
        }
        let out = dir.join(it.name);
        let mut status = "ok".to_string();
        if force || !out.exists() {
            let t = std::time::Instant::now();
            if let Err(e) = (it.make)(&dir, &out) {
                status = format!("failed: {e}");
                let _ = std::fs::remove_file(&out);
            }
            eprintln!("{:<28} {} ({:.1}s)", it.name, status.lines().next().unwrap_or(""), t.elapsed().as_secs_f64());
        }
        let bytes = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        manifest.push(json!({
            "file": it.name, "kind": kind_of(it.name), "purpose": it.purpose, "tags": it.tags,
            "bytes": bytes, "status": status,
        }));
    }
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&json!({
            "made_with": "ffmpeg (run as a program) and this tool", "files": manifest,
        }))?,
    )?;
    seed_fuzz(&dir)?;
    let total: u64 = manifest.iter().filter_map(|m| m["bytes"].as_u64()).sum();
    eprintln!("corpus: {} files, {:.0} MB in {}", manifest.len(), total as f64 / 1e6, dir.display());
    Ok(())
}

/// Small files (under 600 kB) copied as fuzz seeds, plus a head of each bigger media file.
fn seed_fuzz(dir: &Path) -> Result<()> {
    let seeds = dir.join("fuzz-seeds");
    for e in std::fs::read_dir(dir)?.flatten() {
        let p = e.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue };
        if !p.is_file() || name.starts_with('.') || name.ends_with(".json") {
            continue;
        }
        let b = std::fs::read(&p)?;
        let cut = &b[..b.len().min(400_000)];
        std::fs::write(seeds.join(name), cut)?;
    }
    Ok(())
}

pub fn path(name: &str) -> Option<PathBuf> {
    let p = dir().join(name);
    p.exists().then_some(p)
}

pub fn has_ffmpeg() -> bool {
    Path::new(proc::ffmpeg_bin()).exists()
}
