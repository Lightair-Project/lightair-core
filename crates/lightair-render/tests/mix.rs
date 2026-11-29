//! A sequence's sound mixed in Rust (`mix::Mix`), sample by sample, from made-up sources read
//! through a media backend of the test's own: `<level>.dc` is four seconds of that constant
//! level. No FFmpeg needed. Its own test program: the backend is the process's.

use std::path::Path;
use std::sync::Arc;

use lightair_render::media::{self, Backend, Contents, MediaError, Probe, VideoReader};
use lightair_render::mix::Mix;
use lightair_render::sequence::{Media, Project, Track, TrackKind};

const RATE: u32 = 1_000;

struct Dc;

fn level(path: &Path) -> Result<f32, MediaError> {
    let ok = path.extension().is_some_and(|e| e == "dc");
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse().ok())
        .filter(|_| ok)
        .ok_or_else(|| MediaError::Unreadable(path.into()))
}

impl Backend for Dc {
    fn contents(&self, path: &Path) -> Result<Contents, MediaError> {
        level(path)?;
        Ok(Contents { video: false, audio: true, still: false, width: 0, height: 0, duration_ms: 4_000 })
    }

    fn probe(&self, path: &Path) -> Result<Probe, MediaError> {
        Err(MediaError::Unreadable(path.into()))
    }

    fn video(&self, path: &Path, _: u64, _: f64, _: (u32, u32)) -> Result<Box<dyn VideoReader>, MediaError> {
        Err(MediaError::Unreadable(path.into()))
    }

    fn audio(&self, path: &Path, _track: Option<u32>, rate: u32, channels: u32) -> Result<Vec<f32>, MediaError> {
        Ok(vec![level(path)?; (rate * channels * 4) as usize])
    }
}

/// A sequence with one audio track per source: (file, start, edit of the clip).
/// A clip's file, where it starts, and what's done to it.
type Placed<'a> = (&'a str, u64, &'a dyn Fn(&mut lightair_render::sequence::Clip));

fn sequence(clips: &[Placed]) -> Project {
    let mut project = Project::new("", (320, 180), 30);
    let mut s = project.first_mut();
    s.tracks.clear();
    for (file, start, edit) in clips {
        let m = Media::from_file(Path::new(file)).unwrap();
        let id = s.add_media(m.clone());
        let mut c = lightair_render::sequence::Clip::new(id, *start, m.duration_ms);
        edit(&mut c);
        s.tracks.push(Track { clips: vec![c], ..Track::empty(TrackKind::Audio) });
    }
    project
}

fn left(stereo: &[f32], ms: usize) -> f32 {
    stereo[ms * RATE as usize / 1000 * 2]
}

#[test]
fn clips_are_placed_shaped_sped_and_ducked() {
    media::set_backend(Arc::new(Dc));

    // placed at 1 s, at half volume, faded in over a second
    let s = sequence(&[("/a/0.5.dc", 1_000, &|c| {
        c.volume = 0.5;
        c.fade_in_ms = 1_000;
    })]);
    let mix = Mix::new(s.first(), RATE).unwrap().unwrap();
    let all = mix.render(0, 6 * RATE as usize);
    assert_eq!(left(&all, 500), 0.0, "before it starts");
    assert!((left(&all, 1_500) - 0.125).abs() < 0.01, "half faded in: {}", left(&all, 1_500));
    assert!((left(&all, 3_000) - 0.25).abs() < 1e-4);
    assert_eq!(left(&all, 5_500), 0.0, "after it ends");
    // any stretch renders the same alone as in a run
    let piece = mix.render(2_000, RATE as usize);
    assert_eq!(&piece[..], &all[2 * RATE as usize * 2..3 * RATE as usize * 2]);

    // twice as fast: half as long, the same level
    let s = sequence(&[("/a/0.5.dc", 0, &|c| {
        c.speed = 2.0;
    })]);
    assert_eq!(s.duration_ms(), 2_000);
    let fast = Mix::new(s.first(), RATE).unwrap().unwrap().render(0, 3 * RATE as usize);
    assert!((left(&fast, 1_000) - 0.5).abs() < 1e-3, "{}", left(&fast, 1_000));
    assert_eq!(left(&fast, 2_500), 0.0);

    // music under a voice is pressed down; alone it isn't
    let duck = |c: &mut lightair_render::sequence::Clip| c.duck = true;
    let music =
        Mix::new(sequence(&[("/a/0.4.dc", 0, &duck)]).first(), RATE).unwrap().unwrap().render(0, 3 * RATE as usize);
    assert!((left(&music, 2_000) - 0.4).abs() < 1e-4);
    let s = sequence(&[("/a/0.4.dc", 0, &duck), ("/a/0.3.dc", 1_000, &|_| {})]);
    let both = Mix::new(s.first(), RATE).unwrap().unwrap().render(0, 3 * RATE as usize);
    assert!((left(&both, 500) - 0.4).abs() < 1e-4, "no voice yet: {}", left(&both, 500));
    // the voice 0.3 and the music 12 dB down (the ducking's amount)
    let down = 0.4 * 10f32.powf(-12.0 / 20.0);
    assert!((left(&both, 2_500) - (0.3 + down)).abs() < 1e-3, "{}", left(&both, 2_500));

    // a muted clip and silence
    let s = sequence(&[("/a/0.5.dc", 0, &|c| c.muted = true)]);
    assert!(Mix::new(s.first(), RATE).unwrap().is_none());
}

/// Music (ducked, 0.4) under a 0.3 voice that speaks `words` (source ms of its transcript).
/// Both play for four seconds from 0; the voice's own sound is 0.3 all along, so the music
/// alone is the mix minus 0.3.
fn voice_over_music(words: &[(u64, u64)]) -> Project {
    let mut project = sequence(&[("/a/0.4.dc", 0, &|c| c.duck = true), ("/a/0.3.dc", 0, &|_| {})]);
    let mut s = project.first_mut();
    let voice = s.tracks[1].clips[0].media;
    s.media_mut(voice).unwrap().transcript = Some(lightair_render::speech::Transcript {
        language: "en".into(),
        words: words
            .iter()
            .map(|&(start_ms, end_ms)| lightair_render::speech::Word { start_ms, end_ms, text: "x".into() })
            .collect(),
    });
    project
}

fn bed(project: &Project, ms: usize) -> f32 {
    let mix = Mix::new(project.first(), RATE).unwrap().unwrap().render(0, 4 * RATE as usize);
    left(&mix, ms) - 0.3
}

fn db(gain: f32) -> f32 {
    20.0 * (gain / 0.4).log10()
}

#[test]
fn the_bed_is_fully_down_when_the_first_word_starts() {
    media::set_backend(Arc::new(Dc));
    let s = voice_over_music(&[(1_500, 2_000)]);
    assert!((bed(&s, 1_000) - 0.4).abs() < 1e-3, "still up well before the word: {}", bed(&s, 1_000));
    let at_word = db(bed(&s, 1_500));
    assert!((at_word + 12.0).abs() < 0.3, "{at_word} dB at the first word");
    let on_the_way = db(bed(&s, 1_425));
    assert!(on_the_way < -3.0 && on_the_way > -9.0, "going down before the word: {on_the_way} dB");
}

#[test]
fn a_short_gap_between_words_holds_the_bed_down_but_a_long_pause_lets_it_back_up() {
    media::set_backend(Arc::new(Dc));
    // 200 ms between the first two words, 1.4 s before the third
    let s = voice_over_music(&[(500, 1_000), (1_200, 1_600), (3_000, 3_300)]);
    let gap = db(bed(&s, 1_100));
    assert!((gap + 12.0).abs() < 0.3, "no swell in a short gap: {gap} dB");
    let pause = db(bed(&s, 2_600));
    assert!(pause > -0.3, "back up in a long pause: {pause} dB");
}

#[test]
fn the_depth_does_not_depend_on_how_loud_the_voice_is() {
    media::set_backend(Arc::new(Dc));
    let depth = |voice_volume: f32| {
        let mut s =
            sequence(&[("/a/0.4.dc", 0, &|c| c.duck = true), ("/a/0.3.dc", 0, &move |c| c.volume = voice_volume)]);
        // found from its level (no transcript)
        let curve = lightair_render::duck::curve(s.first_mut().view()).expect("a voice over the threshold ducks");
        curve.db_at(2_000.0)
    };
    let (quiet, loud) = (depth(0.1), depth(1.0));
    assert!((quiet + 12.0).abs() < 0.01 && (loud + 12.0).abs() < 0.01, "{quiet} dB and {loud} dB");
}

#[test]
fn ducking_off_for_the_canvas_leaves_the_bed_alone() {
    media::set_backend(Arc::new(Dc));
    let mut s = voice_over_music(&[(500, 3_000)]);
    assert!(bed(&s, 2_000) < 0.2, "ducked while on");
    s.first_mut().seq.ducking.on = false;
    assert!(lightair_render::duck::curve(s.first()).is_none());
    assert!((bed(&s, 2_000) - 0.4).abs() < 1e-3, "{}", bed(&s, 2_000));
}

#[test]
fn ducking_written_as_volume_keys_sounds_like_the_live_curve() {
    media::set_backend(Arc::new(Dc));
    let mut s = voice_over_music(&[(500, 1_200), (3_000, 3_300)]);
    let times = [0, 300, 400, 500, 900, 1_400, 1_800, 2_200, 2_800, 3_100, 3_800];
    let live: Vec<f32> = times.iter().map(|&t| bed(&s, t)).collect();
    assert!(live.iter().any(|v| *v < 0.2), "the test needs a ducked stretch");
    let music = s.first().tracks[0].clips[0].id;
    assert!(s.first_mut().duck_as_keys(music));
    assert!(!s.first().tracks[0].clips[0].duck, "stops ducking by itself");
    for (t, want) in times.iter().zip(&live) {
        let got = bed(&s, *t);
        assert!((got - want).abs() < 0.01, "at {t} ms: {got} instead of {want}");
    }
}
