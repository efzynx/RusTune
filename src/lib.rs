//! Rustune — classic-modern local + OpenSubsonic music player.
//! UI: Slint. Audio: Symphonia decode + cpal output (AAudio on Android).
//! Android framework glue lives in `android.rs` plus one thin Java service.

#[cfg(target_os = "android")]
mod android;
mod config;
mod library;
mod model;
mod player;
mod subsonic;

use config::Config;
use model::{format_duration, Album, Artist, LyricLine, Playlist, Rng, Track, TrackSource};
use player::{OutputDeviceInfo, PipelineStats, PlayRequest, PlaySource, Player, PlayerEvent};
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

enum UiUpdate {
    LocalTracks(Vec<Track>),
    Albums(Vec<Album>),
    Artists(Vec<Artist>),
    Connected(String),
    ServerTracks { label: String, tracks: Vec<Track> },
    Playlists(Vec<Playlist>),
    Lyrics { key: String, lines: Vec<LyricLine> },
    Devices(Vec<OutputDeviceInfo>),
    Cover { key: String, bytes: Option<Vec<u8>> },
    Status(String),
}

struct AppState {
    config: Config,
    data_dir: PathBuf,
    player: Player,
    updates: Receiver<UiUpdate>,
    update_sender: Sender<UiUpdate>,
    local_tracks: Vec<Track>,
    server_tracks: Vec<Track>,
    displayed: Vec<Track>,
    albums: Vec<Album>,
    artists: Vec<Artist>,
    local_albums: Vec<Album>,
    local_artists: Vec<Artist>,
    stream_loaded: bool,
    playlists: Vec<Playlist>,
    lyrics: Vec<LyricLine>,
    lyric_active: Option<usize>,
    devices: Vec<OutputDeviceInfo>,
    started_at: std::time::Instant,
    permission_requested: bool,
    rescanned_after_permission: bool,
    queue: Vec<Track>,
    current: Option<usize>,
    shuffle: bool,
    repeat_mode: i32, // 0 off, 1 all, 2 one
    playing: bool,
    position_secs: f64,
    duration_secs: f64,
    disc_angle: f32,
    level: f32,
    scrobbled: bool,
    last_pipeline_update: Option<std::time::Instant>,
    /// Mirrored playback facts written by the player-event thread and
    /// the Android action handler (both UI-independent); tick() copies
    /// them into window properties when a window exists.
    output_info: String,
    bit_perfect_active: bool,
    status_message: Option<String>,
    ui_track_key: String,
}

type Shared = Arc<Mutex<AppState>>;

/// Process-global app state. The player, queue and config must outlive
/// the activity: when the user leaves the app, android_main returns
/// and the window is dropped, but playback (and the foreground
/// service) keep running against this state. Previously the state was
/// a local in run_inner, so leaving the app dropped the Player, the
/// engine thread saw its command channel disconnect, and playback
/// stopped.
static GLOBAL_STATE: std::sync::OnceLock<Shared> = std::sync::OnceLock::new();

fn global_state(data_dir: PathBuf, config: Config) -> (Shared, bool) {
    let mut first = false;
    let state = GLOBAL_STATE
        .get_or_init(|| {
            first = true;
            let (update_sender, updates) = std::sync::mpsc::channel::<UiUpdate>();
            let mut player = Player::new(config.audio.clone());
            let events = player.take_events();
            let state: Shared = Arc::new(Mutex::new(AppState {
                config: config.clone(),
                data_dir: data_dir.clone(),
                player,
                updates,
                update_sender,
                local_tracks: Vec::new(),
                server_tracks: Vec::new(),
                displayed: Vec::new(),
                albums: Vec::new(),
                artists: Vec::new(),
                local_albums: Vec::new(),
                local_artists: Vec::new(),
                stream_loaded: false,
                playlists: Vec::new(),
                lyrics: Vec::new(),
                lyric_active: None,
                devices: Vec::new(),
                started_at: std::time::Instant::now(),
                permission_requested: false,
                rescanned_after_permission: false,
                queue: Vec::new(),
                current: None,
                shuffle: false,
                repeat_mode: 0,
                playing: false,
                position_secs: 0.0,
                duration_secs: 0.0,
                disc_angle: 0.0,
                level: 0.0,
                scrobbled: false,
                last_pipeline_update: None,
                output_info: String::new(),
                bit_perfect_active: false,
                status_message: None,
                ui_track_key: String::new(),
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
        .clone();
    (state, first)
}

/// Dedicated player-event thread: position, scrobble threshold and
/// track-end auto-advance keep working with no activity/UI alive.
/// It only writes AppState; tick() mirrors that into the window.
fn player_event_loop(state: Shared, events: Receiver<PlayerEvent>) {
    while let Ok(event) = events.recv() {
        match event {
            PlayerEvent::Started {
                duration_secs,
                output_info,
                bit_perfect,
            } => {
                let mut state = state.lock().unwrap();
                if duration_secs > 0.0 {
                    state.duration_secs = duration_secs;
                }
                if !output_info.is_empty() {
                    state.output_info = output_info;
                }
                state.bit_perfect_active = bit_perfect;
            }
            PlayerEvent::OutputChanged {
                output_info,
                bit_perfect,
            } => {
                let mut state = state.lock().unwrap();
                state.status_message = Some(format!("Output: {output_info}"));
                state.output_info = output_info;
                state.bit_perfect_active = bit_perfect;
            }
            PlayerEvent::Position {
                secs,
                duration_secs,
            } => {
                let mut scrobble_id: Option<String> = None;
                {
                    let mut state = state.lock().unwrap();
                    state.position_secs = secs;
                    if duration_secs > 0.0 {
                        state.duration_secs = duration_secs;
                    }
                    // Standard scrobble rule: half the track or 4 minutes.
                    if state.playing && !state.scrobbled && state.duration_secs > 30.0 {
                        let threshold = (state.duration_secs / 2.0).min(240.0);
                        if secs >= threshold {
                            state.scrobbled = true;
                            if let Some(track) = current_track(&state) {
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
            PlayerEvent::Paused => {
                state.lock().unwrap().playing = false;
            }
            PlayerEvent::Resumed => {
                state.lock().unwrap().playing = true;
            }
            PlayerEvent::Ended => step_track_core(&state, 1, true),
            PlayerEvent::Error(message) => {
                let mut state = state.lock().unwrap();
                state.playing = false;
                state.status_message = Some(message);
            }
        }
    }
}

/// Notification / media-session actions, handled directly against the
/// global state on the delivering Java thread. No UI required.
#[cfg(target_os = "android")]
fn handle_android_action(state: &Shared, action: &str) {
    match action {
        "play" => {
            if !state.lock().unwrap().playing {
                toggle_play_core(state);
            }
        }
        "pause" => {
            if state.lock().unwrap().playing {
                toggle_play_core(state);
            }
        }
        "toggle" => toggle_play_core(state),
        "next" => step_track_core(state, 1, false),
        "previous" => previous_track_core(state),
        "stop" => {
            {
                let mut state = state.lock().unwrap();
                state.player.stop();
                state.playing = false;
            }
            android::stop_playback_service();
        }
        _ => {}
    }
}

pub fn run() {
    run_inner(None);
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    let internal_data = app.internal_data_path();
    if let Some(dir) = &internal_data {
        let _ = std::fs::create_dir_all(dir);
        install_panic_hook(dir);
        breadcrumb(dir, "android_main entered");
    }
    android::init(app.vm_as_ptr(), app.activity_as_ptr());
    // A recreated activity in the same process finds the platform
    // already set; that must not panic the launch.
    match slint::android::init(app) {
        Ok(()) => {}
        Err(error) => eprintln!("rustune: slint android init: {error:?}"),
    }
    if let Some(dir) = &internal_data {
        breadcrumb(dir, "slint init done, entering run_inner");
    }
    run_inner(internal_data);
}

fn breadcrumb(dir: &PathBuf, stage: &str) {
    eprintln!("rustune boot: {stage}");
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("boot.log"))
    {
        let _ = writeln!(file, "{stage}");
    }
}

fn run_inner(android_internal: Option<PathBuf>) {
    let data_dir = config::data_dir(android_internal);
    let _ = std::fs::create_dir_all(&data_dir);
    install_panic_hook(&data_dir);
    let previous_crash = read_previous_crash(&data_dir);
    breadcrumb(&data_dir, "run_inner: creating window");
    let window = AppWindow::new().expect("failed to create window");
    breadcrumb(&data_dir, "run_inner: window created");
    let config = Config::load(&data_dir);
    // State is process-global: a recreated activity reuses the same
    // player/queue instead of starting over (and killing playback).
    let (state, first_launch) = global_state(data_dir.clone(), config);
    let config = state.lock().unwrap().config.clone();

    #[cfg(target_os = "android")]
    {
        let action_state = state.clone();
        android::register_action_handler(Arc::new(move |action: String| {
            handle_android_action(&action_state, &action);
        }));
    }

    window.set_server_url(config.server_url.clone().into());
    window.set_username(config.username.clone().into());
    window.set_password(config.password.clone().into());
    window.set_bitrate(config.max_bit_rate_kbps as i32);
    window.set_configured(config.is_configured());
    apply_audio_ui(&window, &config);
    if let Some(crash) = previous_crash {
        window.set_status(format!("Previous crash: {crash}").into());
    } else if config.is_configured() {
        window.set_status(format!("Saved server: {}", config.server_url).into());
    }
    // Restore now-playing UI when returning to a still-playing app.
    sync_now_playing(&window, &state, true);
    {
        let state = state.lock().unwrap();
        window.set_playing(state.playing);
        window.set_shuffle(state.shuffle);
        window.set_repeat_mode(state.repeat_mode);
        if !state.output_info.is_empty() {
            window.set_output_info(state.output_info.clone().into());
        }
        window.set_bit_perfect_active(state.bit_perfect_active);
        if !state.local_tracks.is_empty() && window.get_mode() == 0 {
            window.set_context_label("LOCAL LIBRARY".into());
            refresh_track_model(&window, &state);
            refresh_artist_model(&window, &state);
            refresh_album_model(&window, &state);
        }
    }

    register_callbacks(&window, &state);

    // Poll player events, background results and Android actions.
    let timer = Timer::default();
    {
        let weak = window.as_weak();
        let state = state.clone();
        timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            if let Some(window) = weak.upgrade() {
                tick(&window, &state);
            }
        });
    }

    // Permission is requested from tick() after the window is up;
    // asking during startup (before the activity resumes) is one of
    // the suspected force-close triggers on some devices.
    if first_launch || state.lock().unwrap().local_tracks.is_empty() {
        load_local(&window, &state);
    }
    refresh_devices(&state);

    let boot_dir = state.lock().unwrap().data_dir.clone();
    breadcrumb(&boot_dir, "run_inner: entering event loop");
    window.run().expect("event loop failed");
    breadcrumb(&boot_dir, "run_inner: event loop finished");
    drop(timer);
}

fn register_callbacks(window: &AppWindow, state: &Shared) {
    macro_rules! on {
        ($method:ident, $handler:expr) => {{
            let weak = window.as_weak();
            let state = state.clone();
            window.$method(move |arg| {
                if let Some(window) = weak.upgrade() {
                    $handler(&window, &state, arg);
                }
            });
        }};
        ($method:ident, noarg, $handler:expr) => {{
            let weak = window.as_weak();
            let state = state.clone();
            window.$method(move || {
                if let Some(window) = weak.upgrade() {
                    $handler(&window, &state);
                }
            });
        }};
    }

    on!(on_set_mode, |window: &AppWindow, state: &Shared, mode: i32| {
        set_mode(window, state, mode)
    });
    on!(on_set_view, |window: &AppWindow, state: &Shared, view: i32| {
        set_view(window, state, view)
    });
    on!(on_artist_clicked, |window: &AppWindow, state: &Shared, index: i32| {
        open_artist(window, state, index as usize)
    });
    on!(on_connect_server, noarg, |window: &AppWindow, state: &Shared| {
        connect_server(window, state)
    });
    on!(on_refresh_current, noarg, |window: &AppWindow, state: &Shared| {
        refresh_current(window, state)
    });
    on!(on_track_clicked, |window: &AppWindow, state: &Shared, index: i32| {
        play_displayed(window, state, index as usize)
    });
    on!(on_album_clicked, |window: &AppWindow, state: &Shared, index: i32| {
        open_album(window, state, index as usize)
    });
    on!(on_play_pause, noarg, |window: &AppWindow, state: &Shared| {
        toggle_play(window, state)
    });
    on!(on_next_track, noarg, |window: &AppWindow, state: &Shared| {
        step_track(window, state, 1, false)
    });
    on!(on_previous_track, noarg, |window: &AppWindow, state: &Shared| {
        previous_track(window, state)
    });
    on!(on_toggle_shuffle, noarg, |window: &AppWindow, state: &Shared| {
        let mut state = state.lock().unwrap();
        state.shuffle = !state.shuffle;
        window.set_shuffle(state.shuffle);
    });
    on!(on_cycle_repeat, noarg, |window: &AppWindow, state: &Shared| {
        let mut state = state.lock().unwrap();
        state.repeat_mode = (state.repeat_mode + 1) % 3;
        window.set_repeat_mode(state.repeat_mode);
    });
    on!(on_seek, |window: &AppWindow, state: &Shared, ratio: f32| {
        let state = state.lock().unwrap();
        if state.duration_secs > 0.0 {
            state
                .player
                .seek((ratio.clamp(0.0, 1.0) as f64) * state.duration_secs);
        }
        let _ = window;
    });
    on!(on_search, |window: &AppWindow, state: &Shared, query: slint::SharedString| {
        search_current(window, state, query.to_string())
    });
    on!(on_random_songs, noarg, |window: &AppWindow, state: &Shared| {
        load_server_tracks(window, state, ServerList::Random)
    });
    on!(on_starred_songs, noarg, |window: &AppWindow, state: &Shared| {
        load_server_tracks(window, state, ServerList::Starred)
    });
    on!(on_rescan_local, noarg, |window: &AppWindow, state: &Shared| {
        #[cfg(target_os = "android")]
        android::request_permissions();
        load_local(window, state)
    });
    on!(on_save_server, noarg, |window: &AppWindow, state: &Shared| {
        save_server(window, state, false)
    });
    on!(on_test_server, noarg, |window: &AppWindow, state: &Shared| {
        save_server(window, state, true)
    });
    on!(on_playlist_clicked, |window: &AppWindow, state: &Shared, index: i32| {
        open_playlist(window, state, index as usize)
    });
    on!(on_playlist_delete, |window: &AppWindow, state: &Shared, index: i32| {
        delete_playlist(window, state, index as usize)
    });
    on!(on_create_playlist, |window: &AppWindow, state: &Shared, name: slint::SharedString| {
        create_playlist(window, state, name.to_string())
    });
    on!(on_add_current_to_playlist, |window: &AppWindow, state: &Shared, index: i32| {
        add_current_to_playlist(window, state, index as usize)
    });
    on!(on_toggle_lyrics, noarg, |window: &AppWindow, state: &Shared| {
        let show = !window.get_show_lyrics();
        window.set_show_lyrics(show);
        if show {
            let (empty, track, config) = {
                let state = state.lock().unwrap();
                (state.lyrics.is_empty(), current_track(&state), state.config.clone())
            };
            if empty {
                if let Some(track) = track {
                    fetch_lyrics(state, &track, &config);
                }
            }
            let position = state.lock().unwrap().position_secs;
            refresh_lyric_model(window, state, position, true);
        }
    });
    on!(on_select_device, |window: &AppWindow, state: &Shared, index: i32| {
        select_device(window, state, index)
    });
    on!(on_refresh_devices, noarg, |window: &AppWindow, state: &Shared| {
        refresh_devices(state);
        window.set_status("Refreshing output devices...".into());
    });
    on!(on_toggle_bit_perfect, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| audio.bit_perfect = !audio.bit_perfect)
    });
    on!(on_toggle_exclusive, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| audio.exclusive = !audio.exclusive)
    });
    on!(on_toggle_low_latency, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| audio.low_latency = !audio.low_latency)
    });
    on!(on_cycle_rate_mode, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| {
            audio.sample_rate_mode = (audio.sample_rate_mode + 1) % 3
        })
    });
    on!(on_cycle_fixed_rate, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| {
            audio.fixed_sample_rate = match audio.fixed_sample_rate {
                44_100 => 48_000,
                48_000 => 88_200,
                88_200 => 96_000,
                96_000 => 176_400,
                176_400 => 192_000,
                _ => 44_100,
            }
        })
    });
    on!(on_cycle_format, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| {
            audio.sample_format = (audio.sample_format + 1) % 3
        })
    });
    on!(on_cycle_buffer, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| {
            audio.buffer_mode = (audio.buffer_mode + 1) % 4
        })
    });
    on!(on_set_volume, |window: &AppWindow, state: &Shared, value: f32| {
        change_audio(window, state, |audio| audio.volume = value.clamp(0.0, 1.0))
    });
    on!(on_toggle_replay_gain, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| audio.replay_gain = !audio.replay_gain)
    });
    on!(on_toggle_eq, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| audio.eq_enabled = !audio.eq_enabled)
    });
    on!(on_set_balance, |window: &AppWindow, state: &Shared, value: f32| {
        change_audio(window, state, |audio| audio.balance = value.clamp(-1.0, 1.0))
    });
    on!(on_toggle_mono, noarg, |window: &AppWindow, state: &Shared| {
        change_audio(window, state, |audio| audio.mono = !audio.mono)
    });
    {
        let weak = window.as_weak();
        let state = state.clone();
        window.on_set_eq_band(move |index, value| {
            if let Some(window) = weak.upgrade() {
                change_audio(&window, &state, |audio| {
                    if let Some(band) = audio.eq_bands_db.get_mut(index as usize) {
                        *band = value.clamp(-12.0, 12.0);
                    }
                });
            }
        });
    }
    on!(on_set_bitrate, |window: &AppWindow, state: &Shared, kbps: i32| {
        let mut state = state.lock().unwrap();
        state.config.max_bit_rate_kbps = kbps.max(0) as u32;
        let _ = state.config.save(&state.data_dir.clone());
        window.set_bitrate(kbps);
        window.set_status(
            if kbps == 0 {
                "Streaming quality: original file".to_string()
            } else {
                format!("Streaming quality: transcode {kbps} kbps")
            }
            .into(),
        );
    });
}

/// LOCAL (0) and STREAM (1) are strictly separated: each mode only ever
/// shows its own track/artist/album lists.
fn set_mode(window: &AppWindow, state: &Shared, mode: i32) {
    window.set_mode(mode);
    if mode == 0 {
        if window.get_view() == 3 {
            window.set_view(0);
        }
        let empty = {
            let mut locked = state.lock().unwrap();
            locked.displayed = locked.local_tracks.clone();
            window.set_context_label("LOCAL LIBRARY".into());
            refresh_track_model(window, &locked);
            refresh_artist_model(window, &locked);
            refresh_album_model(window, &locked);
            locked.local_tracks.is_empty()
        };
        if empty {
            load_local(window, state);
        }
    } else {
        let (configured, loaded) = {
            let mut locked = state.lock().unwrap();
            locked.displayed = locked.server_tracks.clone();
            window.set_context_label("ALL SONGS".into());
            refresh_track_model(window, &locked);
            refresh_artist_model(window, &locked);
            refresh_album_model(window, &locked);
            (locked.config.is_configured(), locked.stream_loaded)
        };
        window.set_configured(configured);
        // First entry into STREAM with saved credentials loads the
        // whole library automatically, no button press needed.
        if configured && !loaded {
            load_all_stream_songs(window, state);
        }
    }
}

/// One menu, switchable views: 0 songs, 1 artists, 2 albums, 3 playlists.
fn set_view(window: &AppWindow, state: &Shared, view: i32) {
    window.set_view(view);
    let mode = window.get_mode();
    match view {
        0 => {
            let mut locked = state.lock().unwrap();
            if mode == 0 {
                locked.displayed = locked.local_tracks.clone();
                window.set_context_label("LOCAL LIBRARY".into());
            } else {
                locked.displayed = locked.server_tracks.clone();
                window.set_context_label("ALL SONGS".into());
            }
            refresh_track_model(window, &locked);
        }
        1 => {
            refresh_artist_model(window, &state.lock().unwrap());
            if mode == 1 && state.lock().unwrap().artists.is_empty() {
                load_artists(window, state);
            }
        }
        2 => {
            refresh_album_model(window, &state.lock().unwrap());
            if mode == 1 && state.lock().unwrap().albums.is_empty() {
                load_albums(window, state);
            }
        }
        3 => {
            if mode == 1 && state.lock().unwrap().playlists.is_empty() {
                load_playlists(window, state);
            }
        }
        _ => {}
    }
}

fn refresh_current(window: &AppWindow, state: &Shared) {
    let mode = window.get_mode();
    let view = window.get_view();
    if mode == 0 {
        #[cfg(target_os = "android")]
        android::request_permissions();
        load_local(window, state);
        return;
    }
    match view {
        1 => load_artists(window, state),
        2 => load_albums(window, state),
        3 => load_playlists(window, state),
        _ => load_all_stream_songs(window, state),
    }
}

/// Load every song the server offers: search3 with an empty query
/// (Navidrome and friends return the whole library), falling back to
/// 500 random songs when that comes back empty.
fn load_all_stream_songs(window: &AppWindow, state: &Shared) {
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status("Loading your server library...".into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let result = match client.search_songs("", 500) {
            Ok(tracks) if !tracks.is_empty() => Ok(tracks),
            Ok(_) => client.random_songs(500),
            Err(message) => Err(message),
        };
        let update = match result {
            Ok(tracks) => UiUpdate::ServerTracks {
                label: "ALL SONGS".to_string(),
                tracks,
            },
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

fn load_artists(window: &AppWindow, state: &Shared) {
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status("Loading artists from server...".into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let update = match client.artists() {
            Ok(artists) => UiUpdate::Artists(artists),
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

fn open_artist(window: &AppWindow, state: &Shared, index: usize) {
    if window.get_mode() == 0 {
        let artist = {
            let state = state.lock().unwrap();
            state.local_artists.get(index).cloned()
        };
        let Some(artist) = artist else { return };
        let mut locked = state.lock().unwrap();
        locked.displayed = locked
            .local_tracks
            .iter()
            .filter(|track| track.artist == artist.name)
            .cloned()
            .collect();
        window.set_view(0);
        window.set_context_label(format!("ARTIST — {}", artist.name.to_uppercase()).into());
        refresh_track_model(window, &locked);
        return;
    }
    let artist = {
        let state = state.lock().unwrap();
        state.artists.get(index).cloned()
    };
    let Some(artist) = artist else { return };
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status(format!("Loading songs by {}...", artist.name).into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let update = match client.search_songs(&artist.name, 500) {
            Ok(tracks) => UiUpdate::ServerTracks {
                label: format!("ARTIST — {}", artist.name.to_uppercase()),
                tracks,
            },
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

/// Search works in both modes: local filtering vs server search3.
fn search_current(window: &AppWindow, state: &Shared, query: String) {
    let query = query.trim().to_string();
    window.set_view(0);
    if window.get_mode() == 0 {
        let needle = query.to_lowercase();
        let mut locked = state.lock().unwrap();
        locked.displayed = if needle.is_empty() {
            locked.local_tracks.clone()
        } else {
            locked
                .local_tracks
                .iter()
                .filter(|track| {
                    track.title.to_lowercase().contains(&needle)
                        || track.artist.to_lowercase().contains(&needle)
                        || track.album.to_lowercase().contains(&needle)
                })
                .cloned()
                .collect()
        };
        window.set_context_label(
            if needle.is_empty() {
                "LOCAL LIBRARY".to_string()
            } else {
                format!("SEARCH: {}", query.to_uppercase())
            }
            .into(),
        );
        refresh_track_model(window, &locked);
        return;
    }
    if query.is_empty() {
        load_all_stream_songs(window, state);
        return;
    }
    search_server(window, state, query);
}

/// Derive local artists/albums by grouping the local library.
fn derive_local_groups(state: &mut AppState) {
    let mut artists: Vec<Artist> = Vec::new();
    let mut albums: Vec<Album> = Vec::new();
    for track in &state.local_tracks {
        match artists.iter_mut().find(|artist| artist.name == track.artist) {
            Some(artist) => artist.album_count += 1,
            None => artists.push(Artist {
                id: track.artist.clone(),
                name: track.artist.clone(),
                // For local artists this counts songs, shown as detail.
                album_count: 1,
            }),
        }
        if !track.album.is_empty() {
            match albums
                .iter_mut()
                .find(|album| album.name == track.album && album.artist == track.artist)
            {
                Some(album) => album.song_count += 1,
                None => albums.push(Album {
                    id: format!("{} — {}", track.artist, track.album),
                    name: track.album.clone(),
                    artist: track.artist.clone(),
                    year: None,
                    song_count: 1,
                    cover_id: None,
                }),
            }
        }
    }
    artists.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    albums.sort_by(|a, b| {
        a.artist
            .to_lowercase()
            .cmp(&b.artist.to_lowercase())
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    state.local_artists = artists;
    state.local_albums = albums;
}

fn refresh_artist_model(window: &AppWindow, state: &AppState) {
    let local = window.get_mode() == 0;
    let source = if local {
        &state.local_artists
    } else {
        &state.artists
    };
    let items: Vec<ArtistItem> = source
        .iter()
        .map(|artist| ArtistItem {
            name: artist.name.clone().into(),
            detail: if local {
                format!("{} songs", artist.album_count)
            } else if artist.album_count > 0 {
                format!("{} albums", artist.album_count)
            } else {
                "Artist".to_string()
            }
            .into(),
            initial: artist
                .name
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "R".to_string())
                .into(),
        })
        .collect();
    window.set_artists(ModelRc::new(VecModel::from(items)));
}

fn load_local(window: &AppWindow, state: &Shared) {
    window.set_busy(true);
    window.set_status("Scanning local music folders...".into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let tracks = library::scan_local(&library::default_roots());
        let _ = sender.send(UiUpdate::LocalTracks(tracks));
    });
}

fn client(state: &Shared) -> Result<subsonic::Client, String> {
    let config = state.lock().unwrap().config.clone();
    if !config.is_configured() {
        return Err("Server is not configured yet. Enter your credentials in STREAM mode or Settings.".to_string());
    }
    subsonic::Client::from_config(&config)
}

fn load_albums(window: &AppWindow, state: &Shared) {
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status("Loading albums from server...".into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let update = match client.album_list("newest", 100, 0) {
            Ok(albums) => UiUpdate::Albums(albums),
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

enum ServerList {
    Random,
    Starred,
}

fn load_server_tracks(window: &AppWindow, state: &Shared, kind: ServerList) {
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let (label, result) = match kind {
            ServerList::Random => ("SHUFFLE ALL", client.random_songs(500)),
            ServerList::Starred => ("FAVORITES", client.starred_songs()),
        };
        let update = match result {
            Ok(tracks) => UiUpdate::ServerTracks {
                label: label.to_string(),
                tracks,
            },
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

fn search_server(window: &AppWindow, state: &Shared, query: String) {
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status(format!("Searching for \"{query}\"...").into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let update = match client.search_songs(&query, 500) {
            Ok(tracks) => UiUpdate::ServerTracks {
                label: format!("SEARCH: {}", query.to_uppercase()),
                tracks,
            },
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

fn open_album(window: &AppWindow, state: &Shared, index: usize) {
    if window.get_mode() == 0 {
        let album = {
            let state = state.lock().unwrap();
            state.local_albums.get(index).cloned()
        };
        let Some(album) = album else { return };
        let mut locked = state.lock().unwrap();
        locked.displayed = locked
            .local_tracks
            .iter()
            .filter(|track| track.album == album.name && track.artist == album.artist)
            .cloned()
            .collect();
        window.set_view(0);
        window.set_context_label(format!("ALBUM — {}", album.name.to_uppercase()).into());
        refresh_track_model(window, &locked);
        return;
    }
    let album = {
        let state = state.lock().unwrap();
        state.albums.get(index).cloned()
    };
    let Some(album) = album else { return };
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status(format!("Loading album {}...", album.name).into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let update = match client.album_tracks(&album.id) {
            Ok(tracks) => UiUpdate::ServerTracks {
                label: format!("ALBUM — {}", album.name.to_uppercase()),
                tracks,
            },
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

fn save_server(window: &AppWindow, state: &Shared, test: bool) {
    {
        let mut state = state.lock().unwrap();
        let changed = state.config.server_url != window.get_server_url().to_string()
            || state.config.username != window.get_username().to_string()
            || state.config.password != window.get_password().to_string();
        state.config.server_url = window.get_server_url().to_string();
        state.config.username = window.get_username().to_string();
        state.config.password = window.get_password().to_string();
        if changed {
            // Different server/account: drop cached stream lists so the
            // next STREAM entry reloads from the new server.
            state.stream_loaded = false;
            state.server_tracks.clear();
            state.artists.clear();
            state.albums.clear();
            state.playlists.clear();
        }
        if let Err(message) = state.config.save(&state.data_dir.clone()) {
            window.set_status(format!("Failed to save: {message}").into());
            return;
        }
        window.set_configured(state.config.is_configured());
    }
    if !test {
        window.set_status("Server settings saved.".into());
        return;
    }
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status("Contacting server...".into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let message = match client.ping() {
            Ok(info) => format!(
                "Connected to {} {}{}.",
                info.server_type,
                info.server_version,
                if info.open_subsonic {
                    " (OpenSubsonic)"
                } else {
                    ""
                }
            ),
            Err(message) => message,
        };
        let _ = sender.send(UiUpdate::Status(message));
    });
}

/// STREAM login card: save credentials, verify with ping, then load the
/// whole library automatically.
fn connect_server(window: &AppWindow, state: &Shared) {
    {
        let mut state = state.lock().unwrap();
        state.config.server_url = window.get_server_url().to_string();
        state.config.username = window.get_username().to_string();
        state.config.password = window.get_password().to_string();
        if let Err(message) = state.config.save(&state.data_dir.clone()) {
            window.set_status(format!("Failed to save: {message}").into());
            return;
        }
    }
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status("Connecting to your server...".into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let update = match client.ping() {
            Ok(info) => UiUpdate::Connected(format!(
                "Connected to {} {}{}.",
                info.server_type,
                info.server_version,
                if info.open_subsonic {
                    " (OpenSubsonic)"
                } else {
                    ""
                }
            )),
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

fn play_displayed(window: &AppWindow, state: &Shared, index: usize) {
    {
        let mut state = state.lock().unwrap();
        if index >= state.displayed.len() {
            return;
        }
        state.queue = state.displayed.clone();
        state.current = Some(index);
    }
    start_current_core(state);
    sync_now_playing(window, state, true);
    sync_status(window, state);
}

fn current_track(state: &AppState) -> Option<Track> {
    state
        .current
        .and_then(|index| state.queue.get(index).cloned())
}

fn track_key(track: &Track) -> String {
    match &track.source {
        TrackSource::Local(path) => format!("local:{}", path.display()),
        TrackSource::Server(id) => format!("server:{id}"),
    }
}

/// Windowless: starts the current queue track, updates the Android
/// service, and records status in state. Safe to call from the
/// player-event thread and the Android action handler, i.e. while no
/// activity exists. That is what makes background playback and
/// notification controls work.
fn start_current_core(state: &Shared) {
    let (track, data_dir, config) = {
        let mut state = state.lock().unwrap();
        let Some(track) = current_track(&state) else {
            return;
        };
        state.position_secs = 0.0;
        state.duration_secs = track.duration_secs;
        state.scrobbled = false;
        state.lyrics.clear();
        state.lyric_active = None;
        state.playing = true;
        (track, state.data_dir.clone(), state.config.clone())
    };

    fetch_cover(state, &track, &config);
    fetch_lyrics(state, &track, &config);
    update_android_service(state, &track, true);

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
            // Report "now playing" to the server.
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
            let cache_path = data_dir
                .join("cache")
                .join(format!("{safe_id}.{extension}"));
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
                        // Progressive streaming: decoding starts while
                        // the file is still downloading, and the bytes
                        // are written through to the cache.
                        let (url_template, stream_extension) =
                            client.stream_url_template(id);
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
    state.lock().unwrap().status_message = Some(status);
}

fn source_info(track: &Track) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(suffix) = &track.suffix {
        parts.push(suffix.to_uppercase());
    }
    if let Some(rate) = track.sample_rate {
        if rate % 1000 == 0 {
            parts.push(format!("{} kHz", rate / 1000));
        } else {
            parts.push(format!("{:.1} kHz", rate as f64 / 1000.0));
        }
    }
    if let Some(depth) = track.bit_depth {
        parts.push(format!("{depth}-bit"));
    }
    if let Some(bit_rate) = track.bit_rate_kbps {
        parts.push(format!("{bit_rate} kbps"));
    }
    parts.join(" · ")
}

fn fetch_cover(state: &Shared, track: &Track, config: &Config) {
    let sender = state.lock().unwrap().update_sender.clone();
    let key = track_key(track);
    match &track.source {
        TrackSource::Local(path) => {
            let path = path.clone();
            std::thread::spawn(move || {
                let bytes = library::embedded_cover(&path);
                let _ = sender.send(UiUpdate::Cover { key, bytes });
            });
        }
        TrackSource::Server(_) => {
            let Some(cover_id) = track.cover_id.clone() else {
                return;
            };
            let Ok(client) = subsonic::Client::from_config(config) else {
                return;
            };
            std::thread::spawn(move || {
                let bytes = client.cover_art(&cover_id, 512).ok();
                let _ = sender.send(UiUpdate::Cover { key, bytes });
            });
        }
    }
}

/// Copy now-playing facts from state into the window. With
/// `force = false` it only does work when the track changed (e.g.
/// auto-advanced in the background), so tick() can call it cheaply.
fn sync_now_playing(window: &AppWindow, state: &Shared, force: bool) {
    let (track, position, duration) = {
        let mut state = state.lock().unwrap();
        let track = current_track(&state);
        let key = track.as_ref().map(track_key).unwrap_or_default();
        if !force && key == state.ui_track_key {
            return;
        }
        state.ui_track_key = key;
        (track, state.position_secs, state.duration_secs)
    };
    let Some(track) = track else {
        window.set_has_track(false);
        return;
    };
    window.set_now_title(track.title.clone().into());
    window.set_now_artist(
        if track.album.is_empty() {
            track.artist.clone()
        } else {
            format!("{} — {}", track.artist, track.album)
        }
        .into(),
    );
    window.set_has_track(true);
    window.set_source_info(source_info(&track).into());
    window.set_has_cover(false);
    window.set_lyrics(ModelRc::new(VecModel::from(Vec::<LyricItem>::new())));
    window.set_position_text(format_duration(position).into());
    window.set_duration_text(format_duration(duration).into());
    if duration > 0.0 {
        window.set_progress((position / duration).clamp(0.0, 1.0) as f32);
    }
    refresh_track_model(window, &state.lock().unwrap());
    // Cover/lyrics results may already be queued; if not, refetch so
    // returning to the app does not show a blank disc.
    let config = state.lock().unwrap().config.clone();
    fetch_cover(state, &track, &config);
}

fn sync_status(window: &AppWindow, state: &Shared) {
    if let Some(message) = state.lock().unwrap().status_message.take() {
        window.set_status(message.into());
    }
}

fn toggle_play(window: &AppWindow, state: &Shared) {
    toggle_play_core(state);
    window.set_playing(state.lock().unwrap().playing);
    sync_now_playing(window, state, false);
    sync_status(window, state);
}

fn toggle_play_core(state: &Shared) {
    let (has_current, playing, displayed_empty) = {
        let state = state.lock().unwrap();
        (
            state.current.is_some(),
            state.playing,
            state.displayed.is_empty(),
        )
    };
    if !has_current {
        if !displayed_empty {
            {
                let mut state = state.lock().unwrap();
                state.queue = state.displayed.clone();
                state.current = Some(0);
            }
            start_current_core(state);
        }
        return;
    }
    if playing {
        state.lock().unwrap().player.pause();
        state.lock().unwrap().playing = false;
    } else {
        state.lock().unwrap().player.resume();
        state.lock().unwrap().playing = true;
    }
    if let Some(track) = current_track(&state.lock().unwrap()) {
        update_android_service(state, &track, !playing);
    }
}

fn step_track(window: &AppWindow, state: &Shared, direction: i32, automatic: bool) {
    step_track_core(state, direction, automatic);
    window.set_playing(state.lock().unwrap().playing);
    sync_now_playing(window, state, true);
    sync_status(window, state);
}

fn step_track_core(state: &Shared, direction: i32, automatic: bool) {
    let next_index = {
        let state = state.lock().unwrap();
        let Some(current) = state.current else {
            return;
        };
        if state.queue.is_empty() {
            return;
        }
        if automatic && state.repeat_mode == 2 {
            Some(current)
        } else if state.shuffle && state.queue.len() > 1 {
            let mut rng = Rng::new();
            let mut index = rng.below(state.queue.len());
            while index == current {
                index = rng.below(state.queue.len());
            }
            Some(index)
        } else {
            let candidate = current as i32 + direction;
            if candidate < 0 {
                Some(state.queue.len() - 1)
            } else if candidate as usize >= state.queue.len() {
                if automatic && state.repeat_mode == 0 {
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
            start_current_core(state);
        }
        None => {
            {
                let mut state = state.lock().unwrap();
                state.player.stop();
                state.playing = false;
                state.status_message = Some("Queue finished.".to_string());
            }
            #[cfg(target_os = "android")]
            android::stop_playback_service();
        }
    }
}

fn previous_track(window: &AppWindow, state: &Shared) {
    previous_track_core(state);
    sync_now_playing(window, state, true);
    sync_status(window, state);
}

fn previous_track_core(state: &Shared) {
    let position = state.lock().unwrap().position_secs;
    if position > 3.0 {
        state.lock().unwrap().player.seek(0.0);
        return;
    }
    step_track_core(state, -1, false);
}

fn update_android_service(state: &Shared, track: &Track, playing: bool) {
    #[cfg(target_os = "android")]
    {
        let (position, duration) = {
            let state = state.lock().unwrap();
            (state.position_secs, state.duration_secs)
        };
        android::update_playback_service(
            &track.title,
            &track.artist,
            &track.album,
            playing,
            position,
            duration,
        );
    }
    #[cfg(not(target_os = "android"))]
    let _ = (state, track, playing);
}

fn refresh_track_model(window: &AppWindow, state: &AppState) {
    let active_key = current_track(state).map(|track| track_key(&track));
    let items: Vec<TrackItem> = state
        .displayed
        .iter()
        .map(|track| TrackItem {
            title: track.title.clone().into(),
            artist: track.artist.clone().into(),
            album: track.album.clone().into(),
            duration: format_duration(track.duration_secs).into(),
            active: active_key.as_deref() == Some(track_key(track).as_str()),
            server: track.is_server(),
        })
        .collect();
    window.set_tracks(ModelRc::new(VecModel::from(items)));
}

fn refresh_album_model(window: &AppWindow, state: &AppState) {
    let source = if window.get_mode() == 0 {
        &state.local_albums
    } else {
        &state.albums
    };
    let items: Vec<AlbumItem> = source
        .iter()
        .map(|album| {
            let mut detail = album.artist.clone();
            if let Some(year) = album.year {
                detail.push_str(&format!(" · {year}"));
            }
            if album.song_count > 0 {
                detail.push_str(&format!(" · {} songs", album.song_count));
            }
            AlbumItem {
                name: album.name.clone().into(),
                artist: album.artist.clone().into(),
                detail: detail.into(),
                initial: album
                    .name
                    .chars()
                    .next()
                    .map(|c| c.to_uppercase().to_string())
                    .unwrap_or_else(|| "R".to_string())
                    .into(),
            }
        })
        .collect();
    window.set_albums(ModelRc::new(VecModel::from(items)));
}

fn install_panic_hook(data_dir: &PathBuf) {
    let log_path = data_dir.join("crash.log");
    std::panic::set_hook(Box::new(move |info| {
        let message = format!("{info}\n");
        eprintln!("rustune panic: {message}");
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = file.write_all(message.as_bytes());
        }
    }));
}

fn read_previous_crash(data_dir: &PathBuf) -> Option<String> {
    let path = data_dir.join("crash.log");
    let text = std::fs::read_to_string(&path).ok()?;
    let first = text.lines().next()?.trim().to_string();
    if first.is_empty() {
        return None;
    }
    // Keep it for inspection but do not report it again next launch.
    let _ = std::fs::rename(&path, data_dir.join("crash.log.old"));
    Some(first.chars().take(160).collect())
}

fn apply_audio_ui(window: &AppWindow, config: &Config) {
    let audio = &config.audio;
    window.set_bit_perfect(audio.bit_perfect);
    window.set_exclusive(audio.exclusive);
    window.set_low_latency(audio.low_latency);
    window.set_sample_rate_mode(audio.sample_rate_mode as i32);
    window.set_fixed_rate(audio.fixed_sample_rate as i32);
    window.set_sample_format(audio.sample_format as i32);
    window.set_buffer_mode(audio.buffer_mode as i32);
    window.set_volume(audio.volume);
    window.set_replay_gain(audio.replay_gain);
    window.set_eq_enabled(audio.eq_enabled);
    window.set_eq_bands(ModelRc::new(VecModel::from(audio.eq_bands_db.to_vec())));
    window.set_balance(audio.balance);
    window.set_mono(audio.mono);
}

fn change_audio(
    window: &AppWindow,
    state: &Shared,
    change: impl FnOnce(&mut player::AudioSettings),
) {
    let (config, settings) = {
        let mut state = state.lock().unwrap();
        change(&mut state.config.audio);
        state.config.audio.snap();
        let _ = state.config.save(&state.data_dir.clone());
        (state.config.clone(), state.config.audio.clone())
    };
    state.lock().unwrap().player.apply_settings(settings);
    apply_audio_ui(window, &config);
}

fn refresh_devices(state: &Shared) {
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let devices = player::list_output_devices();
        let _ = sender.send(UiUpdate::Devices(devices));
    });
}

fn refresh_device_model(window: &AppWindow, state: &AppState) {
    let mut labels = vec!["System default (automatic routing)".to_string()];
    labels.extend(state.devices.iter().map(|device| device.label.clone()));
    let selected = state
        .devices
        .iter()
        .position(|device| device.id == state.config.audio.output_device_id)
        .map(|index| index as i32 + 1)
        .unwrap_or(0);
    window.set_output_devices(ModelRc::new(VecModel::from(
        labels
            .into_iter()
            .map(slint::SharedString::from)
            .collect::<Vec<_>>(),
    )));
    window.set_selected_device(selected);
}

fn select_device(window: &AppWindow, state: &Shared, index: i32) {
    let (id, name) = {
        let state = state.lock().unwrap();
        if index <= 0 {
            (String::new(), String::new())
        } else {
            match state.devices.get((index - 1) as usize) {
                Some(device) => (device.id.clone(), device.label.clone()),
                None => return,
            }
        }
    };
    change_audio(window, state, |audio| {
        audio.output_device_id = id;
        audio.output_device_name = name;
    });
    refresh_device_model(window, &state.lock().unwrap());
    window.set_status("Output device selected; applies to the next track, or immediately while playing.".into());
}

fn load_playlists(window: &AppWindow, state: &Shared) {
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status("Loading playlists from server...".into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let update = match client.playlists() {
            Ok(playlists) => UiUpdate::Playlists(playlists),
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

fn refresh_playlist_model(window: &AppWindow, state: &AppState) {
    let items: Vec<PlaylistItem> = state
        .playlists
        .iter()
        .map(|playlist| PlaylistItem {
            name: playlist.name.clone().into(),
            detail: format!(
                "{} songs · {}",
                playlist.song_count,
                format_duration(playlist.duration_secs)
            )
            .into(),
        })
        .collect();
    window.set_playlists(ModelRc::new(VecModel::from(items)));
}

fn open_playlist(window: &AppWindow, state: &Shared, index: usize) {
    let playlist = {
        let state = state.lock().unwrap();
        state.playlists.get(index).cloned()
    };
    let Some(playlist) = playlist else { return };
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    window.set_status(format!("Loading playlist {}...", playlist.name).into());
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        let update = match client.playlist_tracks(&playlist.id) {
            Ok(tracks) => UiUpdate::ServerTracks {
                label: format!("PLAYLIST — {}", playlist.name.to_uppercase()),
                tracks,
            },
            Err(message) => UiUpdate::Status(message),
        };
        let _ = sender.send(update);
    });
}

/// Run a playlist mutation, then reload the list and report the result.
fn playlist_action(
    window: &AppWindow,
    state: &Shared,
    action: impl FnOnce(&subsonic::Client) -> Result<String, String> + Send + 'static,
) {
    let client = match client(state) {
        Ok(client) => client,
        Err(message) => {
            window.set_status(message.into());
            return;
        }
    };
    window.set_busy(true);
    let sender = state.lock().unwrap().update_sender.clone();
    std::thread::spawn(move || {
        match action(&client) {
            Ok(message) => {
                if let Ok(playlists) = client.playlists() {
                    let _ = sender.send(UiUpdate::Playlists(playlists));
                }
                let _ = sender.send(UiUpdate::Status(message));
            }
            Err(message) => {
                let _ = sender.send(UiUpdate::Status(message));
            }
        }
    });
}

fn create_playlist(window: &AppWindow, state: &Shared, name: String) {
    let name = name.trim().to_string();
    if name.is_empty() {
        window.set_status("Enter a playlist name first.".into());
        return;
    }
    let song_ids: Vec<String> = {
        let state = state.lock().unwrap();
        let source = if state.queue.is_empty() {
            &state.server_tracks
        } else {
            &state.queue
        };
        source
            .iter()
            .filter_map(|track| match &track.source {
                TrackSource::Server(id) => Some(id.clone()),
                TrackSource::Local(_) => None,
            })
            .collect()
    };
    if song_ids.is_empty() {
        window.set_status("The queue has no server songs; play or open a server song list first.".into());
        return;
    }
    let count = song_ids.len();
    window.set_playlist_name("".into());
    playlist_action(window, state, move |client| {
        client.create_playlist(&name, &song_ids)?;
        Ok(format!("Playlist '{name}' created with {count} songs."))
    });
}

fn delete_playlist(window: &AppWindow, state: &Shared, index: usize) {
    let playlist = {
        let state = state.lock().unwrap();
        state.playlists.get(index).cloned()
    };
    let Some(playlist) = playlist else { return };
    playlist_action(window, state, move |client| {
        client.delete_playlist(&playlist.id)?;
        Ok(format!("Playlist '{}' deleted.", playlist.name))
    });
}

fn add_current_to_playlist(window: &AppWindow, state: &Shared, index: usize) {
    let (playlist, song_id) = {
        let state = state.lock().unwrap();
        let playlist = state.playlists.get(index).cloned();
        let song_id = current_track(&state).and_then(|track| match track.source {
            TrackSource::Server(id) => Some(id),
            TrackSource::Local(_) => None,
        });
        (playlist, song_id)
    };
    let (Some(playlist), Some(song_id)) = (playlist, song_id) else {
        window.set_status("Play a server song first to add it to a playlist.".into());
        return;
    };
    playlist_action(window, state, move |client| {
        client.add_to_playlist(&playlist.id, &[song_id])?;
        Ok(format!("Song added to playlist '{}'.", playlist.name))
    });
}

fn fetch_lyrics(state: &Shared, track: &Track, config: &Config) {
    let sender = state.lock().unwrap().update_sender.clone();
    let key = track_key(track);
    match &track.source {
        TrackSource::Local(path) => {
            let path = path.clone();
            std::thread::spawn(move || {
                let lines = library::embedded_lyrics(&path).unwrap_or_default();
                let _ = sender.send(UiUpdate::Lyrics { key, lines });
            });
        }
        TrackSource::Server(id) => {
            let Ok(client) = subsonic::Client::from_config(config) else {
                return;
            };
            let (id, artist, title) = (id.clone(), track.artist.clone(), track.title.clone());
            std::thread::spawn(move || {
                let lines = client.lyrics(&id, &artist, &title).unwrap_or_default();
                let _ = sender.send(UiUpdate::Lyrics { key, lines });
            });
        }
    }
}

fn refresh_lyric_model(window: &AppWindow, state: &Shared, position_secs: f64, force: bool) {
    let items = {
        let mut state = state.lock().unwrap();
        if state.lyrics.is_empty() {
            return;
        }
        let position_ms = (position_secs * 1000.0) as i64;
        let active = state
            .lyrics
            .iter()
            .rposition(|line| line.start_ms.map(|start| start <= position_ms).unwrap_or(false));
        if !force && active == state.lyric_active {
            return;
        }
        state.lyric_active = active;
        state
            .lyrics
            .iter()
            .enumerate()
            .map(|(index, line)| LyricItem {
                text: line.text.clone().into(),
                active: Some(index) == active,
            })
            .collect::<Vec<_>>()
    };
    window.set_lyrics(ModelRc::new(VecModel::from(items)));
}


fn tick(window: &AppWindow, state: &Shared) {
    // Delayed runtime-permission request, once the activity is resumed.
    #[cfg(target_os = "android")]
    {
        let (request, rescan) = {
            let mut state = state.lock().unwrap();
            let elapsed = state.started_at.elapsed();
            let request = !state.permission_requested
                && elapsed > Duration::from_millis(1200);
            if request {
                state.permission_requested = true;
            }
            let rescan = state.permission_requested
                && !state.rescanned_after_permission
                && state.local_tracks.is_empty()
                && elapsed > Duration::from_millis(4500);
            if rescan {
                state.rescanned_after_permission = true;
            }
            (request, rescan)
        };
        if request {
            android::request_permissions();
        }
        if rescan {
            load_local(window, state);
        }
    }

    // Background results.
    loop {
        let update = {
            let state = state.lock().unwrap();
            state.updates.try_recv()
        };
        let Ok(update) = update else { break };
        window.set_busy(false);
        match update {
            UiUpdate::LocalTracks(tracks) => {
                let count = tracks.len();
                let mut state = state.lock().unwrap();
                state.local_tracks = tracks;
                derive_local_groups(&mut state);
                if window.get_mode() == 0 {
                    state.displayed = state.local_tracks.clone();
                    window.set_context_label("LOCAL LIBRARY".into());
                    refresh_track_model(window, &state);
                    refresh_artist_model(window, &state);
                    refresh_album_model(window, &state);
                }
                window.set_status(
                    if count == 0 {
                        "No local songs found in the Music/Download folders.".to_string()
                    } else {
                        format!("{count} local songs found.")
                    }
                    .into(),
                );
            }
            UiUpdate::Albums(albums) => {
                let count = albums.len();
                let mut state = state.lock().unwrap();
                state.albums = albums;
                refresh_album_model(window, &state);
                window.set_status(format!("{count} albums from server.").into());
            }
            UiUpdate::Artists(artists) => {
                let count = artists.len();
                let mut state = state.lock().unwrap();
                state.artists = artists;
                refresh_artist_model(window, &state);
                window.set_status(format!("{count} artists from server.").into());
            }
            UiUpdate::Connected(message) => {
                window.set_configured(true);
                window.set_mode(1);
                window.set_view(0);
                window.set_status(message.into());
                load_all_stream_songs(window, state);
            }
            UiUpdate::ServerTracks { label, mut tracks } => {
                // Drop duplicate server ids (some servers repeat songs
                // across album/search responses).
                let mut seen = std::collections::HashSet::new();
                tracks.retain(|track| seen.insert(track_key(track)));
                let count = tracks.len();
                let mut state = state.lock().unwrap();
                state.server_tracks = tracks.clone();
                state.displayed = tracks;
                state.stream_loaded = true;
                window.set_mode(1);
                window.set_view(0);
                window.set_context_label(label.into());
                refresh_track_model(window, &state);
                window.set_status(format!("{count} songs from server.").into());
            }
            UiUpdate::Playlists(playlists) => {
                let count = playlists.len();
                let mut state = state.lock().unwrap();
                state.playlists = playlists;
                refresh_playlist_model(window, &state);
                window.set_status(format!("{count} playlists on server.").into());
            }
            UiUpdate::Lyrics { key, lines } => {
                let is_current = {
                    let mut state = state.lock().unwrap();
                    let is_current = current_track(&state)
                        .map(|track| track_key(&track) == key)
                        .unwrap_or(false);
                    if is_current {
                        state.lyrics = lines;
                        state.lyric_active = None;
                    }
                    is_current
                };
                if is_current {
                    let position = state.lock().unwrap().position_secs;
                    refresh_lyric_model(window, state, position, true);
                }
            }
            UiUpdate::Devices(devices) => {
                let mut state = state.lock().unwrap();
                state.devices = devices;
                refresh_device_model(window, &state);
            }
            UiUpdate::Cover { key, bytes } => {
                let is_current = {
                    let state = state.lock().unwrap();
                    current_track(&state)
                        .map(|track| track_key(&track) == key)
                        .unwrap_or(false)
                };
                if is_current {
                    if let Some(bytes) = bytes {
                        if let Ok(image) = image::load_from_memory(&bytes) {
                            let rgba = image.to_rgba8();
                            let (width, height) = rgba.dimensions();
                            let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                                rgba.as_raw().as_slice(),
                                width,
                                height,
                            );
                            window.set_cover(slint::Image::from_rgba8(buffer));
                            window.set_has_cover(true);
                        }
                    }
                }
            }
            UiUpdate::Status(message) => {
                window.set_status(message.into());
            }
        }
    }

    // Mirror UI-independent playback state (player-event thread and
    // Android action handler write it; this only copies it across).
    sync_now_playing(window, state, false);
    sync_status(window, state);
    {
        let (playing, position, duration, output_info, bit_perfect) = {
            let state = state.lock().unwrap();
            (
                state.playing,
                state.position_secs,
                state.duration_secs,
                state.output_info.clone(),
                state.bit_perfect_active,
            )
        };
        window.set_playing(playing);
        window.set_bit_perfect_active(bit_perfect);
        if !output_info.is_empty() {
            window.set_output_info(output_info.into());
        }
        window.set_position_text(format_duration(position).into());
        if duration > 0.0 {
            window.set_duration_text(format_duration(duration).into());
            window.set_progress((position / duration).clamp(0.0, 1.0) as f32);
        }
        if window.get_show_lyrics() {
            refresh_lyric_model(window, state, position, false);
        }
    }

    // Disc rotation + VU meter decay.
    let (angle, level) = {
        let mut state = state.lock().unwrap();
        if state.playing {
            state.disc_angle = (state.disc_angle + 3.0) % 360.0;
        }
        let raw = state.player.level().clamp(0.0, 1.0);
        state.level = raw.max(state.level * 0.82);
        if !state.playing {
            state.level *= 0.7;
        }
        (state.disc_angle, state.level)
    };
    window.set_disc_angle(angle);
    window.set_level(level);

    // Live audio-pipeline panel, refreshed about twice a second.
    if window.get_show_player() && window.get_show_pipeline() {
        let due = {
            let mut state = state.lock().unwrap();
            let due = state
                .last_pipeline_update
                .map(|last| last.elapsed() >= Duration::from_millis(500))
                .unwrap_or(true);
            if due {
                state.last_pipeline_update = Some(std::time::Instant::now());
            }
            due
        };
        if due {
            let stats = state.lock().unwrap().player.pipeline_stats();
            window.set_pipeline_text(format_pipeline(&stats).into());
            let items: Vec<VerdictItem> = stats
                .verdict()
                .into_iter()
                .map(|(label, ok, detail)| VerdictItem {
                    label: label.into(),
                    ok,
                    detail: detail.into(),
                })
                .collect();
            window.set_verdict(ModelRc::new(VecModel::from(items)));
            window.set_bit_perfect_active(stats.is_bit_perfect());
        }
    }
}

fn format_pipeline(stats: &PipelineStats) -> String {
    let opt_i32 = |value: Option<i32>| {
        value
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    };
    let depth = stats
        .source_bit_depth
        .map(|depth| format!("{depth}-bit"))
        .unwrap_or_else(|| "depth unknown".to_string());
    let codec = if stats.source_codec.is_empty() {
        "unknown codec".to_string()
    } else {
        stats.source_codec.clone()
    };
    let resampler = if stats.resampler_active {
        format!(
            "ACTIVE {} -> {} Hz (ratio {:.4})",
            stats.source_rate,
            stats.output_rate,
            stats.source_rate as f64 / stats.output_rate.max(1) as f64
        )
    } else if stats.dsp_bypass {
        "BYPASS (bit-perfect)".to_string()
    } else {
        "bypass (rates identical)".to_string()
    };
    let eq = if stats.dsp_bypass {
        "BYPASS".to_string()
    } else if stats.eq_active {
        format!(
            "ON [{:.0} {:.0} {:.0} {:.0} {:.0} dB]",
            stats.eq_bands_db[0],
            stats.eq_bands_db[1],
            stats.eq_bands_db[2],
            stats.eq_bands_db[3],
            stats.eq_bands_db[4]
        )
    } else {
        "off".to_string()
    };
    let replay_gain = if stats.dsp_bypass {
        "BYPASS".to_string()
    } else if stats.replay_gain_active {
        format!("{:+.1} dB applied", stats.replay_gain_db.unwrap_or(0.0))
    } else {
        "off".to_string()
    };
    let gain_stage = if stats.dsp_bypass {
        "volume/balance/mono BYPASS (unity)".to_string()
    } else {
        format!(
            "volume {:.2} · balance {:.2} · mono {}",
            stats.volume,
            stats.balance,
            if stats.mono { "on" } else { "off" }
        )
    };
    let xrun = match stats.xrun_count {
        Some(count) => format!("XRUN (AAudio)  {count}"),
        None => format!(
            "UNDERRUN      {} callbacks, {} silence frames (ring starved)",
            stats.underrun_callbacks, stats.silence_frames
        ),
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
         EQ        {eq}\n\
         REPLAYGAIN {replay_gain}\n\
         GAIN      {gain_stage}\n\
         OUTPUT    {} · {} Hz · {} · {} ch\n\
         DEVICE ID {}\n\
         MODE      {} · performance {} · state {}\n\
         BUFFER    capacity {} fr · size {} fr · callback {} fr · burst {} fr\n\
         RING      {:.0}% full\n\
         {xrun}\n\
         RENDERED  {} frames · peak {:.1} dBFS · {}\n\
         {attempts}",
        stats.source_rate,
        stats.source_channels,
        stats.decoder_rate,
        stats.output_device_label,
        stats.output_rate,
        stats.output_format,
        stats.output_channels,
        if stats.output_device_id.is_empty() {
            "system default".to_string()
        } else {
            stats.output_device_id.clone()
        },
        stats.sharing_mode,
        stats.performance_mode,
        stats.stream_state,
        opt_i32(stats.buffer_capacity_frames),
        opt_i32(stats.buffer_size_frames),
        opt_i32(stats.frames_per_callback),
        opt_i32(stats.frames_per_burst),
        stats.ring_fill_percent,
        stats.rendered_frames,
        stats.peak_dbfs,
        if stats.playing { "playing" } else { "paused" },
    )
}
