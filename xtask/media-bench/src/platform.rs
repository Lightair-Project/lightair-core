//! FFmpeg's hardware decode and encode settings on this platform, and their names in the table.
//!
//! macOS decodes and encodes with VideoToolbox. Windows decodes with Direct3D 11 video
//! (`-hwaccel d3d11va`) and encodes with Intel Quick Sync (`h264_qsv`, `hevc_qsv`); ProRes has no
//! hardware encoder there, so it's `prores_ks` with the same profile and 10-bit 4:2:2.

/// `-hwaccel` for FFmpeg's hardware decode.
#[cfg(not(windows))]
pub const HWACCEL: &str = "videotoolbox";
#[cfg(windows)]
pub const HWACCEL: &str = "d3d11va";

/// `-hwaccel_output_format` that keeps decoded frames on the GPU.
#[cfg(not(windows))]
pub const GPU_FRAMES: &str = "videotoolbox_vld";
#[cfg(windows)]
pub const GPU_FRAMES: &str = "d3d11";

/// The hardware decoder's name in the table.
#[cfg(not(windows))]
pub const DECODER: &str = "VideoToolbox";
#[cfg(windows)]
pub const DECODER: &str = "D3D11VA";

/// What the ProRes correctness row says FFmpeg's hardware decode was.
#[cfg(not(windows))]
pub const PRORES_HW: &str = "FFmpeg's VideoToolbox";
#[cfg(windows)]
pub const PRORES_HW: &str = "FFmpeg's D3D11VA (Direct3D 11 video has no ProRes decoder: its software fallback)";

/// Lightair's reader's decoder for ProRes, as the correctness row names it.
#[cfg(not(windows))]
pub const PRORES_READER: &str = "the reader's decoder (VideoToolbox)";
#[cfg(windows)]
pub const PRORES_READER: &str = "the reader's decoder";

/// The proxy's H.264 encode: 4 Mb/s, a keyframe every 15 frames.
#[cfg(not(windows))]
pub const PROXY_H264: &[&str] = &["-c:v", "h264_videotoolbox", "-b:v", "4000k", "-pix_fmt", "yuv420p", "-g", "15"];
// Quick Sync's `veryfast` preset: these encodes are timed, and VideoToolbox runs at its own fixed speed
#[cfg(windows)]
pub const PROXY_H264: &[&str] =
    &["-c:v", "h264_qsv", "-preset", "veryfast", "-b:v", "4000k", "-pix_fmt", "nv12", "-g", "15"];

// The export presets' encoder arguments, with their constant quality (FFmpeg's best and today
// rows) and without it (Lightair's row re-runs today's at the bitrate Lightair's file came out
// at). VideoToolbox's `-q:v 76` is on its 1-100 scale (higher is better); Quick Sync's nearest is
// its intelligent constant quality, `-global_quality` on the 1-51 scale (lower is better), at 23.

/// Export H.264 High, constant quality.
#[cfg(not(windows))]
pub const EXPORT_H264: &[&str] =
    &["-c:v", "h264_videotoolbox", "-pix_fmt", "yuv420p", "-profile:v", "high", "-q:v", "76", "-g", "60"];
#[cfg(windows)]
pub const EXPORT_H264: &[&str] = &[
    "-c:v",
    "h264_qsv",
    "-preset",
    "veryfast",
    "-pix_fmt",
    "nv12",
    "-profile:v",
    "high",
    "-global_quality",
    "23",
    "-g",
    "60",
];

/// Export H.264 High, no rate setting.
#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
#[cfg(not(windows))]
pub const EXPORT_H264_NO_RATE: &[&str] =
    &["-c:v", "h264_videotoolbox", "-pix_fmt", "yuv420p", "-profile:v", "high", "-g", "60"];
#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
#[cfg(windows)]
pub const EXPORT_H264_NO_RATE: &[&str] =
    &["-c:v", "h264_qsv", "-preset", "veryfast", "-pix_fmt", "nv12", "-profile:v", "high", "-g", "60"];

/// Export HEVC Main 10, constant quality.
#[cfg(not(windows))]
pub const EXPORT_HEVC10: &[&str] =
    &["-c:v", "hevc_videotoolbox", "-pix_fmt", "p010le", "-tag:v", "hvc1", "-q:v", "76", "-g", "60"];
#[cfg(windows)]
pub const EXPORT_HEVC10: &[&str] = &[
    "-c:v",
    "hevc_qsv",
    "-preset",
    "veryfast",
    "-pix_fmt",
    "p010le",
    "-profile:v",
    "main10",
    "-tag:v",
    "hvc1",
    "-global_quality",
    "23",
    "-g",
    "60",
];

/// Export HEVC Main 10, no rate setting.
#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
#[cfg(not(windows))]
pub const EXPORT_HEVC10_NO_RATE: &[&str] =
    &["-c:v", "hevc_videotoolbox", "-pix_fmt", "p010le", "-tag:v", "hvc1", "-g", "60"];
#[cfg_attr(not(feature = "lightair"), allow(dead_code))]
#[cfg(windows)]
pub const EXPORT_HEVC10_NO_RATE: &[&str] = &[
    "-c:v",
    "hevc_qsv",
    "-preset",
    "veryfast",
    "-pix_fmt",
    "p010le",
    "-profile:v",
    "main10",
    "-tag:v",
    "hvc1",
    "-g",
    "60",
];

/// Export ProRes 422 HQ (profile 3, 10-bit 4:2:2).
#[cfg(not(windows))]
pub const EXPORT_PRORES: &[&str] = &["-c:v", "prores_videotoolbox", "-profile:v", "3", "-pix_fmt", "p210le"];
#[cfg(windows)]
pub const EXPORT_PRORES: &[&str] = &["-c:v", "prores_ks", "-profile:v", "3", "-pix_fmt", "yuv422p10le"];

/// The raw pictures FFmpeg's best ProRes export is fed: what its encoder takes, 4 bytes a pixel.
#[cfg(not(windows))]
pub const PRORES_INPUT: &str = "p210le";
#[cfg(windows)]
pub const PRORES_INPUT: &str = "yuv422p10le";
