use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub enum TrackSource {
    Local(PathBuf),
    /// OpenSubsonic song id.
    Server(String),
}

#[derive(Clone, Debug)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_secs: f64,
    pub source: TrackSource,
    /// OpenSubsonic cover-art id, or a local file path for embedded art.
    pub cover_id: Option<String>,
    pub suffix: Option<String>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub bit_rate_kbps: Option<u32>,
    pub replay_gain_db: Option<f32>,
}

impl Default for Track {
    fn default() -> Self {
        Self {
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_secs: 0.0,
            source: TrackSource::Server(String::new()),
            cover_id: None,
            suffix: None,
            sample_rate: None,
            bit_depth: None,
            bit_rate_kbps: None,
            replay_gain_db: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Artist {
    pub id: String,
    pub name: String,
    pub album_count: i64,
}

#[derive(Clone, Debug)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub song_count: i64,
    pub duration_secs: f64,
}

#[derive(Clone, Debug)]
pub struct LyricLine {
    /// Start time in milliseconds for synced lyrics.
    pub start_ms: Option<i64>,
    pub text: String,
}

impl Track {
    pub fn is_server(&self) -> bool {
        matches!(self.source, TrackSource::Server(_))
    }
}

#[derive(Clone, Debug)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub artist: String,
    pub year: Option<i64>,
    pub song_count: i64,
    pub cover_id: Option<String>,
}

pub fn format_duration(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "0:00".to_string();
    }
    let total = secs as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Small deterministic PRNG (xorshift64*) for shuffle and auth salts.
/// Not cryptographic; salts only need to be unpredictable enough per request,
/// and they are seeded from the system clock plus the process id.
pub struct Rng(u64);

impl Rng {
    pub fn new() -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e3779b97f4a7c15);
        Self(now ^ ((std::process::id() as u64) << 32) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545f4914f6cdd1d)
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }

    pub fn hex_string(&mut self, len: usize) -> String {
        const HEX: &[u8] = b"0123456789abcdef";
        (0..len)
            .map(|_| HEX[self.below(16)] as char)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::format_duration;

    #[test]
    fn formats_durations() {
        assert_eq!(format_duration(0.0), "0:00");
        assert_eq!(format_duration(65.0), "1:05");
        assert_eq!(format_duration(3725.0), "1:02:05");
        assert_eq!(format_duration(f64::NAN), "0:00");
    }
}
