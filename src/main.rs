use axum::{
    extract::{Request, State},
    http::{uri::Authority, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::sync::{mpsc, oneshot};
use tower_http::cors::CorsLayer;
use tray_item::TrayItem;

mod restream;
mod setup;

// ── Types ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct DeviceInfo {
    index: usize,
    name: String,
    max_channels: u16,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

#[derive(Deserialize)]
struct PlayRequest {
    url: String,
    device_index: usize,
    channel_pair: usize,
}

#[derive(Serialize)]
struct PlayResponse {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Deserialize)]
struct StopRequest {
    device_index: usize,
    channel_pair: Option<usize>,
}

// ── Tray Types ──────────────────────────────────────────────────────

enum TrayUpdate {
    UpdateAvailable { tag: String, url: String },
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
}

// ── Mixer ────────────────────────────────────────────────────────────
// One stream per device, mixing all active channel pairs in its callback.

/// Short linear ramp (~1.3 ms at 48 kHz) at clip edges to prevent audible clicks.
const FADE_FRAMES: usize = 64;
/// Stack-allocated finished-pair cap per RT callback; avoids heap allocation on the audio thread.
const MAX_FINISHED_PAIRS: usize = 64;
/// Pre-allocated retired buffer slots drained on the control thread so the RT callback never calls free().
const RETIRED_BUFFER_CAP: usize = 64;

/// Per-pair audio data: stereo interleaved samples + playback position
struct PairAudio {
    /// Stereo interleaved PCM (L, R, L, R, ...)
    samples: Arc<Vec<f32>>,
    /// Current read position (in stereo samples, so position/2 = frame)
    position: usize,
}

/// Shared mixer state for one device — locked by the stream callback
struct DeviceMixer {
    /// Active channel pair playback slots
    pairs: HashMap<usize, PairAudio>,
    /// Completed sample buffers parked here by the RT callback and freed on the control thread
    retired: Vec<Arc<Vec<f32>>>,
}

impl DeviceMixer {
    // Keep the callback's reserved slots intact. Drop samples after unlocking.
    fn drain_retired(&mut self) -> Vec<Arc<Vec<f32>>> {
        let mut retired = Vec::new();
        retired.append(&mut self.retired);
        retired
    }

    fn new() -> Self {
        Self {
            pairs: HashMap::with_capacity(16),
            retired: Vec::with_capacity(RETIRED_BUFFER_CAP),
        }
    }
}

/// Mix all active channel pairs into `data` without heap allocation or deallocation.
fn mix_audio_block(mx: &mut DeviceMixer, data: &mut [f32], total_ch: usize) {
    data.fill(0.0);
    if total_ch < 2 || mx.pairs.is_empty() {
        return;
    }

    let frame_count = data.len() / total_ch;
    let mut finished_pairs = [0usize; MAX_FINISHED_PAIRS];
    let mut finished_count = 0usize;

    for (&pair_idx, pair) in mx.pairs.iter_mut() {
        let left_ch = pair_idx * 2;
        let right_ch = left_ch + 1;

        if right_ch >= total_ch {
            continue;
        }

        let stereo_len = pair.samples.len();
        let total_frames = stereo_len / 2;
        if pair.position >= stereo_len || total_frames == 0 {
            if finished_count < MAX_FINISHED_PAIRS {
                finished_pairs[finished_count] = pair_idx;
                finished_count += 1;
            }
            continue;
        }

        let fade_len = FADE_FRAMES.min(total_frames / 2).max(1);
        let start_frame = pair.position / 2;
        let remaining_frames = total_frames.saturating_sub(start_frame);
        let frames_to_play = frame_count.min(remaining_frames);

        for frame in 0..frames_to_play {
            let abs_frame = start_frame + frame;
            let stereo_pos = abs_frame * 2;
            let mut l = pair.samples[stereo_pos];
            let mut r = pair.samples[stereo_pos + 1];

            // Apply short linear fade-in / fade-out at clip boundaries to avoid clicks.
            let gain = if abs_frame < fade_len {
                abs_frame as f32 / fade_len as f32
            } else if abs_frame + fade_len >= total_frames {
                (total_frames - 1 - abs_frame) as f32 / fade_len as f32
            } else {
                1.0
            };
            l *= gain;
            r *= gain;

            let out_base = frame * total_ch;
            data[out_base + left_ch] = (data[out_base + left_ch] + l).clamp(-1.0, 1.0);
            data[out_base + right_ch] = (data[out_base + right_ch] + r).clamp(-1.0, 1.0);
        }

        pair.position += frames_to_play * 2;
        if pair.position >= total_frames * 2 && finished_count < MAX_FINISHED_PAIRS {
            finished_pairs[finished_count] = pair_idx;
            finished_count += 1;
        }
    }

    for &pair_idx in &finished_pairs[..finished_count] {
        if let Some(done) = mx.pairs.remove(&pair_idx) {
            // Park inside pre-allocated capacity so the RT callback never invokes malloc/free.
            if mx.retired.len() < mx.retired.capacity() {
                mx.retired.push(done.samples);
            }
        }
    }
}

fn shared_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()
            .expect("Failed to initialize HTTP client")
    })
}

/// Per-device state held by the audio thread
struct DeviceState {
    mixer: Arc<Mutex<DeviceMixer>>,
    #[allow(dead_code)]
    stream: cpal::Stream, // held to keep stream alive
    channels: u16,
    sample_rate: u32,
}

/// Commands sent from HTTP handlers to the audio thread
enum AudioCmd {
    Play {
        device_index: usize,
        channel_pair: usize,
        /// Stereo interleaved PCM
        stereo_pcm: Vec<f32>,
        channels: u16,
        sample_rate: u32,
        duration_ms: u64,
        reply: oneshot::Sender<Result<u64, String>>,
    },
    Stop {
        device_index: usize,
        channel_pair: Option<usize>,
        reply: oneshot::Sender<()>,
    },
}

#[derive(Clone)]
struct AppState {
    audio_tx: mpsc::UnboundedSender<AudioCmd>,
    restream: restream::RestreamSupervisor,
}

// ── Auto-Start ──────────────────────────────────────────────────────

/// Install auto-start on login (runs once, idempotent)
fn setup_autostart() {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[AutoStart] Could not determine executable path: {e}");
            return;
        }
    };
    let exe_path = exe.to_string_lossy();

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_default();
        let agents_dir = format!("{home}/Library/LaunchAgents");
        let plist_path = format!("{agents_dir}/dk.ocplan.audio-router.plist");

        if std::path::Path::new(&plist_path).exists() {
            println!("  Auto-start: already configured");
            return;
        }

        // Ensure LaunchAgents directory exists
        let _ = std::fs::create_dir_all(&agents_dir);

        let plist = format!(
r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>dk.ocplan.audio-router</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_path}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>StandardOutPath</key>
    <string>{home}/Library/Logs/ocvoice-audio-router.log</string>
    <key>StandardErrorPath</key>
    <string>{home}/Library/Logs/ocvoice-audio-router.log</string>
</dict>
</plist>"#
        );

        match std::fs::write(&plist_path, plist) {
            Ok(_) => println!("  Auto-start: installed (will start on login)"),
            Err(e) => eprintln!("  Auto-start: failed to write plist: {e}"),
        }
    }

    #[cfg(target_os = "windows")]
    {
        use std::process::Command;

        // Check if already registered
        let check = Command::new("reg")
            .args(["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "OCvoiceAudioRouter"])
            .output();

        if let Ok(output) = check {
            if output.status.success() {
                println!("  Auto-start: already configured");
                return;
            }
        }

        let result = Command::new("reg")
            .args([
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v", "OCvoiceAudioRouter",
                "/t", "REG_SZ",
                "/d", &exe_path,
                "/f",
            ])
            .output();

        match result {
            Ok(output) if output.status.success() => {
                println!("  Auto-start: installed (will start on login)");
            }
            Ok(output) => {
                eprintln!("  Auto-start: registry write failed: {}", String::from_utf8_lossy(&output.stderr));
            }
            Err(e) => eprintln!("  Auto-start: failed: {e}"),
        }
    }

    #[cfg(target_os = "linux")]
    {
        // XDG autostart: desktop sessions launch every entry in this directory
        // at login. Exec is quoted because the extracted folder may contain spaces;
        // the Desktop Entry spec escapes twice — once for the quoted argument,
        // then backslashes again as a string value — and doubles '%'.
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")));
        let Some(config_home) = config_home else {
            eprintln!("  Auto-start: neither XDG_CONFIG_HOME nor HOME is set");
            return;
        };
        let autostart_dir = config_home.join("autostart");
        let desktop_path = autostart_dir.join("ocvoice-audio-router.desktop");

        if desktop_path.exists() {
            println!("  Auto-start: already configured");
            return;
        }

        let _ = std::fs::create_dir_all(&autostart_dir);

        let quoted = exe_path
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('`', "\\`")
            .replace('$', "\\$");
        let exec = quoted.replace('\\', "\\\\").replace('%', "%%");
        let entry = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=OCvoice Audio Router\n\
             Exec=\"{exec}\"\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n"
        );

        match std::fs::write(&desktop_path, entry) {
            Ok(_) => println!("  Auto-start: installed (will start on login)"),
            Err(e) => eprintln!("  Auto-start: failed to write desktop entry: {e}"),
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = exe_path;
        println!("  Auto-start: not supported on this platform");
    }
}

// ── Audio Thread ─────────────────────────────────────────────────────
// cpal::Stream is !Send, so all stream management lives on one thread.
// We maintain ONE stream per device. The stream callback mixes all
// active channel pairs from the shared DeviceMixer.

fn run_audio_thread(mut rx: mpsc::UnboundedReceiver<AudioCmd>) {
    // One DeviceState per device_index — stream is reused across all pairs
    let mut devices: HashMap<usize, DeviceState> = HashMap::new();

    // Track active pair count for logging
    let active_pairs = Arc::new(AtomicUsize::new(0));

    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            AudioCmd::Play {
                device_index,
                channel_pair,
                stereo_pcm,
                channels,
                sample_rate,
                duration_ms,
                reply,
            } => {
                // Ensure we have a stream for this device
                let needs_new_stream = match devices.get(&device_index) {
                    None => true,
                    Some(ds) => ds.channels != channels || ds.sample_rate != sample_rate,
                };

                if needs_new_stream {
                    // Drop old stream if config changed
                    devices.remove(&device_index);

                    let result = (|| -> Result<DeviceState, String> {
                        let host = cpal::default_host();
                        let device = host
                            .output_devices()
                            .map_err(|e| format!("Enumerate failed: {e}"))?
                            .nth(device_index)
                            .ok_or(format!("Device {device_index} not found"))?;

                        let config = cpal::StreamConfig {
                            channels,
                            sample_rate: cpal::SampleRate(sample_rate),
                            buffer_size: cpal::BufferSize::Default,
                        };

                        let mixer = Arc::new(Mutex::new(DeviceMixer::new()));

                        let mixer_cb = mixer.clone();
                        let total_ch = channels as usize;

                        let stream = device
                            .build_output_stream(
                                &config,
                                move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                                    // Non-blocking lock: never stall the OS real-time audio thread.
                                    match mixer_cb.try_lock() {
                                        Ok(mut mx) => mix_audio_block(&mut mx, data, total_ch),
                                        Err(_) => data.fill(0.0),
                                    }
                                },
                                |err| eprintln!("[AudioRouter] Stream error: {err}"),
                                None,
                            )
                            .map_err(|e| format!("Build stream failed: {e}"))?;

                        stream.play().map_err(|e| format!("Play failed: {e}"))?;

                        Ok(DeviceState {
                            mixer,
                            stream,
                            channels,
                            sample_rate,
                        })
                    })();

                    match result {
                        Ok(ds) => {
                            devices.insert(device_index, ds);
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                    }
                }

                // Insert pair audio into the device mixer and drain retired buffers off the RT thread.
                if let Some(ds) = devices.get(&device_index) {
                    let (replaced, retired, pair_count) = {
                        let mut mx = ds.mixer.lock().unwrap();
                        let replaced = mx.pairs.insert(
                            channel_pair,
                            PairAudio {
                                samples: Arc::new(stereo_pcm),
                                position: 0,
                            },
                        );
                        let retired = mx.drain_retired();
                        let pair_count = mx.pairs.len();
                        (replaced, retired, pair_count)
                    };
                    drop(replaced);
                    drop(retired);
                    active_pairs.store(pair_count, Ordering::Relaxed);
                    let _ = reply.send(Ok(duration_ms));
                } else {
                    let _ = reply.send(Err("Device state missing".to_string()));
                }
            }
            AudioCmd::Stop {
                device_index,
                channel_pair,
                reply,
            } => {
                match channel_pair {
                    Some(pair) => {
                        if let Some(ds) = devices.get(&device_index) {
                            let (removed, retired, is_empty) = {
                                let mut mx = ds.mixer.lock().unwrap();
                                let removed = mx.pairs.remove(&pair);
                                let retired = mx.drain_retired();
                                (removed, retired, mx.pairs.is_empty())
                            };
                            drop(removed);
                            drop(retired);
                            if is_empty {
                                devices.remove(&device_index);
                            }
                        }
                    }
                    None => {
                        devices.remove(&device_index);
                    }
                }
                active_pairs.store(
                    devices.values().map(|ds| ds.mixer.lock().unwrap().pairs.len()).sum(),
                    Ordering::Relaxed,
                );
                let _ = reply.send(());
            }
        }
    }
}

// ── Handlers ─────────────────────────────────────────────────────────

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
    })
}

async fn list_devices() -> Result<Json<Vec<DeviceInfo>>, (StatusCode, String)> {
    let host = cpal::default_host();
    let mut devices = Vec::new();

    for (i, device) in host
        .output_devices()
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to enumerate devices: {e}"),
            )
        })?
        .enumerate()
    {
        let name = device.name().unwrap_or_else(|_| format!("Device {i}"));
        let max_channels = device
            .supported_output_configs()
            .map(|configs| configs.map(|c| c.channels()).max().unwrap_or(0))
            .unwrap_or(0);

        devices.push(DeviceInfo {
            index: i,
            name,
            max_channels,
        });
    }

    Ok(Json(devices))
}

async fn play_audio(
    State(state): State<AppState>,
    Json(req): Json<PlayRequest>,
) -> Result<Json<PlayResponse>, (StatusCode, String)> {
    // 1. Resolve device config (on current thread — device enumeration is Send)
    let host = cpal::default_host();
    let device = host
        .output_devices()
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Enumerate failed: {e}"),
            )
        })?
        .nth(req.device_index)
        .ok_or((
            StatusCode::BAD_REQUEST,
            format!("Device {} not found", req.device_index),
        ))?;

    let device_name = device.name().unwrap_or_default();
    let needed_channels = ((req.channel_pair + 1) * 2) as u16;

    let config_range = device
        .supported_output_configs()
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("No output configs: {e}"),
            )
        })?
        .filter(|c| c.channels() >= needed_channels)
        .max_by_key(|c| c.channels())
        .ok_or((
            StatusCode::BAD_REQUEST,
            format!(
                "Device '{}' doesn't support {} channels (need pair {})",
                device_name, needed_channels, req.channel_pair
            ),
        ))?;

    let out_channels = config_range.channels();
    let min_rate = config_range.min_sample_rate().0;
    let max_rate = config_range.max_sample_rate().0;

    // 2. Fetch audio over HTTP using the pooled client (async, on tokio runtime)
    let audio_bytes = shared_http_client()
        .get(&req.url)
        .send()
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Fetch failed: {e}")))?
        .bytes()
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Read bytes failed: {e}")))?;

    // 3. Decode MP3 → stereo PCM and match the hardware sample rate off the async worker threads
    let raw_bytes = audio_bytes.to_vec();
    let (stereo_samples, sample_rate) = tokio::task::spawn_blocking(move || -> Result<(Vec<f32>, u32), String> {
        let decoded = decode_mp3_to_stereo(raw_bytes)?;
        let target_rate = select_output_sample_rate(min_rate, max_rate, decoded.sample_rate);
        let samples = if decoded.sample_rate == target_rate {
            decoded.stereo_samples
        } else {
            resample_stereo(&decoded.stereo_samples, decoded.sample_rate, target_rate)
        };
        Ok((samples, target_rate))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Decode task failed: {e}")))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("Decode: {e}")))?;

    // Calculate duration from output stereo frames and output sample rate
    let frame_count = stereo_samples.len() / 2;
    let duration_ms = if sample_rate > 0 {
        (frame_count as u64 * 1000) / sample_rate as u64
    } else {
        0
    };

    // 4. Send stereo PCM to audio thread (mixer handles channel mapping)
    let (reply_tx, reply_rx) = oneshot::channel();
    state
        .audio_tx
        .send(AudioCmd::Play {
            device_index: req.device_index,
            channel_pair: req.channel_pair,
            stereo_pcm: stereo_samples,
            channels: out_channels,
            sample_rate,
            duration_ms,
            reply: reply_tx,
        })
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Audio thread not running".to_string(),
            )
        })?;

    match reply_rx.await {
        Ok(Ok(dur_ms)) => {
            println!(
                "[AudioRouter] Playing on '{}' ch {}-{} (pair {}) duration {}ms",
                device_name,
                req.channel_pair * 2 + 1,
                req.channel_pair * 2 + 2,
                req.channel_pair,
                dur_ms
            );
            Ok(Json(PlayResponse {
                ok: true,
                duration_ms: Some(dur_ms),
                error: None,
            }))
        }
        Ok(Err(e)) => Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
        Err(_) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Audio thread dropped reply".to_string(),
        )),
    }
}

async fn stop_playback(
    State(state): State<AppState>,
    Json(req): Json<StopRequest>,
) -> Result<Json<PlayResponse>, (StatusCode, String)> {
    let (reply_tx, reply_rx) = oneshot::channel();
    state
        .audio_tx
        .send(AudioCmd::Stop {
            device_index: req.device_index,
            channel_pair: req.channel_pair,
            reply: reply_tx,
        })
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Audio thread not running".to_string(),
            )
        })?;

    let _ = reply_rx.await;
    Ok(Json(PlayResponse {
        ok: true,
        duration_ms: None,
        error: None,
    }))
}

// ── MP3 Decoder & Resampler ──────────────────────────────────────────

struct DecodedAudio {
    stereo_samples: Vec<f32>,
    sample_rate: u32,
}

/// Prefer standard broadcast rates (48 kHz / 44.1 kHz) or exact source rate
/// rather than blindly opening interfaces at 96/192 kHz.
fn select_output_sample_rate(min_hz: u32, max_hz: u32, source_hz: u32) -> u32 {
    if source_hz >= min_hz && source_hz <= max_hz && source_hz > 0 {
        source_hz
    } else if 48_000 >= min_hz && 48_000 <= max_hz {
        48_000
    } else if 44_100 >= min_hz && 44_100 <= max_hz {
        44_100
    } else if source_hz > 0 {
        source_hz.clamp(min_hz, max_hz)
    } else {
        max_hz
    }
}

/// Interleaved stereo resampler using 4-point Catmull-Rom cubic interpolation.
fn resample_stereo(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    let in_frames = input.len() / 2;
    if in_frames == 0 || from_rate == 0 || to_rate == 0 {
        return Vec::new();
    }
    if from_rate == to_rate || in_frames == 1 {
        return input[..in_frames * 2].to_vec();
    }

    let ratio = from_rate as f64 / to_rate as f64;
    let out_frames = ((in_frames as f64 * to_rate as f64) / from_rate as f64).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_frames * 2);
    let max_idx = in_frames - 1;

    #[inline]
    fn catmull_rom(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
        let t2 = t * t;
        let t3 = t2 * t;
        0.5 * ((2.0 * y1)
            + (-y0 + y2) * t
            + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
            + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
    }

    for out_i in 0..out_frames {
        let pos = out_i as f64 * ratio;
        let base = (pos.floor() as usize).min(max_idx);
        let frac = (pos - base as f64) as f32;

        let i0 = base.saturating_sub(1);
        let i1 = base;
        let i2 = (base + 1).min(max_idx);
        let i3 = (base + 2).min(max_idx);

        let l = catmull_rom(
            input[i0 * 2],
            input[i1 * 2],
            input[i2 * 2],
            input[i3 * 2],
            frac,
        )
        .clamp(-1.0, 1.0);
        let r = catmull_rom(
            input[i0 * 2 + 1],
            input[i1 * 2 + 1],
            input[i2 * 2 + 1],
            input[i3 * 2 + 1],
            frac,
        )
        .clamp(-1.0, 1.0);
        out.push(l);
        out.push(r);
    }

    out
}

fn decode_mp3_to_stereo(data: Vec<u8>) -> Result<DecodedAudio, String> {
    let cursor = Cursor::new(data);
    let mss = MediaSourceStream::new(Box::new(cursor), Default::default());

    let mut hint = Hint::new();
    hint.with_extension("mp3");

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("Probe failed: {e}"))?;

    let mut format = probed.format;
    let track = format.default_track().ok_or("No default track")?;
    let track_id = track.id;
    let mut sample_rate = track.codec_params.sample_rate.unwrap_or(0);

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("Decoder init failed: {e}"))?;

    let mut stereo_samples: Vec<f32> = Vec::new();
    let mut reusable_buf: Option<(usize, symphonia::core::audio::SignalSpec, SampleBuffer<f32>)> =
        None;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::IoError(ref e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(e) => return Err(format!("Packet read error: {e}")),
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = decoder
            .decode(&packet)
            .map_err(|e| format!("Decode error: {e}"))?;
        let spec = *decoded.spec();
        if sample_rate == 0 {
            sample_rate = spec.rate;
        }
        let channels = spec.channels.count().max(1);
        let num_frames = decoded.capacity();

        let needs_new_buf = match reusable_buf {
            Some((cap, prev_spec, _)) => cap < num_frames || prev_spec != spec,
            None => true,
        };
        if needs_new_buf {
            reusable_buf = Some((
                num_frames,
                spec,
                SampleBuffer::<f32>::new(num_frames as u64, spec),
            ));
        }

        let (_, _, ref mut sample_buf) = reusable_buf.as_mut().unwrap();
        sample_buf.copy_interleaved_ref(decoded);
        let raw = sample_buf.samples();

        match channels {
            2 => stereo_samples.extend_from_slice(raw),
            1 => {
                stereo_samples.reserve(raw.len() * 2);
                for &s in raw {
                    stereo_samples.push(s);
                    stereo_samples.push(s);
                }
            }
            ch => {
                let frames = raw.len() / ch;
                stereo_samples.reserve(frames * 2);
                for f in 0..frames {
                    stereo_samples.push(raw[f * ch]);
                    stereo_samples.push(raw[f * ch + 1]);
                }
            }
        }
    }

    if sample_rate == 0 {
        sample_rate = 48_000;
    }

    Ok(DecodedAudio {
        stereo_samples,
        sample_rate,
    })
}

// ── HTTP Server ─────────────────────────────────────────────────────

fn is_local_authority(value: &str) -> bool {
    value
        .parse::<Authority>()
        .is_ok_and(|authority| !authority.as_str().contains('@') && is_local_host(authority.host()))
}

fn is_local_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || matches!(host, "127.0.0.1" | "[::1]")
}

fn is_local_origin(value: &str) -> bool {
    value.parse::<axum::http::Uri>().is_ok_and(|uri| {
        matches!(uri.scheme_str(), Some("http" | "https"))
            && uri.authority().is_some_and(|authority| {
                !authority.as_str().contains('@') && is_local_host(authority.host())
            })
            && uri.path() == "/"
            && uri.query().is_none()
    })
}

fn restream_request_origin_guard_allows(host: Option<&str>, origin: Option<&str>) -> bool {
    host.is_some_and(is_local_authority) && origin.is_none_or(is_local_origin)
}

/// Restream control is intentionally unauthenticated for the native localhost client.
/// Require a local Host and reject browser requests originating outside localhost.
async fn restream_origin_guard(request: Request, next: Next) -> Response {
    let host = request
        .headers()
        .get(axum::http::header::HOST)
        .map(|value| value.to_str().unwrap_or(""));
    let origin = request
        .headers()
        .get(axum::http::header::ORIGIN)
        .map(|value| value.to_str().unwrap_or(""));

    if !restream_request_origin_guard_allows(host, origin) {
        return StatusCode::FORBIDDEN.into_response();
    }

    next.run(request).await
}

fn http_app(state: AppState) -> Router {

    let legacy_routes = Router::new()
        .route("/health", get(health))
        .route("/devices", get(list_devices))
        .route("/play", post(play_audio))
        .route("/stop", post(stop_playback))
        .layer(
            CorsLayer::new()
                .allow_origin(tower_http::cors::Any)
                .allow_methods(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any),
        );

    let restream_control_routes = Router::new()
        .route("/setup", get(restream::setup_status))
        .route("/pair", post(restream::pair))
        .route("/start", post(restream::start))
        .route("/stop", post(restream::stop))
        .route_layer(middleware::from_fn(restream_origin_guard));

    let setup_routes = Router::new()
        .route("/setup", get(setup::page))
        .route("/setup.js", get(setup::script))
        .route("/setup.css", get(setup::style))
        .route_layer(middleware::from_fn(restream_origin_guard));

    legacy_routes
        .merge(setup_routes)
        .nest(
            "/restream",
            Router::new()
                .merge(restream_control_routes)
                .route("/status", get(restream::status)),
        )
        .with_state(state)
}

async fn run_http_server(
    audio_tx: mpsc::UnboundedSender<AudioCmd>,
    restream: restream::RestreamSupervisor,
    port: u16,
) {
    let app = http_app(AppState { audio_tx, restream });
    let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}"))
        .await
        .expect("Failed to bind port");

    axum::serve(listener, app).await.expect("Server error");
}

// ── Auto-Update ─────────────────────────────────────────────────────

async fn check_for_update() -> Option<(String, String)> {
    let resp = shared_http_client()
        .get("https://api.github.com/repos/OCplan/ocvoice-audio-router/releases?per_page=100")
        .header("User-Agent", "ocvoice-audio-router")
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    let releases = resp.json::<Vec<GitHubRelease>>().await.ok()?;
    select_update(releases, env!("CARGO_PKG_VERSION"))
}

fn select_update(releases: Vec<GitHubRelease>, current: &str) -> Option<(String, String)> {
    let current = semver::Version::parse(current).ok()?;
    releases.into_iter().filter_map(|release| {
        if release.draft || release.prerelease {
            return None;
        }
        let version = semver::Version::parse(release.tag_name.strip_prefix('v')?).ok()?;
        let has_app = release.assets.iter().any(|asset| {
            asset.name.starts_with("OCvoice-Audio-Router-")
                && (asset.name.ends_with(".dmg") || asset.name.ends_with(".zip")
                    || asset.name.ends_with(".exe"))
        });
        (version > current && version.pre.is_empty() && has_app)
            .then_some((version, release.tag_name, release.html_url))
    }).max_by(|a, b| a.0.cmp(&b.0)).map(|(_, tag, url)| (tag, url))
}

async fn update_check_loop(tray_tx: std::sync::mpsc::Sender<TrayUpdate>) {
    // Check on startup
    if let Some((tag, url)) = check_for_update().await {
        println!("[Update] New version available: {tag}");
        let _ = tray_tx.send(TrayUpdate::UpdateAvailable { tag, url });
    }

    // Then every 4 hours
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(4 * 60 * 60)).await;
        if let Some((tag, url)) = check_for_update().await {
            println!("[Update] New version available: {tag}");
            let _ = tray_tx.send(TrayUpdate::UpdateAvailable { tag, url });
        }
    }
}

// ── System Tray ─────────────────────────────────────────────────────

fn run_tray(device_count: usize, tray_rx: std::sync::mpsc::Receiver<TrayUpdate>, port: u16) {
    #[cfg(target_os = "macos")]
    let icon = tray_item::IconSource::Data {
        width: 36,
        height: 36,
        data: include_bytes!("../resources/macos/tray-icon.png").to_vec(),
    };
    // ksni unwraps its DBus session connection on its own thread, so without a
    // desktop session (headless, SSH) it panics there. The HTTP server is the
    // app; the tray is only a menu, so skip it rather than print a panic.
    #[cfg(target_os = "linux")]
    if ["DBUS_SESSION_BUS_ADDRESS", "DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .all(|var| std::env::var_os(var).is_none())
    {
        println!("  Tray: no desktop session, running without a tray icon");
        loop {
            std::thread::park();
        }
    }

    // A freedesktop icon-theme name; every desktop theme ships "audio-card".
    #[cfg(target_os = "linux")]
    let icon = tray_item::IconSource::Resource("audio-card");
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let icon = tray_item::IconSource::Resource("");

    let mut tray = TrayItem::new("OCvoice Audio Router", icon)
        .expect("Failed to create tray item");

    let version = env!("CARGO_PKG_VERSION");
    let _ = tray.add_label(&format!("OCvoice Audio Router v{version}"));
    let _ = tray.add_label(&format!("{device_count} audio device{}", if device_count == 1 { "" } else { "s" }));

    let _ = tray.add_menu_item("YouTube setup / Opsætning", move || {
        let _ = open::that(format!("http://127.0.0.1:{port}/setup"));
    });

    // Store update URL behind a mutex so the menu callback can read it
    let update_url: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let update_url_click = update_url.clone();

    // Spawn a thread to receive update notifications and store the URL
    std::thread::spawn(move || {
        while let Ok(TrayUpdate::UpdateAvailable { tag, url }) = tray_rx.recv() {
            println!("[Tray] Update indicator set for {tag}");
            *update_url.lock().unwrap() = Some(url);
        }
    });

    // ── Platform-specific menu construction + event loop ──

    #[cfg(target_os = "macos")]
    {
        let _ = tray.add_label(""); // visual gap (no separator on macOS)
        let _ = tray.add_menu_item("Check for Update", move || {
            let url = update_url_click.lock().unwrap();
            if let Some(ref u) = *url {
                let _ = open::that(u);
            } else {
                let _ = open::that("https://github.com/OCplan/ocvoice-audio-router/releases");
            }
        });
        let _ = tray.add_label(""); // visual gap
        tray.inner_mut().add_quit_item("Quit");

        // display() calls NSApp().run() — blocks forever on the main thread
        tray.inner_mut().display();
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        let _ = tray.inner_mut().add_separator();
        let _ = tray.add_menu_item("Check for Update", move || {
            let url = update_url_click.lock().unwrap();
            if let Some(ref u) = *url {
                let _ = open::that(u);
            } else {
                let _ = open::that("https://github.com/OCplan/ocvoice-audio-router/releases");
            }
        });
        let _ = tray.inner_mut().add_separator();
        let _ = tray.add_menu_item("Quit", || {
            std::process::exit(0);
        });

        // tray-item runs its own event thread here (the Win32 message loop,
        // or the ksni DBus service on Linux). Park the main thread to keep
        // the process alive.
        loop {
            std::thread::park();
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = update_url_click; // suppress unused warning
        // No tray support — just park the main thread
        loop {
            std::thread::park();
        }
    }
}

// ── Main ─────────────────────────────────────────────────────────────
// Main thread: tray-item event loop (AppKit requires main thread on macOS)
// OS thread #1: audio mixer (cpal, !Send)
// OS thread #2: tokio runtime → axum HTTP server + update checker

fn main() {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(9876);

    // Print device list on startup
    let host = cpal::default_host();
    println!("\n  OCvoice Audio Router v{}", env!("CARGO_PKG_VERSION"));
    println!("  ─────────────────────────────────");
    let mut device_count = 0;
    if let Ok(devices) = host.output_devices() {
        for (i, dev) in devices.enumerate() {
            let name = dev.name().unwrap_or_else(|_| "?".into());
            let max_ch = dev
                .supported_output_configs()
                .map(|c| c.map(|c| c.channels()).max().unwrap_or(0))
                .unwrap_or(0);
            println!("  [{i}] {name} ({max_ch}ch)");
            device_count = i + 1;
        }
    }

    // Set up auto-start on login
    setup_autostart();

    // Spawn audio thread (cpal::Stream is !Send)
    let (audio_tx, audio_rx) = mpsc::unbounded_channel();
    std::thread::spawn(move || run_audio_thread(audio_rx));

    // Create channel for tray updates from the update checker
    let (tray_tx, tray_rx) = std::sync::mpsc::channel();

    // Spawn tokio runtime on a background thread for HTTP server + update checker
    let audio_tx_clone = audio_tx.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        rt.block_on(async {
            tokio::spawn(update_check_loop(tray_tx));
            let restream = restream::RestreamSupervisor::load();
            run_http_server(audio_tx_clone, restream, port).await;
        });
    });

    println!("\n  Listening on http://localhost:{port}");
    println!("  Your web app will detect this automatically.\n");

    // Main thread: run tray event loop (blocks forever)
    run_tray(device_count, tray_rx, port);
}

#[cfg(test)]
mod origin_guard_tests {
    use super::restream_request_origin_guard_allows;

    #[test]
    fn origin_guard_allows_native_and_local_origins() {
        assert!(restream_request_origin_guard_allows(
            Some("localhost:48721"),
            None
        ));
        assert!(restream_request_origin_guard_allows(
            Some("127.0.0.1:48721"),
            Some("http://127.0.0.1:3000")
        ));
        assert!(restream_request_origin_guard_allows(
            Some("[::1]:48721"),
            Some("https://[::1]:3000")
        ));
    }

    #[test]
    fn origin_guard_rejects_remote_origin_and_non_local_host() {
        assert!(!restream_request_origin_guard_allows(
            Some("localhost:48721"),
            Some("https://attacker.example")
        ));
        assert!(!restream_request_origin_guard_allows(
            Some("router.attacker.example:48721"),
            None
        ));
        assert!(!restream_request_origin_guard_allows(None, None));
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn updater_selects_highest_app_release_not_dependency_or_preview() {
        let releases: Vec<GitHubRelease> = serde_json::from_value(serde_json::json!([
            {"tag_name":"ffmpeg-deps-99.0.0","html_url":"deps","draft":false,"prerelease":false,"assets":[{"name":"ffmpeg.gz"}]},
            {"tag_name":"v0.4.0","html_url":"app","draft":false,"prerelease":false,"assets":[{"name":"OCvoice-Audio-Router-Windows.zip"}]},
            {"tag_name":"v0.3.2","html_url":"old","draft":false,"prerelease":false,"assets":[{"name":"OCvoice-Audio-Router-Windows.exe"}]},
            {"tag_name":"v99.0.0","html_url":"draft","draft":true,"prerelease":false,"assets":[{"name":"OCvoice-Audio-Router-Windows.zip"}]},
            {"tag_name":"v98.0.0","html_url":"preview","draft":false,"prerelease":true,"assets":[{"name":"OCvoice-Audio-Router-Windows.zip"}]},
            {"tag_name":"v97.0.0","html_url":"empty","draft":false,"prerelease":false,"assets":[]}
        ])).unwrap();
        assert_eq!(select_update(releases, "0.3.2"), Some(("v0.4.0".into(), "app".into())));
        assert_eq!(select_update(vec![], "0.4.0"), None);
    }
}

#[cfg(test)]
mod audio_dsp_and_mixer_tests {
    use super::*;

    #[test]
    fn sample_rate_selection_avoids_unnecessary_high_rate_upscaling() {
        // 192 kHz capable USB audio interface receiving 24 kHz or 48 kHz speech
        assert_eq!(select_output_sample_rate(44_100, 192_000, 48_000), 48_000);
        assert_eq!(select_output_sample_rate(44_100, 192_000, 24_000), 48_000);
        assert_eq!(select_output_sample_rate(44_100, 44_100, 24_000), 44_100);
        assert_eq!(select_output_sample_rate(96_000, 192_000, 48_000), 96_000);
    }

    #[test]
    fn stereo_resampler_preserves_duration_and_signal_accuracy() {
        // 100 ms of 440 Hz stereo sine at 24 kHz → resampled to 48 kHz
        let from_rate = 24_000u32;
        let to_rate = 48_000u32;
        let in_frames = 2_400usize;
        let mut input = Vec::with_capacity(in_frames * 2);
        for i in 0..in_frames {
            let t = i as f64 / from_rate as f64;
            let l = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.5;
            let r = (2.0 * std::f64::consts::PI * 880.0 * t).cos() as f32 * 0.5;
            input.push(l);
            input.push(r);
        }

        let output = resample_stereo(&input, from_rate, to_rate);
        assert_eq!(output.len(), 4_800 * 2);

        // Verify interior samples match analytical waveform within tight cubic error
        let mut max_err_l = 0.0f32;
        let mut max_err_r = 0.0f32;
        for i in 16..(4_800 - 16) {
            let t = i as f64 / to_rate as f64;
            let exp_l = (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.5;
            let exp_r = (2.0 * std::f64::consts::PI * 880.0 * t).cos() as f32 * 0.5;
            max_err_l = max_err_l.max((output[i * 2] - exp_l).abs());
            max_err_r = max_err_r.max((output[i * 2 + 1] - exp_r).abs());
        }
        assert!(max_err_l < 0.005, "left channel cubic error too high: {max_err_l}");
        assert!(max_err_r < 0.01, "right channel cubic error too high: {max_err_r}");
    }

    #[test]
    fn rt_mixer_routes_pairs_applies_fades_clamps_and_retires_without_freeing() {
        let mut mx = DeviceMixer::new();
        let clip = Arc::new(vec![0.8f32; 256 * 2]);
        let strong_ref = Arc::clone(&clip);
        mx.pairs.insert(0, PairAudio { samples: clip, position: 0 });
        mx.pairs.insert(1, PairAudio { samples: Arc::new(vec![1.5f32; 256 * 2]), position: 0 });

        let mut out = vec![0.0f32; 256 * 4]; // 4-channel device (2 stereo pairs)
        mix_audio_block(&mut mx, &mut out, 4);

        // First frame starts at 0.0 (fade-in prevents pop)
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.0);
        // Middle frame reaches full amplitude on pair 0, clamped to 1.0 on pair 1
        assert!((out[128 * 4] - 0.8).abs() < 1e-6);
        assert!((out[128 * 4 + 1] - 0.8).abs() < 1e-6);
        assert_eq!(out[128 * 4 + 2], 1.0);
        assert_eq!(out[128 * 4 + 3], 1.0);
        // Last frame ends at 0.0 (fade-out prevents pop)
        assert_eq!(out[255 * 4], 0.0);
        assert_eq!(out[255 * 4 + 1], 0.0);

        // Finished clips are removed from active pairs and parked in `retired` (refcount still >= 2)
        assert!(mx.pairs.is_empty());
        assert_eq!(mx.retired.len(), 2);
        let capacity = mx.retired.capacity();
        let drained = mx.drain_retired();
        assert_eq!(drained.len(), 2);
        assert!(mx.retired.is_empty());
        assert_eq!(mx.retired.capacity(), capacity);
        assert_eq!(Arc::strong_count(&strong_ref), 2);
    }
}
