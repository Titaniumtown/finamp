//! The addresses a Jellyfin server offers a track at.
//!
//! The file itself comes from `/Items/{id}/File`, which sends any byte
//! range. Lesser qualities are Opus in Ogg from
//! `/Audio/{id}/stream.opus`, which the server makes on request from
//! any point in the track (`startTimeTicks`). Checked against Jellyfin
//! 12.4.
//!
//! Every such request carries a `playSessionId` of its own. The server
//! keeps what it makes under the device and that id alone, not under
//! what was asked for: a second request with the same two is answered
//! from the first one's audio, whatever point in the track or bit rate
//! it names.
//!
//! The user's token goes in the `Authorization` header and never in an
//! address: addresses end up in logs.

use std::sync::Arc;

use super::stream::{Delivery, StreamSpec, Variant};
use super::Request;

/// A Jellyfin server, and the user signed in to it.
#[derive(Clone, Debug)]
pub struct Jellyfin {
    /// As the user gave it: `https://music.example.org`, with a path if
    /// the server is under one.
    pub server: String,
    pub token: String,
    /// These four tell the server what is asking: they show in its
    /// dashboard.
    pub client: String,
    pub device: String,
    pub device_id: String,
    pub version: String,
}

/// What the server says of a track: from its `MediaSources`.
#[derive(Clone, Debug)]
pub struct JellyfinTrack {
    pub id: String,
    /// `RunTimeTicks` over ten million.
    pub seconds: Option<f64>,
    /// The file's `Bitrate`.
    pub bits_per_second: Option<u32>,
    /// The file's `Container`: "flac", "mp3".
    pub container: Option<String>,
    /// Something that changes when the file does, if the application
    /// has it (the item's `Etag`, or its `DateModified`): what is kept
    /// in the cache is then not mistaken for a file that has since been
    /// replaced.
    pub revision: Option<String>,
}

/// The Opus bit rates offered below the file itself.
pub const LADDER: [u32; 4] = [192_000, 128_000, 96_000, 64_000];

impl Jellyfin {
    /// The header that tells the server who is asking: for
    /// [`super::NetOptions::headers`].
    pub fn headers(&self) -> Vec<(String, String)> {
        let clean = |s: &str| s.replace(['"', '\\', '\r', '\n'], "");
        let value = format!(
            "MediaBrowser Client=\"{}\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\", Token=\"{}\"",
            clean(&self.client),
            clean(&self.device),
            clean(&self.device_id),
            clean(&self.version),
            clean(&self.token)
        );
        vec![("Authorization".to_string(), value)]
    }

    /// What the file of a track is kept under in the cache.
    pub fn original_key(id: &str, revision: &str) -> String {
        let id: String = id.chars().filter(char::is_ascii_alphanumeric).collect();
        format!("jellyfin/{id}/{revision}/original")
    }

    fn base(&self) -> &str {
        self.server.trim_end_matches('/')
    }

    /// The qualities `track` can be had in: the file, and Opus at each
    /// rate of `ladder` that is well below the file's.
    pub fn spec(&self, track: &JellyfinTrack, ladder: &[u32]) -> StreamSpec {
        let id: String = track.id.chars().filter(char::is_ascii_alphanumeric).collect();
        let revision = track.revision.as_deref().unwrap_or("");
        // Lossless audio runs to about this when the server does not say.
        let file_rate = track.bits_per_second.unwrap_or(1_000_000);
        let mut variants = vec![Variant {
            name: "original".to_string(),
            bits_per_second: file_rate,
            delivery: Delivery::File(Request::get(format!("{}/Items/{id}/File", self.base()))),
            extension: track.container.as_deref().map(|c| c.split(',').next().unwrap_or(c).to_string()),
            cache_key: Some(Self::original_key(&id, revision)),
        }];
        for &rate in ladder {
            // A transcode that saves little is not worth what it loses.
            if u64::from(rate) * 4 > u64::from(file_rate) * 3 {
                continue;
            }
            let base = format!(
                "{}/Audio/{id}/stream.opus?audioCodec=opus&audioBitRate={rate}&audioSampleRate=48000&maxAudioChannels=2",
                self.base()
            );
            variants.push(Variant {
                name: format!("opus {}", rate / 1000),
                bits_per_second: rate,
                delivery: Delivery::Made(Arc::new(move |seconds: f64| {
                    let ticks = (seconds.max(0.0) * 1e7).round() as u64;
                    Request::get(format!("{base}&startTimeTicks={ticks}&playSessionId={}", session_id()))
                })),
                extension: Some("opus".to_string()),
                cache_key: Some(format!("jellyfin/{id}/{revision}/opus-{rate}")),
            });
        }
        StreamSpec { variants, seconds: track.seconds }
    }
}

/// An id no other request has had: from this process, or, as near as
/// makes no difference, from any other.
fn session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let seed = *SEED.get_or_init(|| {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
        (nanos ^ (u64::from(std::process::id()) << 40)).wrapping_mul(0x9E37_79B9_7F4A_7C15)
    });
    format!("{seed:016x}{:08x}", COUNT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_track_is_offered_as_its_file_and_as_opus_below_it() {
        let server = Jellyfin {
            server: "https://music.example.org/jf/".into(),
            token: "t0k\"en".into(),
            client: "Finamp".into(),
            device: "Deck".into(),
            device_id: "abc".into(),
            version: "1".into(),
        };
        let headers = server.headers();
        assert_eq!(headers[0].0, "Authorization");
        assert!(headers[0].1.ends_with("Token=\"t0ken\""), "{}", headers[0].1);
        let track = JellyfinTrack {
            id: "0123-abcd/../x".into(),
            seconds: Some(200.0),
            bits_per_second: Some(160_000),
            container: Some("mp3".into()),
            revision: None,
        };
        let spec = server.spec(&track, &LADDER);
        let names: Vec<&str> = spec.variants.iter().map(|v| v.name.as_str()).collect();
        // 192 and 128 would save little or nothing on a 160 kbit/s file.
        assert_eq!(names, ["original", "opus 96", "opus 64"]);
        let Delivery::File(file) = &spec.variants[0].delivery else { panic!() };
        assert_eq!(file.url, "https://music.example.org/jf/Items/0123abcdx/File");
        let Delivery::Made(make) = &spec.variants[2].delivery else { panic!() };
        let url = make(83.2).url;
        assert!(url.starts_with("https://music.example.org/jf/Audio/0123abcdx/stream.opus?audioCodec=opus&audioBitRate=64000"));
        let (asked, session) = url.split_once("&playSessionId=").expect("a session of its own");
        assert!(asked.ends_with("&startTimeTicks=832000000"), "{url}");
        assert_eq!(session.len(), 24);
        assert_ne!(make(83.2).url, url, "two requests with one session");
        assert!(!url.contains("t0k"), "the token is in the address");
    }
}
