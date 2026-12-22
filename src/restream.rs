use axum::{extract::State, http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::AppState;

const TAIL_LIMIT: usize = 50;
// The engine prints this line whenever an output changes. Engines before
// 0.1.2 never do, and the page then says only that the connection runs.
const ENGINE_STATUS_LINE: &str = "restream-status ";
// Public deployment used by the OCvoice web client; HTTP actions use .site.
const PRODUCT_BACKEND: &str = "https://pastel-bandicoot-601.convex.site";
const PUBLIC_API: &str = "https://api.ocvoice.dk";

// A persisted device token belongs to the origin that issued it. A developer
// override must never forward that token to another backend.
fn pairing_origin(requested: Option<&str>, persisted: &PersistedConfig) -> Option<String> {
    let saved = persisted.convex_site_url.as_deref().unwrap_or(PRODUCT_BACKEND);
    let origin = requested.unwrap_or(saved).trim_end_matches('/');
    if persisted.device_token.is_some() && origin != saved.trim_end_matches('/') {
        return None;
    }
    let local = requested.is_some() && origin.strip_prefix("http://127.0.0.1:")
        .and_then(|port| port.parse::<u16>().ok())
        .is_some_and(|port| port != 0 && origin == format!("http://127.0.0.1:{port}"));
    (matches!(origin, PRODUCT_BACKEND | PUBLIC_API) || local).then(|| origin.to_owned())
}

const PAIR_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_GRACE: Duration = Duration::from_secs(2);
const RESTART_WINDOW: Duration = Duration::from_secs(10 * 60);
const MAX_RESTARTS: usize = 5;
const MAX_BACKOFF: Duration = Duration::from_secs(30);

type SharedChild = Arc<tokio::sync::Mutex<Child>>;

#[derive(Clone)]
pub(crate) struct RestreamSupervisor {
    inner: Arc<Mutex<RestreamInner>>,
    operation_lock: Arc<tokio::sync::Mutex<()>>,
}

struct RestreamInner {
    config: RestreamConfig,
    persisted: PersistedConfig,
    status: RestreamStatus,
    child: Option<SharedChild>,
    outputs: Option<HashMap<String, EngineOutput>>,
    supervisor_task: Option<JoinHandle<()>>,
    tail: VecDeque<String>,
    stopping: bool,
    restarts: VecDeque<Instant>,
    next_backoff: Duration,
}

#[derive(Clone, Debug)]
enum RestreamStatus {
    Stopped,
    Starting,
    Running { since_unix: u64 },
    Errored { message: String },
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct EngineOutput {
    state: String,
    source_away: bool,
    video_away: bool,
}

/// What the broadcasts are doing, worst news first: one language in trouble
/// must not hide behind the others.
fn broadcast_summary(outputs: &HashMap<String, EngineOutput>) -> &'static str {
    let any = |matches: fn(&EngineOutput) -> bool| outputs.values().any(matches);
    if outputs.is_empty() {
        "idle"
    } else if any(|output| output.state == "error") {
        "failed"
    } else if any(|output| output.video_away) {
        "videoAway"
    } else if any(|output| output.state != "live") {
        "starting"
    } else if any(|output| output.source_away) {
        "sourceAway"
    } else {
        "sending"
    }
}

struct RestreamConfig {
    convex_site_url: Option<String>,
    engine_path: PathBuf,
    ffmpeg_path: Option<PathBuf>,
    rtmp_port: u16,
    persistence_path: PathBuf,
}

#[derive(Clone, Default, Deserialize, Serialize)]
struct PersistedConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    convex_site_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    org_name: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct PairInfo {
    #[serde(rename = "orgName")]
    org_name: String,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestreamStatusView {
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<u64>,
    device_linked: bool,
    convex_configured: bool,
    tail: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct PairRequest {
    code: String,
    name: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct OkResponse {
    ok: bool,
}

#[derive(Serialize)]
pub(crate) struct ErrorResponse {
    error: String,
}

impl RestreamConfig {
    fn load() -> (Self, PersistedConfig) {
        let base = user_config_dir();
        Self::load_at(base.join("OCvoiceAudioRouter").join("restream.json"))
    }

    fn load_at(persistence_path: PathBuf) -> (Self, PersistedConfig) {
        let persisted = load_persisted(&persistence_path).unwrap_or_else(|error| {
            eprintln!("[Restream] Could not load persisted config: {error}");
            PersistedConfig::default()
        });
        let requested = std::env::var("RESTREAM_CONVEX_URL").ok();
        let convex_site_url = pairing_origin(requested.as_deref(), &persisted);
        let engine_path = std::env::var_os("RESTREAM_ENGINE_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(default_engine_path);
        let ffmpeg_path = std::env::var_os("RESTREAM_FFMPEG_PATH")
            .map(PathBuf::from)
            .or_else(|| bundled_ffmpeg_path(&engine_path));
        let rtmp_port = std::env::var("RESTREAM_RTMP_PORT")
            .ok()
            .and_then(|port| port.parse().ok())
            .unwrap_or(1935);

        (
            Self {
                convex_site_url,
                engine_path,
                ffmpeg_path,
                rtmp_port,
                persistence_path,
            },
            persisted,
        )
    }
}

fn user_config_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support");
    }

    #[cfg(target_os = "windows")]
    if let Some(app_data) = std::env::var_os("APPDATA") {
        return PathBuf::from(app_data);
    }

    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
}

impl RestreamSupervisor {
    pub(crate) fn load() -> Self {
        let (config, persisted) = RestreamConfig::load();
        Self::new(config, persisted)
    }

    fn new(config: RestreamConfig, persisted: PersistedConfig) -> Self {
        let mut tail = VecDeque::new();
        let status = if config.engine_path.is_file() {
            RestreamStatus::Stopped
        } else {
            let message = missing_engine_message(&config.engine_path);
            tail.push_back(format!("[supervisor] {message}"));
            RestreamStatus::Errored { message }
        };

        Self {
            inner: Arc::new(Mutex::new(RestreamInner {
                config,
                persisted,
                status,
                child: None,
                outputs: None,
                supervisor_task: None,
                tail,
                stopping: false,
                restarts: VecDeque::new(),
                next_backoff: Duration::from_secs(1),
            })),
            operation_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub(crate) async fn pair(
        &self,
        code: String,
        name: Option<String>,
    ) -> Result<PairInfo, String> {
        let _operation_guard = self.operation_lock.lock().await;
        let code = code.trim();
        if code.is_empty() || code.len() > 128 {
            return Err("pairing code must not be empty or longer than 128 characters".to_string());
        }
        let convex_url = {
            let inner = self.lock_inner();
            if inner.supervisor_task.is_some() {
                return Err("Stop the connection before pairing another computer account".to_string());
            }
            ensure_engine_exists(&inner.config.engine_path)?;
            inner.config.convex_site_url.clone()
                .ok_or_else(|| "OCvoice connection is not configured".to_string())?
        };
        // Codes and device tokens stay in HTTPS bodies, never process arguments or logs.
        let client = reqwest::Client::builder()
            .timeout(PAIR_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build().map_err(|_| "Could not connect to OCvoice".to_string())?;
        let mut payload = serde_json::json!({
            "code": code,
            "appVersion": concat!("ocvoice-audio-router/", env!("CARGO_PKG_VERSION")),
        });
        // The backend accepts an optional string, not JSON null.
        if let Some(name) = name.filter(|value| !value.trim().is_empty()) {
            payload["name"] = serde_json::Value::String(name);
        }
        let response = client.post(format!("{}/restream-device/pair", convex_url.trim_end_matches('/')))
            .json(&payload)
            .send().await.map_err(|_| "Could not reach OCvoice. Check your internet connection before generating a new code.".to_string())?;
        if !response.status().is_success() {
            return Err("OCvoice could not pair this code. Generate a new code in OCvoice and try again.".to_string());
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PairResponse {
            device_token: String,
            org_name: String,
        }
        let paired: PairResponse = response.json().await
            .map_err(|_| "OCvoice returned an invalid pairing response. Generate a new code.".to_string())?;
        if paired.device_token.is_empty() || paired.org_name.is_empty() {
            return Err("OCvoice returned an incomplete pairing response. Generate a new code.".to_string());
        }
        let org_name = paired.org_name.clone();
        let mut inner = self.lock_inner();
        let persisted = PersistedConfig {
            convex_site_url: Some(convex_url),
            device_token: Some(paired.device_token),
            org_name: Some(paired.org_name),
        };
        save_persisted(&inner.config.persistence_path, &persisted)?;
        inner.persisted = persisted;

        Ok(PairInfo { org_name })
    }

    pub(crate) async fn start(&self) -> Result<(), String> {
        let _operation_guard = self.operation_lock.lock().await;
        {
            let mut inner = self.lock_inner();
            if matches!(
                inner.status,
                RestreamStatus::Running { .. } | RestreamStatus::Starting
            ) || inner.supervisor_task.is_some()
            {
                return Ok(());
            }
            validate_start_config(&inner)?;
            inner.stopping = false;
            inner.restarts.clear();
            inner.next_backoff = Duration::from_secs(1);
            inner.status = RestreamStatus::Starting;
        }

        if let Err(error) = self.spawn_run_process().await {
            self.set_error(error.clone());
            return Err(error);
        }

        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let supervisor = self.clone();
        let task = tokio::spawn(async move {
            if ready_rx.await.is_err() {
                return;
            }
            supervisor.supervise().await;
        });
        self.lock_inner().supervisor_task = Some(task);
        let _ = ready_tx.send(());
        Ok(())
    }

    async fn spawn_run_process(&self) -> Result<(), String> {
        let (engine_path, convex_url, token, ffmpeg_path, rtmp_port) = {
            let inner = self.lock_inner();
            validate_start_config(&inner)?;
            (
                inner.config.engine_path.clone(),
                inner.config.convex_site_url.clone().unwrap_or_default(),
                inner.persisted.device_token.clone().unwrap_or_default(),
                inner.config.ffmpeg_path.clone(),
                inner.config.rtmp_port,
            )
        };

        let mut command = Command::new(&engine_path);
        command
            .kill_on_drop(true)
            .env("RESTREAM_DEVICE_TOKEN", &token)
            .arg("run")
            .arg("--convex")
            .arg(convex_url)
            .arg("--port")
            .arg(rtmp_port.to_string())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if let Some(path) = ffmpeg_path {
            command.arg("--ffmpeg").arg(path);
        }

        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to start restream engine: {error}"))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let child = Arc::new(tokio::sync::Mutex::new(child));
        {
            let mut inner = self.lock_inner();
            inner.child = Some(child);
            inner.outputs = None;
            inner.status = RestreamStatus::Running {
                since_unix: unix_now(),
            };
        }

        if let Some(stdout) = stdout {
            self.spawn_tail_reader(stdout, "stdout");
        }
        if let Some(stderr) = stderr {
            self.spawn_tail_reader(stderr, "stderr");
        }
        Ok(())
    }

    fn spawn_tail_reader<R>(&self, stream: R, label: &'static str)
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let supervisor = self.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stream).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(status) = line.strip_prefix(ENGINE_STATUS_LINE) {
                    supervisor.lock_inner().outputs = serde_json::from_str(status).ok();
                    continue;
                }
                supervisor.push_tail(format!("[{label}] {line}"));
            }
        });
    }

    async fn supervise(&self) {
        loop {
            let child = {
                let inner = self.lock_inner();
                if inner.stopping {
                    break;
                }
                inner.child.clone()
            };

            let failure = if let Some(child) = child {
                match child.lock().await.wait().await {
                    Ok(status) => {
                        if self.lock_inner().stopping {
                            self.clear_supervisor_task();
                            return;
                        }
                        format!("restream engine exited unexpectedly with {status}")
                    }
                    Err(error) => {
                        if self.lock_inner().stopping {
                            self.clear_supervisor_task();
                            return;
                        }
                        format!("failed to monitor restream engine: {error}")
                    }
                }
            } else {
                "restream engine was not running".to_string()
            };

            {
                let mut inner = self.lock_inner();
                inner.child = None;
                inner.status = RestreamStatus::Errored {
                    message: failure.clone(),
                };
            }
            self.push_tail(format!("[supervisor] {failure}"));

            let Some(delay) = self.next_restart_delay() else {
                break;
            };
            self.push_tail(format!(
                "[supervisor] Restarting in {} second(s)",
                delay.as_secs()
            ));
            tokio::time::sleep(delay).await;
            if self.lock_inner().stopping {
                break;
            }
            self.lock_inner().status = RestreamStatus::Starting;

            if let Err(error) = self.spawn_run_process().await {
                self.set_error(error.clone());
                self.push_tail(format!("[supervisor] {error}"));
            }
        }
        self.clear_supervisor_task();
    }

    fn next_restart_delay(&self) -> Option<Duration> {
        let mut inner = self.lock_inner();
        let now = Instant::now();
        while inner
            .restarts
            .front()
            .is_some_and(|attempt| now.duration_since(*attempt) > RESTART_WINDOW)
        {
            inner.restarts.pop_front();
        }
        inner.restarts.push_back(now);
        if inner.restarts.len() > MAX_RESTARTS {
            let message = format!("restream engine exceeded {MAX_RESTARTS} restarts in 10 minutes");
            inner.status = RestreamStatus::Errored {
                message: message.clone(),
            };
            push_tail_inner(&mut inner, format!("[supervisor] {message}"));
            return None;
        }

        let delay = inner.next_backoff;
        inner.next_backoff = (inner.next_backoff * 2).min(MAX_BACKOFF);
        Some(delay)
    }

    pub(crate) async fn stop(&self) -> Result<(), String> {
        let _operation_guard = self.operation_lock.lock().await;
        let (child, task) = {
            let mut inner = self.lock_inner();
            inner.stopping = true;
            (inner.child.clone(), inner.supervisor_task.take())
        };

        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }

        let stop_result = if let Some(child) = child {
            stop_child(&child).await
        } else {
            Ok(())
        };

        let mut inner = self.lock_inner();
        inner.child = None;
        inner.stopping = false;
        inner.restarts.clear();
        inner.next_backoff = Duration::from_secs(1);
        if let Err(error) = &stop_result {
            inner.status = RestreamStatus::Errored {
                message: error.clone(),
            };
            push_tail_inner(&mut inner, format!("[supervisor] {error}"));
        } else {
            inner.status = RestreamStatus::Stopped;
        }
        stop_result
    }

    pub(crate) async fn status(&self) -> RestreamStatusView {
        let inner = self.lock_inner();
        let engine_missing = !inner.config.engine_path.is_file()
            && !matches!(inner.status, RestreamStatus::Running { .. });
        let (status, since) = if engine_missing {
            ("errored", None)
        } else {
            match &inner.status {
                RestreamStatus::Stopped => ("stopped", None),
                RestreamStatus::Starting => ("starting", None),
                RestreamStatus::Running { since_unix } => ("running", Some(*since_unix)),
                RestreamStatus::Errored { message } => {
                    debug_assert!(!message.is_empty());
                    ("errored", None)
                }
            }
        };
        let mut tail: Vec<String> = inner.tail.iter().cloned().collect();
        if engine_missing {
            let message = format!(
                "[supervisor] {}",
                missing_engine_message(&inner.config.engine_path)
            );
            if tail.last() != Some(&message) {
                tail.push(message);
                if tail.len() > TAIL_LIMIT {
                    tail.remove(0);
                }
            }
        }

        RestreamStatusView {
            status,
            since,
            device_linked: inner.persisted.device_token.is_some(),
            convex_configured: inner.config.convex_site_url.is_some(),
            tail,
        }
    }

    pub(crate) async fn setup_status(&self) -> serde_json::Value {
        let status = self.status().await;
        let inner = self.lock_inner();
        serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "status": status.status,
            "broadcast": matches!(inner.status, RestreamStatus::Running { .. })
                .then(|| inner.outputs.as_ref().map(broadcast_summary))
                .flatten(),
            "deviceLinked": status.device_linked,
            "orgName": inner.persisted.org_name,
            "engineAvailable": inner.config.engine_path.is_file(),
            "videoSupportAvailable": inner.config.ffmpeg_path.as_ref().is_some_and(|path| path.is_file()),
            "obsServer": format!("rtmp://127.0.0.1:{}/live", inner.config.rtmp_port),
            "obsStreamKey": "ocvoice",
        })
    }

    fn set_error(&self, message: String) {
        self.lock_inner().status = RestreamStatus::Errored { message };
    }

    fn clear_supervisor_task(&self) {
        self.lock_inner().supervisor_task = None;
    }

    fn push_tail(&self, line: String) {
        let mut inner = self.lock_inner();
        let sanitized = sanitize_tail_line(&line, inner.persisted.device_token.as_deref());
        push_tail_inner(&mut inner, sanitized);
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RestreamInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn validate_start_config(inner: &RestreamInner) -> Result<(), String> {
    ensure_engine_exists(&inner.config.engine_path)?;
    if inner.config.convex_site_url.is_none() {
        return Err("RESTREAM_CONVEX_URL is not configured".to_string());
    }
    if inner.persisted.device_token.is_none() {
        return Err("restream device is not paired".to_string());
    }
    Ok(())
}

fn ensure_engine_exists(path: &Path) -> Result<(), String> {
    if path.is_file() {
        Ok(())
    } else {
        Err(missing_engine_message(path))
    }
}

fn missing_engine_message(path: &Path) -> String {
    format!("restream engine binary not found at {}", path.display())
}

// cfg-gated `return`s per target — needless_return would break the non-matching
// branches, so keep them and silence the lint for this fn only.
#[allow(clippy::needless_return)]
fn default_engine_path() -> PathBuf {
    let executable = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("."));

    #[cfg(target_os = "macos")]
    {
        return executable
            .parent()
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."))
            .join("Resources")
            .join("ocvoice-restream-engine");
    }

    #[cfg(target_os = "windows")]
    {
        return executable
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("ocvoice-restream-engine.exe");
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    executable
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("ocvoice-restream-engine")
}

fn bundled_ffmpeg_path(engine_path: &Path) -> Option<PathBuf> {
    let filename = if cfg!(target_os = "windows") {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let path = engine_path.parent()?.join(filename);
    path.is_file().then_some(path)
}

fn load_persisted(path: &Path) -> Result<PersistedConfig, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("invalid JSON in {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(PersistedConfig::default())
        }
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

fn save_persisted(path: &Path, persisted: &PersistedConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create {}: {error}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(persisted)
        .map_err(|error| format!("could not serialize restream config: {error}"))?;

    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let temporary_path = path.with_extension("json.tmp");
    let mut file = options
        .open(&temporary_path)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    file.write_all(&bytes)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary_path, fs::Permissions::from_mode(0o600))
            .map_err(|_| "Could not protect the saved computer connection".to_string())?;
    }
    file.sync_all().map_err(|_| "Could not save the computer connection".to_string())?;
    drop(file);
    fs::rename(&temporary_path, path)
        .map_err(|_| "Could not save the computer connection".to_string())?;
    Ok(())
}

fn sanitize_tail_line(line: &str, token: Option<&str>) -> String {
    let has_long_credential_like_word = line.split_whitespace().any(|word| {
        word.len() >= 32
            && word
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
    });
    if line.contains("rtmp://") || line.contains("rtmps://")
        || line.to_ascii_lowercase().contains("token")
        || token.is_some_and(|token| line.contains(token))
        || has_long_credential_like_word
    {
        "[engine] [redacted token line]".to_string()
    } else {
        line.to_string()
    }
}

fn push_tail_inner(inner: &mut RestreamInner, line: String) {
    inner.tail.push_back(line);
    while inner.tail.len() > TAIL_LIMIT {
        inner.tail.pop_front();
    }
}

async fn stop_child(child: &SharedChild) -> Result<(), String> {
    let mut child = child.lock().await;

    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let sent_sigterm = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .await
            .is_ok_and(|status| status.success());
        if !sent_sigterm {
            child
                .start_kill()
                .map_err(|error| format!("failed to kill restream engine: {error}"))?;
        }
    }

    #[cfg(not(unix))]
    child
        .start_kill()
        .map_err(|error| format!("failed to kill restream engine: {error}"))?;

    match tokio::time::timeout(STOP_GRACE, child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(format!("failed to wait for restream engine: {error}")),
        Err(_) => {
            child
                .start_kill()
                .map_err(|error| format!("failed to force-kill restream engine: {error}"))?;
            child
                .wait()
                .await
                .map(|_| ())
                .map_err(|error| format!("failed to reap restream engine: {error}"))
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn error_status(error: &str) -> StatusCode {
    if error.contains("not configured")
        || error.contains("not paired")
        || error.contains("must not be empty")
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

pub(crate) async fn pair(
    State(state): State<AppState>,
    Json(request): Json<PairRequest>,
) -> Result<Json<PairInfo>, (StatusCode, Json<ErrorResponse>)> {
    state
        .restream
        .pair(request.code, request.name)
        .await
        .map(Json)
        .map_err(|error| (error_status(&error), Json(ErrorResponse { error })))
}

pub(crate) async fn start(
    State(state): State<AppState>,
) -> Result<Json<OkResponse>, (StatusCode, Json<ErrorResponse>)> {
    state
        .restream
        .start()
        .await
        .map(|()| Json(OkResponse { ok: true }))
        .map_err(|error| (error_status(&error), Json(ErrorResponse { error })))
}

pub(crate) async fn stop(
    State(state): State<AppState>,
) -> Result<Json<OkResponse>, (StatusCode, Json<ErrorResponse>)> {
    state
        .restream
        .stop()
        .await
        .map(|()| Json(OkResponse { ok: true }))
        .map_err(|error| (error_status(&error), Json(ErrorResponse { error })))
}

pub(crate) async fn setup_status(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(state.restream.setup_status().await)
}

pub(crate) async fn status(State(state): State<AppState>) -> Json<RestreamStatusView> {
    Json(state.restream.status().await)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn restream_supervisor_lifecycle_and_auto_restart() {
        let test_dir = std::env::temp_dir().join(format!(
            "ocvoice-restream-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&test_dir).unwrap();
        let engine_path = test_dir.join("stub-engine.sh");
        let pid_path = test_dir.join("engine.pid");
        fs::write(
            &engine_path,
            "#!/bin/sh\nif [ \"$1\" = \"run\" ]; then\n  case \" $* \" in *\" --token \"*) exit 3 ;; esac\n  [ \"$RESTREAM_DEVICE_TOKEN\" = \"test-device-token-secret\" ] || exit 4\n  echo $$ > \"$(dirname \"$0\")/engine.pid\"\n  echo 'stub engine running'\n  trap 'exit 0' TERM INT\n  while :; do sleep 1; done\nfi\nexit 2\n",
        )
        .unwrap();
        fs::set_permissions(&engine_path, fs::Permissions::from_mode(0o700)).unwrap();

        let persistence_path = test_dir.join("config").join("restream.json");
        let persisted = PersistedConfig {
            convex_site_url: Some("https://example.invalid".to_string()),
            device_token: Some("test-device-token-secret".to_string()),
            org_name: Some("Test Org".to_string()),
        };
        save_persisted(&persistence_path, &persisted).unwrap();
        let config = RestreamConfig {
            convex_site_url: persisted.convex_site_url.clone(),
            engine_path,
            ffmpeg_path: None,
            rtmp_port: 1935,
            persistence_path,
        };
        let supervisor = RestreamSupervisor::new(config, persisted);

        let (audio_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = crate::http_app(AppState { audio_tx, restream: supervisor.clone() });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        let client = reqwest::Client::new();

        // Start → wait for the stub to actually write its pid (proves it ran;
        // status flips to Running on spawn, before the child executes, so gate
        // on the pid file rather than status to avoid a race).
        assert!(client.post(format!("{url}/restream/start")).send().await.unwrap().status().is_success());
        let first_pid = wait_for_pid(&pid_path, None, Duration::from_secs(10)).await;
        wait_for_status(&supervisor, "running", Duration::from_secs(2)).await;

        // Deliberate stop → Stopped, and it must NOT auto-restart.
        assert!(client.post(format!("{url}/restream/stop")).send().await.unwrap().status().is_success());
        wait_for_status(&supervisor, "stopped", Duration::from_secs(2)).await;

        // Start again, then KILL the child out from under the supervisor →
        // it must auto-restart with a fresh pid.
        assert!(client.post(format!("{url}/restream/start")).send().await.unwrap().status().is_success());
        let restarted_pid = wait_for_pid(&pid_path, Some(first_pid), Duration::from_secs(10)).await;
        let killed = std::process::Command::new("kill")
            .arg("-KILL")
            .arg(restarted_pid.to_string())
            .status()
            .unwrap();
        assert!(killed.success());

        let after_crash_pid =
            wait_for_pid(&pid_path, Some(restarted_pid), Duration::from_secs(10)).await;
        assert_ne!(restarted_pid, after_crash_pid);
        wait_for_status(&supervisor, "running", Duration::from_secs(2)).await;
        assert!(client.post(format!("{url}/restream/stop")).send().await.unwrap().status().is_success());

        server.abort();
        fs::remove_dir_all(test_dir).unwrap();
    }

    #[tokio::test]
    async fn setup_page_says_what_the_broadcasts_are_doing() {
        let test_dir = std::env::temp_dir().join(format!(
            "ocvoice-restream-outputs-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&test_dir).unwrap();
        let engine_path = test_dir.join("stub-engine.sh");
        fs::write(
            &engine_path,
            "#!/bin/sh\necho 'restream-status {\"en\":{\"state\":\"live\",\"sourceAway\":true,\"videoAway\":false}}'\ntrap 'exit 0' TERM INT\nwhile :; do sleep 1; done\n",
        )
        .unwrap();
        fs::set_permissions(&engine_path, fs::Permissions::from_mode(0o700)).unwrap();
        let supervisor = RestreamSupervisor::new(
            RestreamConfig {
                convex_site_url: Some("https://example.invalid".to_string()),
                engine_path,
                ffmpeg_path: None,
                rtmp_port: 1935,
                persistence_path: test_dir.join("restream.json"),
            },
            PersistedConfig {
                device_token: Some("test-device-token-secret".to_string()),
                ..PersistedConfig::default()
            },
        );
        assert!(supervisor.setup_status().await["broadcast"].is_null());
        supervisor.start().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while supervisor.setup_status().await["broadcast"] != "sourceAway" {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("engine status never reached the setup page");
        supervisor.stop().await.unwrap();
        assert!(supervisor.setup_status().await["broadcast"].is_null());
        fs::remove_dir_all(test_dir).unwrap();
    }

    async fn wait_for_status(supervisor: &RestreamSupervisor, expected: &str, timeout: Duration) {
        let result = tokio::time::timeout(timeout, async {
            loop {
                if supervisor.status().await.status == expected {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        assert!(result.is_ok(), "timed out waiting for {expected}");
    }

    async fn wait_for_pid(path: &Path, previous: Option<u32>, timeout: Duration) -> u32 {
        tokio::time::timeout(timeout, async {
            loop {
                if let Ok(contents) = fs::read_to_string(path) {
                    if let Ok(pid) = contents.trim().parse::<u32>() {
                        if Some(pid) != previous {
                            return pid;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("timed out waiting for stub engine pid")
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use axum::{routing::post, Router};

    #[test]
    fn pairing_targets_are_explicit_and_credentials_cannot_cross_origins() {
        let mut config = PersistedConfig::default();
        assert_eq!(pairing_origin(None, &config).as_deref(), Some(PRODUCT_BACKEND));
        assert_eq!(pairing_origin(Some(PUBLIC_API), &config).as_deref(), Some(PUBLIC_API));
        let local = "http://127.0.0.1:8123";
        assert_eq!(pairing_origin(Some(local), &config).as_deref(), Some(local));
        for bad in ["", "http://127.0.0.1:0", "http://127.0.0.1:80@other.invalid",
                    "https://api.ocvoice.dk.attacker.invalid", "https://api.ocvoice.dk/path"] {
            assert!(pairing_origin(Some(bad), &config).is_none());
        }
        config.device_token = Some("fixture".to_owned());
        assert!(pairing_origin(Some(local), &config).is_none());
        assert!(pairing_origin(Some(PUBLIC_API), &config).is_none());
        config.convex_site_url = Some(local.to_owned());
        assert!(pairing_origin(None, &config).is_none());
        assert_eq!(pairing_origin(Some(local), &config).as_deref(), Some(local));
    }

    async fn serve(app: Router) -> (String, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        (url, task)
    }

    fn fixture(backend: String) -> (RestreamSupervisor, PathBuf) {
        let path = std::env::temp_dir().join(format!("ocvoice-http-{}-{}",
            std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let supervisor = RestreamSupervisor::new(RestreamConfig {
            convex_site_url: Some(backend),
            engine_path: std::env::current_exe().unwrap(),
            ffmpeg_path: Some(std::env::current_exe().unwrap()),
            rtmp_port: 1935,
            persistence_path: path.join("restream.json"),
        }, PersistedConfig::default());
        (supervisor, path)
    }

    async fn pairing_backend(Json(body): Json<serde_json::Value>) -> Response {
        use axum::response::IntoResponse;
        assert_eq!(body["appVersion"], concat!("ocvoice-audio-router/", env!("CARGO_PKG_VERSION")));
        if body.get("name").is_some_and(|name| !name.is_string()) {
            return (StatusCode::BAD_REQUEST, "optional name must be omitted or a string").into_response();
        }
        match body["code"].as_str() {
            Some("TEST2345") => Json(serde_json::json!({
                "deviceToken": "test-only-device-secret", "orgName": "Example organization"
            })).into_response(),
            Some("BROKEN") => Json(serde_json::json!({"deviceToken": ""})).into_response(),
            _ => (StatusCode::BAD_REQUEST, "private-provider-error-test-secret").into_response(),
        }
    }

    use axum::response::Response;

    #[tokio::test]
    async fn real_http_setup_pairing_and_origin_isolation() {
        let (backend, backend_task) = serve(Router::new().route("/restream-device/pair", post(pairing_backend))).await;
        let (supervisor, directory) = fixture(backend);
        let (audio_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (url, task) = serve(crate::http_app(AppState { audio_tx, restream: supervisor.clone() })).await;
        let client = reqwest::Client::new();
        for path in ["/setup", "/setup.js", "/setup.css", "/restream/setup"] {
            let response = client.get(format!("{url}{path}")).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert!(response.headers().get("access-control-allow-origin").is_none());
            if path == "/setup" {
                assert_eq!(response.headers()["x-frame-options"], "DENY");
                assert!(response.headers()["content-security-policy"].to_str().unwrap().contains("frame-ancestors 'none'"));
                assert!(response.text().await.unwrap().contains("pair-form"));
            }
            for (header, value) in [("Origin", "https://attacker.invalid"), ("Host", "attacker.invalid"), ("Origin", "null")] {
                assert_eq!(client.get(format!("{url}{path}")).header(header, value).send().await.unwrap().status(), StatusCode::FORBIDDEN);
            }
        }
        for action in ["pair", "start", "stop"] {
            for (header, value) in [("Origin", "https://attacker.invalid"), ("Host", "attacker.invalid")] {
                assert_eq!(client.post(format!("{url}/restream/{action}")).header(header, value)
                    .json(&serde_json::json!({"code":"TEST2345"})).send().await.unwrap().status(), StatusCode::FORBIDDEN);
            }
        }
        let preflight = client.request(reqwest::Method::OPTIONS, format!("{url}/restream/pair"))
            .header("Origin", "https://attacker.invalid").header("Access-Control-Request-Method", "POST").send().await.unwrap();
        assert!(preflight.headers().get("access-control-allow-origin").is_none());
        let legacy = client.get(format!("{url}/health")).header("Origin", "https://ocvoice.dk").send().await.unwrap();
        assert_eq!(legacy.headers()["access-control-allow-origin"], "*");
        assert_eq!(legacy.json::<serde_json::Value>().await.unwrap()["version"], env!("CARGO_PKG_VERSION"));
        assert!(!supervisor.status().await.device_linked);
        assert_eq!(client.post(format!("{url}/restream/start")).send().await.unwrap().status(), StatusCode::BAD_REQUEST);
        for code in ["EXPIRED", "BROKEN"] {
            let response = client.post(format!("{url}/restream/pair")).json(&serde_json::json!({"code":code})).send().await.unwrap();
            assert!(!response.status().is_success());
            assert!(!response.text().await.unwrap().contains("test-secret"));
            assert!(!supervisor.status().await.device_linked);
        }
        let response = client.post(format!("{url}/restream/pair")).header("Origin", &url)
            .json(&serde_json::json!({"code":" TEST2345 "})).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.json::<serde_json::Value>().await.unwrap(), serde_json::json!({"orgName":"Example organization"}));
        let persisted = load_persisted(&directory.join("restream.json")).unwrap();
        assert_eq!(persisted.device_token.as_deref(), Some("test-only-device-secret"));
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(directory.join("restream.json")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        for path in ["/restream/status", "/restream/setup"] {
            let body = client.get(format!("{url}{path}")).send().await.unwrap().text().await.unwrap();
            assert!(!body.contains("test-only-device-secret"));
            assert!(!body.contains("convex.site"));
        }
        let safe = supervisor.setup_status().await;
        assert_eq!(safe["obsServer"], "rtmp://127.0.0.1:1935/live");
        assert_eq!(safe["deviceLinked"], true);
        assert!(client.post(format!("{url}/restream/stop")).send().await.unwrap().status().is_success());
        task.abort(); backend_task.abort(); fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn failed_persistence_does_not_claim_computer_is_linked() {
        let (backend, backend_task) = serve(Router::new().route("/restream-device/pair", post(pairing_backend))).await;
        let (supervisor, directory) = fixture(backend);
        fs::create_dir_all(&directory).unwrap();
        fs::create_dir(directory.join("restream.json")).unwrap();
        assert!(supervisor.pair("TEST2345".into(), None).await.is_err());
        assert!(!supervisor.status().await.device_linked);
        backend_task.abort(); fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn broadcast_summary_reports_the_worst_language() {
        let summary = |json: &str| broadcast_summary(&serde_json::from_str(json).unwrap());
        let live = r#""da":{"state":"live","sourceAway":false,"videoAway":false}"#;
        assert_eq!(summary("{}"), "idle");
        assert_eq!(summary(&format!("{{{live}}}")), "sending");
        for (output, expected) in [
            (r#"{"state":"live","sourceAway":true}"#, "sourceAway"),
            (r#"{"state":"recovering"}"#, "starting"),
            (r#"{"state":"connecting","videoAway":true}"#, "videoAway"),
            (r#"{"state":"error","futureField":1}"#, "failed"),
        ] {
            assert_eq!(summary(&format!("{{{live},\"en\":{output}}}")), expected);
        }
    }

    #[test]
    fn diagnostics_redact_tokens_and_stream_keys() {
        for line in ["token abc", "rtmps://youtube.invalid/live2/private-key", "rtmp://host/live/private-key", "prefix known-secret suffix"] {
            assert!(sanitize_tail_line(line, Some("known-secret")).contains("redacted"));
        }
        assert_eq!(sanitize_tail_line("waiting for a job", None), "waiting for a job");
    }

    #[tokio::test]
    #[ignore = "manual browser fixture; serves only synthetic local data"]
    async fn setup_browser_preview() {
        let (backend, _backend_task) = serve(Router::new().route("/restream-device/pair", post(pairing_backend))).await;
        let (supervisor, _directory) = fixture(backend);
        let (audio_tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let app = crate::http_app(AppState { audio_tx, restream: supervisor });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:19876").await.unwrap();
        println!("Browser fixture: http://127.0.0.1:19876/setup (synthetic code TEST2345)");
        axum::serve(listener, app).await.unwrap();
    }
}
