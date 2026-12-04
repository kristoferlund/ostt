use crate::transcription::local_models::{self, DownloadProgressEvent};
use crate::transcription::{self, TranscriptionProvider};
use serde::Serialize;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DOWNLOAD_PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(100);

pub async fn handle_model() -> anyhow::Result<()> {
    crate::model::run().await
}

pub async fn handle_model_list(
    provider: Option<String>,
    installed: bool,
    json: bool,
) -> anyhow::Result<()> {
    if let Some(provider_id) = provider.as_deref() {
        if TranscriptionProvider::from_id(provider_id).is_none() {
            return Err(crate::error::InvalidArguments::new(format!(
                "Unknown provider '{}'. Supported providers: {}.",
                provider_id,
                TranscriptionProvider::supported_ids().join(", ")
            ))
            .into());
        }
    }

    let selected = crate::config::get_selected_model_entry()?;
    let config = if !installed
        && provider
            .as_deref()
            .is_none_or(|id| matches!(id, "command" | "http"))
    {
        Some(crate::config::OsttConfig::load().map_err(|err| anyhow::anyhow!(err.to_string()))?)
    } else {
        None
    };

    let (state, registry) = if provider
        .as_deref()
        .is_none_or(TranscriptionProvider::is_local_id)
    {
        let state = local_models::load_state();
        let registry = match local_models::fetch_registry().await {
            Ok(registry) => registry,
            Err(_) => local_models::load_registry_entries().unwrap_or_default(),
        };
        (state, registry)
    } else {
        (local_models::LocalModelState::default(), Vec::new())
    };

    let rows = build_model_list_rows(
        provider.as_deref(),
        installed,
        selected.as_ref(),
        config.as_ref(),
        &state,
        &registry,
        |entry| local_models::model_destination(entry).exists(),
    );

    if json {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{}", serde_json::to_string_pretty(&rows)?)?;
        return Ok(());
    }

    for row in rows {
        let active = if row.active { " *" } else { "" };
        let installed = match row.installed {
            Some(true) => " [installed]",
            Some(false) => "",
            None => "",
        };
        println!(
            "{}/{}\t{}{}{}",
            row.provider, row.model, row.name, installed, active
        );
    }

    Ok(())
}

fn build_model_list_rows(
    provider: Option<&str>,
    installed: bool,
    selected: Option<&crate::config::SelectedModel>,
    config: Option<&crate::config::OsttConfig>,
    state: &local_models::LocalModelState,
    registry: &[local_models::RegistryEntry],
    mut is_entry_installed: impl FnMut(&local_models::RegistryEntry) -> bool,
) -> Vec<ModelListRow> {
    let mut rows = Vec::new();

    if !installed {
        for model in transcription::all_models() {
            if provider.is_some_and(|id| id != model.provider_id) {
                continue;
            }
            rows.push(ModelListRow {
                provider: model.provider_id.to_string(),
                model: model.model_id.to_string(),
                name: model.display_name.to_string(),
                installed: None,
                active: selected.is_some_and(|selected| {
                    selected.provider_id == model.provider_id && selected.model_id == model.model_id
                }),
                local: false,
                streaming: false,
                description: (!model.description.trim().is_empty())
                    .then(|| model.description.to_string()),
                languages: normalize_cloud_languages(model.languages),
                size_mb: None,
                category: None,
                group_id: None,
                recommended_hardware: None,
            });
        }

        if let Some(config) = config {
            for provider_id in ["command", "http"] {
                if provider.is_some_and(|id| id != provider_id) {
                    continue;
                }
                if let Some(provider_config) = config.provider_configs.get(provider_id) {
                    for (profile_id, profile) in &provider_config.models {
                        let description = match provider_id {
                            // Never emit raw shell commands in the catalog JSON: they may contain
                            // bearer tokens or signed URLs.
                            "command" => Some("External command backend".to_string()),
                            "http" => profile
                                .settings
                                .endpoint
                                .as_deref()
                                .filter(|s| !s.trim().is_empty())
                                .and_then(|raw| {
                                    reqwest::Url::parse(raw)
                                        .ok()
                                        .map(|_| local_models::redact_url_for_log(raw))
                                })
                                .or_else(|| Some("OpenAI-compatible HTTP endpoint".to_string())),
                            _ => None,
                        };
                        rows.push(ModelListRow {
                            provider: provider_id.to_string(),
                            model: profile_id.clone(),
                            name: profile
                                .settings
                                .display_name
                                .clone()
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or_else(|| profile_id.clone()),
                            installed: None,
                            active: selected.is_some_and(|selected| {
                                selected.provider_id == provider_id
                                    && selected.model_id == *profile_id
                            }),
                            local: false,
                            streaming: false,
                            description,
                            languages: None,
                            size_mb: None,
                            category: None,
                            group_id: None,
                            recommended_hardware: None,
                        });
                    }
                }
            }
        }
    }

    if provider.is_none_or(TranscriptionProvider::is_local_id) {
        // Custom models shadow registry entries with the same (provider, id),
        // matching `find_local_model_entry` and `local_models::find_model_entry_in`.
        let custom_keys: std::collections::HashSet<(&str, &str)> = state
            .custom_models
            .iter()
            .map(|entry| (entry.provider_id.as_str(), entry.id.as_str()))
            .collect();
        let local_entries = registry
            .iter()
            .filter(|entry| !custom_keys.contains(&(entry.provider_id.as_str(), entry.id.as_str())))
            .chain(state.custom_models.iter());

        for entry in local_entries {
            if provider.is_some_and(|id| id != entry.provider_id) {
                continue;
            }
            let is_installed = is_entry_installed(entry);
            if installed && !is_installed {
                continue;
            }
            let languages: Vec<String> = entry
                .languages
                .iter()
                .map(|lang| lang.trim())
                .filter(|lang| !lang.is_empty())
                .map(ToString::to_string)
                .collect();
            rows.push(ModelListRow {
                provider: entry.provider_id.clone(),
                model: entry.id.clone(),
                name: entry.name.clone(),
                installed: Some(is_installed),
                active: selected.is_some_and(|selected| {
                    selected.provider_id == entry.provider_id && selected.model_id == entry.id
                }),
                local: true,
                streaming: entry.streaming,
                description: (!entry.description.trim().is_empty())
                    .then(|| entry.description.clone()),
                languages: (!languages.is_empty()).then_some(languages),
                size_mb: (entry.size_mb > 0).then_some(entry.size_mb),
                category: entry
                    .category
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
                group_id: entry
                    .group_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
                recommended_hardware: entry
                    .recommended_hardware
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string),
            });
        }
    }

    rows
}

/// Converts human-readable cloud model language labels (e.g. `"Multilingual"`,
/// `"Swedish"`, `"90+ languages"`) into stable lowercase language codes
/// (`"multi"`, `"sv"`, …), ignoring prose counts.
fn normalize_cloud_languages(labels: &[&str]) -> Option<Vec<String>> {
    let mut codes = Vec::new();
    for label in labels {
        let normalized = label.trim().to_ascii_lowercase();
        let code = match normalized.as_str() {
            "multilingual" | "multi" => Some("multi"),
            "english" => Some("en"),
            "swedish" => Some("sv"),
            "norwegian" => Some("no"),
            "bokmal" | "bokmål" => Some("nb"),
            "nynorsk" => Some("nn"),
            "danish" => Some("da"),
            "finnish" => Some("fi"),
            "icelandic" => Some("is"),
            "faroese" => Some("fo"),
            other
                if (2..=3).contains(&other.len())
                    && other.bytes().all(|b| b.is_ascii_lowercase()) =>
            {
                Some(other)
            }
            _ => None,
        };
        if let Some(code) = code {
            if !codes.iter().any(|existing: &String| existing == code) {
                codes.push(code.to_string());
            }
        }
    }
    (!codes.is_empty()).then_some(codes)
}

pub fn handle_model_current(json: bool) -> anyhow::Result<()> {
    let Some(selected) = crate::config::get_selected_model_entry()? else {
        return Err(crate::error::NoModelSelected(
            "No model selected. Run 'ostt model' to choose one.".to_string(),
        )
        .into());
    };
    let full = format!("{}/{}", selected.provider_id, selected.model_id);
    if json {
        let local = TranscriptionProvider::is_local_id(&selected.provider_id);
        let streaming =
            local && local_models::is_model_streaming(&selected.provider_id, &selected.model_id);
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "model": full,
                "provider": selected.provider_id,
                "model_id": selected.model_id,
                "local": local,
                "streaming": streaming,
            }))?
        );
    } else {
        println!("{full}");
    }
    Ok(())
}

pub fn handle_model_params(model: Option<String>, json: bool) -> anyhow::Result<()> {
    let selected = match model {
        Some(model) => crate::config::parse_provider_model(&model)?,
        None => crate::config::get_selected_model_entry()?.ok_or_else(|| {
            crate::error::NoModelSelected(
                "No model selected. Pass PROVIDER/MODEL or run 'ostt model' first.".to_string(),
            )
        })?,
    };
    crate::config::file::validate_model_id(&selected.provider_id, &selected.model_id)?;
    if matches!(selected.provider_id.as_str(), "command" | "http") {
        let config =
            crate::config::OsttConfig::load().map_err(|err| anyhow::anyhow!(err.to_string()))?;
        if config
            .provider_configs
            .get(&selected.provider_id)
            .and_then(|provider| provider.models.get(&selected.model_id))
            .is_none()
        {
            return Err(crate::error::ModelNotFound(format!(
                "Unknown external profile: {}/{}",
                selected.provider_id, selected.model_id
            ))
            .into());
        }
    }
    let full_model_id = format!("{}/{}", selected.provider_id, selected.model_id);
    let schema = transcription::api::option_schema(&selected.provider_id, &selected.model_id)
        .ok_or_else(|| {
            crate::error::InvalidArguments::new(format!(
                "No params are supported for {full_model_id}."
            ))
        })?;

    if json {
        let options: Vec<_> = schema
            .options()
            .iter()
            .map(|option| {
                serde_json::json!({
                    "name": option.name,
                    "type": option.kind.name(),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "provider": selected.provider_id,
                "model": selected.model_id,
                    "params": options,
            }))?
        );
        return Ok(());
    }

    for option in schema.options() {
        println!("{}: {}", option.name, option.kind.name());
    }

    Ok(())
}

/// Activates an installed local model. Selection reads the cached registry, so
/// when it has no entry for the model (no cache yet, or a catalog newer than
/// the cache) the registry is fetched once and the selection retried.
async fn activate_local_model<F, Fut>(
    provider_id: &str,
    model_id: &str,
    refresh_registry: F,
) -> anyhow::Result<crate::config::SelectedModel>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    match local_models::activate_model_for_provider(provider_id, model_id) {
        Err(error)
            if matches!(
                error.downcast_ref::<local_models::ModelError>(),
                Some(local_models::ModelError::NotFound(_))
            ) =>
        {
            tracing::info!("Local model '{model_id}' is not in the cached registry; refreshing it");
            if let Err(refresh_error) = refresh_registry().await {
                tracing::warn!("Could not refresh the local model registry: {refresh_error}");
                return Err(error);
            }
            local_models::activate_model_for_provider(provider_id, model_id)
        }
        result => result,
    }
}

pub async fn handle_model_select(model: String) -> anyhow::Result<()> {
    let selected = crate::config::parse_provider_model(&model)?;
    if crate::transcription::TranscriptionProvider::is_local_id(&selected.provider_id) {
        let activated = activate_local_model(&selected.provider_id, &selected.model_id, || async {
            local_models::fetch_registry().await.map(|_| ())
        })
        .await?;
        crate::transcription::daemon_client::reload_if_running(&selected.model_id).await?;
        println!(
            "Selected model: {}/{}",
            activated.provider_id, activated.model_id
        );
        return Ok(());
    }

    if matches!(selected.provider_id.as_str(), "command" | "http") {
        let config =
            crate::config::OsttConfig::load().map_err(|err| anyhow::anyhow!(err.to_string()))?;
        if config
            .provider_configs
            .get(&selected.provider_id)
            .and_then(|provider| provider.models.get(&selected.model_id))
            .is_none()
        {
            return Err(crate::error::ModelNotFound(format!(
                "Unknown external profile: {}/{}",
                selected.provider_id, selected.model_id
            ))
            .into());
        }
        crate::config::save_selected_model(&selected.provider_id, &selected.model_id)?;
        println!(
            "Selected model: {}/{}",
            selected.provider_id, selected.model_id
        );
        return Ok(());
    }

    if crate::config::get_api_key(&selected.provider_id)?.is_none() {
        return Err(crate::error::MissingApiKey(format!(
            "No credential found for provider '{}'. Run 'ostt auth login' first.",
            selected.provider_id
        ))
        .into());
    }

    crate::config::save_selected_model(&selected.provider_id, &selected.model_id)?;
    println!(
        "Selected model: {}/{}",
        selected.provider_id, selected.model_id
    );
    Ok(())
}

pub async fn handle_model_local_download(model_id: String, jsonl: bool) -> anyhow::Result<()> {
    let requested = parse_local_model_arg(&model_id)?;
    let entry = find_local_model_entry(&requested).await?;
    let destination = local_models::model_destination(&entry);
    let full_model_id = format!("{}/{}", entry.provider_id, entry.id);

    if jsonl {
        let reporter = Arc::new(Mutex::new(JsonlDownloadReporter::new(
            std::io::stdout(),
            DOWNLOAD_PROGRESS_MIN_INTERVAL,
        )));
        if destination.exists() {
            reporter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .on_done(full_model_id, destination.to_string_lossy().into_owned())?;
            return Ok(());
        }

        let callback_reporter = Arc::clone(&reporter);
        local_models::download_model_with_events(
            &entry.url,
            &destination,
            entry.sha256.as_deref(),
            Some(Box::new(move |event| {
                let mut reporter = callback_reporter
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match event {
                    DownloadProgressEvent::Progress {
                        downloaded_bytes,
                        total_bytes,
                        ..
                    } => reporter.on_progress(downloaded_bytes, total_bytes, Instant::now()),
                    DownloadProgressEvent::Verifying => reporter.on_verifying(),
                }
            })),
            None,
        )
        .await?;
        local_models::mark_downloaded_registry_model(&entry)?;
        reporter
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .on_done(full_model_id, destination.to_string_lossy().into_owned())?;
        return Ok(());
    }

    if destination.exists() {
        println!("Local model already downloaded: {full_model_id}");
        return Ok(());
    }

    eprintln!("Downloading local model: {full_model_id}");
    local_models::download_model(
        &entry.url,
        &destination,
        entry.sha256.as_deref(),
        Some(Box::new(|downloaded_bytes, total_bytes, speed_mbps| {
            print_download_progress(downloaded_bytes, total_bytes, speed_mbps);
        })),
        None,
    )
    .await?;
    eprintln!();
    local_models::mark_downloaded_registry_model(&entry)?;
    println!("Downloaded local model: {full_model_id}");
    Ok(())
}

pub async fn handle_model_local_remove(model_id: String) -> anyhow::Result<()> {
    let requested = parse_local_model_arg(&model_id)?;
    let loaded_model_id = crate::transcription::daemon_client::probe_daemon()
        .await
        .map(|info| info.model_id);
    local_models::delete_model_for_provider(requested.provider_id.as_deref(), &requested.model_id)?;
    if loaded_model_id.as_deref() == Some(requested.model_id.as_str()) {
        crate::transcription::daemon_client::shutdown_daemon().await?;
    }
    println!("Removed local model: {}", requested.label());
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ModelListRow {
    provider: String,
    model: String,
    name: String,
    installed: Option<bool>,
    active: bool,
    local: bool,
    streaming: bool,
    description: Option<String>,
    languages: Option<Vec<String>>,
    size_mb: Option<u32>,
    category: Option<String>,
    group_id: Option<String>,
    recommended_hardware: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum DownloadEvent {
    Progress { bytes: u64, total: Option<u64> },
    Verifying,
    Done { model: String, path: String },
}

struct JsonlDownloadReporter<W: Write> {
    writer: W,
    last_emit: Option<Instant>,
    last_emitted_bytes: Option<u64>,
    latest_progress: Option<(u64, Option<u64>)>,
    min_interval: Duration,
}

impl<W: Write> JsonlDownloadReporter<W> {
    fn new(writer: W, min_interval: Duration) -> Self {
        Self {
            writer,
            last_emit: None,
            last_emitted_bytes: None,
            latest_progress: None,
            min_interval,
        }
    }

    fn on_progress(
        &mut self,
        bytes: u64,
        total_bytes: Option<u64>,
        now: Instant,
    ) -> anyhow::Result<()> {
        let total = total_bytes.filter(|&t| t > 0);
        self.latest_progress = Some((bytes, total));

        let due = self
            .last_emit
            .is_none_or(|prev| now.saturating_duration_since(prev) >= self.min_interval);
        let completed = total
            .is_some_and(|t| bytes >= t && self.last_emitted_bytes.is_none_or(|prev| prev < t));

        if (due || completed) && self.last_emitted_bytes != Some(bytes) {
            self.write_event(&DownloadEvent::Progress { bytes, total })?;
            self.last_emit = Some(now);
            self.last_emitted_bytes = Some(bytes);
        }
        Ok(())
    }

    fn flush_final_progress(&mut self) -> anyhow::Result<()> {
        if let Some((bytes, total)) = self.latest_progress {
            if self.last_emitted_bytes != Some(bytes) {
                self.write_event(&DownloadEvent::Progress { bytes, total })?;
                self.last_emitted_bytes = Some(bytes);
            }
        }
        Ok(())
    }

    fn on_verifying(&mut self) -> anyhow::Result<()> {
        self.flush_final_progress()?;
        self.write_event(&DownloadEvent::Verifying)
    }

    fn on_done(&mut self, model: String, path: String) -> anyhow::Result<()> {
        self.flush_final_progress()?;
        self.write_event(&DownloadEvent::Done { model, path })
    }

    fn write_event(&mut self, event: &DownloadEvent) -> anyhow::Result<()> {
        writeln!(self.writer, "{}", serde_json::to_string(event)?)?;
        self.writer.flush()?;
        Ok(())
    }
}

struct LocalModelArg {
    /// `None` for a bare model id: any local provider with that model matches.
    provider_id: Option<String>,
    model_id: String,
}

impl LocalModelArg {
    fn matches(&self, entry: &local_models::RegistryEntry) -> bool {
        entry.id == self.model_id
            && self
                .provider_id
                .as_deref()
                .is_none_or(|provider_id| provider_id == entry.provider_id)
    }

    fn label(&self) -> String {
        match &self.provider_id {
            Some(provider_id) => format!("{provider_id}/{}", self.model_id),
            None => self.model_id.clone(),
        }
    }
}

fn parse_local_model_arg(value: &str) -> anyhow::Result<LocalModelArg> {
    if let Some(selected) = value
        .contains('/')
        .then(|| crate::config::parse_provider_model(value))
        .transpose()?
    {
        return Ok(LocalModelArg {
            provider_id: Some(selected.provider_id),
            model_id: selected.model_id,
        });
    }

    Ok(LocalModelArg {
        provider_id: None,
        model_id: value.to_string(),
    })
}

async fn find_local_model_entry(
    requested: &LocalModelArg,
) -> anyhow::Result<local_models::RegistryEntry> {
    let state = local_models::load_state();
    if let Some(entry) = state
        .custom_models
        .iter()
        .find(|entry| requested.matches(entry))
        .cloned()
    {
        return Ok(entry);
    }

    let registry = match local_models::fetch_registry().await {
        Ok(registry) => registry,
        Err(error) => local_models::load_registry_entries().map_err(|_| error)?,
    };
    registry
        .into_iter()
        .find(|entry| requested.matches(entry))
        .ok_or_else(|| {
            crate::error::ModelNotFound(format!("Unknown local model: {}", requested.label()))
                .into()
        })
}

fn print_download_progress(downloaded_bytes: u64, total_bytes: u64, speed_mbps: f64) {
    if total_bytes > 0 {
        let percent = (downloaded_bytes as f64 / total_bytes as f64 * 100.0).clamp(0.0, 100.0);
        eprint!(
            "\r{percent:>5.1}%  {} / {}  {speed_mbps:.1} MB/s",
            format_bytes(downloaded_bytes),
            format_bytes(total_bytes),
        );
    } else {
        eprint!(
            "\r{} downloaded  {speed_mbps:.1} MB/s",
            format_bytes(downloaded_bytes),
        );
    }
    let _ = std::io::stderr().flush();
}

fn format_bytes(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.0} MB")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `test` with empty, isolated config and models directories.
    fn with_isolated_dirs(test: impl FnOnce(std::path::PathBuf)) {
        let _guard = local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous_xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ostt-model-select-test-{unique}"));
        let models_dir = dir.join("models");
        std::fs::create_dir_all(&models_dir).expect("create models dir");
        std::env::set_var("XDG_CONFIG_HOME", dir.join("config"));
        local_models::set_test_models_dir(Some(models_dir.clone()));

        test(models_dir);

        local_models::set_test_models_dir(None);
        match previous_xdg_config_home {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn parakeet_entry() -> local_models::RegistryEntry {
        local_models::RegistryEntry {
            id: "parakeet-ultra".to_string(),
            provider_id: "parakeet".to_string(),
            name: "Parakeet Ultra".to_string(),
            description: String::new(),
            languages: Vec::new(),
            size_mb: 0,
            url: "https://example.com/parakeet-ultra.gguf".to_string(),
            recommended_hardware: None,
            sha256: None,
            category: None,
            group_id: None,
            streaming: false,
        }
    }

    /// An installed model must be selectable before the registry was ever
    /// cached, e.g. when the file was copied in by hand.
    #[test]
    fn selecting_an_installed_model_without_a_cached_registry_fetches_it() {
        with_isolated_dirs(|models_dir| {
            std::fs::write(models_dir.join("parakeet-ultra.gguf"), [0]).expect("write model");
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            let refreshed = std::cell::Cell::new(false);
            let selected = runtime
                .block_on(activate_local_model("parakeet", "parakeet-ultra", || {
                    refreshed.set(true);
                    let cache = models_dir.join("registry.json");
                    async move {
                        std::fs::write(cache, serde_json::to_vec(&[parakeet_entry()])?)?;
                        Ok(())
                    }
                }))
                .expect("select after refresh");

            assert!(refreshed.get());
            assert_eq!(selected.provider_id, "parakeet");
            let config = crate::config::OsttConfig::load().expect("load config");
            assert_eq!(
                config.transcription.model.as_deref(),
                Some("parakeet-ultra")
            );
        });
    }

    /// Offline, the original "not found" error is reported, not the fetch error.
    #[test]
    fn a_failed_registry_refresh_reports_the_original_error() {
        with_isolated_dirs(|models_dir| {
            std::fs::write(models_dir.join("parakeet-ultra.gguf"), [0]).expect("write model");
            let runtime = tokio::runtime::Runtime::new().expect("runtime");
            let error = runtime
                .block_on(activate_local_model(
                    "parakeet",
                    "parakeet-ultra",
                    || async { anyhow::bail!("offline") },
                ))
                .expect_err("no registry entry");

            assert!(error.to_string().contains("was not found"), "{error}");
        });
    }

    #[test]
    fn parse_local_model_arg_accepts_short_id_for_any_local_provider() {
        // A bare id must not assume Whisper, or `ostt model download
        // parakeet-ultra` would look for a Whisper model of that name.
        let parsed = parse_local_model_arg("parakeet-ultra").unwrap();
        let mut entry = local_models::RegistryEntry {
            id: "parakeet-ultra".to_string(),
            provider_id: "parakeet".to_string(),
            name: String::new(),
            description: String::new(),
            languages: Vec::new(),
            size_mb: 0,
            url: String::new(),
            recommended_hardware: None,
            sha256: None,
            category: None,
            group_id: None,
            streaming: false,
        };

        assert_eq!(parsed.provider_id, None);
        assert!(parsed.matches(&entry));
        entry.id = "turbo".to_string();
        assert!(!parsed.matches(&entry));
    }

    #[test]
    fn parse_local_model_arg_accepts_full_id() {
        let parsed = parse_local_model_arg("whisper/turbo").unwrap();

        assert_eq!(parsed.provider_id.as_deref(), Some("whisper"));
        assert_eq!(parsed.model_id, "turbo");

        let moonshine = parse_local_model_arg("moonshine/moonshine-streaming-tiny").unwrap();
        assert_eq!(moonshine.provider_id.as_deref(), Some("moonshine"));
        assert_eq!(moonshine.model_id, "moonshine-streaming-tiny");

        let voxtral = parse_local_model_arg("voxtral/voxtral-mini-4b-realtime-q4").unwrap();
        assert_eq!(voxtral.provider_id.as_deref(), Some("voxtral"));
        assert_eq!(voxtral.model_id, "voxtral-mini-4b-realtime-q4");
    }

    #[test]
    fn delete_model_for_provider_rejects_mismatched_provider_without_deleting_file() {
        with_isolated_dirs(|models_dir| {
            let entry = local_models::RegistryEntry {
                id: "moonshine-streaming-tiny".to_string(),
                provider_id: "moonshine".to_string(),
                name: "Moonshine Streaming Tiny".to_string(),
                description: String::new(),
                languages: vec!["en".to_string()],
                size_mb: 49,
                url: "https://example.com/moonshine-streaming-tiny.gguf".to_string(),
                recommended_hardware: None,
                sha256: None,
                category: None,
                group_id: Some("moonshine".to_string()),
                streaming: true,
            };
            let file = models_dir.join("moonshine-streaming-tiny.gguf");
            std::fs::write(&file, b"bytes").unwrap();
            std::fs::write(
                models_dir.join("registry.json"),
                serde_json::to_vec(&[entry]).unwrap(),
            )
            .unwrap();

            let err = local_models::delete_model_for_provider(
                Some("whisper"),
                "moonshine-streaming-tiny",
            )
            .expect_err("mismatched provider must fail");
            assert!(err.to_string().contains("moonshine"), "{err}");
            assert!(file.exists(), "model file must not be deleted on mismatch");

            local_models::delete_model_for_provider(Some("moonshine"), "moonshine-streaming-tiny")
                .expect("matching provider deletes model");
            assert!(!file.exists());
        });
    }

    #[test]
    fn model_current_returns_error_when_no_model_is_selected() {
        with_isolated_dirs(|_| {
            let err = handle_model_current(false).expect_err("unset model must exit non-zero");
            assert!(err.to_string().contains("No model selected"));
            let err_json = handle_model_current(true).expect_err("unset model json must fail");
            assert!(err_json.to_string().contains("No model selected"));
        });
    }

    #[test]
    fn is_model_streaming_reads_registry_and_custom_models_offline() {
        with_isolated_dirs(|models_dir| {
            let entry = local_models::RegistryEntry {
                id: "nemotron-3.5-asr-streaming-0.6b".to_string(),
                provider_id: "parakeet".to_string(),
                name: "Nemotron Streaming".to_string(),
                description: String::new(),
                languages: vec!["en".to_string()],
                size_mb: 717,
                url: "https://example.com/nemotron.gguf".to_string(),
                recommended_hardware: None,
                sha256: None,
                category: None,
                group_id: Some("nemotron".to_string()),
                streaming: true,
            };
            std::fs::write(
                models_dir.join("registry.json"),
                serde_json::to_vec(&[entry, parakeet_entry()]).unwrap(),
            )
            .unwrap();

            assert!(local_models::is_model_streaming(
                "parakeet",
                "nemotron-3.5-asr-streaming-0.6b"
            ));
            assert!(!local_models::is_model_streaming(
                "parakeet",
                "parakeet-ultra"
            ));
            assert!(!local_models::is_model_streaming("openai", "whisper-1"));
        });
    }

    #[test]
    fn every_cloud_model_normalizes_to_valid_language_codes() {
        for model in transcription::all_models() {
            let codes = normalize_cloud_languages(model.languages).unwrap_or_else(|| {
                panic!(
                    "{} had no recognized language codes from {:?}",
                    model.full_id(),
                    model.languages
                )
            });
            assert!(!codes.is_empty());
            for code in &codes {
                assert!(
                    code == "multi"
                        || ((2..=3).contains(&code.len())
                            && code.bytes().all(|b| b.is_ascii_lowercase())),
                    "unexpected language code '{code}' for {}",
                    model.full_id()
                );
            }
        }
        assert_eq!(
            normalize_cloud_languages(&["Multilingual", "90+ languages"]),
            Some(vec!["multi".to_string()])
        );
        assert_eq!(
            normalize_cloud_languages(&["Norwegian", "Bokmal", "Nynorsk", "English"]),
            Some(vec![
                "no".to_string(),
                "nb".to_string(),
                "nn".to_string(),
                "en".to_string()
            ])
        );
        assert_eq!(normalize_cloud_languages(&[]), None);
    }

    #[test]
    fn build_model_list_rows_populates_catalog_fields_for_cloud_external_and_local_entries() {
        let config: crate::config::OsttConfig = toml::from_str(
            r#"
            [audio]
            device = "default"

            [command.my-cmd]
            command = "curl -H 'Authorization: Bearer sk-secret' -F 'file=@{audio_path}' https://api.example.com"

            [http.my-http]
            endpoint = "https://example.com/transcribe?token=secret"
            "#,
        )
        .unwrap();
        let selected = crate::config::SelectedModel {
            provider_id: "parakeet".to_string(),
            model_id: "parakeet-ultra".to_string(),
        };
        let registry = vec![
            local_models::RegistryEntry {
                id: "parakeet-ultra".to_string(),
                provider_id: "parakeet".to_string(),
                name: "Parakeet Ultra".to_string(),
                description: "Fast multilingual model".to_string(),
                languages: vec!["multi".to_string()],
                size_mb: 740,
                url: "https://example.com/parakeet-ultra.gguf".to_string(),
                recommended_hardware: Some("8GB+ RAM".to_string()),
                sha256: Some("abc".to_string()),
                category: Some("canonical".to_string()),
                group_id: Some("nvidia".to_string()),
                streaming: false,
            },
            local_models::RegistryEntry {
                id: "shadowed".to_string(),
                provider_id: "whisper".to_string(),
                name: "Registry Shadowed".to_string(),
                description: "From registry".to_string(),
                languages: vec!["en".to_string()],
                size_mb: 100,
                url: "https://example.com/shadowed.bin".to_string(),
                recommended_hardware: None,
                sha256: Some("def".to_string()),
                category: None,
                group_id: None,
                streaming: false,
            },
        ];
        let state = local_models::LocalModelState {
            version: 1,
            custom_models: vec![
                local_models::RegistryEntry {
                    id: "custom-model".to_string(),
                    provider_id: "whisper".to_string(),
                    name: "Custom".to_string(),
                    description: String::new(),
                    languages: Vec::new(),
                    size_mb: 0,
                    url: "https://example.com/custom.bin".to_string(),
                    recommended_hardware: Some(" ".to_string()),
                    sha256: None,
                    category: Some(String::new()),
                    group_id: None,
                    streaming: false,
                },
                local_models::RegistryEntry {
                    id: "shadowed".to_string(),
                    provider_id: "whisper".to_string(),
                    name: "Custom Shadowed".to_string(),
                    description: "From custom".to_string(),
                    languages: vec!["sv".to_string()],
                    size_mb: 200,
                    url: "https://example.com/custom-shadowed.bin".to_string(),
                    recommended_hardware: None,
                    sha256: None,
                    category: None,
                    group_id: None,
                    streaming: true,
                },
            ],
        };

        let rows = build_model_list_rows(
            None,
            false,
            Some(&selected),
            Some(&config),
            &state,
            &registry,
            |entry| entry.id == "parakeet-ultra",
        );

        let cloud = rows
            .iter()
            .find(|r| r.provider == "openai" && r.model == "whisper-1")
            .expect("openai/whisper-1");
        let cloud_json = serde_json::to_value(cloud).unwrap();
        assert_eq!(cloud_json["local"], false);
        assert!(cloud_json["installed"].is_null());
        assert_eq!(cloud_json["languages"], serde_json::json!(["multi"]));
        assert!(cloud_json["size_mb"].is_null());
        assert!(cloud_json["category"].is_null());
        assert!(cloud_json["group_id"].is_null());
        assert!(cloud_json["recommended_hardware"].is_null());
        assert!(cloud_json["description"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));

        let cmd = rows
            .iter()
            .find(|r| r.provider == "command" && r.model == "my-cmd")
            .expect("command/my-cmd");
        let cmd_json = serde_json::to_value(cmd).unwrap();
        assert_eq!(cmd_json["local"], false);
        assert!(cmd_json["languages"].is_null());
        assert_eq!(cmd_json["description"], "External command backend");
        assert!(!cmd_json["description"]
            .as_str()
            .unwrap()
            .contains("sk-secret"));

        let http = rows
            .iter()
            .find(|r| r.provider == "http" && r.model == "my-http")
            .expect("http/my-http");
        let http_json = serde_json::to_value(http).unwrap();
        assert_eq!(http_json["local"], false);
        assert!(http_json["languages"].is_null());
        assert!(!http_json["description"]
            .as_str()
            .unwrap()
            .contains("secret"));

        let local = rows
            .iter()
            .find(|r| r.provider == "parakeet" && r.model == "parakeet-ultra")
            .expect("parakeet/parakeet-ultra");
        let local_json = serde_json::to_value(local).unwrap();
        assert_eq!(local_json["local"], true);
        assert_eq!(local_json["installed"], true);
        assert_eq!(local_json["active"], true);
        assert_eq!(local_json["size_mb"], 740);
        assert_eq!(local_json["languages"], serde_json::json!(["multi"]));
        assert_eq!(local_json["category"], "canonical");
        assert_eq!(local_json["group_id"], "nvidia");
        assert_eq!(local_json["recommended_hardware"], "8GB+ RAM");

        let custom = rows
            .iter()
            .find(|r| r.provider == "whisper" && r.model == "custom-model")
            .expect("whisper/custom-model");
        let custom_json = serde_json::to_value(custom).unwrap();
        assert_eq!(custom_json["local"], true);
        assert_eq!(custom_json["installed"], false);
        assert!(custom_json["description"].is_null());
        assert!(custom_json["languages"].is_null());
        assert!(custom_json["size_mb"].is_null());
        assert!(custom_json["category"].is_null());
        assert!(custom_json["group_id"].is_null());
        assert!(custom_json["recommended_hardware"].is_null());

        // Custom model with same (provider, id) shadows registry entry without duplication.
        let shadowed: Vec<_> = rows
            .iter()
            .filter(|r| r.provider == "whisper" && r.model == "shadowed")
            .collect();
        assert_eq!(shadowed.len(), 1);
        assert_eq!(shadowed[0].name, "Custom Shadowed");
    }

    #[test]
    fn jsonl_download_reporter_throttles_progress_and_emits_verifying_and_done() {
        let mut buf = Vec::new();
        let t0 = Instant::now();
        {
            let mut reporter = JsonlDownloadReporter::new(&mut buf, Duration::from_millis(100));
            // First chunk emits immediately.
            reporter.on_progress(100, Some(1000), t0).unwrap();
            // Rapid chunks within 100ms are throttled.
            reporter
                .on_progress(200, Some(1000), t0 + Duration::from_millis(20))
                .unwrap();
            reporter
                .on_progress(300, Some(1000), t0 + Duration::from_millis(50))
                .unwrap();
            // Chunk after >= 100ms emits.
            reporter
                .on_progress(600, Some(1000), t0 + Duration::from_millis(110))
                .unwrap();
            // Non-final chunk within 100ms is buffered, then flushed by verifying.
            reporter
                .on_progress(950, Some(1000), t0 + Duration::from_millis(130))
                .unwrap();
            reporter.on_verifying().unwrap();
            reporter
                .on_done("parakeet/parakeet-ultra".into(), "/tmp/p.gguf".into())
                .unwrap();
        }

        let lines: Vec<serde_json::Value> = String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines,
            vec![
                serde_json::json!({"event": "progress", "bytes": 100, "total": 1000}),
                serde_json::json!({"event": "progress", "bytes": 600, "total": 1000}),
                serde_json::json!({"event": "progress", "bytes": 950, "total": 1000}),
                serde_json::json!({"event": "verifying"}),
                serde_json::json!({"event": "done", "model": "parakeet/parakeet-ultra", "path": "/tmp/p.gguf"}),
            ]
        );
    }

    #[test]
    fn jsonl_download_reporter_handles_overshoot_duplicates_and_unknown_total() {
        // Overshoot (`bytes > total`) still respects the throttle and duplicate bytes never re-emit.
        let mut buf = Vec::new();
        let t0 = Instant::now();
        {
            let mut reporter = JsonlDownloadReporter::new(&mut buf, Duration::from_millis(100));
            reporter.on_progress(1000, Some(1000), t0).unwrap();
            // Overshoot chunks within 100ms must still be throttled (not treated as fresh completions).
            reporter
                .on_progress(1100, Some(1000), t0 + Duration::from_millis(20))
                .unwrap();
            reporter
                .on_progress(1200, Some(1000), t0 + Duration::from_millis(40))
                .unwrap();
            // Once the throttle interval elapses, the latest overshoot total emits once.
            reporter
                .on_progress(1200, Some(1000), t0 + Duration::from_millis(150))
                .unwrap();
            // Same bytes again even after >= 100ms must not emit a duplicate.
            reporter
                .on_progress(1200, Some(1000), t0 + Duration::from_millis(300))
                .unwrap();
            reporter
                .on_done("whisper/custom".into(), "/tmp/c.bin".into())
                .unwrap();
        }
        let lines: Vec<serde_json::Value> = String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines,
            vec![
                serde_json::json!({"event": "progress", "bytes": 1000, "total": 1000}),
                serde_json::json!({"event": "progress", "bytes": 1200, "total": 1000}),
                serde_json::json!({"event": "done", "model": "whisper/custom", "path": "/tmp/c.bin"}),
            ]
        );

        // Unknown Content-Length (`None`) emits `"total": null`.
        let mut buf = Vec::new();
        {
            let mut reporter = JsonlDownloadReporter::new(&mut buf, Duration::from_millis(100));
            reporter.on_progress(512, None, t0).unwrap();
            reporter
                .on_progress(1024, None, t0 + Duration::from_millis(10))
                .unwrap();
            reporter
                .on_done("whisper/custom".into(), "/tmp/c.bin".into())
                .unwrap();
        }

        let lines: Vec<serde_json::Value> = String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines,
            vec![
                serde_json::json!({"event": "progress", "bytes": 512, "total": null}),
                serde_json::json!({"event": "progress", "bytes": 1024, "total": null}),
                serde_json::json!({"event": "done", "model": "whisper/custom", "path": "/tmp/c.bin"}),
            ]
        );
    }
}
