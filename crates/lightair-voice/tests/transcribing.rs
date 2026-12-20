//! A recording's words as a transcription service gives them back: Scribe's speakers kept and
//! its spacing and sound events left out, and a long recording sent to a Whisper service in
//! pieces with every piece's words at their time in the whole. A stand-in service on a local
//! port; nothing leaves the computer.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

use lightair_voice::transcribe::{RATE, parse_scribe, transcribe};

#[test]
fn scribes_words_keep_their_speakers_and_leave_spacing_and_sounds_out() {
    let answer = serde_json::json!({
        "language_code": "eng",
        "words": [
            {"text": "Hello", "start": 0.12, "end": 0.5, "type": "word", "speaker_id": "speaker_0"},
            {"text": " ", "start": 0.5, "end": 0.52, "type": "spacing", "speaker_id": "speaker_0"},
            {"text": "(laughter)", "start": 0.52, "end": 1.1, "type": "audio_event"},
            {"text": "hi", "start": 1.2, "end": 1.4, "type": "word", "speaker_id": "speaker_1"}
        ]
    });
    let h = parse_scribe(&answer);
    let words: Vec<(&str, u64, Option<&str>)> =
        h.words.iter().map(|w| (w.text.as_str(), w.start_ms, w.speaker.as_deref())).collect();
    assert_eq!(words, [("Hello", 120, Some("speaker_0")), ("hi", 1200, Some("speaker_1"))]);
    assert_eq!(h.language, "eng");
}

/// A stand-in Whisper service: answers every transcription with one word, "word", heard 1–1.5 s
/// into the piece it was sent. How many pieces it was sent, when it's done.
fn stand_in(pieces: usize) -> (String, std::thread::JoinHandle<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let served = std::thread::spawn(move || {
        let mut n = 0;
        for stream in listener.incoming().take(pieces) {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let answer = r#"{"language":"english","words":[{"word":"word","start":1.0,"end":1.5}]}"#;
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len()).unwrap();
            n += 1;
        }
        n
    });
    (base, served)
}

#[test]
fn a_long_recordings_words_land_at_their_time_in_the_whole() {
    // eleven minutes: more than one piece (a Whisper service takes up to ten at once)
    let pcm = vec![0i16; RATE as usize * 660];
    let (base, served) = stand_in(2);
    let h = transcribe("groq", &base, "a key", &pcm, &mut |_, _| {}).expect("transcribed");
    assert_eq!(served.join().unwrap(), 2, "sent in two pieces");
    let starts: Vec<u64> = h.words.iter().map(|w| w.start_ms).collect();
    assert_eq!(starts, [1_000, 601_000], "the second piece's word, ten minutes in");
}
