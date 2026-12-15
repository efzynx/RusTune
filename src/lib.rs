//! Rustune core: decoder, DSP, AAudio/cpal output, OpenSubsonic client,
//! queue and pipeline stats. No UI dependency; the Kotlin/Compose shell
//! talks to this crate through the JSON JNI bridge at the bottom of this
//! file (`id.efzyn.rustune.RustCore`). See docs/kotlin-migration.md.

// The bridge is Android-only; on host builds the core API surface is
// exercised by tests and CI checks, not by a UI.
#![allow(dead_code)]

mod config;
#[allow(dead_code)] // folder scan kept for desktop/tests; Android uses MediaStore
mod library;
#[allow(dead_code)]
mod model;
mod player;
mod subsonic;

use config::Config;
use model::{Album, Artist, LyricLine, Playlist, Rng, Track, TrackSource};
use player::{PipelineStats, PlayRequest, PlaySource, Player, PlayerEvent};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

struct CoreState {
    config: Config,
    data_dir: PathBuf,
    player: Player,
    queue: Vec<Track>,
    current: Option<usize>,
    shuffle: bool,
    repeat_mode: i32, // 0 off, 1 all, 2 one
    playing: bool,
    position_secs: f64,
    duration_secs: f64,
    output_info: String,
    bit_perfect_active: bool,
    status: String,
    scrobbled: bool,
}

type Shared = Arc<Mutex<CoreState>>;

/// Process-global state: playback must outlive the activity, so the
/// player, queue and config live here, not in any UI object. The
/// MediaSession service and the Compose UI both poll this state.
static CORE: OnceLock<Shared> = OnceLock::new();

fn core() -> Option<Shared> {
    CORE.get().cloned()
}

fn init_core(data_dir: PathBuf) -> Shared {
    CORE.get_or_init(|| {
        let _ = std::fs::create_dir_all(&data_dir);
        let config = Config::load(&data_dir);
        let mut player = Player::new(config.audio.clone());
        let events = player.take_events();
        let state: Shared = Arc::new(Mutex::new(CoreState {
            config,
            data_dir,
            player,
            queue: Vec::new(),
            current: None,
            shuffle: false,
            repeat_mode: 0,
            playing: false,
            position_secs: 0.0,
            duration_secs: 0.0,
            output_info: String::new(),
            bit_perfect_active: false,
            status: String::new(),
            scrobbled: false,
        }));
        if let Some(events) = events {
            let event_state = state.clone();
            std::thread::Builder::new()
                .name("rustune-events".to_string())
                .spawn(move || player_event_loop(event_state, events))
                .ok();
        }
        state
    })
    .clone()
}

fn client(state: &Shared) -> Result<subsonic::Client, String> {
    let config = state.lock().unwrap().config.clone();
    if !config.is_configured() {
        return Err("Server is not configured yet".to_string());
    }
    subsonic::Client::from_config(&config)
}

fn current_track(state: &CoreState) -> Option<Track> {
    state.current.and_then(|i| state.queue.get(i).cloned())
}

/// Player events run on a dedicated thread so position, scrobbling and
/// track-end auto-advance keep working with no activity alive.
fn player_event_loop(state: Shared, events: std::sync::mpsc::Receiver<PlayerEvent>) {
    while let Ok(event) = events.recv() {
        match event {
            PlayerEvent::Started { duration_secs, output_info, bit_perfect } => {
                let mut s = state.lock().unwrap();
                if duration_secs > 0.0 {
                    s.duration_secs = duration_secs;
                }
                if !output_info.is_empty() {
                    s.output_info = output_info;
                }
                s.bit_perfect_active = bit_perfect;
            }
            PlayerEvent::OutputChanged { output_info, bit_perfect } => {
                let mut s = state.lock().unwrap();
                s.status = format!("Output: {output_info}");
                s.output_info = output_info;
                s.bit_perfect_active = bit_perfect;
            }
            PlayerEvent::Position { secs, duration_secs } => {
                let mut scrobble_id: Option<String> = None;
                {
                    let mut s = state.lock().unwrap();
                    s.position_secs = secs;
                    if duration_secs > 0.0 {
                        s.duration_secs = duration_secs;
                    }
                    if s.playing && !s.scrobbled && s.duration_secs > 30.0 {
                        let threshold = (s.duration_secs / 2.0).min(240.0);
                        if secs >= threshold {
                            s.scrobbled = true;
                            if let Some(track) = current_track(&s) {
                                if let TrackSource::Server(id) = track.source {
                                    scrobble_id = Some(id);
                                }
                            }
                        }
                    }
                }
                if let Some(id) = scrobble_id {
                    if let Ok(client) = client(&state) {
                        std::thread::spawn(move || client.scrobble(&id, true));
                    }
                }
            }
            PlayerEvent::Paused => state.lock().unwrap().playing = false,
            PlayerEvent::Resumed => state.lock().unwrap().playing = true,
            PlayerEvent::Ended => step_track(&state, 1, true),
            PlayerEvent::Error(message) => {
                let mut s = state.lock().unwrap();
                s.playing = false;
                s.status = message;
            }
        }
    }
}

fn start_current(state: &Shared) {
    let (track, data_dir, config) = {
        let mut s = state.lock().unwrap();
        let Some(track) = current_track(&s) else { return };
        s.position_secs = 0.0;
        s.duration_secs = track.duration_secs;
        s.scrobbled = false;
        s.playing = true;
        (track, s.data_dir.clone(), s.config.clone())
    };
    let status = match &track.source {
        TrackSource::Local(path) => {
            state.lock().unwrap().player.play(PlayRequest {
                source: PlaySource::File(path.clone()),
                duration_hint: track.duration_secs,
                source_sample_rate: track.sample_rate,
                source_bit_depth: track.bit_depth,
                replay_gain_db: track.replay_gain_db,
            });
            String::new()
        }
        TrackSource::Server(id) => {
            if let Ok(client) = subsonic::Client::from_config(&config) {
                let id = id.clone();
                std::thread::spawn(move || client.scrobble(&id, false));
            }
            let extension = if config.max_bit_rate_kbps > 0 {
                "mp3".to_string()
            } else {
                track.suffix.clone().unwrap_or_else(|| "mp3".to_string())
            };
            let safe_id: String = id
                .chars()
                .map(|c| if c.is_alphanumeric() { c } else { '_' })
                .collect();
            let cache_path = data_dir.join("cache").join(format!("{safe_id}.{extension}"));
            if cache_path.exists() {
                state.lock().unwrap().player.play(PlayRequest {
                    source: PlaySource::File(cache_path),
                    duration_hint: track.duration_secs,
                    source_sample_rate: track.sample_rate,
                    source_bit_depth: track.bit_depth,
                    replay_gain_db: track.replay_gain_db,
                });
                "Playing from cache.".to_string()
            } else {
                match subsonic::Client::from_config(&config) {
                    Ok(client) => {
                        let (url_template, stream_extension) = client.stream_url_template(id);
                        let extension = if stream_extension.is_empty() {
                            extension
                        } else {
                            stream_extension
                        };
                        state.lock().unwrap().player.play(PlayRequest {
                            source: PlaySource::Stream {
                                url_template,
                                extension,
                                cache_path: Some(cache_path),
                            },
                            duration_hint: track.duration_secs,
                            source_sample_rate: if config.max_bit_rate_kbps > 0 {
                                None
                            } else {
                                track.sample_rate
                            },
                            source_bit_depth: if config.max_bit_rate_kbps > 0 {
                                None
                            } else {
                                track.bit_depth
                            },
                            replay_gain_db: track.replay_gain_db,
                        });
                        "Streaming from server...".to_string()
                    }
                    Err(message) => {
                        state.lock().unwrap().playing = false;
                        message
                    }
                }
            }
        }
    };
    state.lock().unwrap().status = status;
}

fn step_track(state: &Shared, direction: i32, automatic: bool) {
    let next_index = {
        let s = state.lock().unwrap();
        let Some(current) = s.current else { return };
        if s.queue.is_empty() {
            return;
        }
        if automatic && s.repeat_mode == 2 {
            Some(current)
        } else if s.shuffle && s.queue.len() > 1 {
            let mut rng = Rng::new();
            let mut index = rng.below(s.queue.len());
            while index == current {
                index = rng.below(s.queue.len());
            }
            Some(index)
        } else {
            let candidate = current as i32 + direction;
            if candidate < 0 {
                Some(s.queue.len() - 1)
            } else if candidate as usize >= s.queue.len() {
                if automatic && s.repeat_mode == 0 {
                    None
                } else {
                    Some(0)
                }
            } else {
                Some(candidate as usize)
            }
        }
    };
    match next_index {
        Some(index) => {
            state.lock().unwrap().current = Some(index);
            start_current(state);
        }
        None => {
            let mut s = state.lock().unwrap();
            s.player.stop();
            s.playing = false;
            s.status = "Queue finished.".to_string();
        }
    }
}

fn previous_track(state: &Shared) {
    if state.lock().unwrap().position_secs > 3.0 {
        state.lock().unwrap().player.seek(0.0);
        return;
    }
    step_track(state, -1, false);
}

// ---------------------------------------------------------------------------
// JSON DTOs (bridge contract with Kotlin; keep field names stable)
// ---------------------------------------------------------------------------

fn track_json(track: &Track) -> Value {
    let (source_type, source_id) = match &track.source {
        TrackSource::Local(path) => ("local", path.display().to_string()),
        TrackSource::Server(id) => ("server", id.clone()),
    };
    json!({
        "title": track.title,
        "artist": track.artist,
        "album": track.album,
        "durationSecs": track.duration_secs,
        "sourceType": source_type,
        "sourceId": source_id,
        "coverId": track.cover_id,
        "suffix": track.suffix,
        "sampleRate": track.sample_rate,
        "bitDepth": track.bit_depth,
        "bitRateKbps": track.bit_rate_kbps,
        "replayGainDb": track.replay_gain_db,
    })
}

fn track_from_json(value: &Value) -> Option<Track> {
    let source_id = value.get("sourceId")?.as_str()?.to_string();
    let source = match value.get("sourceType").and_then(Value::as_str) {
        Some("local") => TrackSource::Local(PathBuf::from(source_id)),
        _ => TrackSource::Server(source_id),
    };
    let opt_u32 = |key: &str| value.get(key).and_then(Value::as_u64).map(|v| v as u32);
    Some(Track {
        title: value.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
        artist: value.get("artist").and_then(Value::as_str).unwrap_or_default().to_string(),
        album: value.get("album").and_then(Value::as_str).unwrap_or_default().to_string(),
        duration_secs: value.get("durationSecs").and_then(Value::as_f64).unwrap_or(0.0),
        source,
        cover_id: value.get("coverId").and_then(Value::as_str).map(str::to_string),
        suffix: value.get("suffix").and_then(Value::as_str).map(str::to_string),
        sample_rate: opt_u32("sampleRate"),
        bit_depth: opt_u32("bitDepth"),
        bit_rate_kbps: opt_u32("bitRateKbps"),
        replay_gain_db: value.get("replayGainDb").and_then(Value::as_f64).map(|v| v as f32),
    })
}

fn tracks_json(tracks: &[Track]) -> Value {
    Value::Array(tracks.iter().map(track_json).collect())
}

fn album_json(album: &Album) -> Value {
    json!({
        "id": album.id, "name": album.name, "artist": album.artist,
        "year": album.year, "songCount": album.song_count, "coverId": album.cover_id,
    })
}

fn artist_json(artist: &Artist) -> Value {
    json!({ "id": artist.id, "name": artist.name, "albumCount": artist.album_count })
}

fn playlist_json(playlist: &Playlist) -> Value {
    json!({
        "id": playlist.id, "name": playlist.name,
        "songCount": playlist.song_count, "durationSecs": playlist.duration_secs,
    })
}

fn lyrics_json(lines: &[LyricLine]) -> Value {
    Value::Array(
        lines
            .iter()
            .map(|line| json!({ "startMs": line.start_ms, "text": line.text }))
            .collect(),
    )
}

fn ok(value: Value) -> String {
    json!({ "ok": true, "data": value }).to_string()
}

fn err(message: impl Into<String>) -> String {
    json!({ "ok": false, "error": message.into() }).to_string()
}

fn result_json<T>(result: Result<T, String>, map: impl FnOnce(T) -> Value) -> String {
    match result {
        Ok(value) => ok(map(value)),
        Err(message) => err(message),
    }
}

fn state_json(state: &Shared) -> String {
    let s = state.lock().unwrap();
    let track = current_track(&s);
    ok(json!({
        "playing": s.playing,
        "positionSecs": s.position_secs,
        "durationSecs": s.duration_secs,
        "queueIndex": s.current,
        "queueLength": s.queue.len(),
        "shuffle": s.shuffle,
        "repeatMode": s.repeat_mode,
        "outputInfo": s.output_info,
        "bitPerfectActive": s.bit_perfect_active,
        "status": s.status,
        "level": s.player.level(),
        "track": track.as_ref().map(track_json),
        "queue": tracks_json(&s.queue),
    }))
}

fn format_pipeline(stats: &PipelineStats) -> String {
    let opt = |v: Option<i32>| v.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into());
    let depth = stats
        .source_bit_depth
        .map(|d| format!("{d}-bit"))
        .unwrap_or_else(|| "depth unknown".into());
    let codec = if stats.source_codec.is_empty() { "unknown codec" } else { &stats.source_codec };
    let resampler = if stats.resampler_active {
        format!("ACTIVE {} -> {} Hz", stats.source_rate, stats.output_rate)
    } else if stats.dsp_bypass {
        "BYPASS (bit-perfect)".to_string()
    } else {
        "bypass (rates identical)".to_string()
    };
    let attempts = if stats.attempts.is_empty() {
        "ATTEMPTS  (no direct AAudio attempt recorded)".to_string()
    } else {
        let mut text = String::from("ATTEMPTS");
        for attempt in &stats.attempts {
            text.push_str(&format!("\n  {attempt}"));
        }
        text
    };
    format!(
        "SOURCE    {codec} · {} Hz · {depth} · {} ch\n\
         DECODER   Symphonia -> stereo f32 @ {} Hz\n\
         RESAMPLER {resampler}\n\
         DSP       bypass={} eq={} replayGain={} volume={:.2} balance={:.2} mono={}\n\
         OUTPUT    {} · {} Hz · {} · {} ch\n\
         MODE      {} · performance {} · state {}\n\
         BUFFER    capacity {} fr · size {} fr · callback {} fr · burst {} fr\n\
         RING      {:.0}% full · underruns {} · rendered {} frames · peak {:.1} dBFS\n\
         {attempts}",
        stats.source_rate,
        stats.source_channels,
        stats.decoder_rate,
        stats.dsp_bypass,
        stats.eq_active,
        stats.replay_gain_active,
        stats.volume,
        stats.balance,
        stats.mono,
        stats.output_device_label,
        stats.output_rate,
        stats.output_format,
        stats.output_channels,
        stats.sharing_mode,
        stats.performance_mode,
        stats.stream_state,
        opt(stats.buffer_capacity_frames),
        opt(stats.buffer_size_frames),
        opt(stats.frames_per_callback),
        opt(stats.frames_per_burst),
        stats.ring_fill_percent,
        stats.underrun_callbacks,
        stats.rendered_frames,
        stats.peak_dbfs,
    )
}

fn pipeline_json(state: &Shared) -> String {
    let stats = state.lock().unwrap().player.pipeline_stats();
    let verdict: Vec<Value> = stats
        .verdict()
        .into_iter()
        .map(|(label, passed, detail)| json!({ "label": label, "passed": passed, "detail": detail }))
        .collect();
    ok(json!({ "text": format_pipeline(&stats), "verdict": verdict }))
}

/// Settings for the UI. The password never leaves the core: the UI only
/// learns whether one is stored, and sends a new one only when typed.
fn settings_json(state: &Shared) -> String {
    let s = state.lock().unwrap();
    ok(json!({
        "serverUrl": s.config.server_url,
        "username": s.config.username,
        "hasPassword": !s.config.password.is_empty(),
        "configured": s.config.is_configured(),
        "maxBitRateKbps": s.config.max_bit_rate_kbps,
        "audio": serde_json::to_value(&s.config.audio).unwrap_or(Value::Null),
    }))
}

fn save_server(state: &Shared, value: &Value) -> String {
    let mut s = state.lock().unwrap();
    if let Some(url) = value.get("serverUrl").and_then(Value::as_str) {
        s.config.server_url = url.trim().to_string();
    }
    if let Some(user) = value.get("username").and_then(Value::as_str) {
        s.config.username = user.trim().to_string();
    }
    // Empty password field means "keep the stored one".
    if let Some(password) = value.get("password").and_then(Value::as_str) {
        if !password.is_empty() {
            s.config.password = password.to_string();
        }
    }
    if let Some(rate) = value.get("maxBitRateKbps").and_then(Value::as_u64) {
        s.config.max_bit_rate_kbps = rate as u32;
    }
    let dir = s.data_dir.clone();
    match s.config.save(&dir) {
        Ok(()) => ok(json!({ "configured": s.config.is_configured() })),
        Err(message) => err(message),
    }
}

fn apply_settings(state: &Shared, value: &Value) -> String {
    let audio_value = value.get("audio").cloned().unwrap_or(Value::Null);
    let audio: player::AudioSettings = match serde_json::from_value(audio_value) {
        Ok(audio) => audio,
        Err(e) => return err(format!("Invalid audio settings: {e}")),
    };
    let settings = {
        let mut s = state.lock().unwrap();
        s.config.audio = audio;
        s.config.audio.snap();
        if let Some(rate) = value.get("maxBitRateKbps").and_then(Value::as_u64) {
            s.config.max_bit_rate_kbps = rate as u32;
        }
        let dir = s.data_dir.clone();
        let _ = s.config.save(&dir);
        s.config.audio.clone()
    };
    state.lock().unwrap().player.apply_settings(settings);
    settings_json(state)
}

// ---------------------------------------------------------------------------
// JNI bridge: id.efzyn.rustune.RustCore
// Blocking server calls must be made from a background dispatcher.
// ---------------------------------------------------------------------------

#[cfg(target_os = "android")]
mod jni_bridge {
    use super::*;
    use jni::objects::{JByteArray, JClass, JObject, JString};
    use jni::sys::{jboolean, jbyteArray};
    use jni::JNIEnv;
    use std::sync::atomic::{AtomicBool, Ordering};

    static NDK_CONTEXT_READY: AtomicBool = AtomicBool::new(false);

    fn to_jstring(env: &mut JNIEnv, text: String) -> JString<'static> {
        // SAFETY: the returned string is a fresh local ref owned by the
        // JVM frame; extending its lifetime to 'static is the standard
        // jni 0.21 pattern for returning strings from native methods.
        let string = env.new_string(text).expect("new_string");
        unsafe { std::mem::transmute::<JString<'_>, JString<'static>>(string) }
    }

    fn from_jstring(env: &mut JNIEnv, value: &JString) -> String {
        env.get_string(value)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn with_core(env: &mut JNIEnv, f: impl FnOnce(&Shared) -> String) -> JString<'static> {
        let text = match core() {
            Some(state) => f(&state),
            None => err("Rust core is not initialized"),
        };
        to_jstring(env, text)
    }

    fn parse(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or(Value::Null)
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_init(
        mut env: JNIEnv,
        _class: JClass,
        context: JObject,
        data_dir: JString,
    ) -> JString<'static> {
        // cpal's AAudio backend needs ndk-context; initialize exactly
        // once with the application context (leaked global ref, process
        // lifetime). A second call would assert inside ndk-context.
        if !NDK_CONTEXT_READY.swap(true, Ordering::SeqCst) {
            if let Ok(vm) = env.get_java_vm() {
                if let Ok(global) = env.new_global_ref(&context) {
                    let vm_ptr = vm.get_java_vm_pointer() as *mut std::ffi::c_void;
                    let context_ptr = global.as_obj().as_raw() as *mut std::ffi::c_void;
                    std::mem::forget(global);
                    unsafe {
                        ndk_context::initialize_android_context(vm_ptr, context_ptr);
                    }
                }
            }
        }
        let dir = from_jstring(&mut env, &data_dir);
        let state = init_core(PathBuf::from(dir));
        to_jstring(&mut env, settings_json(&state))
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_stateJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, state_json)
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_pipelineJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, pipeline_json)
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_settingsJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, settings_json)
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_setQueue(
        mut env: JNIEnv,
        _class: JClass,
        tracks_json_text: JString,
        index: i32,
    ) -> JString<'static> {
        let text = from_jstring(&mut env, &tracks_json_text);
        with_core(&mut env, |state| {
            let value = parse(&text);
            let tracks: Vec<Track> = value
                .as_array()
                .map(|items| items.iter().filter_map(track_from_json).collect())
                .unwrap_or_default();
            if tracks.is_empty() {
                return err("Queue is empty");
            }
            {
                let mut s = state.lock().unwrap();
                s.queue = tracks;
                s.current = Some((index.max(0) as usize).min(s.queue.len() - 1));
            }
            start_current(state);
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_pause(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| {
            let mut s = state.lock().unwrap();
            s.player.pause();
            s.playing = false;
            drop(s);
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_resume(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| {
            let has_current = state.lock().unwrap().current.is_some();
            if has_current {
                let mut s = state.lock().unwrap();
                s.player.resume();
                s.playing = true;
            }
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_stop(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| {
            let mut s = state.lock().unwrap();
            s.player.stop();
            s.playing = false;
            s.position_secs = 0.0;
            drop(s);
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_seek(
        mut env: JNIEnv,
        _class: JClass,
        seconds: f64,
    ) -> JString<'static> {
        with_core(&mut env, |state| {
            state.lock().unwrap().player.seek(seconds.max(0.0));
            state.lock().unwrap().position_secs = seconds.max(0.0);
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_next(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| {
            step_track(state, 1, false);
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_previous(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| {
            previous_track(state);
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_setShuffle(
        mut env: JNIEnv,
        _class: JClass,
        enabled: jboolean,
    ) -> JString<'static> {
        with_core(&mut env, |state| {
            state.lock().unwrap().shuffle = enabled != 0;
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_setRepeatMode(
        mut env: JNIEnv,
        _class: JClass,
        mode: i32,
    ) -> JString<'static> {
        with_core(&mut env, |state| {
            state.lock().unwrap().repeat_mode = mode.clamp(0, 2);
            state_json(state)
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_saveServer(
        mut env: JNIEnv,
        _class: JClass,
        json_text: JString,
    ) -> JString<'static> {
        let text = from_jstring(&mut env, &json_text);
        with_core(&mut env, |state| save_server(state, &parse(&text)))
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_applySettings(
        mut env: JNIEnv,
        _class: JClass,
        json_text: JString,
    ) -> JString<'static> {
        let text = from_jstring(&mut env, &json_text);
        with_core(&mut env, |state| apply_settings(state, &parse(&text)))
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_listOutputDevicesJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |_state| {
            let devices: Vec<Value> = player::list_output_devices()
                .into_iter()
                .map(|d| json!({ "id": d.id, "label": d.label, "isUsb": d.is_usb }))
                .collect();
            ok(Value::Array(devices))
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_pingJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| match client(state) {
            Ok(client) => result_json(client.ping(), |info| {
                json!({
                    "serverType": info.server_type,
                    "serverVersion": info.server_version,
                    "openSubsonic": info.open_subsonic,
                })
            }),
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_allSongsJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| match client(state) {
            Ok(client) => {
                // Empty-query search3 returns the whole library on
                // Navidrome-class servers; fall back to random songs.
                let songs = match client.search_songs("", 500) {
                    Ok(songs) if !songs.is_empty() => Ok(songs),
                    _ => client.random_songs(200),
                };
                result_json(songs, |tracks| tracks_json(&tracks))
            }
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_searchJson(
        mut env: JNIEnv,
        _class: JClass,
        query: JString,
    ) -> JString<'static> {
        let query = from_jstring(&mut env, &query);
        with_core(&mut env, |state| match client(state) {
            Ok(client) => result_json(client.search_songs(&query, 200), |t| tracks_json(&t)),
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_albumsJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| match client(state) {
            Ok(client) => result_json(client.album_list("alphabeticalByName", 500, 0), |albums| {
                Value::Array(albums.iter().map(album_json).collect())
            }),
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_albumTracksJson(
        mut env: JNIEnv,
        _class: JClass,
        album_id: JString,
    ) -> JString<'static> {
        let album_id = from_jstring(&mut env, &album_id);
        with_core(&mut env, |state| match client(state) {
            Ok(client) => result_json(client.album_tracks(&album_id), |t| tracks_json(&t)),
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_artistsJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| match client(state) {
            Ok(client) => result_json(client.artists(), |artists| {
                Value::Array(artists.iter().map(artist_json).collect())
            }),
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_playlistsJson(
        mut env: JNIEnv,
        _class: JClass,
    ) -> JString<'static> {
        with_core(&mut env, |state| match client(state) {
            Ok(client) => result_json(client.playlists(), |playlists| {
                Value::Array(playlists.iter().map(playlist_json).collect())
            }),
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_playlistTracksJson(
        mut env: JNIEnv,
        _class: JClass,
        playlist_id: JString,
    ) -> JString<'static> {
        let playlist_id = from_jstring(&mut env, &playlist_id);
        with_core(&mut env, |state| match client(state) {
            Ok(client) => result_json(client.playlist_tracks(&playlist_id), |t| tracks_json(&t)),
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_createPlaylistJson(
        mut env: JNIEnv,
        _class: JClass,
        name: JString,
        song_ids_json: JString,
    ) -> JString<'static> {
        let name = from_jstring(&mut env, &name);
        let ids_text = from_jstring(&mut env, &song_ids_json);
        with_core(&mut env, |state| match client(state) {
            Ok(client) => {
                let ids: Vec<String> = parse(&ids_text)
                    .as_array()
                    .map(|items| {
                        items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
                    })
                    .unwrap_or_default();
                result_json(client.create_playlist(&name, &ids), |()| json!({}))
            }
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_deletePlaylistJson(
        mut env: JNIEnv,
        _class: JClass,
        playlist_id: JString,
    ) -> JString<'static> {
        let playlist_id = from_jstring(&mut env, &playlist_id);
        with_core(&mut env, |state| match client(state) {
            Ok(client) => result_json(client.delete_playlist(&playlist_id), |()| json!({})),
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_addToPlaylistJson(
        mut env: JNIEnv,
        _class: JClass,
        playlist_id: JString,
        song_ids_json: JString,
    ) -> JString<'static> {
        let playlist_id = from_jstring(&mut env, &playlist_id);
        let ids_text = from_jstring(&mut env, &song_ids_json);
        with_core(&mut env, |state| match client(state) {
            Ok(client) => {
                let ids: Vec<String> = parse(&ids_text)
                    .as_array()
                    .map(|items| {
                        items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
                    })
                    .unwrap_or_default();
                result_json(client.add_to_playlist(&playlist_id, &ids), |()| json!({}))
            }
            Err(message) => err(message),
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_lyricsJson(
        mut env: JNIEnv,
        _class: JClass,
        track_json_text: JString,
    ) -> JString<'static> {
        let text = from_jstring(&mut env, &track_json_text);
        with_core(&mut env, |state| {
            let Some(track) = track_from_json(&parse(&text)) else {
                return err("Invalid track");
            };
            match &track.source {
                TrackSource::Local(path) => {
                    let lines = library::embedded_lyrics(path).unwrap_or_default();
                    ok(lyrics_json(&lines))
                }
                TrackSource::Server(id) => match client(state) {
                    Ok(client) => result_json(
                        client.lyrics(id, &track.artist, &track.title),
                        |lines| lyrics_json(&lines),
                    ),
                    Err(message) => err(message),
                },
            }
        })
    }

    #[no_mangle]
    pub extern "system" fn Java_id_efzyn_rustune_RustCore_coverArtBytes(
        mut env: JNIEnv,
        _class: JClass,
        track_json_text: JString,
    ) -> jbyteArray {
        let text = from_jstring(&mut env, &track_json_text);
        let bytes: Option<Vec<u8>> = (|| {
            let state = core()?;
            let track = track_from_json(&parse(&text))?;
            match &track.source {
                TrackSource::Local(path) => library::embedded_cover(path),
                TrackSource::Server(_) => {
                    let cover_id = track.cover_id.clone()?;
                    client(&state).ok()?.cover_art(&cover_id, 512).ok()
                }
            }
        })();
        match bytes {
            Some(bytes) => env
                .byte_array_from_slice(&bytes)
                .map(|array: JByteArray| array.as_raw())
                .unwrap_or(std::ptr::null_mut()),
            None => std::ptr::null_mut(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_json_round_trips() {
        let track = Track {
            title: "So What".into(),
            artist: "Miles Davis".into(),
            album: "Kind of Blue".into(),
            duration_secs: 545.0,
            source: TrackSource::Server("42".into()),
            cover_id: Some("al-1".into()),
            suffix: Some("flac".into()),
            sample_rate: Some(48000),
            bit_depth: Some(24),
            bit_rate_kbps: Some(1411),
            replay_gain_db: Some(-6.5),
        };
        let parsed = track_from_json(&track_json(&track)).expect("round trip");
        assert_eq!(parsed.title, "So What");
        assert_eq!(parsed.sample_rate, Some(48000));
        assert!(parsed.is_server());
    }
}
