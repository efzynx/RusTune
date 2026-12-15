//! Playback engine: Symphonia decodes on a worker thread into a ring
//! buffer; the output callback pulls from the ring. Two output paths:
//!
//! * cpal (AAudio shared mode on Android, ALSA/WASAPI/CoreAudio on
//!   desktop) for normal playback, with explicit output-device selection
//!   so a USB DAC can be chosen.
//! * Direct AAudio (Android only) when exclusive mode or bit-perfect is
//!   requested: sharing mode EXCLUSIVE, exact source sample rate, PCM
//!   I16 for 16-bit sources / float otherwise, and every DSP stage
//!   (resampler, EQ, ReplayGain, volume, balance, mono) bypassed. The
//!   stream's actual rate/format/sharing mode are read back from AAudio
//!   and reported, so the UI never claims bit-perfect it did not get.
//!
//! Sources are local files or progressive HTTP streams (OpenSubsonic
//! `stream`); streams are decoded while downloading and written through
//! to the cache, and seeking a stream restarts it with `timeOffset`.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

pub const EQ_FREQUENCIES: [f32; 5] = [60.0, 230.0, 910.0, 3600.0, 14000.0];

/// Advanced audio settings, persisted in the app config.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    /// cpal device id string; empty = system default output.
    pub output_device_id: String,
    pub output_device_name: String,
    /// Match source rate/format exactly and bypass all DSP.
    pub bit_perfect: bool,
    /// Android: open the output through direct AAudio exclusive mode.
    pub exclusive: bool,
    pub low_latency: bool,
    /// 0 = device default, 1 = match source, 2 = fixed rate.
    pub sample_rate_mode: u8,
    pub fixed_sample_rate: u32,
    /// 0 = auto, 1 = float32, 2 = int16.
    pub sample_format: u8,
    /// 0 = default, 1 = 256, 2 = 1024, 3 = 4096 frames.
    pub buffer_mode: u8,
    pub volume: f32,
    pub replay_gain: bool,
    pub eq_enabled: bool,
    pub eq_bands_db: [f32; 5],
    /// -1.0 (left) .. 1.0 (right).
    pub balance: f32,
    pub mono: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            output_device_id: String::new(),
            output_device_name: String::new(),
            bit_perfect: false,
            exclusive: false,
            low_latency: false,
            sample_rate_mode: 0,
            fixed_sample_rate: 48_000,
            sample_format: 0,
            buffer_mode: 0,
            volume: 1.0,
            replay_gain: false,
            eq_enabled: false,
            eq_bands_db: [0.0; 5],
            balance: 0.0,
            mono: false,
        }
    }
}

impl AudioSettings {
    /// Snap near-unity values to exact unity so the bit-perfect
    /// checklist can actually pass: a balance slider resting at 0.01
    /// or volume at 0.99 is a finger artifact, not a choice.
    pub fn snap(&mut self) {
        if self.balance.abs() < 0.02 {
            self.balance = 0.0;
        }
        if self.volume > 0.98 {
            self.volume = 1.0;
        }
        self.volume = self.volume.clamp(0.0, 1.0);
        self.balance = self.balance.clamp(-1.0, 1.0);
    }

    fn buffer_frames(&self) -> Option<u32> {
        match self.buffer_mode {
            1 => Some(256),
            2 => Some(1024),
            3 => Some(4096),
            _ => None,
        }
    }

    /// Settings that require rebuilding the output stream when changed.
    fn stream_key(&self) -> (String, bool, bool, bool, u8, u32, u8, u8) {
        (
            self.output_device_id.clone(),
            self.bit_perfect,
            self.exclusive,
            self.low_latency,
            self.sample_rate_mode,
            self.fixed_sample_rate,
            self.sample_format,
            self.buffer_mode,
        )
    }
}

#[derive(Debug, Clone)]
pub struct OutputDeviceInfo {
    pub id: String,
    pub label: String,
    pub is_usb: bool,
}

/// Enumerate output devices through cpal. On Android this reads
/// AudioManager's device list, which includes USB DACs.
pub fn list_output_devices() -> Vec<OutputDeviceInfo> {
    let host = cpal::default_host();
    let mut devices = Vec::new();
    if let Ok(iter) = host.output_devices() {
        for device in iter {
            let Ok(id) = device.id() else { continue };
            let (label, is_usb) = match device.description() {
                Ok(description) => {
                    let is_usb =
                        description.interface_type() == cpal::InterfaceType::Usb;
                    let mut label = description.name().to_string();
                    if is_usb && !label.to_lowercase().contains("usb") {
                        label = format!("USB DAC: {label}");
                    }
                    (label, is_usb)
                }
                Err(_) => (id.to_string(), false),
            };
            devices.push(OutputDeviceInfo {
                id: id.to_string(),
                label,
                is_usb,
            });
        }
    }
    devices
}

#[derive(Debug, Clone)]
pub enum PlaySource {
    File(PathBuf),
    Stream {
        /// URL containing `{offset}` replaced with seek seconds.
        url_template: String,
        extension: String,
        /// Write-through cache target; only used when offset is 0.
        cache_path: Option<PathBuf>,
    },
}

#[derive(Debug, Clone)]
pub struct PlayRequest {
    pub source: PlaySource,
    pub duration_hint: f64,
    pub source_sample_rate: Option<u32>,
    pub source_bit_depth: Option<u32>,
    pub replay_gain_db: Option<f32>,
}

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    Started {
        duration_secs: f64,
        output_info: String,
        bit_perfect: bool,
    },
    OutputChanged {
        output_info: String,
        bit_perfect: bool,
    },
    Position {
        secs: f64,
        duration_secs: f64,
    },
    Paused,
    Resumed,
    Ended,
    Error(String),
}

/// Live snapshot of the whole audio pipeline, for the verification
/// panel. Output values come from stream readback where the backend
/// supports it (direct AAudio); cpal cannot read back sharing mode or
/// buffer geometry, and those fields say so instead of guessing.
#[derive(Debug, Clone, Default)]
pub struct PipelineStats {
    pub source_codec: String,
    pub source_rate: u32,
    pub source_bit_depth: Option<u32>,
    pub source_channels: u32,
    pub decoder_rate: u32,
    pub resampler_active: bool,
    pub eq_active: bool,
    pub eq_bands_db: [f32; 5],
    pub replay_gain_db: Option<f32>,
    pub replay_gain_active: bool,
    pub volume: f32,
    pub balance: f32,
    pub mono: bool,
    pub dsp_bypass: bool,
    pub bit_perfect_requested: bool,
    pub output_device_label: String,
    pub output_device_id: String,
    pub output_rate: u32,
    pub output_format: String,
    pub output_channels: u32,
    /// "exclusive", "shared", or "unknown (shared assumed)".
    pub sharing_mode: String,
    pub performance_mode: String,
    pub stream_state: String,
    pub buffer_capacity_frames: Option<i32>,
    pub buffer_size_frames: Option<i32>,
    pub frames_per_callback: Option<i32>,
    pub frames_per_burst: Option<i32>,
    /// AAudio getXRunCount when available.
    pub xrun_count: Option<i64>,
    /// Callbacks that ran out of ring data and inserted silence.
    pub underrun_callbacks: u64,
    pub silence_frames: u64,
    pub rendered_frames: u64,
    pub ring_fill_percent: f32,
    pub peak_dbfs: f32,
    pub playing: bool,
    /// Every output-open attempt for the current stream, in order,
    /// with the combination tried and why it was accepted/rejected.
    pub attempts: Vec<String>,
}

impl PipelineStats {
    /// Explicit bit-perfect checklist: (label, passed, detail).
    pub fn verdict(&self) -> Vec<(String, bool, String)> {
        let khz = |rate: u32| format!("{:.1} kHz", rate as f64 / 1000.0);
        let mut checks = Vec::new();
        let rate_ok = self.source_rate > 0 && self.source_rate == self.output_rate;
        checks.push((
            "Sample rate match".to_string(),
            rate_ok,
            if self.source_rate == 0 {
                "source rate unknown".to_string()
            } else if rate_ok {
                format!("{} = {}", khz(self.source_rate), khz(self.output_rate))
            } else {
                format!(
                    "resampled {} -> {}",
                    khz(self.source_rate),
                    khz(self.output_rate)
                )
            },
        ));
        let (format_ok, format_detail) = match self.source_bit_depth {
            Some(depth) if depth <= 16 => (
                self.output_format == "PCM 16-bit",
                format!("{depth}-bit source needs PCM 16-bit, output is {}", self.output_format),
            ),
            Some(depth) => (
                self.output_format == "Float 32-bit",
                format!(
                    "{depth}-bit source carried as {} (AAudio has no 24-bit PCM)",
                    self.output_format
                ),
            ),
            None => (false, "source bit depth unknown".to_string()),
        };
        checks.push(("Format match".to_string(), format_ok, format_detail));
        checks.push((
            "Exclusive mode".to_string(),
            self.sharing_mode == "exclusive",
            if self.sharing_mode == "exclusive" {
                "AAudio exclusive, no mixer".to_string()
            } else if self.sharing_mode == "shared" {
                "shared mode (Android mixer in path)".to_string()
            } else {
                "unknown (shared assumed); cpal cannot read back sharing mode".to_string()
            },
        ));
        checks.push((
            "Resampler bypass".to_string(),
            !self.resampler_active && self.source_rate > 0,
            if self.resampler_active {
                format!(
                    "active {} -> {}",
                    khz(self.source_rate),
                    khz(self.output_rate)
                )
            } else {
                "bypassed, rates identical".to_string()
            },
        ));
        let mut active_dsp = Vec::new();
        if self.eq_active {
            active_dsp.push("EQ active");
        }
        if self.replay_gain_active {
            active_dsp.push("ReplayGain active");
        }
        if self.mono {
            active_dsp.push("mono downmix");
        }
        checks.push((
            "DSP bypass".to_string(),
            self.dsp_bypass,
            if self.dsp_bypass {
                "EQ, ReplayGain, volume, balance, mono all bypassed".to_string()
            } else if !self.bit_perfect_requested {
                "bit-perfect not enabled in Settings".to_string()
            } else if active_dsp.is_empty() {
                "not bypassed (bit-perfect off or rate/format mismatch)".to_string()
            } else {
                active_dsp.join(", ")
            },
        ));
        let unity = self.dsp_bypass
            || (self.volume == 1.0
                && self.balance == 0.0
                && !self.replay_gain_active);
        checks.push((
            "Unity gain".to_string(),
            unity,
            if unity {
                "gain 1.0, no digital volume".to_string()
            } else {
                format!(
                    "volume {:.2}, balance {:.2}{}",
                    self.volume,
                    self.balance,
                    if self.replay_gain_active {
                        ", ReplayGain applied"
                    } else {
                        ""
                    }
                )
            },
        ));
        checks
    }

    pub fn is_bit_perfect(&self) -> bool {
        self.output_rate > 0 && self.verdict().iter().all(|(_, ok, _)| *ok)
    }
}

#[derive(Default)]
struct StatsInner {
    source_codec: String,
    source_rate: u32,
    source_bit_depth: Option<u32>,
    source_channels: u32,
    decoder_rate: u32,
    replay_gain_db: Option<f32>,
    spec: Option<OutputSpec>,
    stream_state: String,
    xrun_count: Option<i64>,
    buffer_size_frames: Option<i32>,
    frames_written: Option<i64>,
    attempts: Vec<String>,
}

enum Command {
    Play(PlayRequest),
    Pause,
    Resume,
    Stop,
    Seek(f64),
    ApplySettings(AudioSettings),
}

struct Shared {
    ring: Mutex<VecDeque<f32>>,
    settings: Mutex<AudioSettings>,
    generation: AtomicU64,
    decoder_done_generation: AtomicU64,
    played_frames: AtomicU64,
    base_ms: AtomicU64,
    duration_ms: AtomicU64,
    device_rate: AtomicU32,
    playing: AtomicBool,
    level_bits: AtomicU32,
    seek_request_ms: Mutex<Option<u64>>,
    bypass_dsp: AtomicBool,
    stream_dead: AtomicBool,
    stats: Mutex<StatsInner>,
    underrun_callbacks: AtomicU64,
    silence_frames: AtomicU64,
    rendered_frames: AtomicU64,
    callback_frames: AtomicU64,
}

impl Shared {
    fn new() -> Self {
        Self {
            ring: Mutex::new(VecDeque::with_capacity(384_000)),
            settings: Mutex::new(AudioSettings::default()),
            generation: AtomicU64::new(0),
            decoder_done_generation: AtomicU64::new(u64::MAX),
            played_frames: AtomicU64::new(0),
            base_ms: AtomicU64::new(0),
            duration_ms: AtomicU64::new(0),
            device_rate: AtomicU32::new(48_000),
            playing: AtomicBool::new(false),
            level_bits: AtomicU32::new(0),
            seek_request_ms: Mutex::new(None),
            bypass_dsp: AtomicBool::new(false),
            stream_dead: AtomicBool::new(false),
            stats: Mutex::new(StatsInner::default()),
            underrun_callbacks: AtomicU64::new(0),
            silence_frames: AtomicU64::new(0),
            rendered_frames: AtomicU64::new(0),
            callback_frames: AtomicU64::new(0),
        }
    }

    fn position_secs(&self) -> f64 {
        let rate = self.device_rate.load(Ordering::Relaxed).max(1) as f64;
        self.base_ms.load(Ordering::Relaxed) as f64 / 1000.0
            + self.played_frames.load(Ordering::Relaxed) as f64 / rate
    }

    fn duration_secs(&self) -> f64 {
        self.duration_ms.load(Ordering::Relaxed) as f64 / 1000.0
    }

    fn flush(&self) {
        if let Ok(mut ring) = self.ring.lock() {
            ring.clear();
        }
    }
}

pub struct Player {
    commands: Sender<Command>,
    events: Option<Receiver<PlayerEvent>>,
    shared: Arc<Shared>,
}

impl Player {
    pub fn new(mut settings: AudioSettings) -> Self {
        settings.snap();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<Command>();
        let (evt_tx, evt_rx) = std::sync::mpsc::channel::<PlayerEvent>();
        let shared = Arc::new(Shared::new());
        *shared.settings.lock().unwrap() = settings;
        let engine_shared = shared.clone();
        std::thread::Builder::new()
            .name("rustune-player".to_string())
            .spawn(move || engine_loop(cmd_rx, evt_tx, engine_shared))
            .expect("failed to spawn player thread");
        Self {
            commands: cmd_tx,
            events: Some(evt_rx),
            shared,
        }
    }

    /// Take the event receiver once; a dedicated thread owns it so
    /// track-end auto-advance works with no UI/activity alive.
    pub fn take_events(&mut self) -> Option<Receiver<PlayerEvent>> {
        self.events.take()
    }

    pub fn play(&self, request: PlayRequest) {
        let _ = self.commands.send(Command::Play(request));
    }

    pub fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
    }

    pub fn resume(&self) {
        let _ = self.commands.send(Command::Resume);
    }

    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    pub fn seek(&self, secs: f64) {
        let _ = self.commands.send(Command::Seek(secs.max(0.0)));
    }

    pub fn apply_settings(&self, mut settings: AudioSettings) {
        settings.snap();
        let _ = self.commands.send(Command::ApplySettings(settings));
    }

    pub fn pipeline_stats(&self) -> PipelineStats {
        let shared = &self.shared;
        let settings = shared.settings.lock().unwrap().clone();
        let bypass = shared.bypass_dsp.load(Ordering::Relaxed);
        let (inner_codec, inner_rate, inner_depth, inner_channels, decoder_rate, rg_db, spec, stream_state, xrun, buffer_size, frames_written, attempts) = {
            let inner = shared.stats.lock().unwrap();
            (
                inner.source_codec.clone(),
                inner.source_rate,
                inner.source_bit_depth,
                inner.source_channels,
                inner.decoder_rate,
                inner.replay_gain_db,
                inner.spec.clone(),
                inner.stream_state.clone(),
                inner.xrun_count,
                inner.buffer_size_frames,
                inner.frames_written,
                inner.attempts.clone(),
            )
        };
        let output_rate = spec.as_ref().map(|s| s.sample_rate).unwrap_or(0);
        let ring_frames = shared.ring.lock().map(|ring| ring.len() / 2).unwrap_or(0);
        let ring_capacity = (output_rate.max(1) as usize) * 2;
        let level = self.level();
        PipelineStats {
            source_codec: inner_codec,
            source_rate: inner_rate,
            source_bit_depth: inner_depth,
            source_channels: inner_channels,
            decoder_rate,
            resampler_active: inner_rate > 0 && output_rate > 0 && inner_rate != output_rate,
            eq_active: !bypass && settings.eq_enabled,
            eq_bands_db: settings.eq_bands_db,
            replay_gain_db: rg_db,
            replay_gain_active: !bypass && settings.replay_gain && rg_db.is_some(),
            volume: if bypass { 1.0 } else { settings.volume },
            balance: if bypass { 0.0 } else { settings.balance },
            mono: !bypass && settings.mono,
            dsp_bypass: bypass,
            bit_perfect_requested: settings.bit_perfect,
            output_device_label: spec
                .as_ref()
                .map(|s| s.device_label.clone())
                .unwrap_or_else(|| "no output stream".to_string()),
            output_device_id: spec
                .as_ref()
                .map(|s| s.device_id.clone())
                .unwrap_or_default(),
            output_rate,
            output_format: spec
                .as_ref()
                .map(|s| s.format_label.clone())
                .unwrap_or_default(),
            output_channels: spec.as_ref().map(|s| s.channels).unwrap_or(0),
            sharing_mode: spec
                .as_ref()
                .map(|s| s.sharing_mode.clone())
                .unwrap_or_else(|| "unknown (shared assumed)".to_string()),
            performance_mode: spec
                .as_ref()
                .map(|s| s.performance_mode.clone())
                .unwrap_or_else(|| "unknown".to_string()),
            stream_state,
            buffer_capacity_frames: spec.as_ref().and_then(|s| s.buffer_capacity_frames),
            buffer_size_frames: buffer_size
                .or_else(|| spec.as_ref().and_then(|s| s.buffer_size_frames)),
            frames_per_callback: spec
                .as_ref()
                .and_then(|s| s.frames_per_callback)
                .or_else(|| {
                    let frames = shared.callback_frames.load(Ordering::Relaxed);
                    if frames > 0 {
                        Some(frames as i32)
                    } else {
                        None
                    }
                }),
            frames_per_burst: spec.as_ref().and_then(|s| s.frames_per_burst),
            xrun_count: xrun,
            underrun_callbacks: shared.underrun_callbacks.load(Ordering::Relaxed),
            silence_frames: shared.silence_frames.load(Ordering::Relaxed),
            rendered_frames: frames_written
                .map(|frames| frames.max(0) as u64)
                .unwrap_or_else(|| shared.rendered_frames.load(Ordering::Relaxed)),
            ring_fill_percent: (ring_frames as f32 / ring_capacity as f32 * 100.0).min(100.0),
            peak_dbfs: if level > 0.0 {
                20.0 * level.log10()
            } else {
                -120.0
            },
            playing: shared.playing.load(Ordering::Relaxed),
            attempts,
        }
    }

    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level_bits.load(Ordering::Relaxed))
    }
}

/// What the output stream actually ended up as, after fallbacks.
#[derive(Clone, PartialEq)]
struct OutputSpec {
    device_id: String,
    device_label: String,
    sample_rate: u32,
    format_label: String,
    channels: u32,
    exclusive: bool,
    direct_aaudio: bool,
    /// Read back from the stream: "exclusive" / "shared", or
    /// "unknown (shared assumed)" on the cpal path.
    sharing_mode: String,
    performance_mode: String,
    buffer_capacity_frames: Option<i32>,
    buffer_size_frames: Option<i32>,
    frames_per_callback: Option<i32>,
    frames_per_burst: Option<i32>,
    settings_key: (String, bool, bool, bool, u8, u32, u8, u8),
    source_rate: Option<u32>,
}

impl OutputSpec {
    fn info(&self) -> String {
        let mode = if self.exclusive {
            "AAudio exclusive"
        } else if self.direct_aaudio {
            "AAudio shared"
        } else {
            "cpal (shared assumed)"
        };
        format!(
            "{} · {} Hz · {} · {}",
            self.device_label, self.sample_rate, self.format_label, mode
        )
    }
}

enum OutputStream {
    Cpal(cpal::Stream),
    #[cfg(target_os = "android")]
    AAudio(ndk::audio::AudioStream),
}

impl OutputStream {
    fn play(&self) {
        match self {
            OutputStream::Cpal(stream) => {
                let _ = stream.play();
            }
            #[cfg(target_os = "android")]
            OutputStream::AAudio(stream) => {
                let _ = stream.request_start();
            }
        }
    }

    fn pause(&self) {
        match self {
            OutputStream::Cpal(stream) => {
                let _ = stream.pause();
            }
            #[cfg(target_os = "android")]
            OutputStream::AAudio(stream) => {
                let _ = stream.request_pause();
            }
        }
    }

    fn stop_and_close(self) {
        match self {
            OutputStream::Cpal(stream) => {
                let _ = stream.pause();
                drop(stream);
            }
            #[cfg(target_os = "android")]
            OutputStream::AAudio(stream) => {
                let _ = stream.request_stop();
                drop(stream);
            }
        }
    }
}

fn engine_loop(commands: Receiver<Command>, events: Sender<PlayerEvent>, shared: Arc<Shared>) {
    let mut stream: Option<OutputStream> = None;
    let mut spec: Option<OutputSpec> = None;
    let mut current: Option<PlayRequest> = None;
    let mut last_position_emit = std::time::Instant::now();

    loop {
        match commands.recv_timeout(Duration::from_millis(50)) {
            Ok(Command::Play(request)) => {
                shared.underrun_callbacks.store(0, Ordering::Relaxed);
                shared.silence_frames.store(0, Ordering::Relaxed);
                shared.rendered_frames.store(0, Ordering::Relaxed);
                {
                    let mut inner = shared.stats.lock().unwrap();
                    inner.source_rate = request.source_sample_rate.unwrap_or(0);
                    inner.source_bit_depth = request.source_bit_depth;
                    inner.replay_gain_db = request.replay_gain_db;
                    inner.xrun_count = None;
                    inner.frames_written = None;
                }
                let settings = shared.settings.lock().unwrap().clone();
                match ensure_stream(
                    &mut stream,
                    &mut spec,
                    &shared,
                    &settings,
                    request.source_sample_rate,
                    request.source_bit_depth,
                ) {
                    Ok(bit_perfect) => {
                        start_decoder(&shared, &events, &request, 0.0);
                        shared.playing.store(true, Ordering::Relaxed);
                        if let Some(stream) = &stream {
                            stream.play();
                        }
                        let _ = events.send(PlayerEvent::Started {
                            duration_secs: request.duration_hint,
                            output_info: spec.as_ref().map(|s| s.info()).unwrap_or_default(),
                            bit_perfect,
                        });
                        current = Some(request);
                    }
                    Err(message) => {
                        let _ = events.send(PlayerEvent::Error(message));
                    }
                }
            }
            Ok(Command::Pause) => {
                if let Some(stream) = &stream {
                    stream.pause();
                }
                shared.playing.store(false, Ordering::Relaxed);
                let _ = events.send(PlayerEvent::Paused);
            }
            Ok(Command::Resume) => {
                if stream.is_none() {
                    if let Some(request) = current.clone() {
                        let settings = shared.settings.lock().unwrap().clone();
                        let _ = ensure_stream(
                            &mut stream,
                            &mut spec,
                            &shared,
                            &settings,
                            request.source_sample_rate,
                            request.source_bit_depth,
                        );
                    }
                }
                if let Some(stream) = &stream {
                    stream.play();
                }
                shared.playing.store(true, Ordering::Relaxed);
                let _ = events.send(PlayerEvent::Resumed);
            }
            Ok(Command::Stop) => {
                shared.generation.fetch_add(1, Ordering::SeqCst);
                shared.flush();
                shared.playing.store(false, Ordering::Relaxed);
                // Release the device, especially an exclusive DAC stream.
                if let Some(stream) = stream.take() {
                    stream.stop_and_close();
                }
                spec = None;
                shared.stats.lock().unwrap().spec = None;
                shared.stats.lock().unwrap().stream_state = "stopped".to_string();
            }
            Ok(Command::Seek(secs)) => {
                match current.as_ref().map(|request| &request.source) {
                    Some(PlaySource::Stream { .. }) => {
                        // Streams cannot seek in place; restart the
                        // decoder at the offset via the server.
                        if let Some(request) = current.clone() {
                            start_decoder(&shared, &events, &request, secs);
                        }
                    }
                    _ => {
                        *shared.seek_request_ms.lock().unwrap() =
                            Some((secs * 1000.0) as u64);
                    }
                }
            }
            Ok(Command::ApplySettings(settings)) => {
                let old_key = shared.settings.lock().unwrap().stream_key();
                let new_key = settings.stream_key();
                *shared.settings.lock().unwrap() = settings.clone();
                shared.bypass_dsp.store(
                    settings.bit_perfect && spec_matches_source(&spec, &current),
                    Ordering::Relaxed,
                );
                if old_key != new_key && stream.is_some() {
                    if let Some(request) = current.clone() {
                        if let Some(old) = stream.take() {
                            old.stop_and_close();
                        }
                        spec = None;
                        match ensure_stream(
                            &mut stream,
                            &mut spec,
                            &shared,
                            &settings,
                            request.source_sample_rate,
                            request.source_bit_depth,
                        ) {
                            Ok(bit_perfect) => {
                                if shared.playing.load(Ordering::Relaxed) {
                                    if let Some(stream) = &stream {
                                        stream.play();
                                    }
                                }
                                let _ = events.send(PlayerEvent::OutputChanged {
                                    output_info: spec
                                        .as_ref()
                                        .map(|s| s.info())
                                        .unwrap_or_default(),
                                    bit_perfect,
                                });
                            }
                            Err(message) => {
                                let _ = events.send(PlayerEvent::Error(message));
                            }
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // Output device disappeared (DAC unplugged): rebuild on the
        // system default so playback continues instead of dying.
        if shared.stream_dead.swap(false, Ordering::Relaxed) && stream.is_some() {
            if let Some(old) = stream.take() {
                old.stop_and_close();
            }
            spec = None;
            if shared.playing.load(Ordering::Relaxed) {
                if let Some(request) = current.clone() {
                    let mut settings = shared.settings.lock().unwrap().clone();
                    settings.output_device_id.clear();
                    settings.exclusive = false;
                    if ensure_stream(
                        &mut stream,
                        &mut spec,
                        &shared,
                        &settings,
                        request.source_sample_rate,
                        request.source_bit_depth,
                    )
                    .is_ok()
                    {
                        if let Some(stream) = &stream {
                            stream.play();
                        }
                        let _ = events.send(PlayerEvent::OutputChanged {
                            output_info: format!(
                                "Output disconnected, switched to {}",
                                spec.as_ref().map(|s| s.info()).unwrap_or_default()
                            ),
                            bit_perfect: false,
                        });
                    }
                }
            }
        }

        // Track finished: decoder hit EOF and the ring has drained.
        let generation = shared.generation.load(Ordering::Relaxed);
        if shared.playing.load(Ordering::Relaxed)
            && shared.decoder_done_generation.load(Ordering::Relaxed) == generation
            && shared.ring.lock().map(|ring| ring.is_empty()).unwrap_or(false)
        {
            shared.playing.store(false, Ordering::Relaxed);
            shared
                .decoder_done_generation
                .store(u64::MAX, Ordering::Relaxed);
            if let Some(stream) = &stream {
                stream.pause();
            }
            let _ = events.send(PlayerEvent::Ended);
        }

        if last_position_emit.elapsed() >= Duration::from_millis(250) {
            last_position_emit = std::time::Instant::now();
            {
                let mut inner = shared.stats.lock().unwrap();
                match &stream {
                    #[cfg(target_os = "android")]
                    Some(OutputStream::AAudio(aaudio)) => {
                        inner.stream_state = format!("{:?}", aaudio.state());
                        inner.xrun_count = Some(aaudio.x_run_count() as i64);
                        inner.buffer_size_frames = Some(aaudio.buffer_size_in_frames());
                        inner.frames_written = Some(aaudio.frames_written());
                    }
                    Some(OutputStream::Cpal(_)) => {
                        inner.stream_state = if shared.playing.load(Ordering::Relaxed) {
                            "playing (cpal)".to_string()
                        } else {
                            "paused (cpal)".to_string()
                        };
                    }
                    None => {
                        inner.stream_state = "no stream".to_string();
                    }
                }
            }
            let _ = events.send(PlayerEvent::Position {
                secs: shared.position_secs(),
                duration_secs: shared.duration_secs(),
            });
        }
    }
}

fn spec_matches_source(spec: &Option<OutputSpec>, current: &Option<PlayRequest>) -> bool {
    match (spec, current) {
        (Some(spec), Some(request)) => {
            request.source_sample_rate == Some(spec.sample_rate)
        }
        _ => false,
    }
}

fn start_decoder(
    shared: &Arc<Shared>,
    events: &Sender<PlayerEvent>,
    request: &PlayRequest,
    offset_secs: f64,
) {
    let generation = shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
    shared.flush();
    shared.played_frames.store(0, Ordering::Relaxed);
    shared
        .base_ms
        .store((offset_secs * 1000.0) as u64, Ordering::Relaxed);
    shared
        .duration_ms
        .store((request.duration_hint * 1000.0) as u64, Ordering::Relaxed);
    *shared.seek_request_ms.lock().unwrap() = None;
    shared
        .decoder_done_generation
        .store(u64::MAX, Ordering::Relaxed);
    let decoder_shared = shared.clone();
    let decoder_events = events.clone();
    let request = request.clone();
    std::thread::Builder::new()
        .name("rustune-decoder".to_string())
        .spawn(move || decode_request(request, offset_secs, generation, decoder_shared, decoder_events))
        .ok();
}

/// Build or rebuild the output stream if the desired spec changed.
/// Returns whether playback is actually bit-perfect.
fn ensure_stream(
    stream: &mut Option<OutputStream>,
    spec: &mut Option<OutputSpec>,
    shared: &Arc<Shared>,
    settings: &AudioSettings,
    source_rate: Option<u32>,
    source_bit_depth: Option<u32>,
) -> Result<bool, String> {
    let desired_rate = if settings.bit_perfect || settings.sample_rate_mode == 1 {
        source_rate
    } else if settings.sample_rate_mode == 2 {
        Some(settings.fixed_sample_rate)
    } else {
        None
    };
    let want_i16 = match settings.sample_format {
        2 => true,
        1 => false,
        _ => settings.bit_perfect && source_bit_depth.map(|d| d <= 16).unwrap_or(false),
    };
    let settings_key = settings.stream_key();

    let reusable = match spec {
        Some(existing) => {
            existing.settings_key == settings_key
                && existing.source_rate == source_rate
                && desired_rate.map(|rate| rate == existing.sample_rate).unwrap_or(true)
                && stream.is_some()
        }
        None => false,
    };
    if reusable {
        shared.stats.lock().unwrap().spec = spec.clone();
        let existing = spec.as_ref().unwrap();
        let bit_perfect = settings.bit_perfect
            && existing.exclusive
            && source_rate == Some(existing.sample_rate)
            && (!want_i16 || existing.format_label == "PCM 16-bit");
        shared.bypass_dsp.store(
            settings.bit_perfect
                && source_rate == Some(existing.sample_rate)
                && (!want_i16 || existing.format_label == "PCM 16-bit"),
            Ordering::Relaxed,
        );
        return Ok(bit_perfect);
    }

    if let Some(old) = stream.take() {
        old.stop_and_close();
    }
    *spec = None;

    // Direct AAudio path: exclusive mode, or bit-perfect on Android.
    #[cfg(target_os = "android")]
    if settings.exclusive || settings.bit_perfect {
        match build_aaudio_stream(shared, settings, desired_rate, want_i16, source_bit_depth) {
            Ok((built, mut built_spec)) => {
                built_spec.settings_key = settings_key.clone();
                built_spec.source_rate = source_rate;
                let bit_perfect = settings.bit_perfect
                    && built_spec.exclusive
                    && source_rate == Some(built_spec.sample_rate)
                    && (!want_i16 || built_spec.format_label == "PCM 16-bit");
                shared.bypass_dsp.store(
                    settings.bit_perfect
                        && source_rate == Some(built_spec.sample_rate)
                        && (!want_i16 || built_spec.format_label == "PCM 16-bit"),
                    Ordering::Relaxed,
                );
                shared
                    .device_rate
                    .store(built_spec.sample_rate, Ordering::Relaxed);
                shared.stats.lock().unwrap().spec = Some(built_spec.clone());
                *stream = Some(built);
                *spec = Some(built_spec);
                return Ok(bit_perfect);
            }
            Err(message) => {
                eprintln!("rustune: direct AAudio failed ({message}), falling back to cpal");
                shared
                    .stats
                    .lock()
                    .unwrap()
                    .attempts
                    .push(format!("direct AAudio exhausted -> cpal fallback ({message})"));
            }
        }
    }

    let (built, mut built_spec) =
        build_cpal_stream(shared, settings, desired_rate, want_i16)?;
    built_spec.settings_key = settings_key;
    built_spec.source_rate = source_rate;
    let bit_perfect = settings.bit_perfect
        && built_spec.exclusive
        && source_rate == Some(built_spec.sample_rate)
        && (!want_i16 || built_spec.format_label == "PCM 16-bit");
    shared.bypass_dsp.store(
        settings.bit_perfect
            && source_rate == Some(built_spec.sample_rate)
            && (!want_i16 || built_spec.format_label == "PCM 16-bit"),
        Ordering::Relaxed,
    );
    shared
        .device_rate
        .store(built_spec.sample_rate, Ordering::Relaxed);
    shared.stats.lock().unwrap().spec = Some(built_spec.clone());
    *stream = Some(built);
    *spec = Some(built_spec);
    Ok(bit_perfect)
}

fn build_cpal_stream(
    shared: &Arc<Shared>,
    settings: &AudioSettings,
    desired_rate: Option<u32>,
    want_i16: bool,
) -> Result<(OutputStream, OutputSpec), String> {
    let host = cpal::default_host();
    let mut device_label = "System default output".to_string();
    let device = if settings.output_device_id.is_empty() {
        host.default_output_device()
    } else {
        let mut found = None;
        if let Ok(iter) = host.output_devices() {
            for candidate in iter {
                if candidate.id().map(|id| id.to_string()).ok().as_deref()
                    == Some(settings.output_device_id.as_str())
                {
                    if let Ok(description) = candidate.description() {
                        device_label = description.name().to_string();
                    }
                    found = Some(candidate);
                    break;
                }
            }
        }
        found.or_else(|| host.default_output_device())
    }
    .ok_or_else(|| "No audio output device".to_string())?;

    // Candidate configs in preference order. Enumerated ranges on some
    // Android devices advertise rates AAudio then rejects with
    // InvalidRate (seen on MIUI/MediaTek), so every candidate is
    // actually tried and the device default is always a fallback.
    let wanted_format = if want_i16 {
        SampleFormat::I16
    } else {
        SampleFormat::F32
    };
    let mut candidates: Vec<(cpal::StreamConfig, SampleFormat)> = Vec::new();
    let explicit = desired_rate.is_some()
        || settings.sample_format != 0
        || settings.bit_perfect;
    if explicit {
        if let Ok(configs) = device.supported_output_configs() {
            let ranges: Vec<_> = configs.collect();
            let pick = |rate: Option<u32>, format: Option<SampleFormat>| {
                ranges.iter().find_map(|range| {
                    if range.channels() != 2 {
                        return None;
                    }
                    if let Some(format) = format {
                        if range.sample_format() != format {
                            return None;
                        }
                    }
                    match rate {
                        Some(rate) => range.try_with_sample_rate(rate),
                        None => Some(range.with_max_sample_rate()),
                    }
                })
            };
            if let Some(config) = pick(desired_rate, Some(wanted_format))
                .or_else(|| pick(desired_rate, None))
            {
                candidates.push((config.config(), config.sample_format()));
            }
        }
        if let Some(rate) = desired_rate {
            candidates.push((
                cpal::StreamConfig {
                    channels: 2,
                    sample_rate: rate,
                    buffer_size: cpal::BufferSize::Default,
                },
                wanted_format,
            ));
        }
    }
    if let Ok(default) = device.default_output_config() {
        candidates.push((default.config(), default.sample_format()));
    }
    for rate in [48_000, 44_100] {
        candidates.push((
            cpal::StreamConfig {
                channels: 2,
                sample_rate: rate,
                buffer_size: cpal::BufferSize::Default,
            },
            SampleFormat::F32,
        ));
    }
    candidates.dedup_by(|a, b| a.0.channels == b.0.channels && a.0.sample_rate == b.0.sample_rate && a.1 == b.1);

    let mut last_error = String::from("No usable audio configuration");
    let mut built: Option<(cpal::Stream, cpal::StreamConfig, SampleFormat)> = None;
    for (mut config, sample_format) in candidates {
        if let Some(frames) = settings.buffer_frames() {
            config.buffer_size = cpal::BufferSize::Fixed(frames);
        }
        let channels = config.channels as usize;
        macro_rules! build {
            ($sample:ty) => {{
                let shared = shared.clone();
                let error_shared = shared.clone();
                device
                    .build_output_stream(
                        config.clone(),
                        move |data: &mut [$sample], _| {
                            fill_output::<$sample>(data, channels, &shared)
                        },
                        move |err| {
                            eprintln!("rustune: audio stream error: {err}");
                            error_shared.stream_dead.store(true, Ordering::Relaxed);
                        },
                        None,
                    )
                    .map_err(|e| format!("Failed to create audio stream: {e}"))
            }};
        }
        let result = match sample_format {
            SampleFormat::F32 => build!(f32),
            SampleFormat::I16 => build!(i16),
            SampleFormat::I32 => build!(i32),
            SampleFormat::U16 => build!(u16),
            other => Err(format!("Unsupported sample format {other:?}")),
        };
        match result {
            Ok(stream) => {
                built = Some((stream, config, sample_format));
                break;
            }
            Err(message) => {
                eprintln!(
                    "rustune: output candidate {} Hz {:?} failed: {message}",
                    config.sample_rate, sample_format
                );
                last_error = message;
            }
        }
    }
    let (stream, config, sample_format) = built.ok_or(last_error)?;
    let sample_rate = config.sample_rate;
    let format_label = match sample_format {
        SampleFormat::F32 => "Float 32-bit",
        SampleFormat::I16 => "PCM 16-bit",
        SampleFormat::I32 => "PCM 32-bit",
        SampleFormat::U16 => "PCM 16-bit unsigned",
        _ => "PCM",
    }
    .to_string();

    Ok((
        OutputStream::Cpal(stream),
        OutputSpec {
            device_id: settings.output_device_id.clone(),
            device_label,
            sample_rate,
            format_label,
            channels: config.channels as u32,
            exclusive: false,
            direct_aaudio: false,
            // cpal exposes no sharing-mode / buffer readback.
            sharing_mode: "unknown (shared assumed)".to_string(),
            performance_mode: "unknown".to_string(),
            buffer_capacity_frames: match config.buffer_size {
                cpal::BufferSize::Fixed(frames) => Some(frames as i32),
                cpal::BufferSize::Default => None,
            },
            buffer_size_frames: None,
            frames_per_callback: None,
            frames_per_burst: None,
            settings_key: settings.stream_key(),
            source_rate: None,
        },
    ))
}

#[cfg(target_os = "android")]
fn build_aaudio_stream(
    shared: &Arc<Shared>,
    settings: &AudioSettings,
    desired_rate: Option<u32>,
    want_i16: bool,
    source_bit_depth: Option<u32>,
) -> Result<(OutputStream, OutputSpec), String> {
    use ndk::audio::{
        AudioCallbackResult, AudioDirection, AudioFormat, AudioPerformanceMode,
        AudioSharingMode, AudioStreamBuilder,
    };
    // Usage/content type are left at the AAudio defaults, which are
    // already Media/Music; the explicit setters need API 28 while
    // minSdk is 26.

    // cpal device ids on Android look like "aaudio:<AudioDeviceInfo id>".
    let device_id: i32 = settings
        .output_device_id
        .strip_prefix("aaudio:")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    struct Attempt {
        label: String,
        exclusive: bool,
        low_latency: bool,
        use_device: bool,
        i16_format: bool,
        fixed_buffer: bool,
    }

    let open = |attempt: &Attempt| -> Result<ndk::audio::AudioStream, String> {
        let mut builder = AudioStreamBuilder::new()
            .map_err(|e| e.to_text().into_owned())?
            .direction(AudioDirection::Output)
            .channel_count(2)
            .format(if attempt.i16_format {
                AudioFormat::PCM_I16
            } else {
                AudioFormat::PCM_Float
            })
            .sharing_mode(if attempt.exclusive {
                AudioSharingMode::Exclusive
            } else {
                AudioSharingMode::Shared
            })
            .performance_mode(if attempt.low_latency {
                AudioPerformanceMode::LowLatency
            } else {
                AudioPerformanceMode::None
            });
        if let Some(rate) = desired_rate {
            builder = builder.sample_rate(rate as i32);
        }
        if attempt.use_device && device_id != 0 {
            builder = builder.device_id(device_id);
        }
        if attempt.fixed_buffer {
            if let Some(frames) = settings.buffer_frames() {
                builder = builder
                    .frames_per_data_callback(frames as i32)
                    .buffer_capacity_in_frames((frames * 4) as i32);
            }
        }
        let callback_shared = shared.clone();
        let i16_format = attempt.i16_format;
        builder = builder.data_callback(Box::new(
            move |_stream, data: *mut std::ffi::c_void, num_frames: i32| {
                let frames = num_frames.max(0) as usize;
                if i16_format {
                    let slice =
                        unsafe { std::slice::from_raw_parts_mut(data as *mut i16, frames * 2) };
                    fill_output::<i16>(slice, 2, &callback_shared);
                } else {
                    let slice =
                        unsafe { std::slice::from_raw_parts_mut(data as *mut f32, frames * 2) };
                    fill_output::<f32>(slice, 2, &callback_shared);
                }
                AudioCallbackResult::Continue
            },
        ));
        let error_shared = shared.clone();
        builder = builder.error_callback(Box::new(move |_stream, error| {
            eprintln!("rustune: AAudio error: {}", error.to_text());
            error_shared.stream_dead.store(true, Ordering::Relaxed);
        }));
        builder.open_stream().map_err(|e| e.to_text().into_owned())
    };

    let fmt = |i16_format: bool| if i16_format { "PCM16" } else { "float" };
    let dev = |use_device: bool| {
        if use_device && device_id != 0 {
            format!("device {device_id}")
        } else {
            "system routing".to_string()
        }
    };
    let perf = |low_latency: bool| {
        if low_latency {
            "low-latency"
        } else {
            "performance none"
        }
    };

    // Exclusive attempt ladder. A single exclusive attempt is not
    // enough: on the user's Redmi Note 8 Pro + USB DAC the first
    // combination (low-latency + explicit device) was silently served
    // as shared. Some HALs refuse exclusive with low-latency, some
    // refuse it with an explicit device id, some only grant it for
    // float. Try them in order, verify the readback sharing mode, and
    // only fall back to shared when every exclusive combination has
    // been refused. Every attempt is recorded for the pipeline panel.
    let mut attempts: Vec<Attempt> = Vec::new();
    let want_exclusive = settings.exclusive || settings.bit_perfect;
    if want_exclusive {
        for (low_latency, use_device) in
            [(true, true), (false, true), (true, false), (false, false)]
        {
            if !use_device && device_id == 0 {
                continue; // same as the use_device variant when no device chosen
            }
            attempts.push(Attempt {
                label: format!(
                    "exclusive + {} + {} + {}",
                    perf(low_latency),
                    dev(use_device),
                    fmt(want_i16)
                ),
                exclusive: true,
                low_latency,
                use_device,
                i16_format: want_i16,
                fixed_buffer: true,
            });
        }
        if settings.buffer_frames().is_some() {
            attempts.push(Attempt {
                label: format!(
                    "exclusive + low-latency + {} + {} + default buffer",
                    dev(true),
                    fmt(want_i16)
                ),
                exclusive: true,
                low_latency: true,
                use_device: true,
                i16_format: want_i16,
                fixed_buffer: false,
            });
        }
        // Last exclusive resort: float. Only when format is auto and
        // the source is <=16-bit (so PCM16 was our choice, not the
        // user's). This sacrifices the format-match check; the verdict
        // will say so.
        if settings.sample_format == 0
            && want_i16
            && source_bit_depth.map(|depth| depth <= 16).unwrap_or(false)
        {
            attempts.push(Attempt {
                label: format!(
                    "exclusive + low-latency + {} + float (sacrifices format match)",
                    dev(true)
                ),
                exclusive: true,
                low_latency: true,
                use_device: true,
                i16_format: false,
                fixed_buffer: true,
            });
        }
    }
    // Shared is only the last fallback.
    attempts.push(Attempt {
        label: format!(
            "shared + {} + {} + {}",
            perf(settings.low_latency),
            dev(true),
            fmt(want_i16)
        ),
        exclusive: false,
        low_latency: settings.low_latency,
        use_device: true,
        i16_format: want_i16,
        fixed_buffer: true,
    });
    if device_id != 0 {
        attempts.push(Attempt {
            label: format!(
                "shared + {} + system routing + {}",
                perf(settings.low_latency),
                fmt(want_i16)
            ),
            exclusive: false,
            low_latency: settings.low_latency,
            use_device: false,
            i16_format: want_i16,
            fixed_buffer: true,
        });
    }

    let mut log: Vec<String> = Vec::new();
    let mut chosen: Option<(ndk::audio::AudioStream, bool)> = None;
    let mut last_error = String::from("no AAudio attempt ran");
    for attempt in &attempts {
        match open(attempt) {
            Ok(stream) => {
                let readback = stream.sharing_mode();
                if attempt.exclusive && readback != AudioSharingMode::Exclusive {
                    // Opened, but the HAL quietly downgraded us. That is
                    // a refusal, not a success: close and keep trying.
                    let entry = format!(
                        "{} -> opened but readback is shared, closed and retrying",
                        attempt.label
                    );
                    eprintln!("rustune: AAudio attempt: {entry}");
                    log.push(entry);
                    let _ = stream.request_stop();
                    drop(stream);
                    last_error = "exclusive downgraded to shared by HAL".to_string();
                    continue;
                }
                let entry = format!(
                    "{} -> OK (readback {}, {} Hz, {})",
                    attempt.label,
                    if readback == AudioSharingMode::Exclusive {
                        "exclusive"
                    } else {
                        "shared"
                    },
                    stream.sample_rate(),
                    fmt(attempt.i16_format)
                );
                eprintln!("rustune: AAudio attempt: {entry}");
                log.push(entry);
                chosen = Some((stream, attempt.i16_format));
                break;
            }
            Err(message) => {
                let entry = format!("{} -> refused: {message}", attempt.label);
                eprintln!("rustune: AAudio attempt: {entry}");
                log.push(entry);
                last_error = message;
            }
        }
    }
    shared.stats.lock().unwrap().attempts = log;
    let (stream, _chosen_i16) = chosen.ok_or(last_error)?;

    let sample_rate = stream.sample_rate().max(0) as u32;
    let exclusive = stream.sharing_mode() == AudioSharingMode::Exclusive;
    let performance_mode = match stream.performance_mode() {
        AudioPerformanceMode::LowLatency => "low-latency",
        AudioPerformanceMode::PowerSaving => "power-saving",
        _ => "none",
    }
    .to_string();
    let buffer_capacity_frames = Some(stream.buffer_capacity_in_frames());
    let buffer_size_frames = Some(stream.buffer_size_in_frames());
    let frames_per_callback = stream.frames_per_data_callback();
    let frames_per_burst = Some(stream.frames_per_burst());
    let channels = stream.channel_count().max(0) as u32;
    let format_label = match stream.format() {
        AudioFormat::PCM_I16 => "PCM 16-bit",
        AudioFormat::PCM_Float => "Float 32-bit",
        _ => "PCM",
    }
    .to_string();
    let device_label = if settings.output_device_name.is_empty() {
        "System default output".to_string()
    } else {
        settings.output_device_name.clone()
    };

    Ok((
        OutputStream::AAudio(stream),
        OutputSpec {
            device_id: if device_id != 0 {
                format!("aaudio:{device_id}")
            } else {
                settings.output_device_id.clone()
            },
            device_label,
            sample_rate,
            format_label,
            channels,
            exclusive,
            direct_aaudio: true,
            sharing_mode: if exclusive {
                "exclusive".to_string()
            } else {
                "shared".to_string()
            },
            performance_mode,
            buffer_capacity_frames,
            buffer_size_frames,
            frames_per_callback,
            frames_per_burst,
            settings_key: settings.stream_key(),
            source_rate: None,
        },
    ))
}

fn fill_output<T>(data: &mut [T], channels: usize, shared: &Shared)
where
    T: SizedSample + FromSample<f32>,
{
    let bypass = shared.bypass_dsp.load(Ordering::Relaxed);
    let (volume, balance, mono) = if bypass {
        (1.0, 0.0, false)
    } else {
        match shared.settings.try_lock() {
            Ok(settings) => (settings.volume, settings.balance, settings.mono),
            Err(_) => (1.0, 0.0, false),
        }
    };
    let left_gain = volume * if balance > 0.0 { 1.0 - balance } else { 1.0 };
    let right_gain = volume * if balance < 0.0 { 1.0 + balance } else { 1.0 };

    let mut peak = 0.0f32;
    let mut frames_played = 0u64;
    let mut silence = 0u64;
    shared.callback_frames.store(
        (data.len() / channels.max(1)) as u64,
        Ordering::Relaxed,
    );
    if let Ok(mut ring) = shared.ring.try_lock() {
        for frame in data.chunks_mut(channels.max(1)) {
            if ring.is_empty() {
                silence += 1;
            }
            let mut left = ring.pop_front().unwrap_or(0.0);
            let mut right = ring.pop_front().unwrap_or(left);
            if mono {
                let mixed = (left + right) * 0.5;
                left = mixed;
                right = mixed;
            }
            left *= left_gain;
            right *= right_gain;
            peak = peak.max(left.abs()).max(right.abs());
            frames_played += 1;
            for (index, sample) in frame.iter_mut().enumerate() {
                let value = match index {
                    0 => left,
                    1 => right,
                    _ => 0.0,
                };
                *sample = T::from_sample(value.clamp(-1.0, 1.0));
            }
            if channels == 1 {
                frame[0] = T::from_sample(((left + right) * 0.5).clamp(-1.0, 1.0));
            }
        }
    } else {
        for sample in data.iter_mut() {
            *sample = T::from_sample(0.0);
        }
    }
    if silence > 0 {
        shared.underrun_callbacks.fetch_add(1, Ordering::Relaxed);
        shared.silence_frames.fetch_add(silence, Ordering::Relaxed);
    }
    shared
        .rendered_frames
        .fetch_add(frames_played, Ordering::Relaxed);
    shared
        .played_frames
        .fetch_add(frames_played, Ordering::Relaxed);
    shared.level_bits.store(peak.to_bits(), Ordering::Relaxed);
}

/// HTTP stream reader that also writes through to the cache file. The
/// partial file is renamed on clean EOF and removed otherwise.
struct CacheTeeReader {
    inner: Mutex<Box<dyn Read + Send>>,
    cache_file: Option<std::fs::File>,
    part_path: Option<PathBuf>,
    final_path: Option<PathBuf>,
    completed: bool,
}

impl Read for CacheTeeReader {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.lock().unwrap().read(buffer)?;
        if read == 0 {
            self.completed = true;
        } else if let Some(file) = &mut self.cache_file {
            use std::io::Write;
            if file.write_all(&buffer[..read]).is_err() {
                // Cache failure must not break playback.
                self.cache_file = None;
                self.part_path = None;
                self.final_path = None;
            }
        }
        Ok(read)
    }
}

impl Drop for CacheTeeReader {
    fn drop(&mut self) {
        self.cache_file = None;
        if let (Some(part), Some(final_path)) = (&self.part_path, &self.final_path) {
            if self.completed {
                let _ = std::fs::rename(part, final_path);
            } else {
                let _ = std::fs::remove_file(part);
            }
        }
    }
}

struct StreamSource {
    reader: CacheTeeReader,
    byte_len: Option<u64>,
}

impl Read for StreamSource {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buffer)
    }
}

impl Seek for StreamSource {
    fn seek(&mut self, _position: SeekFrom) -> std::io::Result<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "stream cannot seek in place",
        ))
    }
}

impl MediaSource for StreamSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        self.byte_len
    }
}

fn open_stream_source(
    url: &str,
    cache_path: Option<PathBuf>,
) -> Result<StreamSource, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .build()
        .into();
    let mut response = agent
        .get(url)
        .call()
        .map_err(|e| format!("Streaming failed: {e}"))?;
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_lowercase();
    if content_type.contains("json") || content_type.contains("xml") {
        let body = response
            .body_mut()
            .read_to_string()
            .unwrap_or_default();
        return Err(format!(
            "Server rejected the stream: {}",
            body.chars().take(200).collect::<String>()
        ));
    }
    let byte_len = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let reader = response.into_body().into_reader();

    let (cache_file, part_path, final_path) = match cache_path {
        Some(final_path) => {
            if let Some(parent) = final_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let part = final_path.with_extension("part");
            match std::fs::File::create(&part) {
                Ok(file) => (Some(file), Some(part), Some(final_path)),
                Err(_) => (None, None, None),
            }
        }
        None => (None, None, None),
    };

    Ok(StreamSource {
        reader: CacheTeeReader {
            inner: Mutex::new(Box::new(reader)),
            cache_file,
            part_path,
            final_path,
            completed: false,
        },
        byte_len,
    })
}

fn decode_request(
    request: PlayRequest,
    offset_secs: f64,
    generation: u64,
    shared: Arc<Shared>,
    events: Sender<PlayerEvent>,
) {
    if let Err(message) = decode_inner(&request, offset_secs, generation, &shared) {
        if shared.generation.load(Ordering::Relaxed) == generation {
            shared.playing.store(false, Ordering::Relaxed);
            let _ = events.send(PlayerEvent::Error(message));
        }
        return;
    }
    if shared.generation.load(Ordering::Relaxed) == generation {
        shared
            .decoder_done_generation
            .store(generation, Ordering::Relaxed);
    }
}

fn decode_inner(
    request: &PlayRequest,
    offset_secs: f64,
    generation: u64,
    shared: &Shared,
) -> Result<(), String> {
    let (mss, extension) = match &request.source {
        PlaySource::File(path) => {
            let file =
                std::fs::File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
            let extension = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_string();
            (
                MediaSourceStream::new(Box::new(file), Default::default()),
                extension,
            )
        }
        PlaySource::Stream {
            url_template,
            extension,
            cache_path,
        } => {
            let url = url_template.replace("{offset}", &format!("{offset_secs:.0}"));
            let cache = if offset_secs < 0.5 {
                cache_path.clone()
            } else {
                None
            };
            let source = open_stream_source(&url, cache)?;
            (
                MediaSourceStream::new(Box::new(source), Default::default()),
                extension.clone(),
            )
        }
    };
    let mut hint = Hint::new();
    if !extension.is_empty() {
        hint.with_extension(&extension);
    }
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| format!("Unsupported audio format: {e}"))?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| "No audio track".to_string())?
        .clone();
    let codec_params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or_else(|| "Codec parameters unavailable".to_string())?
        .clone();
    {
        let mut inner = shared.stats.lock().unwrap();
        inner.source_codec = codec_params.codec.to_string();
        if let Some(rate) = codec_params.sample_rate {
            inner.source_rate = rate;
            inner.decoder_rate = rate;
        }
        if inner.source_bit_depth.is_none() {
            inner.source_bit_depth = codec_params
                .bits_per_coded_sample
                .or(codec_params.bits_per_sample);
        }
        if let Some(channels) = &codec_params.channels {
            inner.source_channels = channels.count() as u32;
        }
    }
    if shared.duration_ms.load(Ordering::Relaxed) == 0 {
        if let (Some(frames), Some(rate)) = (track.num_frames, codec_params.sample_rate) {
            if rate > 0 {
                shared
                    .duration_ms
                    .store(frames * 1000 / rate as u64, Ordering::Relaxed);
            }
        }
    }
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&codec_params, &AudioDecoderOptions::default())
        .map_err(|e| format!("Unsupported codec: {e}"))?;
    let track_id = track.id;
    let seekable = matches!(request.source, PlaySource::File(_));
    let mut resampler = LinearResampler::new();
    let mut eq = Equalizer::new();
    let mut interleaved: Vec<f32> = Vec::new();

    loop {
        if shared.generation.load(Ordering::Relaxed) != generation {
            return Ok(());
        }
        // Pending seek (files only; streams restart through the engine).
        if seekable {
            let seek_ms = shared.seek_request_ms.lock().unwrap().take();
            if let Some(seek_ms) = seek_ms {
                let secs = seek_ms as f64 / 1000.0;
                if let Some(time) = Time::try_from_secs_f64(secs) {
                    let _ = format.seek(
                        SeekMode::Accurate,
                        SeekTo::Time {
                            time,
                            track_id: Some(track_id),
                        },
                    );
                }
                decoder.reset();
                resampler.reset();
                eq.reset();
                shared.flush();
                shared.played_frames.store(0, Ordering::Relaxed);
                shared.base_ms.store(seek_ms, Ordering::Relaxed);
                shared
                    .decoder_done_generation
                    .store(u64::MAX, Ordering::Relaxed);
            }
        }

        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(SymphoniaError::ResetRequired) => break,
            Err(err) => return Err(format!("Failed to read audio: {err}")),
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) | Err(SymphoniaError::IoError(_)) => continue,
            Err(err) => return Err(format!("Failed to decode audio: {err}")),
        };
        let frames = decoded.frames();
        if frames == 0 {
            continue;
        }
        let channels = (decoded.samples_interleaved() / frames).max(1);
        let source_rate = decoded.spec().rate();
        interleaved.resize(decoded.samples_interleaved(), 0.0);
        decoded.copy_to_slice_interleaved(&mut interleaved);

        // Convert to stereo.
        let mut stereo: Vec<f32> = Vec::with_capacity(frames * 2);
        for frame in interleaved.chunks_exact(channels) {
            let left = frame[0];
            let right = if channels > 1 { frame[1] } else { left };
            stereo.push(left);
            stereo.push(right);
        }

        // DSP: ReplayGain + EQ, fully bypassed in bit-perfect mode.
        if !shared.bypass_dsp.load(Ordering::Relaxed) {
            let settings = shared.settings.lock().unwrap().clone();
            if settings.replay_gain {
                if let Some(db) = request.replay_gain_db {
                    let gain = 10f32.powf(db / 20.0).clamp(0.1, 2.0);
                    for sample in stereo.iter_mut() {
                        *sample *= gain;
                    }
                }
            }
            if settings.eq_enabled {
                eq.process(&mut stereo, source_rate, &settings.eq_bands_db);
            }
        }

        let device_rate = shared.device_rate.load(Ordering::Relaxed);
        let output = resampler.process(&stereo, source_rate, device_rate);
        let ring_capacity = (device_rate as usize) * 2 * 2; // ~2 s stereo

        // Push into the ring, waiting for space. Bail out on track change
        // or when a seek arrives so the UI stays responsive.
        let mut offset = 0;
        while offset < output.len() {
            if shared.generation.load(Ordering::Relaxed) != generation {
                return Ok(());
            }
            if seekable && shared.seek_request_ms.lock().unwrap().is_some() {
                break;
            }
            let mut ring = shared.ring.lock().unwrap();
            if ring.len() >= ring_capacity {
                drop(ring);
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let space = ring_capacity - ring.len();
            let take = space.min(output.len() - offset);
            ring.extend(&output[offset..offset + take]);
            offset += take;
        }
    }
    Ok(())
}

/// Five-band peaking EQ (RBJ biquads), stereo with shared coefficients.
struct Equalizer {
    // Per band: [b0, b1, b2, a1, a2], state per channel [x1, x2, y1, y2].
    coefficients: [[f32; 5]; 5],
    state: [[[f32; 4]; 2]; 5],
    configured_rate: u32,
    configured_gains: [f32; 5],
}

impl Equalizer {
    fn new() -> Self {
        Self {
            coefficients: [[1.0, 0.0, 0.0, 0.0, 0.0]; 5],
            state: [[[0.0; 4]; 2]; 5],
            configured_rate: 0,
            configured_gains: [f32::NAN; 5],
        }
    }

    fn reset(&mut self) {
        self.state = [[[0.0; 4]; 2]; 5];
    }

    fn configure(&mut self, sample_rate: u32, gains_db: &[f32; 5]) {
        self.configured_rate = sample_rate;
        self.configured_gains = *gains_db;
        for (band, frequency) in EQ_FREQUENCIES.iter().enumerate() {
            let gain_db = gains_db[band].clamp(-12.0, 12.0);
            if gain_db.abs() < 0.01 || sample_rate == 0 {
                self.coefficients[band] = [1.0, 0.0, 0.0, 0.0, 0.0];
                continue;
            }
            let a = 10f32.powf(gain_db / 40.0);
            let omega = 2.0 * std::f32::consts::PI * frequency / sample_rate as f32;
            let alpha = omega.sin() / (2.0 * 1.1); // Q = 1.1
            let cos = omega.cos();
            let b0 = 1.0 + alpha * a;
            let b1 = -2.0 * cos;
            let b2 = 1.0 - alpha * a;
            let a0 = 1.0 + alpha / a;
            let a1 = -2.0 * cos;
            let a2 = 1.0 - alpha / a;
            self.coefficients[band] = [b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0];
        }
    }

    fn process(&mut self, stereo: &mut [f32], sample_rate: u32, gains_db: &[f32; 5]) {
        if sample_rate != self.configured_rate || gains_db != &self.configured_gains {
            self.configure(sample_rate, gains_db);
        }
        for frame in stereo.chunks_exact_mut(2) {
            for channel in 0..2 {
                let mut sample = frame[channel];
                for band in 0..5 {
                    let [b0, b1, b2, a1, a2] = self.coefficients[band];
                    let state = &mut self.state[band][channel];
                    let output = b0 * sample + b1 * state[0] + b2 * state[1]
                        - a1 * state[2]
                        - a2 * state[3];
                    state[1] = state[0];
                    state[0] = sample;
                    state[3] = state[2];
                    state[2] = output;
                    sample = output;
                }
                frame[channel] = sample;
            }
        }
    }
}

/// Simple linear-interpolation resampler; bypassed entirely when the
/// source and device rates match (the bit-perfect case).
struct LinearResampler {
    position: f64,
    last_frame: [f32; 2],
    device_rate: u32,
}

impl LinearResampler {
    fn new() -> Self {
        Self {
            position: 0.0,
            last_frame: [0.0, 0.0],
            device_rate: 0,
        }
    }

    fn reset(&mut self) {
        self.position = 0.0;
        self.last_frame = [0.0, 0.0];
    }

    fn process(&mut self, stereo: &[f32], source_rate: u32, device_rate: u32) -> Vec<f32> {
        if device_rate != self.device_rate {
            self.device_rate = device_rate;
            self.reset();
        }
        if source_rate == 0 || device_rate == 0 || source_rate == device_rate {
            if stereo.len() >= 2 {
                self.last_frame = [stereo[stereo.len() - 2], stereo[stereo.len() - 1]];
            }
            return stereo.to_vec();
        }
        let ratio = source_rate as f64 / device_rate as f64;
        let frames = stereo.len() / 2;
        let mut out = Vec::with_capacity(((frames as f64 / ratio) as usize + 2) * 2);
        let mut pos = self.position;
        while pos < frames as f64 {
            let index = pos.floor() as usize;
            let frac = (pos - index as f64) as f32;
            let current = if index < frames {
                [stereo[index * 2], stereo[index * 2 + 1]]
            } else {
                self.last_frame
            };
            let next = if index + 1 < frames {
                [stereo[(index + 1) * 2], stereo[(index + 1) * 2 + 1]]
            } else {
                current
            };
            out.push(current[0] + (next[0] - current[0]) * frac);
            out.push(current[1] + (next[1] - current[1]) * frac);
            pos += ratio;
        }
        self.position = pos - frames as f64;
        if frames > 0 {
            self.last_frame = [stereo[(frames - 1) * 2], stereo[(frames - 1) * 2 + 1]];
        }
        out
    }
}
