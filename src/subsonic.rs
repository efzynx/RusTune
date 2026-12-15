//! Minimal OpenSubsonic / Subsonic 1.16.1 REST client.
//!
//! Authentication uses the classic token scheme:
//! `t = md5(password + salt)`, `s = salt`, sent with `u`, `v`, `c`, `f=json`.
//! That works against Navidrome, Airsonic-Advanced, Gonic, LMS and other
//! OpenSubsonic servers. API-key authentication can be added later once the
//! server advertises it through `getOpenSubsonicExtensions`.

use crate::config::Config;
use crate::model::{Album, Artist, LyricLine, Playlist, Rng, Track, TrackSource};
use md5::{Digest, Md5};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::Value;
use std::io::Read;
use std::time::Duration;

const API_VERSION: &str = "1.16.1";
const CLIENT_NAME: &str = "Rustune";

#[derive(Clone)]
pub struct Client {
    base: String,
    username: String,
    password: String,
    pub max_bit_rate_kbps: u32,
    agent: ureq::Agent,
}

pub struct ServerInfo {
    pub server_type: String,
    pub server_version: String,
    pub open_subsonic: bool,
}

impl Client {
    pub fn from_config(config: &Config) -> Result<Self, String> {
        let mut base = config.server_url.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err("Server URL is empty".to_string());
        }
        if !base.starts_with("http://") && !base.starts_with("https://") {
            base = format!("https://{base}");
        }
        // Allow pasting a URL that already ends in /rest.
        if let Some(stripped) = base.strip_suffix("/rest") {
            base = stripped.to_string();
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            .build()
            .into();
        Ok(Self {
            base,
            username: config.username.trim().to_string(),
            password: config.password.clone(),
            max_bit_rate_kbps: config.max_bit_rate_kbps,
            agent,
        })
    }

    fn url(&self, method: &str, params: &[(&str, String)]) -> String {
        let salt = Rng::new().hex_string(12);
        let mut hasher = Md5::new();
        hasher.update(self.password.as_bytes());
        hasher.update(salt.as_bytes());
        let token: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let enc = |s: &str| utf8_percent_encode(s, NON_ALPHANUMERIC).to_string();
        let mut url = format!(
            "{}/rest/{}.view?u={}&t={}&s={}&v={}&c={}&f=json",
            self.base,
            method,
            enc(&self.username),
            token,
            salt,
            API_VERSION,
            CLIENT_NAME
        );
        for (key, value) in params {
            url.push_str(&format!("&{}={}", key, enc(value)));
        }
        url
    }

    fn call(&self, method: &str, params: &[(&str, String)]) -> Result<Value, String> {
        let url = self.url(method, params);
        let mut response = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| format!("Connection failed: {e}"))?;
        let body: Value = response
            .body_mut()
            .read_json()
            .map_err(|e| format!("Invalid server response: {e}"))?;
        let root = body
            .get("subsonic-response")
            .ok_or_else(|| "Response is not in Subsonic format".to_string())?
            .clone();
        if root.get("status").and_then(Value::as_str) != Some("ok") {
            let message = root
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let code = root.pointer("/error/code").and_then(Value::as_i64).unwrap_or(0);
            return Err(format!("Server rejected the request (code {code}): {message}"));
        }
        Ok(root)
    }

    pub fn ping(&self) -> Result<ServerInfo, String> {
        let root = self.call("ping", &[])?;
        Ok(ServerInfo {
            server_type: str_field(&root, "type").unwrap_or_else(|| "Subsonic".to_string()),
            server_version: str_field(&root, "serverVersion").unwrap_or_default(),
            open_subsonic: root
                .get("openSubsonic")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    /// Album list. `kind`: newest, recent, frequent, random, alphabeticalByName, starred.
    pub fn album_list(&self, kind: &str, size: u32, offset: u32) -> Result<Vec<Album>, String> {
        let root = self.call(
            "getAlbumList2",
            &[
                ("type", kind.to_string()),
                ("size", size.to_string()),
                ("offset", offset.to_string()),
            ],
        )?;
        Ok(array_at(&root, "/albumList2/album")
            .into_iter()
            .filter_map(parse_album)
            .collect())
    }

    /// All artists via getArtists (grouped by initial letter on the wire).
    pub fn artists(&self) -> Result<Vec<Artist>, String> {
        let root = self.call("getArtists", &[])?;
        let mut artists = Vec::new();
        for index in array_at(&root, "/artists/index") {
            for artist in array_at(index, "/artist") {
                if let Some(id) = str_field(artist, "id") {
                    artists.push(Artist {
                        id,
                        name: str_field(artist, "name")
                            .unwrap_or_else(|| "Unknown artist".to_string()),
                        album_count: artist
                            .get("albumCount")
                            .and_then(Value::as_i64)
                            .unwrap_or(0),
                    });
                }
            }
        }
        artists.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(artists)
    }

    pub fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>, String> {
        let root = self.call("getAlbum", &[("id", album_id.to_string())])?;
        Ok(array_at(&root, "/album/song")
            .into_iter()
            .filter_map(parse_song)
            .collect())
    }

    pub fn search_songs(&self, query: &str, count: u32) -> Result<Vec<Track>, String> {
        let root = self.call(
            "search3",
            &[
                ("query", query.to_string()),
                ("songCount", count.to_string()),
                ("albumCount", "0".to_string()),
                ("artistCount", "0".to_string()),
            ],
        )?;
        Ok(array_at(&root, "/searchResult3/song")
            .into_iter()
            .filter_map(parse_song)
            .collect())
    }

    pub fn random_songs(&self, size: u32) -> Result<Vec<Track>, String> {
        let root = self.call("getRandomSongs", &[("size", size.to_string())])?;
        Ok(array_at(&root, "/randomSongs/song")
            .into_iter()
            .filter_map(parse_song)
            .collect())
    }

    pub fn starred_songs(&self) -> Result<Vec<Track>, String> {
        let root = self.call("getStarred2", &[])?;
        Ok(array_at(&root, "/starred2/song")
            .into_iter()
            .filter_map(parse_song)
            .collect())
    }

    pub fn cover_art(&self, cover_id: &str, size: u32) -> Result<Vec<u8>, String> {
        let url = self.url(
            "getCoverArt",
            &[("id", cover_id.to_string()), ("size", size.to_string())],
        );
        let mut response = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| format!("Cover art failed to load: {e}"))?;
        let mut bytes = Vec::new();
        response
            .body_mut()
            .as_reader()
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        // Binary endpoints return a JSON error body on failure.
        if bytes.first() == Some(&b'{') {
            return Err("Server has no cover art for this item".to_string());
        }
        Ok(bytes)
    }

    /// Progressive-stream URL template for the player. `{offset}` is
    /// replaced with the seek position in seconds (`timeOffset`), so
    /// playback starts immediately and seeking restarts the stream at
    /// the requested position instead of downloading the whole file.
    pub fn stream_url_template(&self, song_id: &str) -> (String, String) {
        let mut params = vec![("id", song_id.to_string())];
        let extension = if self.max_bit_rate_kbps > 0 {
            params.push(("maxBitRate", self.max_bit_rate_kbps.to_string()));
            params.push(("format", "mp3".to_string()));
            "mp3".to_string()
        } else {
            params.push(("format", "raw".to_string()));
            String::new()
        };
        // Appended after percent-encoding so the placeholder survives.
        let url = format!("{}&timeOffset={{offset}}", self.url("stream", &params));
        (url, extension)
    }

    pub fn playlists(&self) -> Result<Vec<Playlist>, String> {
        let root = self.call("getPlaylists", &[])?;
        Ok(array_at(&root, "/playlists/playlist")
            .into_iter()
            .filter_map(parse_playlist)
            .collect())
    }

    pub fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>, String> {
        let root = self.call("getPlaylist", &[("id", playlist_id.to_string())])?;
        Ok(array_at(&root, "/playlist/entry")
            .into_iter()
            .filter_map(parse_song)
            .collect())
    }

    pub fn create_playlist(&self, name: &str, song_ids: &[String]) -> Result<(), String> {
        let mut params = vec![("name", name.to_string())];
        for id in song_ids {
            params.push(("songId", id.clone()));
        }
        self.call("createPlaylist", &params)?;
        Ok(())
    }

    pub fn add_to_playlist(&self, playlist_id: &str, song_ids: &[String]) -> Result<(), String> {
        let mut params = vec![("playlistId", playlist_id.to_string())];
        for id in song_ids {
            params.push(("songIdToAdd", id.clone()));
        }
        self.call("updatePlaylist", &params)?;
        Ok(())
    }

    pub fn delete_playlist(&self, playlist_id: &str) -> Result<(), String> {
        self.call("deletePlaylist", &[("id", playlist_id.to_string())])?;
        Ok(())
    }

    /// Synced lyrics through the OpenSubsonic `songLyrics` extension,
    /// falling back to the legacy plain-text `getLyrics`.
    pub fn lyrics(
        &self,
        song_id: &str,
        artist: &str,
        title: &str,
    ) -> Result<Vec<LyricLine>, String> {
        if let Ok(root) = self.call("getLyricsBySongId", &[("id", song_id.to_string())]) {
            let entries = array_at(&root, "/lyricsList/structuredLyrics");
            // Prefer a synced entry over a plain one.
            let chosen = entries
                .iter()
                .find(|entry| entry.get("synced").and_then(Value::as_bool) == Some(true))
                .or_else(|| entries.first());
            if let Some(entry) = chosen {
                let offset = entry.get("offset").and_then(Value::as_i64).unwrap_or(0);
                let lines: Vec<LyricLine> = array_at(entry, "/line")
                    .into_iter()
                    .map(|line| LyricLine {
                        start_ms: line
                            .get("start")
                            .and_then(Value::as_i64)
                            .map(|start| start + offset),
                        text: str_field(line, "value").unwrap_or_default(),
                    })
                    .collect();
                if !lines.is_empty() {
                    return Ok(lines);
                }
            }
        }
        let root = self.call(
            "getLyrics",
            &[
                ("artist", artist.to_string()),
                ("title", title.to_string()),
            ],
        )?;
        let text = root
            .pointer("/lyrics/value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Ok(text
            .lines()
            .map(|line| LyricLine {
                start_ms: None,
                text: line.to_string(),
            })
            .collect())
    }

    /// Report playback to the server (updates play counts / now playing).
    pub fn scrobble(&self, song_id: &str, submission: bool) {
        let _ = self.call(
            "scrobble",
            &[
                ("id", song_id.to_string()),
                ("submission", submission.to_string()),
            ],
        );
    }
}

fn str_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_string)
}

/// Subsonic JSON sometimes returns a single object instead of a 1-item array.
fn array_at<'a>(root: &'a Value, pointer: &str) -> Vec<&'a Value> {
    match root.pointer(pointer) {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(single @ Value::Object(_)) => vec![single],
        _ => Vec::new(),
    }
}

fn parse_album(value: &Value) -> Option<Album> {
    Some(Album {
        id: str_field(value, "id")?,
        name: str_field(value, "name").unwrap_or_else(|| "Untitled".to_string()),
        artist: str_field(value, "artist").unwrap_or_else(|| "Unknown artist".to_string()),
        year: value.get("year").and_then(Value::as_i64),
        song_count: value.get("songCount").and_then(Value::as_i64).unwrap_or(0),
        cover_id: str_field(value, "coverArt"),
    })
}

fn parse_playlist(value: &Value) -> Option<Playlist> {
    Some(Playlist {
        id: str_field(value, "id")?,
        name: str_field(value, "name").unwrap_or_else(|| "Unnamed".to_string()),
        song_count: value.get("songCount").and_then(Value::as_i64).unwrap_or(0),
        duration_secs: value
            .get("duration")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
    })
}

fn parse_song(value: &Value) -> Option<Track> {
    if value.get("isDir").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let id = str_field(value, "id")?;
    Some(Track {
        title: str_field(value, "title").unwrap_or_else(|| "Untitled".to_string()),
        artist: str_field(value, "artist").unwrap_or_else(|| "Unknown artist".to_string()),
        album: str_field(value, "album").unwrap_or_default(),
        duration_secs: value
            .get("duration")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        cover_id: str_field(value, "coverArt"),
        suffix: str_field(value, "suffix"),
        sample_rate: value
            .get("samplingRate")
            .and_then(Value::as_u64)
            .map(|rate| rate as u32),
        bit_depth: value
            .get("bitDepth")
            .and_then(Value::as_u64)
            .map(|depth| depth as u32),
        bit_rate_kbps: value
            .get("bitRate")
            .and_then(Value::as_u64)
            .map(|rate| rate as u32),
        replay_gain_db: value
            .pointer("/replayGain/trackGain")
            .and_then(Value::as_f64)
            .map(|gain| gain as f32),
        source: TrackSource::Server(id),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_matches_subsonic_documentation_example() {
        // Documented example: user "joe", password "sesame", salt "c19b2d"
        // produces token 26719a1196d2a940705a59634eb18eab.
        let mut hasher = Md5::new();
        hasher.update(b"sesame");
        hasher.update(b"c19b2d");
        let token: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(token, "26719a1196d2a940705a59634eb18eab");
    }

    #[test]
    fn parses_song_and_album_payloads() {
        let root: Value = serde_json::json!({
            "albumList2": { "album": [{
                "id": "al-1", "name": "Kind of Blue", "artist": "Miles Davis",
                "year": 1959, "songCount": 5, "coverArt": "al-1"
            }]},
            "searchResult3": { "song": {
                "id": "42", "title": "So What", "artist": "Miles Davis",
                "album": "Kind of Blue", "duration": 545, "suffix": "flac",
                "coverArt": "al-1", "isDir": false
            }}
        });
        let albums: Vec<_> = array_at(&root, "/albumList2/album")
            .into_iter()
            .filter_map(parse_album)
            .collect();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].year, Some(1959));

        // Single-object instead of array must still parse (server quirk).
        let songs: Vec<_> = array_at(&root, "/searchResult3/song")
            .into_iter()
            .filter_map(parse_song)
            .collect();
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].duration_secs, 545.0);
        assert!(songs[0].is_server());
    }
}
