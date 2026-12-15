# Rustune

A classic-modern music player for Android: Rust audio core with a
Kotlin/Jetpack Compose shell.
It plays local files and streams from a private OpenSubsonic server
(Navidrome, Airsonic-Advanced, Gonic, LMS, and compatible servers).

The look is deliberate: warm espresso, cream and brass, serif display type,
hairline rules, a spinning vinyl disc and a VU meter, over a clean modern
layout.

## Features (0.4.0, Kotlin/Compose migration)

- Local library from MediaStore (title, artist, album, duration), with
  embedded cover art and lyrics read by the Rust core via lofty.
- OpenSubsonic client with token (MD5 salt) authentication:
  - album list (`getAlbumList2`), album tracks (`getAlbum`)
  - search (`search3`), random songs, starred songs
  - cover art (`getCoverArt`), now-playing and scrobble reporting
  - original-quality streaming or server transcoding (128/192/320 kbps)
  - progressive streaming: playback starts while downloading, seeking
    restarts the stream with `timeOffset`, and bytes are written through
    to the cache for instant replay
  - playlists: list, open, create from the current queue, add the
    playing track, delete
  - synced lyrics via the OpenSubsonic `songLyrics` extension
    (`getLyricsBySongId`), with legacy `getLyrics` and embedded local
    lyrics (including LRC) as fallbacks
 - Playback engine in pure Rust: Symphonia decoding (MP3, FLAC, OGG/Vorbis,
  WAV, AAC/ALAC in MP4) into a ring buffer.
- Advanced audio output:
  - output-device selection, including USB DACs (enumerated through
    AudioManager); unplugging the active device falls back to the
    system default instead of stopping playback
  - bit-perfect mode: exact source sample rate and format (PCM 16-bit
    for 16-bit sources, float otherwise), no resampling, EQ,
    ReplayGain, or digital volume; on Android this uses direct AAudio
    in exclusive mode, and the actual stream rate/format/sharing mode
    are read back and shown, so the badge only appears when the
    hardware really accepted the request
  - exclusive AAudio mode and low-latency performance mode toggles
  - sample-rate mode (device default / match source / fixed
    44.1-192 kHz), sample format, and buffer size selection
  - digital volume, balance, mono downmix, ReplayGain, and a 5-band
    peaking EQ (60/230/910/3600/14000 Hz), all bypassed in bit-perfect
    mode
- Queue, shuffle, repeat (off/all/one), seek, next/previous.
- Media3 `MediaSessionService`: notification, quick-settings toggle,
  lock screen and Bluetooth controls. The session player is a thin
  adapter forwarding to the Rust core over a JSON JNI bridge; Media3
  never decodes or outputs audio, so bit-perfect behavior stays in Rust.
- Server settings are stored in the app-private data directory. The
  password is stored in plain text inside the app sandbox, as with most
  Subsonic clients, because token authentication needs it per request.
  Use a dedicated account or app password where your server supports one.


## Building

Requirements: Rust stable with the `aarch64-linux-android` target,
JDK 17, Android SDK platform 35, and a recent stable NDK.
Minimum Android version is 8.0 (API 26), where AAudio exclusive mode
exists.

```bash
rustup target add aarch64-linux-android
cargo install cargo-ndk

# Build the Rust core into the Gradle project:
cargo ndk -t arm64-v8a --platform 26 -o app/src/main/jniLibs build --release --lib

# Build the APK (Gradle 8.9; run `gradle wrapper` once for ./gradlew):
gradle :app:assembleDebug
# APK: app/build/outputs/apk/debug/
```

A GitHub Actions workflow (`.github/workflows/android.yml`) runs the
same steps and uploads the APK as an artifact. See
`docs/kotlin-migration.md` for the architecture split and the
verified sandbox build constraint (Gradle cannot run there; CI or
Android Studio builds the APK).

## Architecture

| Module | Responsibility |
| --- | --- |
| `app/.../MainActivity.kt` | Compose UI: LOCAL/STREAM, chips, now playing, pipeline panel, settings |
| `app/.../PlaybackService.kt` | Media3 session service, adapter over the Rust core |
| `app/.../MediaStoreLibrary.kt` | Local library via MediaStore |
| `app/.../RustCore.kt` | JNI bridge declarations and JSON models |
| `src/lib.rs` | Queue/state core and the JSON JNI bridge |
| `src/player.rs` | Symphonia decode thread, ring buffer, cpal + direct AAudio output, EQ/ReplayGain DSP |
| `src/subsonic.rs` | OpenSubsonic REST client |
| `src/library.rs` | Embedded cover/lyrics extraction via lofty |
| `src/config.rs`, `src/model.rs` | Persisted config and shared models |

## Roadmap

- Star/unstar from the player, artist browsing, pagination.
- Gapless playback and a high-quality resampler (`rubato`).
- USB Audio Class direct driver for DACs that refuse AAudio exclusive
  mode at the source rate.
- API-key authentication when the server advertises it.

## License

GPL-3.0-only.
