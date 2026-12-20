//! A whole recording's speech to words with a cloud engine, in one go (the Editor's Transcript
//! panel; live hearing is [`crate::hear`]): 16 kHz mono 16-bit sound in, each word's time and
//! text out, and who said it where the engine tells speakers apart.
//!
//! - **ElevenLabs Scribe** (`/v1/speech-to-text`): word times and speakers (diarization).
//! - **Groq** and **OpenAI** (`/audio/transcriptions`, Whisper models, `verbose_json` with word
//!   times): no speakers; they take 25 MB a request, so the sound goes in ten-minute pieces and
//!   the times are put back together.
//!
//! Every call takes its base address, so a stand-in server can check the client without a key.

use std::time::Duration;

use serde_json::Value;

/// The sound's rate (what Lightair sends).
pub const RATE: u32 = 16_000;

/// A word heard: its time (ms from the start), what was said, and who said it (the engine's
/// name for the speaker, "speaker_0"…), when the engine tells speakers apart.
#[derive(Debug, Clone, PartialEq)]
pub struct Heard {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub speaker: Option<String>,
}

/// A recording's words, and the language they're in (as the engine names it).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Heards {
    pub language: String,
    pub words: Vec<Heard>,
}

/// The engines: (id, name, whether it tells speakers apart, its address).
pub const ENGINES: &[(&str, &str, bool, &str)] = &[
    ("elevenlabs", "ElevenLabs Scribe", true, "https://api.elevenlabs.io"),
    ("groq", "Groq", false, "https://api.groq.com/openai"),
    ("openai", "OpenAI", false, "https://api.openai.com"),
];

/// Ten minutes of 16 kHz mono 16-bit is 19.2 MB: under the Whisper endpoints' 25 MB.
const PIECE_SAMPLES: usize = RATE as usize * 600;

/// Transcribes `pcm` with `engine` (an id from [`ENGINES`]) at `base` (its address, or a
/// stand-in's). `progress(done, of)` after each request.
pub fn transcribe(
    engine: &str,
    base: &str,
    key: &str,
    pcm: &[i16],
    progress: &mut dyn FnMut(usize, usize),
) -> Result<Heards, String> {
    match engine {
        "elevenlabs" => {
            progress(0, 1);
            let h = scribe(base, key, pcm)?;
            progress(1, 1);
            Ok(h)
        }
        "groq" | "openai" => {
            let model = if engine == "groq" { "whisper-large-v3-turbo" } else { "whisper-1" };
            let pieces: Vec<&[i16]> = pcm.chunks(PIECE_SAMPLES).collect();
            let mut out = Heards::default();
            for (i, piece) in pieces.iter().enumerate() {
                progress(i, pieces.len());
                let at = (i * PIECE_SAMPLES) as u64 * 1000 / RATE as u64;
                let h = whisper(base, key, model, piece)?;
                if out.language.is_empty() {
                    out.language = h.language;
                }
                out.words.extend(h.words.into_iter().map(|w| Heard { start_ms: w.start_ms + at, end_ms: w.end_ms + at, ..w }));
            }
            progress(pieces.len(), pieces.len());
            Ok(out)
        }
        other => Err(format!("no engine called {other}")),
    }
}

/// A multipart form: its body and content type. Fields are (name, value); the file is a WAV.
fn form(fields: &[(&str, &str)], wav: &[u8]) -> (Vec<u8>, String) {
    let boundary = format!("lightair-{:016x}", wav.len() as u64 ^ 0x5eed_1234_abcd_0000);
    let mut body = Vec::with_capacity(wav.len() + 1024);
    for (k, v) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"speech.wav\"\r\nContent-Type: audio/wav\r\n\r\n")
            .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (body, format!("multipart/form-data; boundary={boundary}"))
}

fn said_no(engine: &str, status: u16, text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let why = v["detail"]["message"]
        .as_str()
        .or(v["error"]["message"].as_str())
        .or(v["detail"].as_str())
        .map(String::from)
        .unwrap_or_else(|| text.chars().take(200).collect());
    format!("{engine} said no ({status}): {why}")
}

fn post(url: &str, auth: (&str, &str), body: Vec<u8>, content_type: &str) -> Result<Value, String> {
    // an hour's sound takes a while to hear
    let mut res = crate::net::agent(Duration::from_secs(1800))
        .post(url)
        .header(auth.0, auth.1)
        .header("Content-Type", content_type)
        .send(&body[..])
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().map_err(|e| e.to_string())?;
    if status >= 300 {
        return Err(said_no(url.split('/').nth(2).unwrap_or("the engine"), status, &text));
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

/// ElevenLabs Scribe, with word times and speakers.
fn scribe(base: &str, key: &str, pcm: &[i16]) -> Result<Heards, String> {
    let wav = crate::write_wav(pcm, RATE);
    let (body, ct) =
        form(&[("model_id", "scribe_v1"), ("diarize", "true"), ("timestamps_granularity", "word"), ("tag_audio_events", "false")], &wav);
    let v = post(&format!("{base}/v1/speech-to-text"), ("xi-api-key", key), body, &ct)?;
    Ok(parse_scribe(&v))
}

/// Scribe's answer: its words (spacing and sound events left out).
pub fn parse_scribe(v: &Value) -> Heards {
    let ms = |x: &Value| (x.as_f64().unwrap_or(0.0) * 1000.0).round().max(0.0) as u64;
    let words = v["words"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w["type"].as_str().is_none_or(|t| t == "word"))
        .filter_map(|w| {
            let text = w["text"].as_str()?.trim().to_string();
            (!text.is_empty()).then(|| Heard {
                start_ms: ms(&w["start"]),
                end_ms: ms(&w["end"]),
                text,
                speaker: w["speaker_id"].as_str().map(String::from),
            })
        })
        .collect();
    Heards { language: v["language_code"].as_str().unwrap_or("").to_string(), words }
}

/// A Whisper endpoint (Groq's or OpenAI's), with word times.
fn whisper(base: &str, key: &str, model: &str, pcm: &[i16]) -> Result<Heards, String> {
    let wav = crate::write_wav(pcm, RATE);
    let (body, ct) = form(&[("model", model), ("response_format", "verbose_json"), ("timestamp_granularities[]", "word")], &wav);
    let v = post(&format!("{base}/v1/audio/transcriptions"), ("Authorization", &format!("Bearer {key}")), body, &ct)?;
    Ok(parse_whisper(&v))
}

/// A Whisper endpoint's answer.
pub fn parse_whisper(v: &Value) -> Heards {
    let ms = |x: &Value| (x.as_f64().unwrap_or(0.0) * 1000.0).round().max(0.0) as u64;
    let words = v["words"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| {
            let text = w["word"].as_str()?.trim().to_string();
            (!text.is_empty()).then(|| Heard { start_ms: ms(&w["start"]), end_ms: ms(&w["end"]), text, speaker: None })
        })
        .collect();
    Heards { language: v["language"].as_str().unwrap_or("").to_string(), words }
}
