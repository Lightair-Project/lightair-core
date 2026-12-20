//! A video's chapters as YouTube needs them in its description: written as lines it reads, or
//! refused with the reason, so an upload never claims chapters YouTube won't show.

use lightair_live::upload::chapter_lines;

fn at(list: &[(u64, &str)]) -> Vec<(u64, String)> {
    list.iter().map(|(ms, n)| (*ms, n.to_string())).collect()
}

#[test]
fn three_chapters_from_the_start_become_lines_youtube_reads() {
    let lines = chapter_lines(&at(&[(0, "Intro"), (102_000, "The glass"), (250_000, "Sharp text")])).unwrap();
    assert_eq!(lines, "00:00 Intro\n01:42 The glass\n04:10 Sharp text");
}

#[test]
fn a_video_over_an_hour_counts_its_chapters_in_hours() {
    let lines = chapter_lines(&at(&[(0, "A"), (600_000, "B"), (3_725_000, "C")])).unwrap();
    assert_eq!(lines.lines().last(), Some("1:02:05 C"));
}

#[test]
fn chapters_youtube_wouldnt_show_are_refused() {
    assert!(chapter_lines(&at(&[(0, "A"), (60_000, "B")])).is_err(), "fewer than three");
    assert!(chapter_lines(&at(&[(5_000, "A"), (60_000, "B"), (120_000, "C")])).is_err(), "not from 0:00");
    assert!(chapter_lines(&at(&[(0, "A"), (5_000, "B"), (120_000, "C")])).is_err(), "one under ten seconds");
}
