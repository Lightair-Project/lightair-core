//! The mix (`mix::Mix`) of real files on a sequence: clips placed, at their volumes, faded, music
//! ducked under a voice, against the loudness worked out from what the files hold; and a file's
//! sound read in ranges joins into the whole of it.

use lightair_render::media::Backend;
use lightair_render::mix::Mix;
use lightair_render::native::NativeBackend;
use lightair_render::sequence::{Clip, Media, Project, Track, TrackKind};

use crate::support::{RATE, tone};

/// Root mean square of each 100 ms of the left channel.
fn loudness(stereo: &[f32]) -> Vec<f32> {
    let n = RATE as usize / 10;
    stereo
        .chunks(n * 2)
        .map(|c| (c.iter().step_by(2).map(|s| s * s).sum::<f32>() / (c.len() / 2) as f32).sqrt())
        .collect()
}

#[test]
fn the_mix_is_as_loud_as_its_clips_faded_and_ducked() {
    let dir = tempfile::tempdir().unwrap();
    // two tones at an eighth of full scale: a voice of 3 s from 1 s, faded in and out over half
    // a second, and music of 5 s at 0.8, ducked under it
    let (voice, music) = (tone(dir.path(), "voice.wav", 440.0, 3.0), tone(dir.path(), "music.wav", 220.0, 5.0));
    let mut s_project = Project::new("", (320, 180), 30);
    let mut s = s_project.first_mut();
    s.tracks.clear();
    for (file, start, edit) in [
        (
            &music,
            0u64,
            &(|c: &mut Clip| {
                c.duck = true;
                c.volume = 0.8;
            }) as &dyn Fn(&mut Clip),
        ),
        (&voice, 1_000, &|c: &mut Clip| {
            c.fade_in_ms = 500;
            c.fade_out_ms = 500;
        }),
    ] {
        let m = Media::from_file(file).unwrap();
        let id = s.add_media(m.clone());
        let mut c = Clip::new(id, start, m.duration_ms);
        edit(&mut c);
        s.tracks.push(Track { clips: vec![c], ..Track::empty(TrackKind::Audio) });
    }
    let duck = lightair_render::duck::curve(s.view()).expect("the music ducks under the voice");
    let ours = Mix::new(s.view(), RATE).unwrap().unwrap().render(0, 5 * RATE as usize);

    // what each 100 ms should be: the two tones' energies added (they don't beat: 220 and 440 Hz
    // over whole periods), the music's through the ducking curve, the voice's through its fades
    let sine_rms = 0.125 / std::f32::consts::SQRT_2;
    let voice_gain = |ms: f64| {
        let t = ms - 1_000.0;
        if !(0.0..3_000.0).contains(&t) { 0.0 } else { (t / 500.0).min((3_000.0 - t) / 500.0).min(1.0) as f32 }
    };
    let expected: Vec<f32> = (0..50)
        .map(|w| {
            let energy: f32 = (0..100)
                .map(|k| {
                    let ms = (w * 100 + k) as f64 + 0.5;
                    let m = 0.8 * duck.gain_at(ms);
                    (m * m + voice_gain(ms).powi(2)) * sine_rms * sine_rms
                })
                .sum::<f32>()
                / 100.0;
            energy.sqrt()
        })
        .collect();
    let got = loudness(&ours);
    // the same loudness, 100 ms by 100 ms: the music alone, the faded voice, ducked, and after
    for (i, (want, x)) in expected.iter().zip(&got).enumerate().take(48) {
        assert!((want - x).abs() < 0.005 + 0.05 * want, "at {} ms: {x:.4}, not {want:.4}", i * 100);
    }
    // ducking really happens
    assert!(duck.gain_at(2_500.0) < 0.5, "{}", duck.gain_at(2_500.0));
}

/// A file's sound read in ranges (what the mix reads long sources in) joins into the whole
/// track, an AAC one too (on macOS, where AudioToolbox makes it): no seam where a read starts.
#[test]
fn ranged_reads_join_into_the_whole_track() {
    let dir = tempfile::tempdir().unwrap();
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut files = vec![tone(dir.path(), "long.wav", 440.0, 25.0)];
    #[cfg(target_os = "macos")]
    files.push(aac(dir.path(), "long.m4a", &crate::support::both(&crate::support::sine(440.0, 0.125, 25.0, |_| 1.0))));
    for file in files {
        let whole = NativeBackend.audio(&file, None, RATE, 2).unwrap();
        let n = 10 * RATE as u64;
        let mut joined = Vec::new();
        for i in 0..3 {
            joined.extend(NativeBackend.audio_range(&file, None, RATE, 2, i * n, n as usize).unwrap());
        }
        assert_eq!(joined.len(), whole.len(), "{}", file.display());
        let worst = joined.iter().zip(&whole).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        assert!(worst < 1e-3, "{}: {worst}", file.display());
    }
}

/// `stereo` (at [`RATE`]) as AAC in an M4A.
#[cfg(target_os = "macos")]
fn aac(dir: &std::path::Path, name: &str, stereo: &[f32]) -> std::path::PathBuf {
    use lightair_encode::apple::{AudioEncoder, AudioSettings};
    use lightair_encode::{Container, Recorder, RecorderOptions, TrackFormat, TrackSpec};
    let mut enc = AudioEncoder::new(AudioSettings::aac(128)).unwrap();
    let mut packets = enc.encode(stereo, 0).unwrap();
    packets.extend(enc.flush().unwrap());
    let path = dir.join(name);
    let spec = TrackSpec::new(TrackFormat::Audio(enc.format().clone()));
    let mut rec = Recorder::create(&path, Container::M4a, vec![spec], RecorderOptions::default()).unwrap();
    for p in &packets {
        rec.write(0, p.packet()).unwrap();
    }
    rec.set_audio_length(0, (stereo.len() / 2) as u64);
    rec.finish().unwrap();
    path
}
