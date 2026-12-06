//! Media Foundation's sound decoders on files FFmpeg made: the sound comes out on time and as
//! long as the stream.

use lightair_media::Timebase;
use lightair_media::decode::audio_decoder;

use crate::support::{fixture, read_all};

/// A rising sweep at 0.5, as `aevalsrc` makes it: `0.5*sin(2*PI*(200*t+4000*t*t))`.
fn sweep(n: usize) -> f64 {
    let t = n as f64 / 48_000.0;
    0.5 * (std::f64::consts::TAU * (200.0 * t + 4000.0 * t * t)).sin()
}

#[test]
fn ac3_from_media_foundation_is_in_step_with_its_source_and_as_long_as_the_stream() {
    // `ffmpeg -f lavfi -i "aevalsrc=0.5*sin(2*PI*(200*t+4000*t*t)):s=48000:d=0.5" -c:a ac3
    //  -b:a 96k ac3-chirp.mp4` (FFmpeg 9.0): 16 frames of 1536, the first at -256 (the encoder's
    // delay, in an edit list), mono
    let mut d = lightair_media::demux::open(&fixture("ac3-chirp.mp4")).unwrap();
    let t = d.tracks()[0].clone();
    assert_eq!(t.timebase, Timebase::per_second(48_000));
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 16);
    let mut dec = audio_decoder(&t).expect("Media Foundation's AC-3 decoder");
    let mut frames = Vec::new();
    for p in &packets {
        dec.send(p).unwrap();
        while let Some(f) = dec.receive().unwrap() {
            frames.push(f);
        }
    }
    dec.flush().unwrap();
    while let Some(f) = dec.receive().unwrap() {
        frames.push(f);
    }
    // every decoded sample by its time in samples, its channels summed (the decoder gives mono
    // as the centre of 5.1)
    let mut sound: Vec<(i64, f32)> = Vec::new();
    for f in &frames {
        assert_eq!(f.rate, 48_000);
        let ch = f.channels as usize;
        sound.extend(f.samples.chunks_exact(ch).enumerate().map(|(j, s)| (f.pts + j as i64, s.iter().sum())));
    }
    assert!(sound.windows(2).all(|w| w[1].0 == w[0].0 + 1), "one run, each sample after the last");
    let (start, end) = (sound[0].0, sound.last().unwrap().0 + 1);
    // an AC-3 frame is 1536 samples, whatever the file's edit list keeps of the last
    let stream = (packets[0].pts, packets[0].pts + 16 * 1536);
    assert!(start <= stream.0, "the sound starts by the first packet's time: {start}, {stream:?}");
    assert_eq!(end, stream.1, "the sound lasts to the end of the last frame, none kept back");
    let at = |time: i64| sound.get((time - start) as usize).map_or(0.0, |s| s.1 as f64);
    let lag = (-60i64..=60)
        .max_by(|&a, &b| {
            let c = |l: i64| (2400..22_000).map(|n| sweep(n as usize) * at(n + l)).sum::<f64>();
            c(a).total_cmp(&c(b))
        })
        .unwrap();
    assert_eq!(lag, 0, "the decoded sound is {lag} samples off its source");
}
