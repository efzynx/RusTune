# Rustune Kotlin/Compose Migration Plan

Status: decided by the maintainer on 2026-12-15; scaffold implemented
on branch `feat/kotlin-compose` the same day (Rust core without Slint,
JSON JNI bridge, Compose shell, Media3 session service, MediaStore
library, Gradle project, CI workflow in `android.yml.new` pending
maintainer move to `.github/workflows/android.yml`). UI and Android
platform layer are Kotlin/Jetpack Compose; the audio and streaming
core stays Rust. This document records the verified build-route
constraint and the split.

## Why

The 0.3.0 device test showed the failure modes are all Android platform
integration, not audio: no media notification / quick-settings toggle,
background playback tied to the activity lifecycle, and manual JNI bridging
for service, MediaSession, permissions, and (planned) MediaStore. Kotlin
with Media3 provides these natively. Slint remains a good lightweight UI
toolkit, but every Android feature has to be bridged by hand.

## Verified build-route constraint (2026-12-15)

Tested in the sandbox before scaffolding:

- JDK 17 (Temurin 17.0.21.1) and Android SDK 36 / NDK 30 are present.
- No Gradle or kotlinc installed.
- A JVM HTTPS request to `dl.google.com`, `repo.maven.apache.org`, and
  `services.gradle.org` fails with `SocketException: Connection reset`,
  even with the sandbox HTTP proxy passed as JVM system properties.
  The same hosts answer HTTP 200 through curl.
- Conclusion: Gradle cannot resolve dependencies from inside the sandbox,
  because Gradle is a JVM program. This matches the earlier BitChord
  finding that local Gradle builds cannot run here.

Build routes, in order of preference:

1. **GitHub Actions**: standard Android workflow (JDK 17, Gradle wrapper,
   Rust target `aarch64-linux-android`, cargo-ndk or plain cargo + copy
   `.so` into `jniLibs`). Produces the APK artifact; signing with a
   throwaway keystore until a release key exists. Requires creating a
   GitHub repository for Rustune, which the maintainer has not yet
   approved.
2. **Maintainer's machine / Android Studio**: the scaffold is a standard
   Gradle project, so it builds locally with no special setup beyond the
   Rust Android target.
3. **Sandbox with curl-seeded caches**: download the Gradle distribution
   and Maven artifacts with curl/python and run Gradle offline. Possible
   in principle, fragile in practice (transitive metadata, transforms).
   Only worth attempting if CI and local builds are both unavailable.

Route 1 was chosen: the repository is `efzynx/RusTune` and CI builds
the APK. Kotlin/Compose compilation is verified by CI, not in the
sandbox; the Rust core is verified in the sandbox with
`cargo check` for host and `aarch64-linux-android`.

## Architecture split

### Rust core (`rustune-core`, cdylib, no UI dependency)

Carries over unchanged from 0.3.1:

- `player.rs`: Symphonia decode, DSP (EQ, ReplayGain, balance, mono,
  volume), resampler, cpal output, direct AAudio exclusive path with the
  six-combination attempt ladder, `PipelineStats` + bit-perfect verdict.
- `subsonic.rs`: OpenSubsonic client (token auth, albums, artists,
  search, playlists, lyrics, scrobble, cover art, progressive stream
  with `timeOffset` seek and cache write-through).
- `config.rs`, `model.rs`: config persistence, Track/Album/Artist/
  Playlist/LyricLine models.
- `library.rs`: tag/cover/lyrics extraction via lofty for local files
  (folder scan is replaced by MediaStore on the Kotlin side; lofty is
  still used for embedded cover/lyrics and ReplayGain).

Removed from the core: Slint dependency, `ui/app.slint`, NativeActivity
entry point, the hand-written `PlaybackService.java` stub, and the
classloader workarounds in `android.rs` (Kotlin owns the service now;
Rust only needs a JavaVM handle for cpal device enumeration).

### Kotlin shell (`app` module, Jetpack Compose)

- UI: same classic-modern design, LOCAL/STREAM segmented modes,
  Songs/Artists/Albums/Playlists chips in one menu, login gate for
  STREAM, separate full-screen now-playing page, mini player,
  AUDIO PIPELINE panel rendering the core's stats and verdict.
- Media3 `MediaSessionService` + `MediaSession`: notification, quick
  toggle, lock screen, Bluetooth controls, audio focus. The session
  player is a thin adapter forwarding to the Rust core; Media3 is not
  used as the decoder, so bit-perfect and DSP behavior stay in Rust.
- MediaStore for the local library (replaces folder walking and the
  `/storage/emulated/0` vs `/sdcard` duplicate problem at the source).
- Runtime permissions, settings storage UI, credential entry. Server
  credentials still go to the core config; never stored outside the
  app sandbox, never in chat or memory.

### JNI bridge

One Kotlin `object RustCore` with `external fun`s; Rust exports matching
`Java_id_efzyn_rustune_RustCore_*` symbols. JSON strings (serde_json is
already a dependency) for structured data to keep the bridge small and
version-tolerant:

- Lifecycle: `init(dataDir)`, `shutdown()`
- Playback: `play(trackJson)`, `pause()`, `resume()`, `stop()`,
  `seek(seconds)`, `setQueue(tracksJson, index)`, `next()`, `previous()`
- State polling (UI/service, ~4 Hz): `stateJson()` returning position,
  duration, playing, current track, level; `pipelineJson()` returning
  `PipelineStats` and the verdict checklist
- Settings: `applySettings(json)`, `listOutputDevicesJson()`
- Server (blocking, call from IO dispatcher): `pingJson()`,
  `albumsJson()`, `artistsJson()`, `searchJson(query)`,
  `playlistsJson()`, `lyricsJson(track)`, `coverArtBytes(id)`
- Events: core-to-Kotlin callbacks only for track-ended and
  output-changed (device unplug fallback); everything else is polled,
  which avoids a callback thread-attachment surface.

## Sequence

1. Maintainer tests 0.3.1 (exclusive ATTEMPTS panel on the JA11,
   notification/quick toggle, background playback). Results carry into
   the core unchanged; if exclusive is rejected by the HAL on USB, the
   USB Audio Class direct-driver question stays open regardless of UI.
2. Extract `rustune-core` crate; drop Slint; add JNI bridge; verify with
   `cargo check --target aarch64-linux-android`.
3. Scaffold Gradle project (Compose, Media3), Kotlin shell feature by
   feature in the order: local library + playback, now-playing +
   pipeline panel, STREAM login + lists, playlists/lyrics, settings.
4. Build via the chosen route; device-test against the same checklist
   as 0.3.1 plus MediaStore library and quick toggle.

## Open items

- Maintainer moves `android.yml.new` to `.github/workflows/android.yml`
  (the Muse GitHub App lacks the workflows permission), then the first
  CI run on `feat/kotlin-compose` is the Kotlin compile gate.
- Device test on Android 11 with the JA11 DAC: MediaStore library,
  STREAM login and playback, notification/quick toggle, background
  playback, pipeline panel verdicts.
