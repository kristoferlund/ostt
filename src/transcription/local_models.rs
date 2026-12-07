use std::fs;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
static TEST_MODELS_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) fn set_test_models_dir(path: Option<PathBuf>) {
    *TEST_MODELS_DIR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = path;
}

use futures_util::StreamExt;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::{self, SelectedModel};

// Version 1 clients reject the whole of models.json if any entry has a provider
// they do not know, so models for newer providers are published in this file.
pub const REMOTE_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/kristoferlund/ostt-models/main/models-v2.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub id: String,
    #[serde(default = "default_local_provider_id")]
    pub provider_id: String,
    pub name: String,
    pub description: String,
    pub languages: Vec<String>,
    pub size_mb: u32,
    pub url: String,
    pub recommended_hardware: Option<String>,
    pub sha256: Option<String>,
    pub category: Option<String>,
    #[serde(default)]
    pub group_id: Option<String>,
    /// Whether the model supports `ostt transcribe - --stream`. Always
    /// written to the cache and the state, so that an entry without it is
    /// known to come from ostt 0.0.37 or older, which did not record it.
    #[serde(default)]
    pub streaming: bool,
}

/// Whether a stored registry entry records `streaming`.
fn records_streaming(entry: &serde_json::Value) -> bool {
    entry.get("streaming").is_some()
}

fn default_local_provider_id() -> String {
    "whisper".to_string()
}

#[derive(Debug, Deserialize)]
struct RegistryDocument {
    version: u32,
    models: Vec<RegistryEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalModelState {
    pub version: u32,
    #[serde(default)]
    pub custom_models: Vec<RegistryEntry>,
}

impl Default for LocalModelState {
    fn default() -> Self {
        Self {
            version: 1,
            custom_models: Vec::new(),
        }
    }
}

/// Returns the directory where local transcription models are stored.
pub fn models_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(path) = TEST_MODELS_DIR
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        return path;
    }

    crate::app_dirs::data_dir().join("models")
}

fn state_path() -> PathBuf {
    models_dir().join("models.json")
}

/// The last successfully fetched remote registry, so downloaded models keep
/// their provider and checksum when the registry cannot be reached.
fn registry_cache_path() -> PathBuf {
    models_dir().join("registry.json")
}

/// Returns the path of the Unix socket used by the local model daemon.
pub fn daemon_socket_path() -> PathBuf {
    crate::app_dirs::data_dir().join("ostt-daemon.sock")
}

/// Checks that the daemon can listen on `socket_path`.
///
/// A Unix socket path is limited to about 104 bytes on macOS and 108 on
/// Linux, so a deeply nested data directory can make it too long. The OS
/// error for that ("path must be shorter than SUN_LEN") does not say which
/// path or what to do.
pub fn check_daemon_socket_path(socket_path: &Path) -> anyhow::Result<()> {
    std::os::unix::net::SocketAddr::from_pathname(socket_path)
        .map(drop)
        .map_err(|_| {
            anyhow::anyhow!(
                "The daemon socket path is too long for a Unix socket ({} bytes): {}\n\
                 Set XDG_DATA_HOME to a shorter directory to use the daemon.",
                socket_path.as_os_str().len(),
                socket_path.display()
            )
        })
}

/// Returns the path of the PID file written by the local model daemon.
pub fn daemon_pid_path() -> PathBuf {
    crate::app_dirs::data_dir().join("ostt-daemon.pid")
}

pub fn model_files_dir() -> PathBuf {
    models_dir()
}

/// Error type for local model-related failures.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("Local model '{0}' was not found in the local model registry or custom models.")]
    NotFound(String),
    #[error("Local model '{0}' is not downloaded. Run `ostt model` to download it.")]
    NotDownloaded(String),
    #[error("Model file not found at {0}")]
    FileNotFound(PathBuf),
    #[error("Failed to load model: {0}")]
    LoadFailed(String),
    #[error("Local model registry source is not configured")]
    RegistryUnavailable,
}

#[derive(Debug, Clone)]
pub struct InstalledModelView {
    pub entry: RegistryEntry,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub modified_at: Option<SystemTime>,
    pub is_active: bool,
}

pub type DownloadProgressCallback = Box<dyn Fn(u64, u64, f64) + Send + Sync + 'static>;

/// Structured lifecycle events reported while downloading a local model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DownloadProgressEvent {
    Progress {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_mbps: f64,
    },
    Verifying,
}

pub type DownloadEventCallback =
    Box<dyn FnMut(DownloadProgressEvent) -> anyhow::Result<()> + Send + 'static>;

#[derive(Debug, Clone)]
pub struct DownloadHandle {
    cancelled: Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for DownloadHandle {
    fn default() -> Self {
        Self {
            cancelled: Arc::new(tokio::sync::watch::Sender::new(false)),
        }
    }
}

impl DownloadHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    /// Resolves once [`cancel`](Self::cancel) has been called.
    async fn cancelled(&self) {
        // The handle owns the sender, so the channel cannot close.
        let _ = self
            .cancelled
            .subscribe()
            .wait_for(|cancelled| *cancelled)
            .await;
    }
}

/// Await `future` unless the download is cancelled first, so a stalled
/// request or stream cannot hold up a cancel.
async fn unless_cancelled<T>(
    handle: Option<&DownloadHandle>,
    future: impl std::future::Future<Output = T>,
) -> anyhow::Result<T> {
    let Some(handle) = handle else {
        return Ok(future.await);
    };
    tokio::select! {
        biased;
        () = handle.cancelled() => anyhow::bail!("model download cancelled"),
        output = future => Ok(output),
    }
}

pub fn model_filename(id: &str, url: &str) -> String {
    let extension = url
        .split(['?', '#'])
        .next()
        .and_then(|without_query| without_query.rsplit('/').next())
        .and_then(|segment| segment.rsplit_once('.').map(|(_, extension)| extension))
        .filter(|extension| {
            !extension.is_empty() && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .unwrap_or("bin");

    format!("{id}.{extension}")
}

/// Strips credentials, query parameters, and fragments from a URL before logging.
pub(crate) fn redact_url_for_log(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(mut url) => {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            url.into()
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

pub fn model_destination(entry: &RegistryEntry) -> PathBuf {
    model_files_dir().join(model_filename(&entry.id, &entry.url))
}

pub fn mark_downloaded_registry_model(entry: &RegistryEntry) -> anyhow::Result<()> {
    let path = model_destination(entry);
    if !path.exists() {
        anyhow::bail!(
            "download completed but model file is missing at {}",
            path.display()
        );
    }

    Ok(())
}

pub fn register_custom_model(entry: RegistryEntry) -> anyhow::Result<()> {
    validate_custom_model_id(&entry)?;
    let mut state = load_state();
    check_filename_collision(&entry, &state)?;
    save_custom_model_entry(entry, &mut state)
}

pub fn register_downloaded_custom_model(entry: RegistryEntry) -> anyhow::Result<()> {
    validate_custom_model_id(&entry)?;
    let mut state = load_state();
    save_custom_model_entry(entry, &mut state)
}

fn save_custom_model_entry(
    entry: RegistryEntry,
    state: &mut LocalModelState,
) -> anyhow::Result<()> {
    state.custom_models.retain(|m| m.id != entry.id);
    state.custom_models.push(entry);
    save_state(state)
}

pub fn validate_custom_model_registration(entry: &RegistryEntry) -> anyhow::Result<()> {
    validate_custom_model_id(entry)?;
    check_filename_collision(entry, &load_state())
}

pub fn is_safe_model_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('.')
        && !id.contains("..")
        && id
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
}

fn is_valid_sha256(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_remote_registry_entry(entry: &RegistryEntry) -> anyhow::Result<()> {
    validate_model_provider(entry)?;
    if !is_safe_model_id(&entry.id) {
        anyhow::bail!("unsafe model id '{}'", entry.id);
    }
    let parsed_url = Url::parse(&entry.url)
        .map_err(|error| anyhow::anyhow!("invalid URL for '{}': {error}", entry.id))?;
    if parsed_url.scheme() != "https" {
        anyhow::bail!("non-HTTPS model URL for '{}'", entry.id);
    }
    let Some(sha256) = entry.sha256.as_deref() else {
        anyhow::bail!("missing sha256 checksum for '{}'", entry.id);
    };
    if !is_valid_sha256(sha256) {
        anyhow::bail!("invalid sha256 checksum for '{}'", entry.id);
    }
    Ok(())
}

pub fn full_model_id(provider_id: &str, id: &str) -> String {
    format!("{provider_id}/{id}")
}

pub fn installed_models(
    registry: &[RegistryEntry],
    state: &LocalModelState,
    selected_model: Option<&SelectedModel>,
) -> Vec<InstalledModelView> {
    registry
        .iter()
        .chain(state.custom_models.iter())
        .filter_map(|entry| {
            let path = model_files_dir().join(model_filename(&entry.id, &entry.url));
            let metadata = fs::metadata(&path).ok()?;

            Some(InstalledModelView {
                entry: entry.clone(),
                path,
                size_bytes: metadata.len(),
                modified_at: metadata.modified().ok(),
                is_active: selected_model
                    .map(|selected| {
                        selected.provider_id == entry.provider_id && selected.model_id == entry.id
                    })
                    .unwrap_or(false),
            })
        })
        .collect()
}

pub fn load_registry_entries() -> Result<Vec<RegistryEntry>, ModelError> {
    let bytes = fs::read(registry_cache_path()).map_err(|_| ModelError::RegistryUnavailable)?;
    serde_json::from_slice(&bytes).map_err(|_| ModelError::RegistryUnavailable)
}

pub async fn fetch_registry() -> anyhow::Result<Vec<RegistryEntry>> {
    let entries = fetch_remote_registry().await?;
    if let Err(error) = save_registry_cache(&entries) {
        tracing::warn!("Failed to cache the local model registry: {error}");
    }
    Ok(entries)
}

fn save_registry_cache(entries: &[RegistryEntry]) -> anyhow::Result<()> {
    crate::app_dirs::private_dir(&models_dir())?;
    let path = registry_cache_path();
    crate::app_dirs::write_private(&path, &serde_json::to_vec_pretty(entries)?)?;
    Ok(())
}

async fn fetch_remote_registry() -> anyhow::Result<Vec<RegistryEntry>> {
    fetch_registry_from_url(REMOTE_REGISTRY_URL).await
}

async fn fetch_registry_from_url(url: &str) -> anyhow::Result<Vec<RegistryEntry>> {
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|error| anyhow::anyhow!("failed to build HTTP client: {error}"))?;
    let response = client.get(url).send().await.map_err(|error| {
        anyhow::anyhow!(
            "failed to fetch remote model registry: {}",
            error.without_url()
        )
    })?;

    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("failed to fetch remote model registry: HTTP {status}");
    }

    let document = response
        .json::<RegistryDocument>()
        .await
        .map_err(|error| anyhow::anyhow!("failed to parse remote model registry: {error}"))?;
    if document.version != 1 {
        anyhow::bail!(
            "unsupported remote model registry version: {}",
            document.version
        );
    }
    // Skip entries for providers this version does not support or that fail
    // safety checks (unsafe ID, non-HTTPS URL, missing checksum).
    Ok(document
        .models
        .into_iter()
        .filter(|entry| match validate_remote_registry_entry(entry) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!("Skipping registry entry: {error}");
                false
            }
        })
        .collect())
}

/// Downloads `url` to `dest_path` through a temporary file, which replaces
/// `dest_path` only once the download is complete and, when `expected_sha256`
/// is given, matches it. A checksum mismatch leaves nothing behind.
pub async fn download_model(
    url: &str,
    dest_path: &Path,
    expected_sha256: Option<&str>,
    progress: Option<DownloadProgressCallback>,
    handle: Option<DownloadHandle>,
) -> anyhow::Result<()> {
    let on_event = progress.map(|callback| -> DownloadEventCallback {
        Box::new(move |event| {
            if let DownloadProgressEvent::Progress {
                downloaded_bytes,
                total_bytes,
                speed_mbps,
            } = event
            {
                callback(downloaded_bytes, total_bytes.unwrap_or(0), speed_mbps);
            }
            Ok(())
        })
    });
    download_model_with_events(url, dest_path, expected_sha256, on_event, handle).await
}

/// How long a download temp file must have gone unmodified before another
/// download may remove it as left behind.
const STALE_DOWNLOAD_AGE: std::time::Duration = std::time::Duration::from_secs(60);

/// A private (0600) `.download-*.tmp` file that a download is written to
/// before it is renamed into place. It is removed if dropped before then, and
/// locked while it exists so that [`remove_stale_downloads`] in another ostt
/// process leaves it alone.
struct TempDownloadFile {
    file: tempfile::NamedTempFile,
}

impl TempDownloadFile {
    fn create_in(parent: &Path) -> anyhow::Result<Self> {
        let file = tempfile::Builder::new()
            .prefix(".download-")
            .suffix(".tmp")
            .tempfile_in(parent)?;
        file.as_file().try_lock()?;
        Ok(Self { file })
    }

    fn file_mut(&mut self) -> &mut fs::File {
        self.file.as_file_mut()
    }

    fn commit(self, dest_path: &Path) -> anyhow::Result<()> {
        self.file
            .persist(dest_path)
            .map_err(|err| anyhow::anyhow!("failed to finalize downloaded model: {}", err.error))?;
        Ok(())
    }
}

/// Removes the temp files that downloads killed before they could clean up
/// left in `dir`, as a model can be gigabytes: `.download-*.tmp`, and
/// `<model>.tmp` from older versions. A live download's file is locked and
/// keeps being written to, so it is left alone; the age check also covers the
/// moment between creating a file and locking it.
fn remove_stale_downloads(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "tmp") {
            continue;
        }
        let stale = entry.metadata().is_ok_and(|metadata| {
            metadata.is_file()
                && metadata
                    .modified()
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age >= STALE_DOWNLOAD_AGE)
        });
        if !stale {
            continue;
        }
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        if file.try_lock().is_ok() {
            match fs::remove_file(&path) {
                Ok(()) => tracing::info!("Removed stale model download {}", path.display()),
                Err(error) => tracing::warn!(
                    "Failed to remove stale model download {}: {error}",
                    path.display()
                ),
            }
        }
    }
}

/// Like [`download_model`], but reports both chunk progress and checksum
/// verification events through `on_event`.
pub async fn download_model_with_events(
    url: &str,
    dest_path: &Path,
    expected_sha256: Option<&str>,
    mut on_event: Option<DownloadEventCallback>,
    handle: Option<DownloadHandle>,
) -> anyhow::Result<()> {
    let response = unless_cancelled(handle.as_ref(), reqwest::get(url))
        .await?
        .map_err(|error| {
            anyhow::anyhow!("failed to start model download: {}", error.without_url())
        })?;

    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("failed to download model: HTTP {status}");
    }

    let parent = dest_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "model destination {} has no parent directory",
                dest_path.display()
            )
        })?;
    crate::app_dirs::private_dir(parent)?;
    remove_stale_downloads(parent);

    let total_bytes = response.content_length();
    let mut temp_file = TempDownloadFile::create_in(parent)?;
    let mut downloaded_bytes = 0_u64;
    let started_at = Instant::now();
    let mut stream = response.bytes_stream();
    let expected_sha256 = expected_sha256.filter(|sha| !sha.is_empty());
    let mut hasher = expected_sha256.map(|_| Sha256::new());

    while let Some(chunk) = unless_cancelled(handle.as_ref(), stream.next()).await? {
        let chunk = chunk.map_err(|error| {
            anyhow::anyhow!("failed while downloading model: {}", error.without_url())
        })?;
        if chunk.is_empty() {
            continue;
        }
        temp_file.file_mut().write_all(&chunk)?;
        if let Some(hasher) = hasher.as_mut() {
            hasher.update(&chunk);
        }
        downloaded_bytes += chunk.len() as u64;

        if let Some(callback) = on_event.as_mut() {
            let elapsed = started_at.elapsed().as_secs_f64();
            let speed_mbps = if elapsed > 0.0 {
                (downloaded_bytes as f64 / (1024.0 * 1024.0)) / elapsed
            } else {
                0.0
            };
            callback(DownloadProgressEvent::Progress {
                downloaded_bytes,
                total_bytes,
                speed_mbps,
            })?;
        }
    }

    temp_file.file_mut().sync_all()?;
    if let (Some(expected), Some(hasher)) = (expected_sha256, hasher) {
        if let Some(callback) = on_event.as_mut() {
            callback(DownloadProgressEvent::Verifying)?;
        }
        let actual = format!("{:x}", hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            anyhow::bail!(
                "downloaded model checksum mismatch for {}: expected {}, got {}",
                dest_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("model"),
                expected,
                actual
            );
        }
    }

    temp_file.commit(dest_path)?;
    Ok(())
}

pub async fn resolve_custom_model(input: &str) -> anyhow::Result<RegistryEntry> {
    let url = Url::parse(input).map_err(|_| anyhow::anyhow!("custom models require a URL"))?;

    if is_direct_model_file_url(&url) {
        return resolve_direct_model_file_url(normalize_hugging_face_file_url(url)?).await;
    }

    if is_hugging_face_model_page_url(&url) {
        return resolve_hugging_face_model_page_url(url).await;
    }

    anyhow::bail!("custom model URL must be a Hugging Face model page or a direct model file URL")
}

fn is_hugging_face_model_page_url(url: &Url) -> bool {
    is_hugging_face_url(url)
        && !is_direct_model_file_url(url)
        && url.path_segments().is_some_and(|segments| {
            let segments: Vec<_> = segments.filter(|segment| !segment.is_empty()).collect();
            segments.len() >= 2
        })
}

fn is_hugging_face_url(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("huggingface.co" | "www.huggingface.co")
    )
}

fn normalize_hugging_face_file_url(url: Url) -> anyhow::Result<Url> {
    if !is_hugging_face_url(&url) {
        return Ok(url);
    }

    let Some(segments) = url.path_segments() else {
        return Ok(url);
    };
    let segments: Vec<_> = segments.filter(|segment| !segment.is_empty()).collect();
    if segments.len() < 5 || !matches!(segments[2], "blob" | "resolve") {
        return Ok(url);
    }

    Url::parse(&format!(
        "https://huggingface.co/{}/{}/resolve/{}/{}",
        segments[0],
        segments[1],
        segments[3],
        segments[4..].join("/")
    ))
    .map_err(Into::into)
}

fn is_direct_model_file_url(url: &Url) -> bool {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .is_some_and(is_compatible_model_filename)
}

pub fn load_state() -> LocalModelState {
    load_state_with(inspect_streaming)
}

/// Whether the installed `entry` at `path` supports streaming, found by
/// loading it on the CPU. A Whisper model never does, as transcribe.cpp has no
/// Whisper streaming, so it is not loaded: a large one takes seconds.
fn inspect_streaming(entry: &RegistryEntry, path: &Path) -> anyhow::Result<bool> {
    if entry.provider_id == "whisper" {
        return Ok(false);
    }
    Ok(crate::transcription::engine::inspect_model_file(path)?.streaming)
}

/// Loads the state. Custom models registered by ostt 0.0.37 or older do not
/// record `streaming`, so each one's installed file is inspected with
/// `inspect_streaming`, once: the result is saved, and a model that is not
/// installed or cannot be inspected is saved as not streaming.
fn load_state_with(
    inspect_streaming: impl Fn(&RegistryEntry, &Path) -> anyhow::Result<bool>,
) -> LocalModelState {
    let Some(document) = fs::read(state_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    else {
        return LocalModelState::default();
    };
    let unrecorded: Vec<String> = document["custom_models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| !records_streaming(entry))
        .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
        .collect();
    let Ok(mut state) = serde_json::from_value::<LocalModelState>(document) else {
        return LocalModelState::default();
    };
    if unrecorded.is_empty() {
        return state;
    }

    for entry in state
        .custom_models
        .iter_mut()
        .filter(|entry| unrecorded.contains(&entry.id))
    {
        let path = model_destination(entry);
        if !path.exists() {
            continue;
        }
        match inspect_streaming(entry, &path) {
            Ok(streaming) => entry.streaming = streaming,
            Err(error) => tracing::warn!(
                "Failed to inspect custom model '{}' for streaming support: {error}",
                entry.id
            ),
        }
    }
    if let Err(error) = save_state(&state) {
        tracing::warn!("Failed to save the streaming support of custom models: {error}");
    }
    state
}

async fn resolve_direct_model_file_url(url: Url) -> anyhow::Result<RegistryEntry> {
    let filename = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .ok_or_else(|| anyhow::anyhow!("direct model URL must include a filename"))?
        .to_string();
    let id = safe_id_from_filename(&filename)?;
    let size_mb = remote_size_mb(url.as_str()).await.unwrap_or(0);
    let entry = RegistryEntry {
        id,
        provider_id: default_local_provider_id(),
        name: filename.to_string(),
        description: "Custom model file".to_string(),
        languages: Vec::new(),
        size_mb,
        url: url.to_string(),
        recommended_hardware: None,
        sha256: None,
        category: Some("custom".to_string()),
        group_id: Some("Custom".to_string()),
        streaming: false,
    };
    validate_custom_model_id(&entry)?;
    Ok(entry)
}

#[derive(Debug, Deserialize)]
struct HuggingFaceModelInfo {
    siblings: Vec<HuggingFaceSibling>,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HuggingFaceSibling {
    rfilename: String,
    #[serde(default)]
    size: Option<u64>,
}

async fn resolve_hugging_face_model_page_url(url: Url) -> anyhow::Result<RegistryEntry> {
    let segments: Vec<_> = url
        .path_segments()
        .unwrap()
        .filter(|segment| !segment.is_empty())
        .collect();
    let repo = format!("{}/{}", segments[0], segments[1]);
    let api_url = format!("https://huggingface.co/api/models/{repo}");
    resolve_hugging_face_model_page_url_from_api(url, &api_url).await
}

async fn resolve_hugging_face_model_page_url_from_api(
    url: Url,
    api_url: &str,
) -> anyhow::Result<RegistryEntry> {
    let segments: Vec<_> = url
        .path_segments()
        .unwrap()
        .filter(|segment| !segment.is_empty())
        .collect();
    let repo = format!("{}/{}", segments[0], segments[1]);
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|error| anyhow::anyhow!("failed to build HTTP client: {error}"))?;
    let response = client
        .get(api_url)
        .header(reqwest::header::USER_AGENT, "ostt")
        .send()
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "failed to query Hugging Face model metadata: {}",
                error.without_url()
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let detail = body.lines().next().unwrap_or_default().trim();
        if detail.is_empty() {
            anyhow::bail!("failed to query Hugging Face model metadata: HTTP {status}");
        }
        anyhow::bail!("failed to query Hugging Face model metadata: HTTP {status}: {detail}");
    }
    let info = response
        .json::<HuggingFaceModelInfo>()
        .await
        .map_err(|error| anyhow::anyhow!("failed to parse Hugging Face model metadata: {error}"))?;
    let file = info
        .siblings
        .iter()
        .filter(|file| is_compatible_model_filename(&file.rfilename))
        .min_by_key(|file| compatible_model_rank(&file.rfilename))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Hugging Face model page does not expose a supported .gguf or ggml .bin model file"
            )
        })?;
    let id = safe_id_from_filename(&format!("{}-{}", repo.replace('/', "-"), file.rfilename))?;
    let languages = info
        .tags
        .iter()
        .filter_map(|tag| tag.strip_prefix("language:"))
        .map(ToString::to_string)
        .collect();
    let file_url = format!(
        "https://huggingface.co/{}/{}/resolve/main/{}",
        segments[0], segments[1], file.rfilename
    );
    let size_mb = match file.size {
        Some(size) => bytes_to_mb(size),
        None => remote_size_mb(&file_url).await.unwrap_or(0),
    };
    let entry = RegistryEntry {
        id,
        provider_id: default_local_provider_id(),
        name: repo,
        description: format!("Custom Hugging Face model file {}", file.rfilename),
        languages,
        size_mb,
        url: file_url,
        recommended_hardware: None,
        sha256: None,
        category: Some("custom".to_string()),
        group_id: Some("Custom".to_string()),
        streaming: false,
    };
    validate_custom_model_id(&entry)?;
    Ok(entry)
}

fn validate_custom_model_id(entry: &RegistryEntry) -> anyhow::Result<()> {
    validate_model_provider(entry)?;
    if !is_safe_model_id(&entry.id) {
        anyhow::bail!("custom model ID '{}' is not filesystem-safe", entry.id);
    }
    Ok(())
}

fn validate_model_provider(entry: &RegistryEntry) -> anyhow::Result<()> {
    if !crate::transcription::TranscriptionProvider::is_local_id(&entry.provider_id) {
        anyhow::bail!(
            "local model '{}' uses unsupported provider_id '{}'. Supported local providers: whisper, parakeet, moonshine, voxtral, cohere.",
            entry.id,
            entry.provider_id
        );
    }
    Ok(())
}

/// Checks for filename collision with an *existing unrelated* installed model.
/// Only called before registering a new custom model, not during URL resolution.
fn check_filename_collision(entry: &RegistryEntry, state: &LocalModelState) -> anyhow::Result<()> {
    let filename = model_filename(&entry.id, &entry.url);
    let path = model_files_dir().join(&filename);
    if !path.exists() {
        return Ok(());
    }
    // Allow collision if this exact ID is already registered as a custom model —
    // that is a replacement, not a conflict.
    let already_registered = state.custom_models.iter().any(|m| m.id == entry.id);
    if !already_registered {
        anyhow::bail!("custom model filename collision detected for {filename}");
    }
    Ok(())
}

fn is_compatible_model_filename(filename: &str) -> bool {
    let name = filename
        .rsplit('/')
        .next()
        .unwrap_or(filename)
        .to_ascii_lowercase();
    name.ends_with(".gguf") || (name.starts_with("ggml-") && name.ends_with(".bin"))
}

fn compatible_model_rank(filename: &str) -> u8 {
    let name = filename.to_ascii_lowercase();
    if name.ends_with(".gguf") {
        0
    } else if name.starts_with("ggml-") && name.ends_with(".bin") {
        1
    } else {
        2
    }
}

fn safe_id_from_filename(filename: &str) -> anyhow::Result<String> {
    let stem = filename
        .rsplit('/')
        .next()
        .and_then(|name| name.rsplit_once('.').map(|(stem, _)| stem).or(Some(name)))
        .unwrap_or(filename)
        .to_ascii_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string();

    if is_safe_model_id(&stem) {
        Ok(stem)
    } else {
        anyhow::bail!("custom model URL did not produce a filesystem-safe model ID")
    }
}

async fn remote_size_mb(url: &str) -> anyhow::Result<u32> {
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let response = client.head(url).send().await?;
    let header_bytes = || {
        response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
    };
    let bytes = response
        .content_length()
        .filter(|bytes| *bytes > 0)
        .or_else(header_bytes);
    Ok(bytes.map(bytes_to_mb).unwrap_or(0))
}

fn bytes_to_mb(bytes: u64) -> u32 {
    bytes.div_ceil(1024 * 1024).try_into().unwrap_or(u32::MAX)
}

pub fn save_state(state: &LocalModelState) -> anyhow::Result<()> {
    // Custom model URLs can be signed, so the state is the user's alone.
    let path = state_path();
    if let Some(parent) = path.parent() {
        crate::app_dirs::private_dir(parent)?;
    }
    let content = serde_json::to_string_pretty(state)?;
    crate::app_dirs::write_private(&path, content.as_bytes())?;
    Ok(())
}

pub fn load_custom_model_entries() -> Result<Vec<RegistryEntry>, ModelError> {
    Ok(load_state().custom_models)
}

pub fn resolve_installed_model_path(model_id: &str) -> Result<PathBuf, ModelError> {
    let entry = match find_model_entry(model_id) {
        Ok(entry) => entry,
        Err(ModelError::NotFound(_)) => return find_installed_file_by_id(model_id),
        Err(error) => return Err(error),
    };
    let path = model_files_dir().join(model_filename(&entry.id, &entry.url));

    if path.exists() {
        Ok(path)
    } else {
        // The entry's URL may name another extension than the file on disk,
        // e.g. after a registry model moved from ggml .bin to .gguf.
        find_installed_file_by_id(model_id)
    }
}

fn find_installed_file_by_id(model_id: &str) -> Result<PathBuf, ModelError> {
    if !is_safe_model_id(model_id) {
        return Err(ModelError::NotFound(model_id.to_string()));
    }

    let files_dir = model_files_dir();
    for extension in ["bin", "gguf"] {
        let path = files_dir.join(format!("{model_id}.{extension}"));
        if path.exists() {
            return Ok(path);
        }
    }

    Err(ModelError::NotDownloaded(model_id.to_string()))
}

pub fn activate_model(model_id: &str) -> anyhow::Result<SelectedModel> {
    activate_model_for_provider("whisper", model_id)
}

pub fn activate_model_for_provider(
    provider_id: &str,
    model_id: &str,
) -> anyhow::Result<SelectedModel> {
    let path = resolve_installed_model_path(model_id)?;
    if !path.exists() {
        return Err(ModelError::NotDownloaded(model_id.to_string()).into());
    }
    match find_model_entry(model_id) {
        Ok(entry) if entry.provider_id != provider_id => anyhow::bail!(
            "Local model '{model_id}' is a {0} model. Select it as {0}/{model_id}.",
            entry.provider_id
        ),
        // Whisper files placed in the models directory by hand have no entry.
        Err(_) if provider_id != "whisper" => {
            find_model_entry_for_provider(provider_id, model_id)?;
        }
        _ => {}
    }
    config::save_selected_model(provider_id, model_id)?;
    Ok(SelectedModel {
        provider_id: provider_id.to_string(),
        model_id: model_id.to_string(),
    })
}

pub fn deactivate_model() -> anyhow::Result<()> {
    config::clear_selected_model()
}

pub fn delete_model_for_provider(
    expected_provider_id: Option<&str>,
    model_id: &str,
) -> anyhow::Result<()> {
    let entry = match expected_provider_id {
        Some(expected) => match find_model_entry_for_provider(expected, model_id) {
            Ok(entry) => Some(entry),
            Err(_) => {
                if let Ok(other) = find_model_entry(model_id) {
                    anyhow::bail!(
                        "Local model '{model_id}' belongs to provider '{}', not '{expected}'. Use '{}/{model_id}'.",
                        other.provider_id,
                        other.provider_id
                    );
                }
                None
            }
        },
        None => find_model_entry(model_id).ok(),
    };
    let provider_id = entry
        .as_ref()
        .map(|entry| entry.provider_id.clone())
        .or_else(|| expected_provider_id.map(str::to_string));

    let file_path = match entry.as_ref().map(model_destination) {
        Some(path) if path.exists() => path,
        // The entry's URL may name another extension than the file on disk,
        // e.g. after a registry model moved from ggml .bin to .gguf, and a
        // Whisper file placed in the models directory by hand has no entry.
        _ => find_installed_file_by_id(model_id)?,
    };

    fs::remove_file(&file_path)?;

    let mut state = load_state();
    let custom_count = state.custom_models.len();
    state.custom_models.retain(|custom| {
        if custom.id != model_id {
            return true;
        }
        match provider_id.as_deref() {
            Some(target) => custom.provider_id != target,
            None => false,
        }
    });
    if state.custom_models.len() != custom_count {
        save_state(&state)?;
    }

    if config::get_selected_model_entry()?.is_some_and(|selected| {
        provider_id.as_deref().is_some_and(|provider_id| {
            selected.provider_id == provider_id && selected.model_id == model_id
        })
    }) {
        config::clear_selected_model()?;
    }

    Ok(())
}

fn find_model_entry_in(
    model_id: &str,
    registry: &[RegistryEntry],
    state: &LocalModelState,
) -> Result<RegistryEntry, ModelError> {
    state
        .custom_models
        .iter()
        .chain(registry.iter())
        .find(|entry| entry.id == model_id)
        .cloned()
        .ok_or_else(|| ModelError::NotFound(model_id.to_string()))
}

fn find_model_entry(model_id: &str) -> Result<RegistryEntry, ModelError> {
    let state = load_state();
    let registry_entries = load_registry_entries().unwrap_or_default();
    find_model_entry_in(model_id, &registry_entries, &state)
}

/// Returns whether the local `provider_id/model_id` supports streaming,
/// according to its custom model entry or the cached registry, without
/// network I/O. A registry cached by ostt 0.0.37 or older does not record
/// that, so the installed model is inspected instead, once: the result is
/// saved in the cache, and a model that cannot be inspected is saved as not
/// streaming.
pub fn is_model_streaming(provider_id: &str, model_id: &str) -> bool {
    is_model_streaming_with(provider_id, model_id, inspect_streaming)
}

fn is_model_streaming_with(
    provider_id: &str,
    model_id: &str,
    inspect_streaming: impl Fn(&RegistryEntry, &Path) -> anyhow::Result<bool>,
) -> bool {
    let is_model = |entry: &RegistryEntry| entry.provider_id == provider_id && entry.id == model_id;
    if let Some(custom) = load_state()
        .custom_models
        .iter()
        .find(|entry| is_model(entry))
    {
        return custom.streaming;
    }
    let Ok(bytes) = fs::read(registry_cache_path()) else {
        return false;
    };
    let (Ok(entries), Ok(mut stored)) = (
        serde_json::from_slice::<Vec<RegistryEntry>>(&bytes),
        serde_json::from_slice::<Vec<serde_json::Value>>(&bytes),
    ) else {
        return false;
    };
    let Some(index) = entries.iter().position(is_model) else {
        return false;
    };
    let entry = &entries[index];
    if records_streaming(&stored[index]) {
        return entry.streaming;
    }
    let path = Some(model_destination(entry))
        .filter(|path| path.exists())
        .or_else(|| find_installed_file_by_id(model_id).ok());
    let Some(path) = path else {
        return false;
    };
    let streaming = inspect_streaming(entry, &path).unwrap_or_else(|error| {
        tracing::warn!("Failed to inspect local model '{model_id}' for streaming support: {error}");
        false
    });
    // Only this entry: the others are still unknown, not non-streaming.
    stored[index]["streaming"] = serde_json::Value::Bool(streaming);
    let saved = serde_json::to_vec_pretty(&stored)
        .map_err(anyhow::Error::from)
        .and_then(|content| {
            Ok(crate::app_dirs::write_private(
                &registry_cache_path(),
                &content,
            )?)
        });
    if let Err(error) = saved {
        tracing::warn!("Failed to save the streaming support of '{model_id}': {error}");
    }
    streaming
}

fn find_model_entry_for_provider(
    provider_id: &str,
    model_id: &str,
) -> Result<RegistryEntry, ModelError> {
    let state = load_state();
    let registry_entries = load_registry_entries().unwrap_or_default();
    state
        .custom_models
        .iter()
        .chain(registry_entries.iter())
        .find(|entry| entry.provider_id == provider_id && entry.id == model_id)
        .cloned()
        .ok_or_else(|| ModelError::NotFound(model_id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn with_isolated_data_dir(test: impl FnOnce(PathBuf)) {
        let _guard = test_env_lock();
        let previous_home = env::var_os("HOME");
        let previous_xdg_config_home = env::var_os("XDG_CONFIG_HOME");
        let previous_xdg_data_home = env::var_os("XDG_DATA_HOME");
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!("ostt-local-models-test-{unique}"));
        let models_dir = dir.join("models");
        set_test_models_dir(Some(models_dir.clone()));
        env::set_var("HOME", &dir);
        env::set_var("XDG_CONFIG_HOME", dir.join(".config"));
        env::set_var("XDG_DATA_HOME", dir.join(".local").join("share"));

        test(models_dir);

        set_test_models_dir(None);
        if let Some(previous_home) = previous_home {
            env::set_var("HOME", previous_home);
        } else {
            env::remove_var("HOME");
        }
        if let Some(previous_xdg_config_home) = previous_xdg_config_home {
            env::set_var("XDG_CONFIG_HOME", previous_xdg_config_home);
        } else {
            env::remove_var("XDG_CONFIG_HOME");
        }
        if let Some(previous_xdg_data_home) = previous_xdg_data_home {
            env::set_var("XDG_DATA_HOME", previous_xdg_data_home);
        } else {
            env::remove_var("XDG_DATA_HOME");
        }
        let _ = fs::remove_dir_all(dir);
    }

    fn registry_entry(id: &str) -> RegistryEntry {
        RegistryEntry {
            id: id.to_string(),
            provider_id: default_local_provider_id(),
            name: format!("{id} model"),
            description: format!("{id} model description"),
            languages: vec!["en".to_string()],
            size_mb: 1,
            url: format!("https://example.com/{id}.bin"),
            recommended_hardware: None,
            sha256: None,
            category: None,
            group_id: None,
            streaming: false,
        }
    }

    fn registry_entry_with_url(id: &str, url: &str) -> RegistryEntry {
        RegistryEntry {
            url: url.to_string(),
            ..registry_entry(id)
        }
    }

    fn serve_once(status: &str, content_type: &str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let url = format!("http://{}", listener.local_addr().expect("server address"));
        let status = status.to_string();
        let content_type = content_type.to_string();

        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0_u8; 1024];
            let read = stream.read(&mut request).unwrap_or(0);
            let is_head = request[..read].starts_with(b"HEAD ");
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write headers");
            if !is_head {
                let _ = stream.write_all(&body);
            }
        });

        url
    }

    fn serve_two_chunks(
        status: &str,
        content_type: &str,
        first: Vec<u8>,
        second: Vec<u8>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let url = format!("http://{}", listener.local_addr().expect("server address"));
        let status = status.to_string();
        let content_type = content_type.to_string();

        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                first.len() + second.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write headers");
            stream.write_all(&first).expect("write first chunk");
            std::thread::sleep(std::time::Duration::from_millis(50));
            stream.write_all(&second).expect("write second chunk");
        });

        url
    }

    #[test]
    fn daemon_socket_path_check_names_a_path_too_long_for_a_unix_socket() {
        assert!(check_daemon_socket_path(Path::new("/tmp/ostt/ostt-daemon.sock")).is_ok());

        let long = PathBuf::from(format!("/{}/ostt-daemon.sock", "d".repeat(120)));
        let message = check_daemon_socket_path(&long).unwrap_err().to_string();
        assert!(message.contains("too long for a Unix socket"), "{message}");
        assert!(message.contains(&long.display().to_string()), "{message}");
        assert!(message.contains("XDG_DATA_HOME"), "{message}");
    }

    #[test]
    fn load_state_returns_default_when_missing() {
        with_isolated_data_dir(|_| {
            let state = load_state();

            assert_eq!(state.version, 1);
            assert!(state.custom_models.is_empty());
        });
    }

    #[test]
    fn models_dir_defaults_to_home_local_share() {
        let _guard = test_env_lock();
        let previous_home = env::var_os("HOME");
        let previous_xdg_config_home = env::var_os("XDG_CONFIG_HOME");
        let previous_xdg_data_home = env::var_os("XDG_DATA_HOME");
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let home = env::temp_dir().join(format!("ostt-models-home-test-{unique}"));
        set_test_models_dir(None);
        env::set_var("HOME", &home);
        env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        env::remove_var("XDG_DATA_HOME");

        assert_eq!(
            models_dir(),
            home.join(".local")
                .join("share")
                .join("ostt")
                .join("models")
        );

        if let Some(previous_home) = previous_home {
            env::set_var("HOME", previous_home);
        } else {
            env::remove_var("HOME");
        }
        if let Some(previous_xdg_data_home) = previous_xdg_data_home {
            env::set_var("XDG_DATA_HOME", previous_xdg_data_home);
        } else {
            env::remove_var("XDG_DATA_HOME");
        }
        if let Some(previous_xdg_config_home) = previous_xdg_config_home {
            env::set_var("XDG_CONFIG_HOME", previous_xdg_config_home);
        } else {
            env::remove_var("XDG_CONFIG_HOME");
        }
    }

    #[test]
    fn load_state_returns_default_when_corrupted() {
        with_isolated_data_dir(|_| {
            fs::create_dir_all(models_dir()).expect("create models dir");
            fs::write(state_path(), "not json").expect("write corrupted state");

            let state = load_state();

            assert_eq!(state.version, 1);
            assert!(state.custom_models.is_empty());
        });
    }

    #[test]
    fn save_and_load_state_round_trips() {
        with_isolated_data_dir(|_| {
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry("custom")],
            };

            save_state(&state).expect("save state");
            let loaded = load_state();

            assert_eq!(loaded.version, 1);
            assert_eq!(loaded.custom_models.len(), 1);
            assert_eq!(loaded.custom_models[0].id, "custom");
            assert_eq!(loaded.custom_models[0].languages, vec!["en"]);
        });
    }

    #[test]
    fn save_state_creates_parent_directory() {
        with_isolated_data_dir(|dir| {
            assert!(!dir.join("ostt").join("models").exists());

            save_state(&LocalModelState::default()).expect("save state");

            assert!(state_path().exists());
        });
    }

    #[test]
    fn model_filename_uses_id_with_url_extension() {
        assert_eq!(
            model_filename(
                "kb-whisper-large",
                "https://example.com/models/kb.bin?download=1"
            ),
            "kb-whisper-large.bin"
        );
        assert_eq!(
            model_filename("turbo", "https://example.com/ggml-turbo.gguf#fragment"),
            "turbo.gguf"
        );
        assert_eq!(
            model_filename("custom", "https://example.com/download"),
            "custom.bin"
        );
    }

    #[test]
    fn safe_model_id_allows_only_portable_filename_characters() {
        assert!(is_safe_model_id("kb-whisper.large_v3"));
        assert!(!is_safe_model_id(""));
        assert!(!is_safe_model_id("."));
        assert!(!is_safe_model_id(".."));
        assert!(!is_safe_model_id(".hidden"));
        assert!(!is_safe_model_id("foo..bar"));
        assert!(!is_safe_model_id("Large"));
        assert!(!is_safe_model_id("model/name"));
        assert!(!is_safe_model_id("model name"));
    }

    #[test]
    fn redact_url_for_log_strips_secrets_and_query_params() {
        assert_eq!(
            redact_url_for_log("https://user:secret@example.com/model.gguf?token=abc#frag"),
            "https://example.com/model.gguf"
        );
        assert_eq!(redact_url_for_log("not a url"), "<invalid-url>");
    }

    #[test]
    fn installed_models_discovers_registry_and_custom_files() {
        with_isolated_data_dir(|_| {
            let registry = vec![registry_entry_with_url(
                "turbo",
                "https://example.com/ggml-turbo.gguf",
            )];
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry("custom")],
            };
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_files_dir().join("turbo.gguf"), [1, 2, 3])
                .expect("write registry model");
            fs::write(model_files_dir().join("custom.bin"), [4, 5]).expect("write custom model");

            let installed = installed_models(&registry, &state, None);

            assert_eq!(installed.len(), 2);
            assert!(installed.iter().any(|model| {
                model.entry.id == "turbo"
                    && model.path == model_files_dir().join("turbo.gguf")
                    && model.size_bytes == 3
                    && model.modified_at.is_some()
            }));
            assert!(installed.iter().any(|model| {
                model.entry.id == "custom"
                    && model.path == model_files_dir().join("custom.bin")
                    && model.size_bytes == 2
            }));
        });
    }

    #[test]
    fn installed_models_marks_selected_model_active() {
        with_isolated_data_dir(|_| {
            let registry = vec![registry_entry("turbo")];
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_files_dir().join("turbo.bin"), [1]).expect("write model");
            let selected_model = SelectedModel {
                provider_id: "whisper".to_string(),
                model_id: "turbo".to_string(),
            };

            let installed = installed_models(
                &registry,
                &LocalModelState::default(),
                Some(&selected_model),
            );

            assert_eq!(installed.len(), 1);
            assert!(installed[0].is_active);
        });
    }

    #[test]
    fn activate_model_saves_local_provider_and_model_id() {
        with_isolated_data_dir(|_| {
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry("custom")],
            };
            save_state(&state).expect("save state");
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_files_dir().join("custom.bin"), [1]).expect("write custom model");

            activate_model("custom").expect("activate model");
            let selected = config::get_selected_model_entry()
                .expect("load selected model")
                .expect("selected model");

            assert_eq!(selected.provider_id, "whisper");
            assert_eq!(selected.model_id, "custom");
        });
    }

    #[test]
    fn activate_model_requires_installed_file() {
        with_isolated_data_dir(|_| {
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry("custom")],
            };
            save_state(&state).expect("save state");

            let error = activate_model("custom").expect_err("activation should fail");

            assert!(error.to_string().contains("not downloaded"));
            assert!(config::get_selected_model_entry()
                .expect("load selected model")
                .is_none());
        });
    }

    #[test]
    fn deactivate_model_clears_selected_model() {
        with_isolated_data_dir(|_| {
            config::save_selected_model("whisper", "custom").expect("save selected model");

            deactivate_model().expect("deactivate model");

            assert!(config::get_selected_model_entry()
                .expect("load selected model")
                .is_none());
        });
    }

    #[test]
    fn delete_model_removes_file_and_clears_active_selection() {
        with_isolated_data_dir(|_| {
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry("custom")],
            };
            save_state(&state).expect("save state");
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            let file_path = model_files_dir().join("custom.bin");
            fs::write(&file_path, [1]).expect("write custom model");
            config::save_selected_model("whisper", "custom").expect("save selected model");

            delete_model_for_provider(None, "custom").expect("delete model");

            assert!(!file_path.exists());
            assert!(config::get_selected_model_entry()
                .expect("load selected model")
                .is_none());
        });
    }

    // A registry model can move from ggml .bin to .gguf. The file the user
    // downloaded before keeps its extension, stays selectable, and must stay
    // removable.
    #[test]
    fn delete_model_removes_registry_model_file_with_another_extension() {
        with_isolated_data_dir(|_| {
            let entry = registry_entry_with_url("tiny", "https://example.com/ggml-tiny.bin");
            save_registry_cache(std::slice::from_ref(&entry)).expect("cache registry");
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            let file_path = model_files_dir().join("tiny.gguf");
            fs::write(&file_path, [1]).expect("write model");
            config::save_selected_model("whisper", "tiny").expect("save selected model");

            delete_model_for_provider(Some("whisper"), "tiny").expect("delete model");

            assert!(!file_path.exists());
            assert!(config::get_selected_model_entry()
                .expect("load selected model")
                .is_none());
        });
    }

    #[test]
    fn delete_model_requires_installed_file() {
        with_isolated_data_dir(|_| {
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry("custom")],
            };
            save_state(&state).expect("save state");

            let error = delete_model_for_provider(None, "custom").expect_err("delete should fail");

            assert!(error.to_string().contains("not downloaded"));
        });
    }

    #[test]
    fn delete_custom_model_removes_metadata() {
        with_isolated_data_dir(|_| {
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry("custom")],
            };
            save_state(&state).expect("save state");
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_files_dir().join("custom.bin"), [1]).expect("write custom model");

            delete_model_for_provider(None, "custom").expect("delete model");
            let state = load_state();

            assert!(state.custom_models.is_empty());
        });
    }

    #[test]
    fn find_model_entry_reports_missing_model() {
        with_isolated_data_dir(|_| {
            let error = resolve_installed_model_path("missing").expect_err("missing model");

            assert!(matches!(error, ModelError::NotDownloaded(model) if model == "missing"));
        });
    }

    #[test]
    fn resolve_installed_model_path_falls_back_to_id_derived_file() {
        with_isolated_data_dir(|_| {
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            let path = model_files_dir().join("tiny.bin");
            fs::write(&path, [1]).expect("write model file");

            let resolved = resolve_installed_model_path("tiny").expect("resolve installed file");

            assert_eq!(resolved, path);
        });
    }

    #[test]
    fn installed_models_does_not_persist_registry_entries() {
        with_isolated_data_dir(|_| {
            let registry = vec![registry_entry("turbo")];
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_files_dir().join("turbo.bin"), [1]).expect("write model");

            let installed = installed_models(&registry, &LocalModelState::default(), None);

            assert_eq!(installed.len(), 1);
            assert!(!state_path().exists());
        });
    }

    fn remote_registry_entry(id: &str) -> RegistryEntry {
        RegistryEntry {
            sha256: Some("0".repeat(64)),
            ..registry_entry(id)
        }
    }

    #[tokio::test]
    async fn fetch_registry_from_url_parses_registry_entries() {
        let body = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "models": [remote_registry_entry("turbo")]
        }))
        .expect("serialize registry");
        let url = serve_once("200 OK", "application/json", body);

        let registry = fetch_registry_from_url(&url).await.expect("fetch registry");

        assert_eq!(registry.len(), 1);
        assert_eq!(registry[0].provider_id, "whisper");
        assert_eq!(registry[0].id, "turbo");
    }

    #[tokio::test]
    async fn fetch_registry_from_url_skips_unsupported_providers_but_keeps_the_rest() {
        // A registry that adds a provider must not hide every model from
        // clients that predate it.
        let mut future = remote_registry_entry("future-model");
        future.provider_id = "not-a-provider".to_string();
        let mut parakeet = remote_registry_entry("parakeet-ultra");
        parakeet.provider_id = "parakeet".to_string();
        let body = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "models": [remote_registry_entry("small"), future, parakeet]
        }))
        .expect("serialize registry");
        let url = serve_once("200 OK", "application/json", body);

        let entries = fetch_registry_from_url(&url).await.expect("registry");

        let ids: Vec<_> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["small", "parakeet-ultra"]);
    }

    #[tokio::test]
    async fn fetch_registry_from_url_skips_unsafe_ids_non_https_and_missing_sha256() {
        let mut traversal = remote_registry_entry("..");
        traversal.id = "../escape".to_string();
        let mut plain_http = remote_registry_entry("http-model");
        plain_http.url = "http://example.com/model.bin".to_string();
        let no_sha = registry_entry("no-sha");
        let body = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "models": [remote_registry_entry("small"), traversal, plain_http, no_sha]
        }))
        .expect("serialize registry");
        let url = serve_once("200 OK", "application/json", body);

        let entries = fetch_registry_from_url(&url).await.expect("registry");
        let ids: Vec<_> = entries.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, ["small"]);
    }

    #[tokio::test]
    async fn download_model_never_installs_file_on_checksum_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("turbo.bin");
        let url = serve_once("200 OK", "application/octet-stream", b"tampered".to_vec());
        let wrong_sha = format!("{:x}", Sha256::digest(b"expected"));

        let err = download_model(&url, &dest, Some(&wrong_sha), None, None)
            .await
            .expect_err("mismatched checksum must fail");
        assert!(err.to_string().contains("checksum mismatch"));
        assert!(
            !dest.exists(),
            "tampered model must not be renamed into place"
        );
        assert!(
            temp_files(dest.parent().unwrap()).is_empty(),
            "temp file must be removed"
        );
    }

    #[tokio::test]
    async fn fetch_registry_from_url_rejects_legacy_array_shape() {
        let body = serde_json::to_vec(&vec![registry_entry("turbo")]).expect("serialize registry");
        let url = serve_once("200 OK", "application/json", body);

        let error = fetch_registry_from_url(&url)
            .await
            .expect_err("legacy array shape should fail");

        assert!(error
            .to_string()
            .contains("failed to parse remote model registry"));
    }

    #[tokio::test]
    async fn fetch_registry_from_url_rejects_unsupported_version() {
        let body = serde_json::to_vec(&serde_json::json!({
            "version": 2,
            "models": [registry_entry("turbo")]
        }))
        .expect("serialize registry");
        let url = serve_once("200 OK", "application/json", body);

        let error = fetch_registry_from_url(&url)
            .await
            .expect_err("unsupported version should fail");

        assert!(error
            .to_string()
            .contains("unsupported remote model registry version"));
    }

    #[test]
    fn load_state_round_trips_custom_entries() {
        with_isolated_data_dir(|_| {
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry("my-custom-model")],
            };
            save_state(&state).expect("save state");

            let loaded = load_state();

            assert_eq!(loaded.custom_models.len(), 1);
            assert_eq!(loaded.custom_models[0].id, "my-custom-model");
        });
    }

    // A custom model URL can be signed: another local account must not read
    // it, even where the umask makes new files readable, nor through a state
    // file an older ostt left readable.
    #[cfg(unix)]
    #[test]
    fn model_state_is_private_to_its_owner() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        with_isolated_data_dir(|dir| {
            fs::create_dir_all(&dir).unwrap();
            fs::write(state_path(), "{}").unwrap();
            for path in [dir.as_path(), state_path().as_path()] {
                fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            // SAFETY: umask has no preconditions.
            let previous = unsafe { libc::umask(0o022) };
            let state = LocalModelState {
                version: 1,
                custom_models: vec![registry_entry_with_url(
                    "signed",
                    "https://example.com/model.bin?signature=secret",
                )],
            };
            let saved = save_state(&state);
            unsafe { libc::umask(previous) };
            saved.expect("save state");

            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&state_path()), 0o600);
        });
    }

    #[tokio::test]
    async fn fetch_registry_from_url_reports_http_errors() {
        let url = serve_once("404 Not Found", "text/plain", b"missing".to_vec());

        let error = fetch_registry_from_url(&url)
            .await
            .expect_err("fetch should fail");

        assert!(error.to_string().contains("HTTP 404"));
    }

    #[tokio::test]
    async fn download_model_streams_to_temp_then_final_path_with_progress() {
        let body = b"model-bytes".to_vec();
        let url = serve_once("200 OK", "application/octet-stream", body.clone());
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!("ostt-download-test-{unique}"));
        let dest_path = dir.join("turbo.bin");
        let progress_events = std::sync::Arc::new(Mutex::new(Vec::new()));
        let callback_events = progress_events.clone();

        download_model(
            &url,
            &dest_path,
            Some(&format!("{:x}", Sha256::digest(&body))),
            Some(Box::new(move |downloaded, total, speed| {
                callback_events
                    .lock()
                    .expect("progress lock")
                    .push((downloaded, total, speed));
            })),
            None,
        )
        .await
        .expect("download model");

        assert_eq!(fs::read(&dest_path).expect("read final file"), body);
        assert!(temp_files(dest_path.parent().unwrap()).is_empty());
        let events = progress_events.lock().expect("progress lock");
        assert!(events
            .iter()
            .any(|(downloaded, total, speed)| *downloaded == 11 && *total == 11 && *speed >= 0.0));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn model_destination_uses_models_dir_and_derived_filename() {
        with_isolated_data_dir(|_| {
            let entry = registry_entry_with_url("turbo", "https://example.com/ggml-turbo.gguf");

            assert_eq!(
                model_destination(&entry),
                model_files_dir().join("turbo.gguf")
            );
        });
    }

    #[test]
    fn mark_downloaded_registry_model_validates_file_without_state_write() {
        with_isolated_data_dir(|_| {
            let entry = registry_entry("turbo");
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_destination(&entry), [1]).expect("write model file");

            mark_downloaded_registry_model(&entry).expect("mark downloaded");

            assert!(!state_path().exists());
        });
    }

    #[test]
    fn mark_downloaded_registry_model_reports_missing_file() {
        with_isolated_data_dir(|_| {
            let error = mark_downloaded_registry_model(&registry_entry("turbo"))
                .expect_err("missing file should fail");

            assert!(error.to_string().contains("model file is missing"));
        });
    }

    #[test]
    fn register_custom_model_replaces_duplicate_ids() {
        with_isolated_data_dir(|_| {
            register_custom_model(registry_entry_with_url(
                "custom",
                "https://example.com/old.bin",
            ))
            .expect("register old custom model");
            register_custom_model(registry_entry_with_url(
                "custom",
                "https://example.com/new.gguf",
            ))
            .expect("register replacement custom model");

            let state = load_state();
            assert_eq!(state.custom_models.len(), 1);
            assert_eq!(state.custom_models[0].id, "custom");
            assert_eq!(state.custom_models[0].url, "https://example.com/new.gguf");
        });
    }

    #[test]
    fn downloaded_parakeet_models_stay_selectable_offline_from_the_registry_cache() {
        // Non-Whisper selection must confirm the provider from a registry entry;
        // without the cached registry, an offline user could not reselect it.
        with_isolated_data_dir(|_| {
            let mut entry = registry_entry("parakeet-ultra");
            entry.provider_id = "parakeet".to_string();
            entry.url = "https://example.com/parakeet-ultra-Q8_0.gguf".to_string();
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_destination(&entry), [1]).expect("write model");

            assert!(activate_model_for_provider("parakeet", "parakeet-ultra").is_err());

            save_registry_cache(std::slice::from_ref(&entry)).expect("cache registry");
            let selected =
                activate_model_for_provider("parakeet", "parakeet-ultra").expect("activate");
            assert_eq!(selected.provider_id, "parakeet");
            assert_eq!(
                resolve_installed_model_path("parakeet-ultra").expect("path"),
                model_destination(&entry)
            );
        });
    }

    #[test]
    fn a_model_cannot_be_selected_under_another_providers_name() {
        // Selecting a Parakeet model as whisper/<id> would apply Whisper
        // settings and output handling to the wrong engine.
        with_isolated_data_dir(|_| {
            let mut entry = registry_entry("parakeet-ultra");
            entry.provider_id = "parakeet".to_string();
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_destination(&entry), [1]).expect("write model");
            save_registry_cache(std::slice::from_ref(&entry)).expect("cache registry");

            let error = activate_model_for_provider("whisper", "parakeet-ultra")
                .expect_err("provider mismatch");
            assert!(error.to_string().contains("parakeet/parakeet-ultra"));
        });
    }

    #[test]
    fn cached_entries_still_find_a_model_saved_under_another_extension() {
        // A registry model that moved from ggml .bin to .gguf must keep
        // working for users who downloaded the old file.
        with_isolated_data_dir(|_| {
            let mut entry = registry_entry("turbo");
            entry.url = "https://example.com/turbo.gguf".to_string();
            save_registry_cache(std::slice::from_ref(&entry)).expect("cache registry");
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            let legacy = model_files_dir().join("turbo.bin");
            fs::write(&legacy, [1]).expect("write model");

            assert_eq!(resolve_installed_model_path("turbo").expect("path"), legacy);
        });
    }

    // The guard serializes HOME/XDG mutation with the sync tests for the whole test.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn download_model_replaces_existing_file_without_activating() {
        let _guard = test_env_lock();
        let previous_home = env::var_os("HOME");
        let previous_xdg_config_home = env::var_os("XDG_CONFIG_HOME");
        let previous_xdg_data_home = env::var_os("XDG_DATA_HOME");

        let first_url = serve_once("200 OK", "application/octet-stream", b"first".to_vec());
        let second_url = serve_once("200 OK", "application/octet-stream", b"second".to_vec());
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!("ostt-redownload-test-{unique}"));
        set_test_models_dir(Some(dir.join("models")));
        env::set_var("HOME", &dir);
        env::set_var("XDG_CONFIG_HOME", dir.join(".config"));
        env::set_var("XDG_DATA_HOME", dir.join(".local").join("share"));
        config::save_selected_model("whisper", "active").expect("save selected model");
        let dest_path = model_files_dir().join("turbo.bin");

        download_model(&first_url, &dest_path, None, None, None)
            .await
            .expect("download first model");
        download_model(&second_url, &dest_path, None, None, None)
            .await
            .expect("replace model");

        assert_eq!(fs::read(&dest_path).expect("read replaced file"), b"second");
        assert!(temp_files(dest_path.parent().unwrap()).is_empty());
        let selected = config::get_selected_model_entry()
            .expect("load selected model")
            .expect("selected model");
        assert_eq!(selected.model_id, "active");
        set_test_models_dir(None);
        if let Some(previous_home) = previous_home {
            env::set_var("HOME", previous_home);
        } else {
            env::remove_var("HOME");
        }
        if let Some(previous_xdg_config_home) = previous_xdg_config_home {
            env::set_var("XDG_CONFIG_HOME", previous_xdg_config_home);
        } else {
            env::remove_var("XDG_CONFIG_HOME");
        }
        if let Some(previous_xdg_data_home) = previous_xdg_data_home {
            env::set_var("XDG_DATA_HOME", previous_xdg_data_home);
        } else {
            env::remove_var("XDG_DATA_HOME");
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn classifies_hugging_face_pages_and_direct_model_files() {
        let hf_page = Url::parse("https://huggingface.co/Supertone/supertonic-3").unwrap();
        let hf_page_trailing =
            Url::parse("https://huggingface.co/Supertone/supertonic-3/").unwrap();
        let hf_tree =
            Url::parse("https://huggingface.co/Supertone/supertonic-3/tree/main").unwrap();
        let hf_file =
            Url::parse("https://huggingface.co/Supertone/supertonic-3/resolve/main/model.gguf")
                .unwrap();
        let direct_file = Url::parse("https://example.com/models/ggml-custom.bin").unwrap();

        assert!(is_hugging_face_model_page_url(&hf_page));
        assert!(is_hugging_face_model_page_url(&hf_page_trailing));
        assert!(is_hugging_face_model_page_url(&hf_tree));
        assert!(!is_hugging_face_model_page_url(&hf_file));
        assert!(is_direct_model_file_url(&hf_file));
        assert!(is_direct_model_file_url(&direct_file));
    }

    #[test]
    fn normalizes_hugging_face_blob_file_urls_to_resolve_urls() {
        let url =
            Url::parse("https://huggingface.co/KBLab/kb-whisper/blob/main/ggml-model-q5_0.bin")
                .unwrap();

        let normalized = normalize_hugging_face_file_url(url).expect("normalize file url");

        assert_eq!(
            normalized.as_str(),
            "https://huggingface.co/KBLab/kb-whisper/resolve/main/ggml-model-q5_0.bin"
        );
    }

    #[tokio::test]
    async fn resolve_custom_model_rejects_non_url_inputs() {
        let error = resolve_custom_model("not a url")
            .await
            .expect_err("non-url input should fail");

        assert!(error.to_string().contains("require a URL"));
    }

    // The guard serializes HOME/XDG mutation with the sync tests for the whole test.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn direct_model_file_url_resolves_to_custom_entry() {
        let _guard = test_env_lock();
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!("ostt-direct-url-test-{unique}"));
        set_test_models_dir(Some(dir.join("models")));
        let url = format!(
            "{}/ggml-custom.bin",
            serve_once(
                "200 OK",
                "application/octet-stream",
                vec![0_u8; 1024 * 1024]
            )
        );

        let entry = resolve_custom_model(&url)
            .await
            .expect("resolve direct URL");

        assert_eq!(entry.id, "ggml-custom");
        assert_eq!(entry.name, "ggml-custom.bin");
        assert_eq!(entry.size_mb, 1);
        assert_eq!(entry.url, url);
        assert_eq!(entry.category.as_deref(), Some("custom"));
        set_test_models_dir(None);
        let _ = fs::remove_dir_all(dir);
    }

    // The guard serializes HOME/XDG mutation with the sync tests for the whole test.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "current_thread")]
    async fn hugging_face_page_resolution_selects_compatible_file() {
        let _guard = test_env_lock();
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!("ostt-hf-url-test-{unique}"));
        set_test_models_dir(Some(dir.join("models")));
        let body = br#"{
            "tags": ["language:sv", "whisper"],
            "siblings": [
                {"rfilename": "README.md"},
                {"rfilename": "model.gguf", "size": 1048576},
                {"rfilename": "ggml-model.bin", "size": 2097152}
            ]
        }"#
        .to_vec();
        let api_url = serve_once("200 OK", "application/json", body);
        let url = Url::parse("https://huggingface.co/KBLab/kb-whisper").unwrap();

        let entry = resolve_hugging_face_model_page_url_from_api(url, &api_url)
            .await
            .expect("resolve Hugging Face page");

        assert_eq!(entry.id, "kblab-kb-whisper-model");
        assert_eq!(entry.languages, vec!["sv"]);
        assert_eq!(entry.size_mb, 1);
        assert_eq!(
            entry.url,
            "https://huggingface.co/KBLab/kb-whisper/resolve/main/model.gguf"
        );
        set_test_models_dir(None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn custom_model_validation_rejects_unsafe_ids_and_unregistered_filename_collisions() {
        with_isolated_data_dir(|_| {
            let mut unsafe_entry = registry_entry("bad/id");
            unsafe_entry.category = Some("custom".to_string());
            let error = register_custom_model(unsafe_entry).expect_err("unsafe ID should fail");
            assert!(error.to_string().contains("filesystem-safe"));

            // A file whose ID is not yet registered counts as a collision.
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_files_dir().join("other.bin"), [1]).expect("write colliding model");
            let mut entry = registry_entry("other");
            entry.category = Some("custom".to_string());
            let error =
                register_custom_model(entry).expect_err("unregistered collision should fail");
            assert!(error.to_string().contains("collision"));

            // Re-registering an already-registered ID (replacement) must succeed even
            // if the file already exists on disk.
            let mut existing = registry_entry("custom");
            existing.category = Some("custom".to_string());
            register_custom_model(existing.clone()).expect("first registration");
            fs::write(model_files_dir().join("custom.bin"), [1]).expect("write model file");
            register_custom_model(existing).expect("replacement of registered model");
        });
    }

    /// Accepts one request, optionally sends headers and the first KiB of a
    /// larger body, then holds the connection open without sending more.
    fn serve_and_stall(send_headers: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let url = format!("http://{}", listener.local_addr().expect("server address"));
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            if send_headers {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n");
                let _ = stream.write_all(&[1_u8; 1024]);
            }
            std::thread::sleep(std::time::Duration::from_secs(30));
        });
        url
    }

    /// Ctrl+C in the model screen waits for the download to stop, so a cancel
    /// must not wait on a server that has gone quiet, before or after headers.
    #[tokio::test]
    async fn cancel_interrupts_a_stalled_download() {
        for send_headers in [false, true] {
            let url = serve_and_stall(send_headers);
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before unix epoch")
                .as_nanos();
            let dir = env::temp_dir().join(format!("ostt-stall-test-{unique}"));
            let dest_path = dir.join("stalled.bin");
            let handle = DownloadHandle::new();
            let task = tokio::spawn({
                let dest_path = dest_path.clone();
                let handle = handle.clone();
                async move { download_model(&url, &dest_path, None, None, Some(handle)).await }
            });
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;

            handle.cancel();
            let error = tokio::time::timeout(std::time::Duration::from_secs(5), task)
                .await
                .expect("cancel must not wait for the stalled server")
                .expect("download task")
                .expect_err("download should be cancelled");

            assert!(error.to_string().contains("cancelled"));
            assert!(temp_files(dest_path.parent().unwrap()).is_empty());
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn cancelled_download_cleans_up_temp_file() {
        let url = serve_two_chunks(
            "200 OK",
            "application/octet-stream",
            vec![1_u8; 1024],
            vec![2_u8; 1024],
        );
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = env::temp_dir().join(format!("ostt-cancel-test-{unique}"));
        let dest_path = dir.join("custom.bin");
        let handle = DownloadHandle::new();
        let callback_handle = handle.clone();

        let error = download_model(
            &url,
            &dest_path,
            None,
            Some(Box::new(move |_, _, _| callback_handle.cancel())),
            Some(handle),
        )
        .await
        .expect_err("download should be cancelled");

        assert!(error.to_string().contains("cancelled"));
        assert!(!dest_path.exists());
        assert!(temp_files(dest_path.parent().unwrap()).is_empty());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn download_model_with_events_cleans_up_temp_on_callback_error_and_skips_verifying_without_sha(
    ) {
        let dir = tempfile::tempdir().unwrap();

        // 1. Callback error (e.g. broken pipe) cleans up temp file cleanly.
        let url = serve_two_chunks(
            "200 OK",
            "application/octet-stream",
            vec![1_u8; 512],
            vec![2_u8; 512],
        );
        let dest = dir.path().join("broken-pipe.bin");
        let err = download_model_with_events(
            &url,
            &dest,
            None,
            Some(Box::new(|_| anyhow::bail!("broken pipe"))),
            None,
        )
        .await
        .expect_err("callback error must abort download");
        assert!(err.to_string().contains("broken pipe"));
        assert!(!dest.exists());
        assert!(temp_files(dest.parent().unwrap()).is_empty());

        // 2. Empty checksum (`Some("")`) skips Verifying and commits final file.
        let url = serve_two_chunks(
            "200 OK",
            "application/octet-stream",
            vec![3_u8; 256],
            vec![4_u8; 256],
        );
        let dest = dir.path().join("no-sha.bin");
        let saw_verifying = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_verifying_cb = Arc::clone(&saw_verifying);
        download_model_with_events(
            &url,
            &dest,
            Some(""),
            Some(Box::new(move |event| {
                if matches!(event, DownloadProgressEvent::Verifying) {
                    saw_verifying_cb.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(())
            })),
            None,
        )
        .await
        .unwrap();
        assert!(!saw_verifying.load(std::sync::atomic::Ordering::SeqCst));
        assert!(dest.exists());
        assert!(temp_files(dest.parent().unwrap()).is_empty());
    }

    /// The download temp files left in `dir`.
    fn temp_files(dir: &Path) -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "tmp"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn write_aged(path: &Path, age: std::time::Duration) -> fs::File {
        let file = fs::File::create(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
        file
    }

    /// A killed download leaves its temp file behind, and a model can be
    /// gigabytes, so the next download removes it. It must not remove the
    /// file of a download still running in another ostt process.
    #[tokio::test]
    async fn download_removes_temp_files_left_by_killed_downloads_only() {
        let dir = tempfile::tempdir().unwrap();
        let old = STALE_DOWNLOAD_AGE * 2;
        let killed = dir.path().join(".download-killed.tmp");
        write_aged(&killed, old);
        let legacy = dir.path().join("turbo.tmp");
        write_aged(&legacy, old);
        let stalled = dir.path().join(".download-stalled.tmp");
        let stalled_file = write_aged(&stalled, old);
        stalled_file.try_lock().unwrap();
        // Just created by another download that has not locked it yet.
        let starting = dir.path().join(".download-starting.tmp");
        write_aged(&starting, std::time::Duration::ZERO);
        let model = dir.path().join("small.bin");
        write_aged(&model, old);

        let url = serve_once("200 OK", "application/octet-stream", b"model".to_vec());
        download_model(&url, &dir.path().join("tiny.bin"), None, None, None)
            .await
            .expect("download model");

        let mut left = temp_files(dir.path());
        left.sort();
        assert_eq!(left, [stalled, starting]);
        assert!(model.exists());
        drop(stalled_file);
    }

    #[tokio::test]
    async fn live_download_temp_file_is_locked_against_removal() {
        let dir = tempfile::tempdir().unwrap();
        let url = serve_and_stall(true);
        let handle = DownloadHandle::new();
        let task = tokio::spawn({
            let dest_path = dir.path().join("stalled.bin");
            let handle = handle.clone();
            async move { download_model(&url, &dest_path, None, None, Some(handle)).await }
        });
        let temp = loop {
            if let Some(temp) = temp_files(dir.path()).pop() {
                break temp;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        fs::File::options()
            .write(true)
            .open(&temp)
            .unwrap()
            .set_modified(SystemTime::now() - STALE_DOWNLOAD_AGE * 2)
            .unwrap();

        remove_stale_downloads(dir.path());

        assert!(temp.exists(), "a live download's temp file must stay");
        handle.cancel();
        task.await
            .unwrap()
            .expect_err("download should be cancelled");
        assert!(temp_files(dir.path()).is_empty());
    }

    // A download can be a custom model from a private URL.
    #[cfg(unix)]
    #[test]
    fn download_temp_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let temp = TempDownloadFile::create_in(dir.path()).unwrap();
        let mode = temp.file.as_file().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn download_without_a_parent_directory_fails() {
        let url = serve_once("200 OK", "application/octet-stream", b"model".to_vec());
        let error = download_model(&url, Path::new("tiny.bin"), None, None, None)
            .await
            .expect_err("a bare file name has no models directory");
        assert!(error.to_string().contains("no parent directory"));
    }

    /// A stored entry as ostt 0.0.37 wrote it, without `streaming`.
    fn legacy_entry_json(entry: &RegistryEntry) -> serde_json::Value {
        let mut value = serde_json::to_value(entry).unwrap();
        value.as_object_mut().unwrap().remove("streaming");
        value
    }

    // The Omarchy plugin and the model screen offer streaming only for models
    // that record it, so a streaming custom model registered before ostt
    // recorded it must not stay non-streaming.
    #[test]
    fn load_state_records_streaming_of_older_custom_models_once() {
        with_isolated_data_dir(|_| {
            let legacy = registry_entry("legacy-streaming");
            let not_installed = registry_entry("not-installed");
            let recorded = registry_entry("recorded");
            let document = serde_json::json!({
                "version": 1,
                "custom_models": [
                    legacy_entry_json(&legacy),
                    legacy_entry_json(&not_installed),
                    serde_json::to_value(&recorded).unwrap(),
                ],
            });
            fs::create_dir_all(models_dir()).unwrap();
            fs::write(state_path(), serde_json::to_vec(&document).unwrap()).unwrap();
            for entry in [&legacy, &recorded] {
                fs::write(model_destination(entry), [1]).unwrap();
            }
            let inspected = Mutex::new(Vec::new());

            let state = load_state_with(|_, path| {
                inspected.lock().unwrap().push(path.to_path_buf());
                Ok(true)
            });

            assert_eq!(*inspected.lock().unwrap(), [model_destination(&legacy)]);
            let streaming: Vec<_> = state
                .custom_models
                .iter()
                .map(|entry| (entry.id.as_str(), entry.streaming))
                .collect();
            assert_eq!(
                streaming,
                [
                    ("legacy-streaming", true),
                    ("not-installed", false),
                    ("recorded", false)
                ]
            );
            let state = load_state_with(|_, _| panic!("streaming is recorded now"));
            assert!(state.custom_models[0].streaming);
        });
    }

    // The Omarchy plugin asks `ostt model current --format json` before every
    // dictation, with a short timeout: a registry cached by an older version
    // must be resolved locally, and only once.
    #[test]
    fn is_model_streaming_inspects_a_model_from_an_older_registry_cache_once() {
        with_isolated_data_dir(|_| {
            let mut nemotron = remote_registry_entry("nemotron-streaming");
            nemotron.provider_id = "parakeet".to_string();
            let mut not_installed = remote_registry_entry("not-installed");
            not_installed.provider_id = "parakeet".to_string();
            fs::create_dir_all(models_dir()).unwrap();
            fs::write(
                registry_cache_path(),
                serde_json::to_vec(&[
                    legacy_entry_json(&nemotron),
                    legacy_entry_json(&not_installed),
                ])
                .unwrap(),
            )
            .unwrap();
            fs::write(model_destination(&nemotron), [1]).unwrap();
            let inspected = Mutex::new(Vec::new());
            let inspect = |entry: &RegistryEntry, _: &Path| {
                inspected.lock().unwrap().push(entry.id.clone());
                Ok(true)
            };

            assert!(is_model_streaming_with(
                "parakeet",
                "nemotron-streaming",
                inspect
            ));
            assert!(!is_model_streaming_with(
                "parakeet",
                "not-installed",
                inspect
            ));
            assert!(is_model_streaming_with(
                "parakeet",
                "nemotron-streaming",
                |_, _| { panic!("streaming is recorded now") }
            ));

            assert_eq!(*inspected.lock().unwrap(), ["nemotron-streaming"]);
            let stored: Vec<serde_json::Value> =
                serde_json::from_slice(&fs::read(registry_cache_path()).unwrap()).unwrap();
            assert_eq!(stored[0]["streaming"], true);
            assert!(
                !records_streaming(&stored[1]),
                "a model not inspected stays unknown"
            );
        });
    }

    #[test]
    fn whisper_models_are_not_loaded_to_learn_they_do_not_stream() {
        let entry = registry_entry("large-v3");
        assert!(!inspect_streaming(&entry, Path::new("/nonexistent/large-v3.bin")).unwrap());
    }
}
