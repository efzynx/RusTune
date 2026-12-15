//! Local library scanning.
//!
//! MVP approach: walk the well-known media folders and read tags with lofty.
//! On Android this relies on the READ_MEDIA_AUDIO permission, which grants
//! direct-path read access to audio files in shared storage. A MediaStore
//! query over JNI is the cleaner long-term replacement.

use crate::model::{Track, TrackSource};
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::tag::{Accessor, ItemKey};
use std::path::{Path, PathBuf};

const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "flac", "ogg", "oga", "opus", "wav", "m4a", "aac", "alac", "aiff", "aif", "wma",
];

pub fn default_roots() -> Vec<PathBuf> {
    if let Ok(dir) = std::env::var("RUSTUNE_MUSIC_DIR") {
        return vec![PathBuf::from(dir)];
    }
    #[cfg(target_os = "android")]
    {
        vec![
            PathBuf::from("/storage/emulated/0/Music"),
            PathBuf::from("/storage/emulated/0/Download"),
            PathBuf::from("/sdcard/Music"),
        ]
    }
    #[cfg(not(target_os = "android"))]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        vec![PathBuf::from(home).join("Music")]
    }
}

pub fn scan_local(roots: &[PathBuf]) -> Vec<Track> {
    let mut files = Vec::new();
    for root in roots {
        collect_audio_files(root, 0, &mut files);
    }
    // /storage/emulated/0/Music and /sdcard/Music are the same folder;
    // canonicalize so every file is scanned exactly once.
    let mut seen = std::collections::HashSet::new();
    files.retain(|path| {
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        seen.insert(key)
    });
    files.sort();
    let mut tracks: Vec<Track> = files.iter().map(|path| read_track(path)).collect();
    tracks.sort_by(|a, b| {
        a.artist
            .to_lowercase()
            .cmp(&b.artist.to_lowercase())
            .then(a.album.to_lowercase().cmp(&b.album.to_lowercase()))
            .then(a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
    tracks
}

fn collect_audio_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 8 || out.len() > 20_000 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with('.'))
                .unwrap_or(false)
            {
                continue;
            }
            collect_audio_files(&path, depth + 1, out);
        } else if is_audio_file(&path) {
            out.push(path);
        }
    }
}

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| AUDIO_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

fn read_track(path: &Path) -> Track {
    let fallback_title = path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("Untitled")
        .to_string();
    let mut track = Track {
        title: fallback_title,
        artist: "Unknown artist".to_string(),
        album: String::new(),
        duration_secs: 0.0,
        cover_id: Some(path.to_string_lossy().to_string()),
        suffix: path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase()),
        sample_rate: None,
        bit_depth: None,
        bit_rate_kbps: None,
        replay_gain_db: None,
        source: TrackSource::Local(path.to_path_buf()),
    };
    if let Ok(tagged) = lofty::read_from_path(path) {
        track.duration_secs = tagged.properties().duration().as_secs_f64();
        track.sample_rate = tagged.properties().sample_rate();
        track.bit_depth = tagged.properties().bit_depth().map(|depth| depth as u32);
        track.bit_rate_kbps = tagged.properties().audio_bitrate();
        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            if let Some(title) = tag.title() {
                if !title.trim().is_empty() {
                    track.title = title.to_string();
                }
            }
            if let Some(artist) = tag.artist() {
                if !artist.trim().is_empty() {
                    track.artist = artist.to_string();
                }
            }
            if let Some(album) = tag.album() {
                track.album = album.to_string();
            }
            if let Some(gain) = tag.get_string(ItemKey::ReplayGainTrackGain) {
                track.replay_gain_db = gain
                    .trim()
                    .trim_end_matches("dB")
                    .trim()
                    .parse::<f32>()
                    .ok();
            }
        }
    }
    track
}

/// Embedded cover art bytes for a local file, if present.
pub fn embedded_cover(path: &Path) -> Option<Vec<u8>> {
    let tagged = lofty::read_from_path(path).ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let picture = tag.pictures().first()?;
    Some(picture.data().to_vec())
}

/// Embedded lyrics (plain text, possibly LRC-formatted) for a local file.
pub fn embedded_lyrics(path: &Path) -> Option<Vec<crate::model::LyricLine>> {
    let tagged = lofty::read_from_path(path).ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let text = tag.get_string(ItemKey::Lyrics)?;
    Some(parse_lyric_text(text))
}

/// Parse plain or LRC ([mm:ss.xx]) lyric text into lines.
pub fn parse_lyric_text(text: &str) -> Vec<crate::model::LyricLine> {
    text.lines()
        .map(|raw| {
            let line = raw.trim();
            if line.starts_with('[') {
                if let Some(end) = line.find(']') {
                    let stamp = &line[1..end];
                    let mut parts = stamp.split(':');
                    if let (Some(minutes), Some(seconds)) = (parts.next(), parts.next()) {
                        if let (Ok(minutes), Ok(seconds)) =
                            (minutes.parse::<i64>(), seconds.parse::<f64>())
                        {
                            return crate::model::LyricLine {
                                start_ms: Some(minutes * 60_000 + (seconds * 1000.0) as i64),
                                text: line[end + 1..].trim().to_string(),
                            };
                        }
                    }
                }
            }
            crate::model::LyricLine {
                start_ms: None,
                text: line.to_string(),
            }
        })
        .filter(|line| !line.text.is_empty() || line.start_ms.is_some())
        .collect()
}
