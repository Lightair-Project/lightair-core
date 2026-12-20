//! ElevenLabs' batch API, for the Editor (docs/plans/editor-connections.md, 4 and 5): dubbing a
//! recording's speech into another language (`/v1/dubbing`), making a voice from someone's own
//! recordings (`/v1/voices/add`), and saying a few words in that voice (`/v1/text-to-speech`).
//! Live speech streams over the WebSocket instead (elevenlabs.rs).
//!
//! Every call takes its base address, so a stand-in server can check the client without a key.

use std::time::Duration;

use serde_json::{Value, json};

/// ElevenLabs' address.
pub const BASE: &str = "https://api.elevenlabs.io";

/// The languages dubbing offers (its codes and names), the ones a creator reaches most.
pub const DUB_LANGUAGES: &[(&str, &str)] = &[
    ("es", "Spanish"),
    ("id", "Indonesian"),
    ("ja", "Japanese"),
    ("pt", "Portuguese"),
    ("fr", "French"),
    ("de", "German"),
    ("it", "Italian"),
    ("ko", "Korean"),
    ("zh", "Chinese"),
    ("hi", "Hindi"),
    ("ar", "Arabic"),
    ("ru", "Russian"),
    ("tr", "Turkish"),
    ("pl", "Polish"),
    ("nl", "Dutch"),
    ("vi", "Vietnamese"),
    ("en", "English"),
];

/// A language's name by its code.
pub fn language_name(code: &str) -> &str {
    DUB_LANGUAGES.iter().find(|(c, _)| *c == code).map_or(code, |(_, n)| n)
}

/// A dubbing language's three-letter code (ISO 639-2, as a file's sound track is tagged);
/// `und` for one it doesn't know.
pub fn iso639_2(code: &str) -> &'static str {
    match code {
        "es" => "spa",
        "id" => "ind",
        "ja" => "jpn",
        "pt" => "por",
        "fr" => "fra",
        "de" => "deu",
        "it" => "ita",
        "ko" => "kor",
        "zh" => "zho",
        "hi" => "hin",
        "ar" => "ara",
        "ru" => "rus",
        "tr" => "tur",
        "pl" => "pol",
        "nl" => "nld",
        "vi" => "vie",
        "en" => "eng",
        _ => "und",
    }
}

fn said_no(status: u16, text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let why = v["detail"]["message"]
        .as_str()
        .or(v["detail"].as_str())
        .or(v["error"]["message"].as_str())
        .map(String::from)
        .unwrap_or_else(|| text.chars().take(200).collect());
    format!("ElevenLabs said no ({status}): {why}")
}

/// A multipart form: (name, value) fields and (name, file name, type, bytes) files.
fn form(fields: &[(&str, &str)], files: &[(&str, &str, &str, &[u8])]) -> (Vec<u8>, String) {
    let boundary = "lightair-form-7f3a9c21e5b84d06";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes(),
        );
    }
    for (k, name, mime, bytes) in files {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (body, format!("multipart/form-data; boundary={boundary}"))
}

fn send(
    req: ureq::RequestBuilder<ureq::typestate::WithBody>,
    key: &str,
    body: Vec<u8>,
    ct: &str,
) -> Result<Vec<u8>, String> {
    let mut res =
        req.header("xi-api-key", key).header("Content-Type", ct).send(&body[..]).map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let bytes = res.body_mut().with_config().limit(1 << 31).read_to_vec().map_err(|e| e.to_string())?;
    if status >= 300 {
        return Err(said_no(status, &String::from_utf8_lossy(&bytes)));
    }
    Ok(bytes)
}

fn get(url: &str, key: &str) -> Result<Vec<u8>, String> {
    let mut res = crate::net::agent(Duration::from_secs(600))
        .get(url)
        .header("xi-api-key", key)
        .call()
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let bytes = res.body_mut().with_config().limit(1 << 31).read_to_vec().map_err(|e| e.to_string())?;
    if status >= 300 {
        return Err(said_no(status, &String::from_utf8_lossy(&bytes)));
    }
    Ok(bytes)
}

/// Starts dubbing `wav` (a recording's sound) into `target`: the dub's id.
pub fn dub_start(base: &str, key: &str, wav: &[u8], name: &str, target: &str) -> Result<String, String> {
    let (body, ct) = form(
        &[
            ("name", name),
            ("source_lang", "auto"),
            ("target_lang", target),
            ("num_speakers", "0"),
            ("watermark", "false"),
        ],
        &[("file", "speech.wav", "audio/wav", wav)],
    );
    let bytes = send(crate::net::agent(Duration::from_secs(1800)).post(&format!("{base}/v1/dubbing")), key, body, &ct)?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    v["dubbing_id"].as_str().map(String::from).ok_or_else(|| "ElevenLabs didn't say the dub's id".into())
}

/// How a dub is going: "dubbing", "dubbed" or "failed" (with why).
pub fn dub_status(base: &str, key: &str, id: &str) -> Result<(String, Option<String>), String> {
    let v: Value = serde_json::from_slice(&get(&format!("{base}/v1/dubbing/{id}"), key)?).map_err(|e| e.to_string())?;
    Ok((v["status"].as_str().unwrap_or("").to_string(), v["error"].as_str().map(String::from)))
}

/// A finished dub's sound in `language` (an MP3 or MP4 file's bytes).
pub fn dub_audio(base: &str, key: &str, id: &str, language: &str) -> Result<Vec<u8>, String> {
    get(&format!("{base}/v1/dubbing/{id}/audio/{language}"), key)
}

/// Dubs `wav` into `target`, waiting for it (`wait`: checked this often, for this long at most):
/// the dubbed sound's bytes. `go_on` false stops waiting.
pub fn dub(
    base: &str,
    key: &str,
    wav: &[u8],
    (name, target): (&str, &str),
    (every, most): (Duration, Duration),
    go_on: &dyn Fn() -> bool,
) -> Result<Vec<u8>, String> {
    let id = dub_start(base, key, wav, name, target)?;
    let began = std::time::Instant::now();
    loop {
        if !go_on() {
            return Err("stopped".into());
        }
        match dub_status(base, key, &id)? {
            (s, _) if s == "dubbed" => return dub_audio(base, key, &id, target),
            (s, why) if s == "failed" => return Err(why.unwrap_or_else(|| "the dub failed".into())),
            _ => {}
        }
        if began.elapsed() > most {
            return Err("the dub took too long".into());
        }
        std::thread::sleep(every);
    }
}

/// Makes a voice from someone's own recordings (`samples`: WAV files' bytes): its id.
pub fn clone_voice(base: &str, key: &str, name: &str, samples: &[Vec<u8>]) -> Result<String, String> {
    let names: Vec<String> = (0..samples.len()).map(|i| format!("sample-{i}.wav")).collect();
    let files: Vec<(&str, &str, &str, &[u8])> =
        samples.iter().zip(&names).map(|(s, n)| ("files", n.as_str(), "audio/wav", s.as_slice())).collect();
    let (body, ct) = form(&[("name", name), ("description", "Made by Lightair from your own recordings")], &files);
    let bytes =
        send(crate::net::agent(Duration::from_secs(600)).post(&format!("{base}/v1/voices/add")), key, body, &ct)?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    v["voice_id"].as_str().map(String::from).ok_or_else(|| "ElevenLabs didn't say the voice's id".into())
}

/// `text` said in `voice`: 16-bit mono PCM at 24 kHz.
pub fn say(base: &str, key: &str, voice: &str, text: &str) -> Result<Vec<i16>, String> {
    let body = json!({ "text": text, "model_id": "eleven_multilingual_v2" }).to_string().into_bytes();
    let bytes = send(
        crate::net::agent(Duration::from_secs(120))
            .post(&format!("{base}/v1/text-to-speech/{voice}?output_format=pcm_24000")),
        key,
        body,
        "application/json",
    )?;
    Ok(bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b)).collect())
}
