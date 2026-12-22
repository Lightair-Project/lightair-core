//! How close a raw take's untouched timeline is to what was live (docs/plans/raw-takes-as-live.md,
//! "Checking 1:1"): the take opened as the Editor opens it, each of its frames beside the program's own
//! picture recorded at the same time.
//!
//! `take_as_live <take folder> <program.mp4> [stills folder]`. The take's screens and cameras are the test
//! copies' films: a grid of white lines every 120 pixels, and the frame's number in 20 bits along the
//! top. For every pair: the number each source shows in both, where the grid's lines are on the screens,
//! and how far apart the pictures are in brightness. With `SWITCHES` set, only how far apart they are, for
//! each switch of scene and between them (a frame's pair is the nearest of the take's three around its
//! moment): any take, whatever its scenes show.

use std::path::Path;

use lightair_render::media::{Stream, probe};
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{Media, MediaKind, Project};
use lightair_store::raw_timeline::Timeline;
use lightair_store::views::{self, Views, WHOLE};

const BITS: usize = 20;
const BIT: f32 = 24.0;

struct Shown {
    name: String,
    /// Its box on the canvas (pixels) and its picture's size.
    at: (f32, f32, f32, f32),
    size: (f32, f32),
    screen: bool,
}

fn luma(px: &[u8], w: usize, x: usize, y: usize) -> f32 {
    let p = &px[(y * w + x) * 4..];
    0.2126 * p[0] as f32 + 0.7152 * p[1] as f32 + 0.0722 * p[2] as f32
}

/// The number a source shows, its picture in `b` (its whole picture's box, wherever a zoom puts that).
fn number(
    px: &[u8],
    (w, h): (usize, usize),
    b: (f32, f32, f32, f32),
    size: (f32, f32),
    clip: (f32, f32, f32, f32),
) -> Option<u32> {
    let mut n = 0;
    for bit in 0..BITS {
        let x = b.0 + (bit as f32 + 0.5) * BIT / size.0 * b.2;
        let y = b.1 + 0.5 * BIT / size.1 * b.3;
        if x < clip.0 || y < clip.1 || x >= clip.0 + clip.2 || y >= clip.1 + clip.3 || x >= w as f32 || y >= h as f32 {
            // (off the canvas: the high bits are nought in a short run)
            if bit < 12 {
                return None;
            }
            continue;
        }
        n |= ((luma(px, w, x as usize, y as usize) > 128.0) as u32) << bit;
    }
    Some(n)
}

/// Where the white lines cross a row (or a column) of a box, to a part of a pixel.
fn lines(px: &[u8], w: usize, b: (usize, usize, usize, usize), across: bool, at: usize) -> Vec<f32> {
    let n = if across { b.2 } else { b.3 };
    let v: Vec<f32> = (0..n)
        .map(|i| {
            (0..3)
                .map(|k| if across { luma(px, w, b.0 + i, at + k) } else { luma(px, w, at + k, b.1 + i) })
                .sum::<f32>()
                / 3.0
        })
        .collect();
    let mut out = Vec::new();
    for i in 4..n.saturating_sub(4) {
        let around = (v[i - 4] + v[i + 4]) / 2.0;
        // (narrow: a cell's dots are wider than a line)
        let narrow = v[i] > v[i - 3].max(v[i + 3]) + 30.0;
        if narrow && v[i] > around + 30.0 && v[i] >= v[i - 1] && v[i] > v[i + 1] && (v[i - 4] - v[i + 4]).abs() < 40.0 {
            let (mut sum, mut mass) = (0.0, 0.0);
            for (k, v) in v.iter().enumerate().take(i + 4).skip(i - 3) {
                let m = (v - around).max(0.0);
                (sum, mass) = (sum + m * k as f32, mass + m);
            }
            out.push(sum / mass);
        }
    }
    out
}

/// How far each line of `a` is from the nearest of `b` (pixels). One too far is one the
/// other's finder didn't tell from what's drawn over it (the pointer, a click); a picture that had moved
/// that much would leave none that match.
fn apart(a: &[f32], b: &[f32]) -> Vec<f32> {
    a.iter().map(|x| b.iter().map(|y| (x - y).abs()).fold(f32::INFINITY, f32::min)).collect()
}

/// Further than this it's another line: lines are 24 pixels apart or more.
const TOLD: f32 = 5.0;

/// How far apart the take and the program are through each switch, and between them.
fn switches(p: &Project, timeline: &Timeline, program: &Path, stills: Option<&Path>) {
    let (w, h) = (timeline.canvas.0 as usize, timeline.canvas.1 as usize);
    let mut r = SequenceRenderer::new(p.first()).expect("a renderer");
    let mut tap = Stream::new(program, timeline.canvas, 60.0);
    let scenes = p.canvases[0].sequence.tracks.iter().flat_map(|t| &t.clips).filter(|c| c.is_scene());
    let windows: Vec<(u64, u64, String)> = scenes
        .filter_map(|c| {
            let (a, b) = c.transition?.window(c.start_ms);
            Some((a, b, format!("{:?} {:?}", c.transition?.kind, c.transition?.direction)))
        })
        .collect();
    let small = |px: &[u8]| -> Vec<u8> { (0..w * h).step_by(5).map(|n| luma(px, w, n % w, n / w) as u8).collect() };
    let mut kept: std::collections::BTreeMap<u64, Vec<u8>> = Default::default();
    let mut sums: Vec<(u32, f64, f64, u64, [u32; 3])> = vec![Default::default(); windows.len() + 1];
    for i in 0.. {
        let t = i * 1000 / 60;
        if t + 60 >= timeline.duration_ms {
            break;
        }
        let Some(live) = tap.frame(t).map(|f| f.to_vec()) else { break };
        let theirs = small(&live);
        kept.retain(|k, _| *k + 1 >= i);
        let mut best = (f64::MAX, 1usize);
        for d in 0..3u64 {
            let Some(j) = (i + d).checked_sub(1) else { continue };
            let ours = kept.entry(j).or_insert_with(|| small(&r.frame(j * 1000 / 60)));
            let sum: u64 = ours.iter().zip(&theirs).map(|(a, b)| a.abs_diff(*b) as u64).sum();
            let e = sum as f64 / theirs.len() as f64;
            if e < best.0 {
                best = (e, d as usize);
            }
        }
        let n = windows.iter().position(|x| x.0 <= t && t < x.1).unwrap_or(windows.len());
        let s = &mut sums[n];
        (s.0, s.1) = (s.0 + 1, s.1 + best.0);
        s.4[best.1] += 1;
        if best.0 > s.2 {
            (s.2, s.3) = (best.0, i);
        }
    }
    windows.iter().map(|x| format!("{:6} ms {:4} ms {}", x.0, x.1 - x.0, x.2)).chain(["between them".into()]).zip(&sums).for_each(
        |(name, s)| {
            println!(
                "{name:44} {:5} frames, {:6.2} apart on average, {:6.2} at most (frame {}), pairs a frame before/at/after {:?}",
                s.0,
                s.1 / s.0.max(1) as f64,
                s.2,
                s.3,
                s.4
            )
        },
    );
    // the furthest of each, live beside ours
    let Some(dir) = stills else { return };
    let mut worst: Vec<(usize, u64)> = sums.iter().enumerate().map(|(n, s)| (n, s.3)).collect();
    worst.extend(windows.iter().enumerate().map(|(n, x)| (n + 100, (x.0 + x.1) / 2 * 60 / 1000)));
    worst.sort_by_key(|w| w.1);
    let mut tap = Stream::new(program, timeline.canvas, 60.0);
    for (n, i) in worst {
        let Some(live) = tap.frame(i * 1000 / 60).map(|f| f.to_vec()) else { continue };
        let ours = r.frame(i * 1000 / 60);
        let side: Vec<u8> = live.chunks(w * 4).zip(ours.chunks(w * 4)).flat_map(|(a, b)| [a, b].concat()).collect();
        let _ = std::fs::write(dir.join(format!("{n:03}-{i:05}.rgba")), side);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (folder, program) = (Path::new(&args[0]), Path::new(&args[1]));
    let stills = args.get(2);
    let timeline = Timeline::read(folder).expect("its timeline");
    let views = Views::read(&folder.join(views::FILE)).unwrap_or_default();
    let size = timeline.canvas;
    let (w, h) = (size.0 as usize, size.1 as usize);
    let mut p = Project::new("As live", size, 60);
    p.first_mut().add_parts(Media::studio_take_layout(folder), Some(0), None, None);
    // (Face blur hides everything where no faces were looked for: it isn't what's compared)
    let own = p.canvases.iter_mut().map(|c| &mut c.sequence).chain(p.compounds.iter_mut().map(|c| &mut c.sequence));
    for c in own.flat_map(|s| &mut s.tracks).flat_map(|t| &mut t.clips) {
        c.effects.retain(|e| e.kind != lightair_render::face_blur::KIND);
    }
    if std::env::var_os("SWITCHES").is_some() {
        return switches(&p, &timeline, program, stills.map(Path::new));
    }
    let seq = &p.canvases[0].sequence;
    println!(
        "zooms on the clips: {:?}",
        seq.tracks
            .iter()
            .flat_map(|t| &t.clips)
            .filter(|c| !c.zooms.is_empty())
            .map(|c| c.zooms.iter().map(|z| (z.start_ms, z.end_ms, z.scale, z.as_live)).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    );
    println!("zooms on the canvas: {}", seq.zooms.len());
    let shown: Vec<Shown> = timeline
        .objects
        .iter()
        .filter(|o| o.kind == "lightair_screen" || o.kind == "lightair_camera")
        .map(|o| Shown {
            name: o.name.clone(),
            at: (o.place.x * w as f32, o.place.y * h as f32, o.place.w * w as f32, o.place.h * h as f32),
            size: if o.kind == "lightair_screen" { (1920.0, 1080.0) } else { (1280.0, 720.0) },
            screen: o.kind == "lightair_screen",
        })
        .collect();
    let ids: Vec<_> =
        shown.iter().map(|s| timeline.objects.iter().find(|o| o.name == s.name).expect("it").id).collect();
    // where object `i`'s whole picture is on the canvas at `t`, and what cuts it
    let place = |i: usize, t: u64| {
        let s = &shown[i];
        let kept = views.get(ids[i]);
        let mut at = s.at;
        if let Some(k) = kept.and_then(|k| k.shrunk.at(t * 1000)).filter(|k| k.by < 1.0) {
            let (ax, ay) = (k.about.0 * w as f32, k.about.1 * h as f32);
            at = (ax + (at.0 - ax) * k.by, ay + (at.1 - ay) * k.by, at.2 * k.by, at.3 * k.by);
        }
        let v = kept.and_then(|k| k.views.at(t * 1000)).unwrap_or(WHOLE);
        ((at.0 - v.0 / v.2 * at.2, at.1 - v.1 / v.3 * at.3, at.2 / v.2, at.3 / v.3), at, v)
    };
    let mut r = SequenceRenderer::new(p.first()).expect("a renderer");
    let _ = MediaKind::Video;
    let live = probe(program).expect("the program");
    let mut tap = Stream::new(program, size, 60.0);
    let frame_ms = |i: u64| i * 1000 / 60;
    let last = live.duration_ms * 60 / 1000;
    let camera = shown.iter().position(|s| !s.screen).unwrap_or(0);
    let read = |px: &[u8], i: usize, t: u64| {
        let (whole, cut, _) = place(i, t);
        number(px, (w, h), whole, shown[i].size, cut)
    };
    // how many frames into the take the program's file starts: where the first source's numbers agree
    let end = timeline.duration_ms * 60 / 1000;
    let numbers: Vec<Vec<Option<u32>>> = (0..end)
        .map(|i| {
            let f = r.frame(frame_ms(i));
            (0..shown.len()).map(|k| read(&f, k, frame_ms(i))).collect()
        })
        .collect();
    let ours: Vec<Option<u32>> = numbers.iter().take(400).map(|n| n[camera]).collect();
    let theirs: Vec<Option<u32>> =
        (0..60).map(|i| tap.frame(frame_ms(i)).and_then(|f| read(&f, camera, frame_ms(i)))).collect();
    let agree = |d: usize| (0..60).filter(|i| theirs[*i].is_some() && ours.get(i + d) == Some(&theirs[*i])).count();
    let lead = (0..ours.len().saturating_sub(60)).max_by_key(|d| agree(*d)).unwrap_or(0);
    println!("the program's file starts {lead} frames in ({} of 60 agree)", agree(lead));
    // every number, by place, in both (for looking into what differs)
    if std::env::var_os("NUMBERS").is_some() {
        for i in 0..last {
            let t = frame_ms(i + lead as u64);
            if t + 40 >= timeline.duration_ms {
                break;
            }
            let ours = r.frame(t);
            let Some(live) = tap.frame(frame_ms(i)).map(|f| f.to_vec()) else { break };
            let all: Vec<_> = (0..shown.len()).map(|k| (read(&live, k, t), read(&ours, k, t))).collect();
            println!("{i} {t} {all:?}");
        }
        return;
    }
    let mut same = vec![(0u32, 0u32, 0i64); shown.len()];
    // (pairs, worst, over a pixel, not told) at rest and while zooming
    let mut grid = [(0u32, 0.0f32, 0u32, 0u32); 2];
    let mut diffs = [(0u32, 0.0f64, 0.0f64); 2];
    let mut worst = (0.0f64, 0u64);
    let (mut ours, mut ours_at) = (Vec::new(), None);
    let told: Option<std::collections::HashMap<u64, i64>> = std::env::var_os("PAIRS").map(|p| {
        let of = |l: &str| l.split_once(' ').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
        std::fs::read_to_string(p).unwrap_or_default().lines().filter_map(of).collect()
    });
    let mut unpaired = 0;
    let mut ran = 0i64;
    let mut off = std::collections::BTreeMap::new();
    let mut before: Vec<views::Rect> = vec![WHOLE; shown.len()];
    for i in 0..last {
        let t = frame_ms(i + lead as u64);
        if t + 40 >= timeline.duration_ms {
            break;
        }
        let Some(live) = tap.frame(frame_ms(i)).map(|f| f.to_vec()) else { break };
        // the pair: ours with the same number on the camera, and on the rest where that can be read; the
        // nearest by its place (the frame grid of the program's file can be one off for a while after a
        // frame it missed)
        let at = i as i64 + lead as i64;
        let of = |j: i64| numbers.get(j as usize).filter(|_| j >= 0);
        let mine: Vec<Option<u32>> = (0..shown.len()).map(|k| read(&live, k, t)).collect();
        let rest = |n: &Vec<Option<u32>>| n.iter().zip(&mine).all(|(a, b)| a.is_none() || b.is_none() || a == b);
        // (nearest to where the pair before was: a number that comes twice says which only so)
        let mut from: Vec<i64> = (-6..=6).collect();
        from.sort_by_key(|d| ((d - ran).abs(), d.abs()));
        let near = || from.iter().copied().filter(|d| of(at + d).is_some_and(|n| n[camera] == mine[camera]));
        // (told which frame of the take it is, by a file of `frame frame` lines: the numbers alone can't say
        // which of two frames that show the same pictures it is, while a zoom moves over them)
        let paired = told.as_ref().map(|t| t.get(&i).map(|n| *n - at));
        let by_number = || near().find(|d| of(at + d).is_some_and(rest)).or_else(|| near().next());
        let Some(d) = paired.unwrap_or_else(by_number) else {
            unpaired += 1;
            continue;
        };
        let t = frame_ms((at + d) as u64);
        if ours_at != Some(t) {
            (ours, ours_at) = (r.frame(t), Some(t));
        }
        let ours = &ours;
        // (how the files are shifted, as the screens' numbers tell; mid-zoom they can't be read)
        if mine.iter().filter(|n| n.is_some()).count() >= shown.len().min(2) {
            ran = d;
        }
        *off.entry(d).or_insert(0u32) += 1;
        let mut moving = 0;
        for (k, s) in shown.iter().enumerate() {
            if let (Some(a), Some(b)) = (read(&live, k, t), read(ours, k, t)) {
                if a != b && std::env::var_os("LINES").is_some() {
                    println!(
                        "a number {a} against {b} at frame {i} ({t} ms, {d} on), source {k}; drawn first {:?}",
                        of(at + d)
                    );
                }
                same[k].0 += 1;
                same[k].1 += (a == b) as u32;
                same[k].2 = same[k].2.max((a as i64 - b as i64).abs());
            }
            let (_, cut, v) = place(k, t);
            if !s.screen {
                continue;
            }
            if (v.2 - before[k].2).abs() > 1e-4 || (v.0 - before[k].0).abs() > 1e-4 {
                moving = 1;
            }
            before[k] = v;
            // (the part no camera is over)
            let b = (
                cut.0.max(0.0).ceil() as usize,
                cut.1.max(0.0).ceil() as usize,
                (cut.2.min(980.0 - cut.0.min(0.0)) as usize).min(w),
                cut.3.min(500.0) as usize,
            );
            for (across, at) in
                [(true, b.1 + b.3 / 3), (true, b.1 + b.3 * 4 / 5), (false, b.0 + b.2 / 3), (false, b.0 + b.2 * 3 / 5)]
            {
                let g = &mut grid[moving];
                for d in apart(&lines(&live, w, b, across, at), &lines(ours, w, b, across, at)) {
                    if d > TOLD {
                        g.3 += 1;
                        continue;
                    }
                    g.0 += 1;
                    g.1 = g.1.max(d);
                    g.2 += (d > 1.0) as u32;
                    if d > 1.0 && std::env::var_os("LINES").is_some() {
                        println!("a line {d:.1} px apart at frame {i} ({t} ms), across {across}, at {at}");
                    }
                }
            }
        }
        let d: f64 = (0..w * h)
            .step_by(7)
            .map(|n| (luma(&live, w, n % w, n / w) - luma(ours, w, n % w, n / w)).abs() as f64)
            .sum::<f64>()
            / (w * h / 7) as f64;
        let e = &mut diffs[moving];
        *e = (e.0 + 1, e.1 + d, e.2.max(d));
        if d > worst.0 {
            worst = (d, i);
        }
        if let Some(dir) = stills
            && (i % 120 == 0 || d > 6.0)
        {
            let side: Vec<u8> = live.chunks(w * 4).zip(ours.chunks(w * 4)).flat_map(|(a, b)| [a, b].concat()).collect();
            let _ = std::fs::write(format!("{dir}/{i:05}-{d:.1}.rgba"), side);
        }
    }
    println!(
        "without a pair (a number the other never drew): {unpaired}; pairs by how far apart in the files (frames): {off:?}"
    );
    for (s, (n, eq, far)) in shown.iter().zip(&same) {
        println!(
            "{}: the same number in {eq} of {n} pairs ({:.2} %), {far} apart at most",
            s.name,
            100.0 * *eq as f64 / (*n).max(1) as f64
        );
    }
    for (name, g) in ["still", "zooming"].iter().zip(grid) {
        println!(
            "grid lines, {name}: {} compared, {:.2} px apart at most, {} over 1 px; {} found in one only",
            g.0, g.1, g.2, g.3
        );
    }
    for (name, d) in ["still", "zooming"].iter().zip(diffs) {
        println!(
            "brightness, {name}: {} frames, {:.2} apart on average, {:.2} at most (of 255)",
            d.0,
            d.1 / d.0.max(1) as f64,
            d.2
        );
    }
    println!("furthest apart: {:.2} at frame {}", worst.0, worst.1);
}
