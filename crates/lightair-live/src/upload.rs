//! Uploading a finished video to the signed-in YouTube channel (YouTube Data API v3): the
//! resumable upload (`videos.insert`, sent in pieces, picked up where it stopped after a broken
//! connection), then its thumbnail (`thumbnails.set`) and its playlist (`playlistItems.insert`).
//! The channel is the one signed in officially for streaming (oauth.rs); its `youtube` scope
//! covers uploads.
//!
//! Every call takes an [`Api`]: Google's addresses, or another's (a stand-in server when checking
//! the client without an account).

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::{net, oauth};

/// Where the API is.
#[derive(Debug, Clone)]
pub struct Api {
    /// For media (`…/upload/youtube/v3`).
    pub upload: String,
    /// For everything else (`…/youtube/v3`).
    pub data: String,
}

impl Default for Api {
    fn default() -> Self {
        Api {
            upload: "https://www.googleapis.com/upload/youtube/v3".into(),
            data: "https://www.googleapis.com/youtube/v3".into(),
        }
    }
}

/// Who can watch it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Privacy {
    #[default]
    Private,
    Unlisted,
    Public,
}

impl Privacy {
    pub fn as_str(self) -> &'static str {
        match self {
            Privacy::Private => "private",
            Privacy::Unlisted => "unlisted",
            Privacy::Public => "public",
        }
    }
}

/// What the video is called and says.
#[derive(Debug, Clone, Default)]
pub struct Meta {
    pub title: String,
    pub description: String,
    pub privacy: Privacy,
    pub tags: Vec<String>,
}

/// The size of each piece sent (a multiple of 256 KiB, as the API asks).
const PIECE: u64 = 8 * 1024 * 1024;

/// The longest title YouTube takes, in characters.
pub const TITLE_MAX: usize = 100;
/// The longest description, in bytes.
pub const DESCRIPTION_MAX: usize = 5000;

fn agent() -> ureq::Agent {
    // its 308s are answers, not redirects; a piece may take a while on a slow line
    let config = ureq::Agent::config_builder()
        .tls_config(net::tls_config())
        .timeout_global(Some(Duration::from_secs(600)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build();
    net::with_dns(config)
}

fn said_no(status: u16, text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let why = v["error"]["message"].as_str().map(String::from).unwrap_or_else(|| text.chars().take(200).collect());
    format!("YouTube said no ({status}): {why}")
}

/// The signed-in channel's token (refreshed when due).
pub fn token() -> Result<String, String> {
    oauth::token("youtube").ok_or_else(|| "Sign in to YouTube in Settings › Connections.".to_string())
}

/// Starts an upload of `size` bytes: the address its pieces go to.
pub fn begin(api: &Api, token: &str, meta: &Meta, size: u64, mime: &str) -> Result<String, String> {
    let title: String = meta.title.chars().take(TITLE_MAX).collect();
    let mut description = meta.description.clone();
    while description.len() > DESCRIPTION_MAX {
        description.pop();
    }
    let body = json!({
        "snippet": { "title": title, "description": description, "tags": meta.tags },
        "status": { "privacyStatus": meta.privacy.as_str(), "selfDeclaredMadeForKids": false },
    });
    let mut res = agent()
        .post(&format!("{}/videos?uploadType=resumable&part=snippet,status", api.upload))
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/json; charset=UTF-8")
        .header("X-Upload-Content-Length", &size.to_string())
        .header("X-Upload-Content-Type", mime)
        .send(body.to_string())
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    if status >= 300 {
        return Err(said_no(status, &res.body_mut().read_to_string().unwrap_or_default()));
    }
    res.headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .ok_or_else(|| "YouTube didn't say where to send the video".into())
}

/// How much of an upload YouTube has (after a broken connection): the bytes it holds, or the
/// video when it has it all.
pub fn received(session: &str, token: &str, size: u64) -> Result<Result<u64, Value>, String> {
    let mut res = agent()
        .put(session)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Range", &format!("bytes */{size}"))
        .send(&[][..])
        .map_err(|e| e.to_string())?;
    answer(&mut res)
}

/// A piece's answer: the bytes held so far (308), or the finished video (200, 201).
fn answer(res: &mut ureq::http::Response<ureq::Body>) -> Result<Result<u64, Value>, String> {
    let status = res.status().as_u16();
    if status == 308 {
        // "Range: bytes=0-n" (none: nothing yet)
        let held = res
            .headers()
            .get("range")
            .and_then(|v| v.to_str().ok())
            .and_then(|r| r.rsplit('-').next())
            .and_then(|n| n.trim().parse::<u64>().ok())
            .map_or(0, |n| n + 1);
        return Ok(Ok(held));
    }
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status == 200 || status == 201 {
        return Ok(Err(serde_json::from_str(&text).map_err(|e| e.to_string())?));
    }
    Err(said_no(status, &text))
}

/// Sends `file` to `session` from byte `from`, piece by piece: the finished video's id.
/// `progress(sent, size)` after each piece; false from it stops (the session can be resumed).
pub fn send(
    session: &str,
    token: &str,
    file: &Path,
    from: u64,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<String, String> {
    let mut f = std::fs::File::open(file).map_err(|e| e.to_string())?;
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    let mut at = from;
    let mut buf = vec![0u8; PIECE as usize];
    let agent = agent();
    loop {
        let n = PIECE.min(size - at) as usize;
        f.seek(SeekFrom::Start(at)).map_err(|e| e.to_string())?;
        f.read_exact(&mut buf[..n]).map_err(|e| e.to_string())?;
        let last = at + n as u64 - 1;
        let mut res = agent
            .put(session)
            .header("Authorization", &format!("Bearer {token}"))
            .header("Content-Range", &format!("bytes {at}-{last}/{size}"))
            .send(&buf[..n])
            .map_err(|e| e.to_string())?;
        match answer(&mut res)? {
            Ok(held) => {
                at = held;
                if !progress(at, size) {
                    return Err("stopped".into());
                }
            }
            Err(video) => {
                progress(size, size);
                return video["id"].as_str().map(String::from).ok_or_else(|| "YouTube didn't say the video's id".into());
            }
        }
    }
}

/// Uploads `file` whole: its id on YouTube. A broken connection is picked up where it stopped
/// (asking YouTube what it holds), up to five times.
pub fn upload(
    api: &Api,
    token: &str,
    file: &Path,
    meta: &Meta,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<String, String> {
    let size = std::fs::metadata(file).map_err(|e| e.to_string())?.len();
    let mime = match file.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("mkv") => "video/x-matroska",
        _ => "video/mp4",
    };
    let session = begin(api, token, meta, size, mime)?;
    let mut from = 0;
    let mut tries = 0;
    loop {
        match send(&session, token, file, from, progress) {
            Ok(id) => return Ok(id),
            Err(e) if e == "stopped" || e.starts_with("YouTube said no") => return Err(e),
            Err(e) => {
                tries += 1;
                if tries > 5 {
                    return Err(e);
                }
                std::thread::sleep(Duration::from_secs(tries * 2));
                match received(&session, token, size)? {
                    Ok(held) => from = held,
                    Err(video) => {
                        return video["id"].as_str().map(String::from).ok_or_else(|| "YouTube didn't say the video's id".into());
                    }
                }
            }
        }
    }
}

/// Sets the video's thumbnail (a JPEG or PNG of 2 MB at most).
pub fn set_thumbnail(api: &Api, token: &str, video: &str, picture: &Path) -> Result<(), String> {
    let bytes = std::fs::read(picture).map_err(|e| e.to_string())?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("YouTube takes a thumbnail of 2 MB at most".into());
    }
    let mime = match bytes.get(..4) {
        Some([0x89, b'P', b'N', b'G']) => "image/png",
        Some([0xFF, 0xD8, ..]) => "image/jpeg",
        _ => return Err("YouTube takes a JPEG or PNG thumbnail".into()),
    };
    let mut res = agent()
        .post(&format!("{}/thumbnails/set?videoId={video}&uploadType=media", api.upload))
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", mime)
        .send(&bytes[..])
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    if status >= 300 {
        return Err(said_no(status, &res.body_mut().read_to_string().unwrap_or_default()));
    }
    Ok(())
}

/// Puts the video at the end of a playlist.
pub fn add_to_playlist(api: &Api, token: &str, playlist: &str, video: &str) -> Result<(), String> {
    let body = json!({ "snippet": { "playlistId": playlist, "resourceId": { "kind": "youtube#video", "videoId": video } } });
    let mut res = agent()
        .post(&format!("{}/playlistItems?part=snippet", api.data))
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .send(body.to_string())
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    if status >= 300 {
        return Err(said_no(status, &res.body_mut().read_to_string().unwrap_or_default()));
    }
    Ok(())
}

/// The channel's playlists: (id, title), as YouTube lists them (50 at most).
pub fn playlists(api: &Api, token: &str) -> Result<Vec<(String, String)>, String> {
    let mut res = agent()
        .get(&format!("{}/playlists?part=snippet&mine=true&maxResults=50", api.data))
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let text = res.body_mut().read_to_string().unwrap_or_default();
    if status >= 300 {
        return Err(said_no(status, &text));
    }
    let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    Ok(v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["id"].as_str()?.to_string(), p["snippet"]["title"].as_str().unwrap_or("").to_string())))
        .collect())
}

/// The watch address of a video.
pub fn watch_url(video: &str) -> String {
    format!("https://youtu.be/{video}")
}

/// The chapters as YouTube reads them from a description ("00:00 Intro" lines), or why they
/// can't be: it wants the first at 0:00, three or more, each at least ten seconds long.
pub fn chapter_lines(chapters: &[(u64, String)]) -> Result<String, &'static str> {
    if chapters.len() < 3 {
        return Err("YouTube shows chapters only with three or more");
    }
    if chapters[0].0 != 0 {
        return Err("YouTube wants the first chapter at 0:00");
    }
    if chapters.windows(2).any(|w| w[1].0 < w[0].0 + 10_000) {
        return Err("YouTube wants each chapter ten seconds or longer");
    }
    let last = chapters.last().map_or(0, |c| c.0);
    let clock = |ms: u64| {
        let s = ms / 1000;
        if last >= 3_600_000 {
            format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
        } else {
            format!("{:02}:{:02}", s / 60, s % 60)
        }
    };
    Ok(chapters.iter().map(|(at, name)| format!("{} {name}", clock(*at))).collect::<Vec<_>>().join("\n"))
}
