# Rustune

A classic-modern music player for Android, written in Rust with a Slint UI.
It plays local files and streams from a private OpenSubsonic server
(Navidrome, Airsonic-Advanced, Gonic, LMS, and compatible servers).

The look is deliberate: warm espresso, cream and brass, serif display type,
hairline rules, a spinning vinyl disc and a VU meter, over a clean modern
layout.

## Features (0.2.0)

- Local library scan of `Music` and `Download` folders with tag reading
  (title, artist, album, duration, embedded cover art) via lofty.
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
- Foreground playback service with notification controls, media session
  (lock screen and Bluetooth), audio focus handling, and pause on headset
  unplug. The service is a thin Java stub because Android requires a
  `Service` class in the APK; all playback logic is Rust and the stub only
  forwards events over JNI.
- Server settings are stored in the app-private data directory. The
  password is stored in plain text inside the app sandbox, as with most
  Subsonic clients, because token authentication needs it per request.
  Use a dedicated account or app password where your server supports one.


## Building

Requirements: Rust stable, JDK 17, Android SDK platform 36, build-tools
36.0.0, and a recent stable NDK (r30 or newer; Slint's prebuilt Skia
renderer needs its C++ standard library).

```bash
rustup target add aarch64-linux-android
cargo install cargo-apk2

# Optional helper if sdkmanager cannot reach dl.google.com:
python3 scripts/fetch-android-toolchain.py
export ANDROID_HOME="$HOME/workspace/tools/android-sdk"
export ANDROID_NDK_ROOT="$(ls -d "$ANDROID_HOME"/ndk/* | sort -V | tail -1)"
export JAVA_HOME=/path/to/jdk-17

# cargo-apk2 needs a signing keystore for release builds:
export CARGO_APK_RELEASE_KEYSTORE=/path/to/your.keystore
export CARGO_APK_RELEASE_KEYSTORE_PASSWORD=...
cargo apk2 build --target aarch64-linux-android --lib --release
# APK: target/release/apk/
```

Install on a connected device with `cargo apk2 run --target
aarch64-linux-android --lib`, or push the APK with `adb install`.

A GitHub Actions workflow (`.github/workflows/android.yml`) builds the
arm64 APK and uploads it as an artifact.

## Desktop development

The same code builds for desktop, which is handy for UI work:

```bash
cargo run --bin rustune-desktop
# RUSTUNE_MUSIC_DIR=/path/to/music cargo run --bin rustune-desktop
```

On Linux you need ALSA and fontconfig development packages
(`libasound2-dev`, `libfontconfig1-dev` on Debian/Ubuntu).

## Architecture

| Module | Responsibility |
| --- | --- |
| `ui/app.slint` | Classic-modern interface |
| `src/lib.rs` | App state, queue logic, UI wiring |
| `src/player.rs` | Symphonia decode thread, ring buffer, cpal + direct AAudio output, EQ/ReplayGain DSP |
| `src/subsonic.rs` | OpenSubsonic REST client |
| `src/library.rs` | Local scan and tag reading |
| `src/android.rs` | JNI glue: permissions, service control, action callback |
| `java/.../PlaybackService.java` | Foreground service, notification, media session |

## Roadmap

- MediaStore-based local library instead of folder walking.
- Star/unstar from the player, artist browsing, pagination.
- Gapless playback and a high-quality resampler (`rubato`).
- USB Audio Class direct driver for DACs that refuse AAudio exclusive
  mode at the source rate.
- API-key authentication when the server advertises it.

## License

GPL-3.0-only. Slint is used under its GPLv3 option.
