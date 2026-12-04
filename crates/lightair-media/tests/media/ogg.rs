//! The Ogg demuxer: pages and their checksums, Opus timing from granules and pre-skip, seeking.

use lightair_media::packet::Codec;
use lightair_media::{Format, SeekMode};

use crate::support::ogg::*;
use crate::support::{open, read_all};

#[test]
fn opus_starts_before_zero_by_its_pre_skip_and_each_packet_is_20_ms_later() {
    let mut d = open(opus_file(312, 40, 10, None));
    assert_eq!(d.format(), Format::Ogg);
    let t = d.tracks()[0].clone();
    assert_eq!(t.codec, Codec::Opus);
    assert_eq!(t.audio.as_ref().unwrap().priming, 312);
    let packets = read_all(&mut *d);
    let times: Vec<i64> = packets.iter().map(|p| p.pts).collect();
    assert_eq!(times, (0..40).map(|i| i * 960 - 312).collect::<Vec<i64>>());
    assert!(packets.iter().all(|p| p.duration == 960));
    assert_eq!(packets[7].data[1], 7, "packets come out whole and in order");
    assert_eq!(t.duration, Some(40 * 960 - 312), "the length leaves out the pre-skip");
}

#[test]
fn a_last_page_whose_granule_is_short_trims_the_end_of_the_sound() {
    // 10 packets hold 9600 samples, but the stream ends at 9000 + pre-skip
    let mut d = open(opus_file(312, 10, 5, Some(9000 + 312)));
    assert_eq!(d.tracks()[0].duration, Some(9000));
    assert!(d.duration_ns().is_some_and(|ns| ns == 9000 * 1_000_000_000 / 48000));
    assert_eq!(read_all(&mut *d).len(), 10, "the packets are all given; the decoder layer cuts at the length");
}

#[test]
fn a_damaged_page_is_skipped_and_said_and_the_rest_still_plays() {
    let mut bytes = opus_file(312, 30, 10, None);
    // flip a byte in the second audio page's body so its checksum no longer matches
    let pages: Vec<usize> = bytes.windows(4).enumerate().filter(|(_, w)| *w == b"OggS").map(|(i, _)| i).collect();
    bytes[pages[3] + 40] ^= 0xFF;
    let mut d = open(bytes);
    let packets = read_all(&mut *d);
    assert_eq!(packets.len(), 20, "the damaged page's packets are dropped");
    assert!(!d.warnings().is_empty(), "the damage is said");
    let last = packets.last().unwrap();
    assert_eq!(last.pts, 29 * 960 - 312, "times after the gap are still right, from the granules");
}

#[test]
fn seeking_in_opus_lands_80_ms_before_the_time_and_labels_what_follows_exactly() {
    let mut d = open(opus_file(312, 600, 10, None));
    let ts = 5 * 48000; // 5 s
    let landed = d.seek(0, ts, SeekMode::SyncBefore).unwrap();
    assert!((ts - 3840 - 960..=ts - 3840).contains(&landed), "landed at {landed}");
    let first = d.read().unwrap().unwrap();
    assert_eq!(first.pts, landed);
    assert_eq!((first.pts + 312) % 960, 0, "packets keep their place on the 20 ms grid");
    assert_eq!(first.data[1] as i64, (first.pts + 312) / 960 % 256, "and it's the packet that belongs there");
    let next = d.read().unwrap().unwrap();
    assert_eq!(next.pts, first.pts + 960);
}
