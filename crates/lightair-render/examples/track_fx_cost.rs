//! What a track's effects cost in the Editor's mix now that they run on the whole track as Live's
//! strip runs them: `cargo run -p lightair-render --release --example track_fx_cost -- <sound>`.
//! Renders a minute in the 50 ms pieces the player asks for, with no track effects, a
//! compressor and EQ, Voice Clarity, and Voice Clarity with a reverb on four tracks, and prints
//! how much faster than real time each is.

fn main() {
    use lightair_render::mix::Mix;
    use lightair_render::sequence::{ClipEffect, Media, Project};
    let a: Vec<String> = std::env::args().collect();
    let path = std::path::Path::new(&a[1]);
    for (label, kinds) in [
        ("no track effects", vec![]),
        ("compressor + EQ", vec!["audio.compressor", "audio.eq"]),
        ("Voice Clarity", vec!["audio.voice"]),
        ("Voice Clarity + reverb on 4 tracks", vec!["audio.voice", "audio.reverb"]),
    ] {
        let mut project = Project::new("", (1920, 1080), 30);
        let mut seq = project.first_mut();
        let tracks = if label.contains("4 tracks") { 4 } else { 1 };
        for _ in 0..tracks {
            let m = seq.add_media(Media::from_file(path).expect("a sound"));
            let c = seq.place(m, 0, None).expect("placed");
            let t = seq.tracks.iter().position(|t| t.clips.iter().any(|x| x.id == c)).unwrap();
            for k in &kinds {
                seq.tracks[t].audio_effects.push(ClipEffect::new(*k, Default::default()));
            }
        }
        let mix = Mix::new(seq.view(), 48_000).unwrap().unwrap();
        let block = 2_400; // 50 ms pieces, as the player asks
        let t0 = std::time::Instant::now();
        let mut at = 0u64;
        while at < 48_000 * 60 {
            let _ = mix.render_at(at, block);
            at += block as u64;
        }
        let s = t0.elapsed().as_secs_f64();
        println!("{label}: 60 s of sound in {:.2} s ({:.0}x real time)", s, 60.0 / s);
    }
}
