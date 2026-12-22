//! A sequence of several tracks rendered and exported; its sound mixed; proxies, filmstrips,
//! takes and their scenes, a file's several sound tracks, zooms, portrait video. Needs a GPU.

use lightair_render::exporter::ExportSettings;
use lightair_render::media;
use lightair_render::mix::Mix;
use lightair_render::seqrender::SequenceRenderer;
use lightair_render::sequence::{
    Content, Filter, Keyframe, Media, Project, SeqRef, Sequence, TextStyle, TrackKind, Transform, Transition,
    TransitionKind,
};

use crate::support::{BLUE, RATE, RED, Sound, halves, moving_card, png, sine, solid, tone, video, wav};

const GREY: [u8; 3] = [128, 128, 128];
const YELLOW: [u8; 3] = [255, 255, 0];

/// The sequence's whole sound, mixed: interleaved stereo at 48 kHz, as long as the sequence.
fn mixed(seq: SeqRef<'_>) -> Vec<f32> {
    let frames = (seq.duration_ms() * RATE as u64 / 1000) as usize;
    Mix::new(seq, RATE).unwrap().expect("it has sound").render(0, frames)
}

fn px(img: &[u8], w: u32, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * w + x) * 4) as usize;
    [img[i], img[i + 1], img[i + 2]]
}

#[test]
fn tracks_stack_clips_follow_each_other_and_the_export_sounds() {
    let dir = tempfile::tempdir().unwrap();
    let (Some(red), Some(blue)) =
        (solid(dir.path(), "red.mp4", (320, 180), RED, 3), solid(dir.path(), "blue.mp4", (320, 180), BLUE, 3))
    else {
        return;
    };
    let tone = tone(dir.path(), "tone.wav", 440.0, 5.0);

    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let r = seq.add_media(Media::from_file(&red).unwrap());
    let b = seq.add_media(Media::from_file(&blue).unwrap());
    let t = seq.add_media(Media::from_file(&tone).unwrap());
    let first = seq.append(r).unwrap();
    let second = seq.append(b).unwrap();
    assert_eq!(seq.clip(second).unwrap().start_ms, seq.clip(first).unwrap().end_ms());
    // a small blue picture over the red, from 1 s
    let over = seq.place(b, 1_000, None).unwrap();
    seq.trim_end(over, 2_000);
    seq.clip_mut(over).unwrap().transform = Transform { scale: 0.3, ..Transform::default() };
    let tone_clip = seq.place(t, 0, None).unwrap();
    let (tt, _) = seq.find(tone_clip).unwrap();
    assert_eq!(seq.tracks[tt].kind, TrackKind::Audio);

    let mut r = match SequenceRenderer::new(seq.view()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("no renderer here ({e}); skipping");
            return;
        }
    };
    let at = |img: &[u8], x, y| px(img, 640, x, y);
    let red_frame = r.frame(500);
    assert!(at(&red_frame, 320, 180)[0] > 200 && at(&red_frame, 320, 180)[2] < 60, "red first");
    let both = r.frame(1_500);
    assert!(at(&both, 320, 180)[2] > 200, "the small blue clip in front, in the middle");
    assert!(at(&both, 20, 20)[0] > 200, "the red around it");
    let later = r.frame(3_500);
    assert!(at(&later, 20, 20)[2] > 200, "then the blue clip on the main track");

    if !cfg!(any(target_os = "macos", windows)) {
        eprintln!("no H.264 encoder on this platform; the export isn't checked");
        return;
    }
    crate::sound_cache();
    let out =
        r.export_with(&dir.path().join("Sequence.mp4"), &ExportSettings::default(), (0, 6_000), |_| true).unwrap();
    let d = crate::readback::open(&out);
    let v = crate::readback::track(&*d, lightair_media::TrackKind::Video).expect("pictures");
    let info = v.video.as_ref().unwrap();
    assert_eq!((info.width, info.height), (640, 360));
    let ms = v.timebase.rescale(v.duration.unwrap(), lightair_media::Timebase::per_second(1_000));
    assert!((ms - 6_000).abs() < 200, "{ms} ms");
    assert!(crate::readback::track(&*d, lightair_media::TrackKind::Audio).is_some(), "the tone is in it");
}

#[test]
fn text_filters_keyframes_and_a_crossfade() {
    let dir = tempfile::tempdir().unwrap();
    let (Some(red), Some(blue)) =
        (solid(dir.path(), "red.mp4", (320, 180), RED, 2), solid(dir.path(), "blue.mp4", (320, 180), BLUE, 2))
    else {
        return;
    };
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let r = seq.add_media(Media::from_file(&red).unwrap());
    let b = seq.add_media(Media::from_file(&blue).unwrap());
    let first = seq.append(r).unwrap();
    let second = seq.append(b).unwrap();
    seq.clip_mut(second).unwrap().transition = Some(Transition::new(TransitionKind::Crossfade, 1_000));
    // the red one in black and white
    seq.clip_mut(first).unwrap().filter = Filter::PRESETS.iter().find(|p| p.0 == "Mono").unwrap().1;
    // a title over both, moving from the left to the right
    let mut style = TextStyle::title("HELLO");
    style.background = Some((0x00FF00, 1.0));
    let title = seq.place_content(Content::Text(style), 0, 4_000);
    let (tt, _) = seq.find(title).unwrap();
    assert_eq!(tt, 0, "a title goes on the top track");
    let c = seq.clip_mut(title).unwrap();
    c.transform.scale = 0.5;
    c.keyframes = vec![
        Keyframe { at_ms: 0, transform: Transform { x: -200.0, scale: 0.5, ..Transform::default() } },
        Keyframe { at_ms: 4_000, transform: Transform { x: 200.0, scale: 0.5, ..Transform::default() } },
    ];

    let mut r = match SequenceRenderer::new(seq.view()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("no renderer here ({e}); skipping");
            return;
        }
    };
    let at = |img: &[u8], x, y| px(img, 640, x, y);
    let early = r.frame(100);
    let grey = at(&early, 600, 340);
    assert!(grey[0].abs_diff(grey[1]) < 12 && grey[0].abs_diff(grey[2]) < 12, "the red clip is grey: {grey:?}");
    // (in the box's padding above the words: where a glyph falls depends on the system's font)
    let g = at(&early, 120, 142);
    assert!(g[1] > 180 && g[0] < 80, "the title's green box on the left at first: {g:?}");
    assert!(at(&early, 520, 180)[1] < 120, "and not on the right");
    let late = r.frame(3_900);
    assert!(at(&late, 520, 180)[1] > 180, "the title moved to the right");
    // halfway through the crossfade: red's grey under half the blue
    let mid = r.frame(2_000);
    let m = at(&mid, 600, 340);
    assert!(m[2] > 90 && m[2] < 220 && m[0] > 20, "a mix of both: {m:?}");
    let after = r.frame(2_600);
    let a = at(&after, 600, 340);
    assert!(a[2] > 220 && a[0] < 40, "then the blue alone: {a:?}");
}

#[test]
fn captions_hear_the_sequences_sound() {
    let dir = tempfile::tempdir().unwrap();
    let tone = tone(dir.path(), "tone.wav", 440.0, 2.0);
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let silent = seq.clone();
    let t = seq.add_media(Media::from_file(&tone).unwrap());
    seq.place(t, 1_000, None).unwrap();
    let wav = dir.path().join("speech.wav");
    assert!(
        !lightair_render::seqrender::sound_to(SeqRef::new(&[], &silent), &wav).unwrap(),
        "no sound, nothing to hear"
    );
    assert!(lightair_render::seqrender::sound_to(seq.view(), &wav).unwrap());
    let c = media::contents(&wav).unwrap();
    assert!(c.audio && (c.duration_ms as i64 - 3_000).abs() < 150, "{} ms", c.duration_ms);

    // the lines become text clips on a captions track, made again in place
    let (style, place) = seq.caption_style();
    let lines = vec![(1_000, 1_800, "Hello there".to_string()), (1_900, 2_600, "again".to_string())];
    let ct = seq.set_captions(&lines, &style, place);
    assert!(seq.tracks[ct].captions && seq.tracks[ct].clips.len() == 2);
    assert_eq!(seq.tracks[ct].clips[0].end_ms(), 1_900, "the short gap closed");
    let again = seq.set_captions(&lines[..1], &style, place);
    assert_eq!((again, seq.tracks[again].clips.len()), (ct, 1));
}

/// The loudest sample (of the left channel) between `a` and `b` ms of 48 kHz stereo.
fn loudest(stereo: &[f32], a: u64, b: u64) -> f32 {
    let f = |ms: u64| ((ms * 48) as usize * 2).min(stereo.len());
    stereo[f(a)..f(b)].iter().step_by(2).fold(0f32, |m, s| m.max(s.abs()))
}

#[test]
fn fades_volume_keys_detached_sound_and_clean_voices() {
    use lightair_render::sequence::{VoiceClean, VolumeKey};
    use lightair_render::sound;
    let dir = tempfile::tempdir().unwrap();
    crate::sound_cache();
    // a picture with a tone in it
    let sound = Sound { name: None, mono: sine(440.0, 0.125, 4.0, |_| 1.0) };
    let Some(toned) = video(&dir.path().join("toned.mkv"), (320, 180), 30, 120, |_, _, _| RED, &[sound]) else {
        return;
    };
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let m = seq.add_media(Media::from_file(&toned).unwrap());
    let clip = seq.append(m).unwrap();
    let full = sound::decode(&toned, 48_000, 2).unwrap();
    let level = loudest(&full, 1_000, 3_000);
    assert!(level > 0.05, "a tone to hear: {level}");

    // its sound, detached: the video goes quiet, the new clip sounds
    let sound_clip = seq.detach_sound(clip).unwrap();
    assert!(seq.clip(clip).unwrap().muted);
    let (t, _) = seq.find(sound_clip).unwrap();
    assert_eq!(seq.tracks[t].kind, TrackKind::Audio);
    assert!(seq.detach_sound(clip).is_none(), "only once");
    // faded in over the first second, then down to a fifth from 2 s to 3 s
    let c = seq.clip_mut(sound_clip).unwrap();
    c.fade_in_ms = 1_000;
    c.volume_keys =
        vec![VolumeKey { at_ms: 2_000, volume: 1.0, bend: 0.0 }, VolumeKey { at_ms: 3_000, volume: 0.2, bend: 0.0 }];

    let mixed = mixed(seq.view());
    assert!(loudest(&mixed, 0, 100) < level * 0.2, "silent at first");
    assert!(loudest(&mixed, 400, 500) < level * 0.6, "fading in");
    assert!(loudest(&mixed, 1_200, 1_900) > level * 0.9, "full");
    assert!(loudest(&mixed, 3_200, 3_800) < level * 0.3, "turned down");

    // from a later point: the same sound from there on
    let later = Mix::new(seq.view(), RATE).unwrap().unwrap().render(1_500, 48 * 2_500);
    let from = 48 * 1_500 * 2;
    let worst = later.iter().zip(&mixed[from..]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
    assert!(later.len() == mixed.len() - from && worst < 1e-4, "{} frames, {worst} apart", later.len() / 2);

    // a cleaned voice is made once, as long as the original, and then mixed instead
    seq.clip_mut(sound_clip).unwrap().voice = Some(VoiceClean::default());
    let jobs = sound::sounds_to_make(seq.view());
    assert_eq!(jobs.len(), 1);
    // (the cache is set once a run: whichever test set it first)
    let made = jobs[0].out();
    assert!(made.starts_with(sound::cache()), "{}", made.display());
    sound::prepare(seq.view()).unwrap();
    assert!(sound::sounds_to_make(seq.view()).is_empty());
    let cleaned = sound::decode(&made, 48_000, 2).unwrap();
    assert!((cleaned.len() as i64 - full.len() as i64).abs() < 48 * 2 * 30, "{} vs {}", cleaned.len(), full.len());
    // waveforms
    let p = sound::peaks(&toned).unwrap();
    assert!((p.len() as i64 - 400).abs() < 5 && p[200] > 0.05, "{}", p.len());
}

/// A voice-like sound with noise under it: a 150 Hz tone with harmonics, switched on and off
/// like syllables, over a steady hiss from a fixed generator. Mono at [`RATE`].
fn noisy_voice(secs: f32) -> Vec<f32> {
    let mut seed = 0x2545_f491_u32;
    let mut hiss = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / (1u32 << 24) as f32 * 2.0 - 1.0
    };
    let voice = |t: f32| {
        let on = if (t * 3.0).fract() < 0.7 { 1.0 } else { 0.0 };
        let w = t * 150.0 * std::f32::consts::TAU;
        on * 0.2 * (w.sin() + 0.5 * (2.0 * w).sin() + 0.25 * (3.0 * w).sin())
    };
    (0..(secs * RATE as f32) as usize).map(|i| voice(i as f32 / RATE as f32) + 0.05 * hiss()).collect()
}

#[test]
fn a_cleaned_voice_is_what_the_mix_plays_instead_of_the_original() {
    use lightair_render::sequence::VoiceClean;
    use lightair_render::sound;
    let dir = tempfile::tempdir().unwrap();
    crate::sound_cache();
    let original = wav(dir.path(), "voice.wav", &noisy_voice(3.0));
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let m = seq.add_media(Media::from_file(&original).unwrap());
    let clip = seq.append(m).unwrap();

    let before = mixed(seq.view());
    let plain = sound::decode(&original, 48_000, 2).unwrap();
    let worst = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
    assert_eq!(before.len(), plain.len());
    assert!(worst(&before, &plain) < 1e-3, "without clean-up the mix plays the file as it is");

    seq.clip_mut(clip).unwrap().voice = Some(VoiceClean { amount: 1.0, ..VoiceClean::default() });
    let jobs = sound::sounds_to_make(seq.view());
    assert_eq!(jobs.len(), 1);
    let made = jobs[0].out();
    sound::prepare(seq.view()).unwrap();
    let cleaned = sound::decode(&made, 48_000, 2).unwrap();
    assert_eq!(cleaned.len(), plain.len(), "as long as the original");
    // the clean-up did something audible, or the comparison below would prove nothing
    let from = 48_000 * 2 / 2;
    let to = 48_000 * 2 * 5 / 2;
    assert!(worst(&cleaned[from..to], &plain[from..to]) > 0.01, "the cleaned file differs from the original");

    let after = mixed(seq.view());
    assert_eq!(after.len(), cleaned.len());
    let (near_cleaned, near_original) =
        (worst(&after[from..to], &cleaned[from..to]), worst(&after[from..to], &plain[from..to]));
    assert!(near_cleaned < 1e-3, "the mix plays the cleaned file: {near_cleaned} apart");
    assert!(near_original > 0.01, "and not the original: {near_original} apart");
}

#[test]
fn proxies_and_filmstrips() {
    let dir = tempfile::tempdir().unwrap();
    crate::sound_cache();
    if !cfg!(any(target_os = "macos", windows)) {
        eprintln!("no HEVC encoder for proxies on this platform; skipping");
        return;
    }
    let Some(big) = moving_card(dir.path(), "big.mp4", (2560, 1440), 10, 3) else { return };
    let mut seq_project = Project::new("", (1920, 1080), 30);
    let m = seq_project.add_media(Media::from_file(&big).unwrap());
    assert!(seq_project.proxies_missing().is_empty(), "only media on the timeline");
    seq_project.first_mut().append(m).unwrap();
    let missing = seq_project.proxies_missing();
    assert_eq!(missing.len(), 1);
    let medium = &missing[0];
    let mut steps = 0;
    lightair_render::proxy::make_proxy(&medium.path, &medium.proxy_path(), medium.duration_ms, |_| {
        steps += 1;
        true
    })
    .unwrap();
    assert!(steps > 0, "it tells how far it is");
    let proxy = medium.proxy().expect("made");
    let p = media::probe(&proxy).unwrap();
    assert_eq!((p.width, p.height), (1920, 1080), "fitted in 1080p");
    assert!(seq_project.proxies_missing().is_empty());
    // named by its content: the file moved (or copied to another device), its proxy is found
    let moved = dir.path().join("elsewhere/big-moved.mp4");
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    std::fs::rename(&big, &moved).unwrap();
    let mut there = medium.clone();
    there.path = moved.clone();
    assert_eq!(there.proxy(), Some(proxy.clone()), "found after the file moved");
    std::fs::rename(&moved, &big).unwrap();
    seq_project.proxies = false;
    assert!(seq_project.proxies_missing().is_empty(), "none wanted when they're off");
    seq_project.proxies = true;

    // a preview reads the proxy, at the player's size; the export the original
    let seq = seq_project.first();
    let mut r = match SequenceRenderer::new(seq) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("no renderer here ({e}); skipping");
            return;
        }
    };
    r.set_preview(Some((960, 540)));
    assert_eq!(r.out_size(), (960, 540));
    let f = r.frame(1_000);
    assert_eq!(f.len(), 960 * 540 * 4);
    r.set_preview(None);
    assert_eq!(r.frame(1_000).len(), 1920 * 1080 * 4);

    let (frames, size) = media::filmstrip(&big, 3_000, 500, 80, 16.0 / 9.0).unwrap();
    assert_eq!(size, (142, 80));
    assert!((5..=7).contains(&frames.len()), "{}", frames.len());
    assert_eq!(frames[0].len(), 142 * 80 * 4);
}

#[test]
fn music_ducks_under_voices() {
    let dir = tempfile::tempdir().unwrap();
    crate::sound_cache();
    let (voice, music) = (tone(dir.path(), "voice.wav", 300.0, 2.0), tone(dir.path(), "music.wav", 800.0, 6.0));
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let v = seq.add_media(Media::from_file(&voice).unwrap());
    let m = seq.add_media(Media::from_file(&music).unwrap());
    seq.place(v, 2_000, None).unwrap();
    let bed = seq.place(m, 0, None).unwrap();
    let media = seq.media.clone();
    let level = |seq: &Sequence, a: u64, b: u64| {
        let s = mixed(SeqRef::new(&media, seq));
        assert_eq!(s.len() / 2, 48 * 6_000, "as long as the music");
        assert!(s[2 * 48 * 5_900..].iter().any(|v| v.abs() > 0.01), "the music carries on to its end",);
        // the music's own frequency, by its energy against the voice: a band-pass by ear is too
        // much here, so its loudness while it's alone and while the voice sounds is compared
        let f = |ms: u64| (ms * 48) as usize * 2;
        (s[f(a)..f(b)].iter().step_by(2).map(|x| x * x).sum::<f32>() / ((b - a) * 48) as f32).sqrt()
    };
    let alone = level(&seq, 500, 1_500);
    seq.clip_mut(bed).unwrap().duck = true;
    let ducked_alone = level(&seq, 500, 1_500);
    assert!((ducked_alone - alone).abs() < alone * 0.1, "not ducked while nobody speaks: {alone} vs {ducked_alone}");
    // after the voice: the music alone again, back to full
    let after = level(&seq, 5_000, 5_800);
    assert!(after > alone * 0.8, "back up after the voice: {after} vs {alone}");
    // while the voice sounds: the sum is quieter than voice + full music
    let mut plain = seq.clone();
    plain.clip_mut(bed).unwrap().duck = false;
    let (with, without) = (level(&seq, 2_500, 3_500), level(&plain, 2_500, 3_500));
    assert!(with < without * 0.85, "the music turned down under the voice: {with} vs {without}");
}

#[test]
fn scrubbing_back_gives_the_frames_a_fresh_read_does() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = moving_card(dir.path(), "count.mp4", (320, 180), 30, 4) else { return };
    let fresh = |ms: u64| media::Stream::new(&src, (320, 180), 30.0).frame(ms).unwrap().to_vec();
    let mut s = media::Stream::new(&src, (320, 180), 30.0);
    s.frame(3_000).unwrap();
    // back a little at a time, as a scrub goes: the same pictures as read afresh
    for ms in [2_900, 2_500, 2_200, 2_100] {
        let f = s.frame(ms).unwrap().to_vec();
        assert!(f == fresh(ms), "the frame at {ms} ms");
    }
}

#[test]
fn a_take_comes_as_its_parts() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Raw.lightair-raw");
    std::fs::create_dir_all(&folder).unwrap();
    let (Some(_), Some(_)) =
        (solid(&folder, "screen.mp4", (640, 360), RED, 2), solid(&folder, "camera.mp4", (320, 180), BLUE, 2))
    else {
        return;
    };
    for name in ["Audio - Mic.wav", "Audio - Desktop audio.wav"] {
        tone(&folder, name, 440.0, 2.0);
    }
    std::fs::write(
        folder.join("take.json"),
        r#"{"duration_ms":2000,"video":[{"name":"Camera","file":"camera.mp4"},{"name":"Screen","file":"screen.mp4"}],"audio":["Audio - Mic.wav","Audio - Desktop audio.wav"]}"#,
    )
    .unwrap();
    let parts = Media::studio_take_parts(&folder);
    let names: Vec<&str> = parts.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names[1..], ["Camera", "Mic", "Desktop audio"]);
    assert!(parts[0].studio_take.is_some() && parts[0].path.ends_with("screen.mp4"), "the screen, with its look");
    assert!(parts[0].audio.is_empty(), "its sound is in the parts, not doubled");
    assert_eq!(parts[1].kind, lightair_render::sequence::MediaKind::Video);
    assert!(parts[2..].iter().all(|m| m.kind == lightair_render::sequence::MediaKind::Audio));
    // placed together, each sound on a track of its own
    let mut seq_project = Project::new("", (1920, 1080), 30);
    let mut seq = seq_project.first_mut();
    let ids: Vec<_> = parts.into_iter().map(|m| seq.add_media(m)).collect();
    let clips: Vec<_> = ids.iter().map(|id| seq.place(*id, 1_000, None).unwrap()).collect();
    let tracks: Vec<usize> = clips.iter().map(|c| seq.find(*c).unwrap().0).collect();
    assert!(clips.iter().all(|c| seq.clip(*c).unwrap().start_ms == 1_000));
    let mut unique = tracks.clone();
    unique.dedup();
    assert_eq!(unique.len(), 4, "four tracks: {tracks:?}");
}

/// What Live drew on a take's camera comes with its clip: its background (`"background"`) and
/// the effects the Editor draws alike (the catalog's shaders, the Studio's grade, beauty and
/// relight), each switched on or off as it was; the screen gets none of them.
#[test]
fn a_takes_camera_comes_with_the_looks_it_had_live() {
    use lightair_render::sequence::TakeRole;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Raw.lightair-raw");
    std::fs::create_dir_all(&folder).unwrap();
    let (Some(_), Some(_)) =
        (solid(&folder, "screen.mp4", (640, 360), RED, 2), solid(&folder, "camera.mp4", (320, 180), BLUE, 2))
    else {
        return;
    };
    tone(&folder, "Audio - Mic.wav", 440.0, 2.0);
    let take = serde_json::json!({
        "duration_ms": 2000,
        "video": [
            {"name": "Screen", "kind": "screen", "file": "screen.mp4"},
            {"name": "Camera", "kind": "camera", "file": "camera.mp4",
             "background": {"mode": 1, "blur": 40.0, "quality": 2},
             "effects": [
                {"kind": "fx.vignette", "settings": {"amount": 0.7}, "on": false},
                {"kind": "studio.grade", "settings": {"filter_preset": "Portra"}},
                {"kind": "studio.beauty", "settings": {"smooth": 60}},
                {"kind": "studio.light", "settings": {"light_preset": "Rembrandt"}},
                {"kind": "studio.bg_blur", "settings": {"bg_blur": 40}},
                {"kind": "studio.mirror", "settings": {}}
             ]}
        ],
        "audio": ["Audio - Mic.wav"]
    });
    std::fs::write(folder.join("take.json"), serde_json::to_vec(&take).unwrap()).unwrap();
    let mut project = Project::new("", (1920, 1080), 30);
    let mut seq = project.first_mut();
    seq.add_parts(Media::studio_take_layout(&folder), Some(0), None, None);
    let clip_of = |file: &str| {
        seq.tracks
            .iter()
            .flat_map(|t| &t.clips)
            .find(|c| seq.media(c.media).is_some_and(|m| m.path.ends_with(file)))
            .unwrap_or_else(|| panic!("{file} on the timeline"))
    };
    let camera = clip_of("camera.mp4");
    assert_eq!(camera.role, Some(TakeRole::Camera));
    let bg = camera.background.as_ref().expect("its background blur");
    assert_eq!((bg.look.mode, bg.look.blur, bg.look.quality, bg.look.refine), (1, 40.0, 2, false), "as it was live");
    let effects: Vec<(&str, bool)> = camera.effects.iter().map(|e| (e.kind.as_str(), e.on)).collect();
    assert_eq!(
        effects,
        [("fx.vignette", false), ("studio.grade", true), ("studio.beauty", true), ("studio.light", true)],
        "the effects the Editor draws, in their order, on or off as they were"
    );
    assert_eq!(camera.effects[1].settings["filter_preset"], "Portra", "with their settings");
    let screen = clip_of("screen.mp4");
    assert!(screen.effects.is_empty() && screen.background.is_none(), "the screen's own: {:?}", screen.effects);
}

#[test]
fn a_takes_scene_comes_back_as_layers_where_they_were() {
    use lightair_render::sequence::{Content, MediaKind};
    use lightair_store::studio_take_scene::{SceneObject, StudioTakeScene, What};
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Raw.lightair-raw");
    std::fs::create_dir_all(folder.join("layers")).unwrap();
    let Some(_) = solid(&folder, "camera.mp4", (640, 360), BLUE, 2) else { return };
    png(&folder.join("layers/0-logo.png"), 200, 200, YELLOW);
    tone(&folder, "Audio - Mic.wav", 440.0, 2.0);
    let camera = lightair_model::Id::new();
    std::fs::write(
        folder.join("take.json"),
        format!(r#"{{"duration_ms":2000,"video":[{{"name":"Camera","file":"camera.mp4","input":"{camera}"}}],"audio":["Audio - Mic.wav"]}}"#),
    )
    .unwrap();
    let layer =
        |name: &str, x, y, w, h, what| SceneObject { name: name.into(), x, y, w, h, rotation: 0.0, opacity: 1.0, what };
    StudioTakeScene {
        canvas: (1920, 1080),
        objects: vec![
            layer("Background", 0.0, 0.0, 1.0, 1.0, What::Colour { color: 0x00FF00, alpha: 1.0 }),
            layer("Camera", 0.05, 0.1, 0.5, 0.5, What::Recorded { source: camera }),
            layer("Logo", 0.8, 0.05, 0.1, 0.1 * 16.0 / 9.0, What::Image { file: "layers/0-logo.png".into() }),
            layer(
                "Title",
                0.6,
                0.7,
                0.35,
                0.2,
                What::Text { text: "Hello".into(), size: 96.0, color: 0xFFFFFF, bold: true },
            ),
            layer("Web", 0.0, 0.0, 0.1, 0.1, What::Other { kind: "browser_source".into() }),
        ],
    }
    .write(&folder)
    .unwrap();

    let parts = Media::studio_take_layout(&folder);
    let names: Vec<&str> = parts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["Background", "Camera", "Logo", "Title", "Mic"], "the browser left out; no screen, so no look");
    assert!(parts[1].media.as_ref().is_some_and(|m| m.studio_take.is_none() && m.kind == MediaKind::Video));
    assert!(matches!(parts[0].content, Some(Content::Shape(_))) && matches!(parts[3].content, Some(Content::Text(_))));

    let mut seq_project = Project::new("", (1920, 1080), 30);
    let mut seq = seq_project.first_mut();
    let clips: Vec<_> = parts.into_iter().map(|p| seq.place_part(p, 0, 2_000, None).unwrap()).collect();
    // bottom to top as in the scene: each later layer on a higher track (track 0 is the top)
    let tracks: Vec<usize> = clips[..4].iter().map(|c| seq.find(*c).unwrap().0).collect();
    assert!(tracks.windows(2).all(|w| w[0] > w[1]), "{tracks:?}");
    let mut r = match SequenceRenderer::new(seq.view()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("no renderer here ({e}); skipping");
            return;
        }
    };
    let f = r.frame(1_000);
    let at = |x: f32, y: f32| px(&f, 1920, (x * 1920.0) as u32, (y * 1080.0) as u32);
    assert!(at(0.02, 0.95)[1] > 200 && at(0.02, 0.95)[0] < 60, "the green background: {:?}", at(0.02, 0.95));
    let cam = at(0.3, 0.35);
    assert!(cam[2] > 200 && cam[0] < 60, "the camera in its box: {cam:?}");
    assert!(at(0.6, 0.35)[1] > 200 && at(0.6, 0.35)[2] < 60, "and not beyond it");
    let logo = at(0.85, 0.14);
    assert!(logo[0] > 200 && logo[1] > 200 && logo[2] < 80, "the logo: {logo:?}");
}

#[test]
fn what_was_behind_a_takes_screen_stays_behind_it() {
    use lightair_store::studio_take_scene::{SceneObject, StudioTakeScene, What};
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Raw recording.lightair-raw");
    std::fs::create_dir_all(folder.join("layers")).unwrap();
    let Some(_) = solid(&folder, "screen.mp4", (640, 360), BLUE, 2) else { return };
    png(&folder.join("layers/0-logo.png"), 200, 200, YELLOW);
    let screen = lightair_model::Id::new();
    std::fs::write(
        folder.join("take.json"),
        format!(r#"{{"duration_ms":2000,"video":[{{"name":"Screen","kind":"screen","file":"screen.mp4","input":"{screen}"}}],"audio":[]}}"#),
    )
    .unwrap();
    let layer = |name: &str, what| SceneObject {
        name: name.into(),
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
        rotation: 0.0,
        opacity: 1.0,
        what,
    };
    StudioTakeScene {
        canvas: (1920, 1080),
        objects: vec![
            layer("Backdrop", What::Colour { color: 0x00FF00, alpha: 1.0 }),
            layer("My app", What::Recorded { source: screen }),
            layer("Logo", What::Image { file: "layers/0-logo.png".into() }),
        ],
    }
    .write(&folder)
    .unwrap();
    let names: Vec<String> = Media::studio_take_layout(&folder).into_iter().map(|p| p.name).collect();
    assert_eq!(names, ["Backdrop", "My app", "Logo"], "the screen where its layer was, named after it");
}

#[test]
fn every_audio_track_of_a_file_is_a_clip_of_its_own() {
    use lightair_render::sound;
    let dir = tempfile::tempdir().unwrap();
    // a picture and three sounds: quiet, middling, loud; the first two named
    let sounds = [
        Sound { name: Some("Mic"), mono: sine(300.0, 0.125 * 0.1, 2.0, |_| 1.0) },
        Sound { name: Some("Desktop audio"), mono: sine(500.0, 0.125 * 0.4, 2.0, |_| 1.0) },
        Sound { name: None, mono: sine(700.0, 0.125 * 0.9, 2.0, |_| 1.0) },
    ];
    let Some(file) = video(&dir.path().join("three.mkv"), (320, 180), 30, 60, |_, _, _| GREY, &sounds) else {
        return;
    };
    let m = Media::from_file(&file).unwrap();
    assert_eq!(m.tracks, ["Mic", "Desktop audio", "Track 3"]);
    let mut seq_project = Project::new("", (320, 180), 30);
    let mut seq = seq_project.first_mut();
    let id = seq.add_media(m);
    let video = seq.append(id).unwrap();
    let sounds = seq.detach_sounds(video);
    assert_eq!(sounds.len(), 3, "a clip per track");
    assert!(seq.clip(video).unwrap().muted);
    let tracks: Vec<usize> = sounds.iter().map(|c| seq.find(*c).unwrap().0).collect();
    assert!(
        tracks[0] != tracks[1] && tracks[1] != tracks[2] && tracks[0] != tracks[2],
        "each on a track of its own: {tracks:?}"
    );
    assert_eq!(sounds.iter().map(|c| seq.clip(*c).unwrap().stream).collect::<Vec<_>>(), [Some(0), Some(1), Some(2)]);
    let mut all = seq.linked(video);
    all.sort();
    let mut want = sounds.clone();
    want.push(video);
    want.sort();
    assert_eq!(all, want, "all linked");

    // each plays its own track: alone, each is as loud as its track
    let media = seq.media.clone();
    let level = |seq: &Sequence| {
        let s = mixed(SeqRef::new(&media, seq));
        s[48 * 2 * 500..48 * 2 * 1500].iter().step_by(2).fold(0f32, |m, v| m.max(v.abs()))
    };
    let mut levels = Vec::new();
    for keep in &sounds {
        let mut one = seq.clone();
        for c in &sounds {
            one.clip_mut(*c).unwrap().muted = c != keep;
        }
        levels.push(level(&one));
    }
    assert!(levels[0] < levels[1] && levels[1] < levels[2], "{levels:?}");
    // (the tone is an eighth of full scale): 0.1, 0.4 and 0.9 of it
    let r = levels[2] / levels[0];
    assert!((6.0..12.0).contains(&r), "{levels:?}");
    // their waveforms too: the middle track's
    let p1 = sound::peaks_of(&file, Some(1)).unwrap();
    assert!((p1[100] - 0.4 * 0.125).abs() < 0.01, "{}", p1[100]);
}

#[test]
fn a_clips_waveform_is_what_it_plays() {
    use lightair_render::sequence::Clip;
    use lightair_render::sound;
    let dir = tempfile::tempdir().unwrap();
    // a studio_take's two stems: a quiet voice for the first second, loud desktop sound the next
    let mic_sound = sine(300.0, 0.125, 2.0, |t| if t < 1.0 { 0.8 } else { 0.05 });
    let desktop_sound = sine(700.0, 0.125, 2.0, |t| if t < 1.0 { 0.0 } else { 1.0 });
    let mic = wav(dir.path(), "Audio - Mic.wav", &mic_sound);
    let desktop = wav(dir.path(), "Audio - Desktop audio.wav", &desktop_sound);
    // an old-style studio_take clip: one picture playing both stems
    let Some(video) = solid(dir.path(), "camera.mp4", (320, 180), GREY, 2) else { return };
    let mut m = Media::from_file(&video).unwrap();
    m.audio = vec![mic.clone(), desktop.clone()];
    let mut seq_project = Project::new("", (320, 180), 30);
    let mut seq = seq_project.first_mut();
    let id = seq.add_media(m);
    let clip = Clip::new(id, 0, 2_000);
    // what it plays: both
    let src = sound::sources(seq.view(), &clip, false);
    assert_eq!(src, vec![(mic.clone(), None), (desktop.clone(), None)]);
    let (pm, pd) = (sound::peaks(&mic).unwrap(), sound::peaks(&desktop).unwrap());
    let both = sound::combine(&[&pm, &pd]);
    // its waveform is the mix's, not the first stem's: loud in the second second too
    let at = |p: &[f32], s: f32| p[(s * 100.0) as usize];
    assert!(at(&pm, 1.5) < 0.02, "the mic alone is quiet then");
    assert!(at(&both, 1.5) > 0.1, "the two together aren't: {}", at(&both, 1.5));
    assert!(at(&both, 0.5) > 0.09, "and loud in the first second: {}", at(&both, 0.5));
    // as the mix itself is
    let sum: Vec<f32> = mic_sound.iter().zip(&desktop_sound).map(|(a, b)| a + b).collect();
    let mixed = wav(dir.path(), "mix.wav", &sum);
    let pmix = sound::peaks(&mixed).unwrap();
    for s in [0.5, 1.5] {
        assert!((at(&pmix, s) - at(&both, s)).abs() < 0.03, "at {s} s: {} vs {}", at(&pmix, s), at(&both, s));
    }
}

#[test]
fn a_takes_zooms_from_the_zoom_track_show() {
    use lightair_render::edit::{Focus, Zoom};
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Raw.lightair-raw");
    std::fs::create_dir_all(&folder).unwrap();
    let Some(_) = moving_card(&folder, "screen.mp4", (640, 360), 30, 3) else { return };
    std::fs::write(
        folder.join("take.json"),
        r#"{"duration_ms":3000,"video":[{"name":"Screen","file":"screen.mp4"}],"audio":[]}"#,
    )
    .unwrap();
    let mut m = Media::studio_take_parts(&folder).into_iter().next().expect("the screen");
    m.zooms = Some(Vec::new());
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let id = seq.add_media(m);
    seq.place(id, 0, None).unwrap();
    let mut r = SequenceRenderer::new(seq.view()).unwrap();
    let flat = r.frame(2_500);
    // a zoom added on the zoom track: the same moment, magnified
    seq.media[0].zooms = Some(vec![Zoom {
        start_ms: 0,
        end_ms: 3_000,
        scale: 3.0,
        focus: Focus::Point { x: 0.5, y: 0.5 },
        auto: false,
        loupe: None,
        ..Zoom::new(0, 0, 1.0, Focus::Pointer)
    }]);
    r.set(seq.view()).unwrap();
    let zoomed = r.frame(2_500);
    let differ = flat
        .chunks(4)
        .zip(zoomed.chunks(4))
        .filter(|(a, b)| a[..3].iter().zip(&b[..3]).any(|(x, y)| x.abs_diff(*y) > 30))
        .count();
    assert!(differ > flat.len() / 4 / 3, "the picture changed: {differ} pixels");
    // and taken away again
    seq.media[0].zooms = Some(Vec::new());
    r.set(seq.view()).unwrap();
    let back = r.frame(2_500);
    let differ = flat
        .chunks(4)
        .zip(back.chunks(4))
        .filter(|(a, b)| a[..3].iter().zip(&b[..3]).any(|(x, y)| x.abs_diff(*y) > 30))
        .count();
    assert!(differ < flat.len() / 4 / 50, "as it was: {differ} pixels");
}

#[test]
fn the_zoom_track_magnifies_the_whole_canvas() {
    use lightair_render::edit::{Focus, Zoom};
    use lightair_render::sequence::{ShapeKind, ShapeStyle};
    let dir = tempfile::tempdir().unwrap();
    // left half red, right half blue
    let Some(file) = halves(dir.path(), "halves.mp4", (640, 180), RED, BLUE, 3) else { return };
    let mut seq_project = Project::new("", (640, 180), 30);
    let mut seq = seq_project.first_mut();
    let id = seq.add_media(Media::from_file(&file).unwrap());
    seq.place(id, 0, None).unwrap();
    // a white square over it, in the middle of the left half (another layer)
    let square = Content::Shape(ShapeStyle {
        shape: ShapeKind::Rectangle,
        width: 20.0,
        height: 20.0,
        fill: Some((0xFFFFFF, 1.0)),
        stroke: None,
        radius: 0.0,
    });
    let sq = seq.place_content(square, 0, 3_000);
    seq.clip_mut(sq).unwrap().transform.x = -160.0;
    let Ok(mut r) = SequenceRenderer::new(seq.view()) else { return };
    let w = 640;
    let flat = r.frame(2_500);
    assert!(px(&flat, w, 600, 90)[2] > 150, "blue on the right");
    let beside = px(&flat, w, 160 + 16, 90);
    assert!(beside[0] > 150 && beside[1] < 100, "red beside the square: {beside:?}");
    // a region on the left half, 2x: the video and the square both magnified
    seq.zooms = vec![Zoom {
        start_ms: 0,
        end_ms: 3_000,
        scale: 2.0,
        focus: Focus::Point { x: 0.25, y: 0.5 },
        auto: false,
        loupe: None,
        ..Zoom::new(0, 0, 1.0, Focus::Pointer)
    }];
    r.set(seq.view()).unwrap();
    let zoomed = r.frame(2_500);
    let right = px(&zoomed, w, 600, 90);
    assert!(right[0] > 150 && right[2] < 100, "the left half fills the frame: {right:?}");
    let grown = px(&zoomed, w, 320 + 16, 90);
    assert!(grown.iter().all(|c| *c > 200), "the square grew with it: {grown:?}");
    // the zoom track switched off: kept, not drawn
    seq.zooms_hidden = true;
    r.set(seq.view()).unwrap();
    assert!(px(&r.frame(2_500), w, 600, 90)[2] > 150, "not zoomed while the track is off");
    seq.zooms_hidden = false;
    seq.zooms.clear();
    r.set(seq.view()).unwrap();
    assert!(px(&r.frame(1_500), w, 600, 90)[2] > 150, "as it was");
}

#[test]
fn a_takes_own_zooms_move_onto_the_zoom_track() {
    use lightair_render::edit::{Focus, Zoom};
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Raw.lightair-raw");
    std::fs::create_dir_all(&folder).unwrap();
    let Some(_) = moving_card(&folder, "screen.mp4", (640, 360), 30, 3) else { return };
    std::fs::write(
        folder.join("take.json"),
        r#"{"duration_ms":3000,"video":[{"name":"Screen","file":"screen.mp4"}],"audio":[]}"#,
    )
    .unwrap();
    let mut m = Media::studio_take_parts(&folder).into_iter().next().expect("the screen");
    m.zooms = Some(vec![Zoom {
        start_ms: 1_000,
        end_ms: 2_000,
        scale: 2.0,
        focus: Focus::Pointer,
        auto: true,
        loupe: None,
        ..Zoom::new(0, 0, 1.0, Focus::Pointer)
    }]);
    let mut seq_project = Project::new("", (640, 360), 30);
    let mut seq = seq_project.first_mut();
    let id = seq.add_media(m);
    // placed a second in, from half a second into the take
    let c = seq.place(id, 1_000, None).unwrap();
    seq.clip_mut(c).unwrap().in_ms = 500;
    assert!(seq.absorb_take_zooms());
    assert_eq!(seq.zooms.len(), 1);
    assert_eq!((seq.zooms[0].start_ms, seq.zooms[0].end_ms), (1_500, 2_500));
    assert_eq!(seq.media[0].zooms, Some(Vec::new()));
    assert!(!seq.absorb_take_zooms(), "once");
}

#[test]
fn a_phones_portrait_video_is_shown_upright() {
    // stored on its side (640×360: red left, blue right) with a quarter turn to show it by, as a
    // phone records portrait video
    let dir = tempfile::tempdir().unwrap();
    let Some(stored) = halves(dir.path(), "stored.mp4", (640, 360), RED, BLUE, 1) else { return };
    let portrait = crate::readback::turned(&stored, 90, "portrait.mp4");
    // its size as shown
    let m = Media::from_file(&portrait).unwrap();
    assert_eq!((m.width, m.height), (360, 640));
    assert_eq!((media::probe(&portrait).unwrap().width, media::probe(&portrait).unwrap().height), (360, 640));
    // and drawn upright: the halves are now top and bottom, not squeezed side by side
    let f = media::frame_at(&portrait, 500, (360, 640)).unwrap();
    let (top, bottom) = (px(&f, 360, 180, 100), px(&f, 360, 180, 540));
    let (left, right) = (px(&f, 360, 40, 100), px(&f, 360, 320, 100));
    assert!(
        top != bottom && (top[0] > 200 || top[2] > 200) && (bottom[0] > 200 || bottom[2] > 200),
        "{top:?} {bottom:?}"
    );
    assert_eq!(left, right, "one colour across");
}

/// A raw recording of a screen and two sound tracks, the mic's file unbaked (`strip` in its
/// `take.json` entry), the desktop's baked, and the master's file beside them.
fn raw_recording(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let folder = dir.join("Raw.lightair-raw");
    std::fs::create_dir_all(&folder).unwrap();
    solid(&folder, "screen.mp4", (640, 360), RED, 2)?;
    for name in ["Audio - Mic.wav", "Audio - Desktop audio.wav", "Audio - Master.wav"] {
        tone(&folder, name, 440.0, 2.0);
    }
    let take = serde_json::json!({
        "duration_ms": 2000,
        "video": [{"name": "Screen", "kind": "screen", "file": "screen.mp4"}],
        "audio": ["Audio - Mic.wav", "Audio - Desktop audio.wav"],
        "audio_tracks": [
            {"file": "Audio - Mic.wav", "name": "Mic", "role": "track", "strip": {
                "trim_db": 6.0, "invert": true, "mono": true, "sync_ms": 40, "volume_db": -3.0, "pan": -0.5,
                "effects": [{"kind": "audio.gain", "settings": {"db": -2.0}, "enabled": true}]
            }},
            {"file": "Audio - Desktop audio.wav", "name": "Desktop audio", "role": "track"},
            {"file": "Audio - Master.wav", "name": "Master", "role": "master"}
        ]
    });
    std::fs::write(folder.join("take.json"), serde_json::to_vec(&take).unwrap()).unwrap();
    Some(folder)
}

/// The track playing the file whose name ends `file`.
fn track_of<'a>(
    seq: &'a lightair_render::sequence::SeqMut,
    file: &str,
) -> Option<&'a lightair_render::sequence::Track> {
    seq.tracks
        .iter()
        .find(|t| t.clips.iter().any(|c| seq.media(c.media).is_some_and(|m| m.path.to_string_lossy().ends_with(file))))
}

#[test]
fn a_raw_recordings_unbaked_file_comes_with_its_strip_and_a_baked_one_plain() {
    let dir = tempfile::tempdir().unwrap();
    let Some(folder) = raw_recording(dir.path()) else { return };
    let mut project = Project::new("", (1920, 1080), 30);
    let mut seq = project.first_mut();
    seq.add_parts(Media::studio_take_layout(&folder), Some(0), None, None);
    let mic = track_of(&seq, "Audio - Mic.wav").expect("the mic on a track");
    assert_eq!(
        (mic.trim_db, mic.invert, mic.mono, mic.sync_ms, mic.gain_db, mic.pan),
        (6.0, true, true, 40, -3.0, -0.5),
        "the mic's strip, as it was live"
    );
    assert_eq!(mic.audio_effects.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["audio.gain"]);
    let desktop = track_of(&seq, "Audio - Desktop audio.wav").expect("the desktop on a track");
    assert!(
        desktop.trim_db == 0.0 && desktop.gain_db == 0.0 && desktop.pan == 0.0 && desktop.audio_effects.is_empty(),
        "a baked file's track starts plain: {desktop:?}"
    );
}

#[test]
fn a_raw_recordings_master_file_is_in_the_project_but_not_on_the_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let Some(folder) = raw_recording(dir.path()) else { return };
    let mut project = Project::new("", (1920, 1080), 30);
    let mut seq = project.first_mut();
    seq.add_parts(Media::studio_take_layout(&folder), Some(0), None, None);
    let master =
        seq.media.iter().find(|m| m.path.ends_with("Audio - Master.wav")).expect("the master's file, in Media");
    let placed = seq.tracks.iter().flat_map(|t| &t.clips).any(|c| c.media == master.id);
    assert!(!placed, "it would play everything twice");
}
