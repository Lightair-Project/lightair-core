//! A canvas's captions as subtitles: which lines go out, timed from the exported range, and the
//! two file formats as players read them.

use lightair_render::sequence::{Content, TextStyle};
use lightair_render::subtitles::{Cue, cues, srt, vtt};

use crate::project;

#[test]
fn subtitles_are_the_captions_tracks_lines_hidden_or_not_timed_from_the_range() {
    let mut p = project();
    let mut s = p.first_mut();
    let (style, place) = s.caption_style();
    let lines = [(500, 1_500, "cut by the range".to_string()), (2_000, 3_000, "inside".to_string())];
    let t = s.set_captions(&lines, &style, place);
    // burned-in captions hidden: they still go out as subtitles
    s.tracks[t].hidden = true;
    // a title isn't a caption
    s.place_content(Content::Text(TextStyle::title("A title")), 2_000, 1_000);
    let got = cues(&s, (1_000, 4_000));
    let want = [
        Cue { start_ms: 0, end_ms: 500, text: "cut by the range".into() },
        Cue { start_ms: 1_000, end_ms: 2_000, text: "inside".into() },
    ];
    assert_eq!(got, want);
}

#[test]
fn subrip_and_webvtt_are_written_as_players_read_them() {
    let cues = [
        Cue { start_ms: 1_500, end_ms: 3_000, text: "Hello".into() },
        Cue { start_ms: 3_723_004, end_ms: 3_725_000, text: "an hour in --> on".into() },
    ];
    assert_eq!(
        srt(&cues),
        "1\n00:00:01,500 --> 00:00:03,000\nHello\n\n2\n01:02:03,004 --> 01:02:05,000\nan hour in --> on\n"
    );
    let v = vtt(&cues);
    assert!(v.starts_with("WEBVTT\n\n00:00:01.500 --> 00:00:03.000\nHello\n\n"), "{v}");
    // a cue's own text can't hold the arrow that ends its timing line
    assert_eq!(v.matches("-->").count(), 2, "{v}");
}
