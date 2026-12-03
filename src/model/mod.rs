mod dialogs;
mod info;
mod list;
mod types;

use ratatui::layout::{Constraint, Layout};
use ratcn::runtime::{CellOffset, DeclareCtx, Event, FocusState, KeyCode, Ratcn};
use ratcn::{terminal::Session, InputState, Tab, Tabs, TabsActivation, Toast};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::{self, SelectedModel};
use crate::transcription::local_models::{
    delete_model_for_provider, fetch_registry, is_safe_model_id, load_state,
    mark_downloaded_registry_model, model_destination, register_downloaded_custom_model,
    resolve_custom_model, validate_custom_model_registration, DownloadHandle, LocalModelState,
    RegistryEntry,
};
use crate::transcription::{self, TranscriptionProvider};
use crate::ui::session::{self, Chrome, Routed};

use types::{
    DaemonStatus, DaemonToggle, DownloadState, Mode, ModelEntry, ModelTab, RunningDownload, State,
};

enum Msg {
    Focus(FocusState),
    DialogMoved(CellOffset),
    Url(InputState),
    Id(InputState),
    Name(InputState),
    SwitchTab(ModelTab),
    PrevTab,
    NextTab,
    FocusList,
    Select(usize),
    Activate(usize),
    Accept,
    Dismiss,
    Info,
    Custom,
    Delete,
    ToggleDaemon,
}

fn runtime() -> Ratcn<State, Msg> {
    Ratcn::new()
        .focus(|state: &State| &state.focus, Msg::Focus)
        .modals(|state| &state.modals)
}

/// Run the model screen until the user leaves it.
pub(crate) async fn run() -> anyhow::Result<()> {
    let local_state = load_state();
    let ostt_config =
        config::OsttConfig::load().map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let authorized_provider_ids = config::get_authorized_providers()?;
    let registry = fetch_registry().await.unwrap_or_else(|error| {
        tracing::error!("Failed to fetch local model registry: {}", error);
        crate::transcription::local_models::load_registry_entries().unwrap_or_default()
    });
    let selected_model = config::get_selected_model_entry()?;
    let daemon = transcription::daemon_client::probe_daemon().await;

    let mut state = State::new(build_model_entries(
        &ostt_config,
        &authorized_provider_ids,
        &local_state,
        &registry,
        selected_model.as_ref(),
    ));
    state.daemon = DaemonStatus::from_probe(daemon.as_ref());
    if registry.is_empty() {
        state.set_mode(Mode::Error {
            message: "Could not load remote registry; custom URL entry is still available with [c]"
                .to_string(),
        });
    }

    ModelsView {
        session: session::open()?,
        ratcn: runtime(),
        state,
        registry,
        download: None,
        daemon_task: None,
    }
    .run()
    .await
}

struct ModelsView {
    session: Session,
    ratcn: Ratcn<State, Msg>,
    state: State,
    registry: Vec<RegistryEntry>,
    download: Option<RunningDownload>,
    /// Starts or stops the daemon without blocking the screen; a large model
    /// can take several seconds to load.
    daemon_task: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

impl ModelsView {
    async fn run(mut self) -> anyhow::Result<()> {
        let mut last_daemon_probe = Instant::now();
        loop {
            self.finish_download().await?;
            self.finish_daemon_task().await?;
            // Re-probe to pick up a daemon started or stopped outside this screen.
            if self.daemon_task.is_none() && last_daemon_probe.elapsed() >= Duration::from_secs(2) {
                let daemon = transcription::daemon_client::probe_daemon().await;
                self.state.daemon = DaemonStatus::from_probe(daemon.as_ref());
                last_daemon_probe = Instant::now();
            }
            self.state.toasts.prune_expired(session::now());
            self.draw()?;

            let Some(event) =
                session::next_event(&mut self.session, Some(Duration::from_millis(100)))?
            else {
                continue;
            };
            let msg = match dialog_shortcut(&self.state.mode, &event) {
                Some(msg) => msg,
                None => {
                    match session::route(&mut self.session, &mut self.ratcn, &self.state, event)? {
                        Routed::Msg(msg) => msg,
                        Routed::Ignored(event)
                            if matches!(self.state.mode, Mode::Browse)
                                && session::is_cancel(&event) =>
                        {
                            return self.quit().await
                        }
                        Routed::Ignored(event) => match shortcut(&self.state.mode, &event) {
                            Some(msg) => msg,
                            None => continue,
                        },
                        Routed::Quit => return self.quit().await,
                        Routed::Redraw => continue,
                    }
                }
            };
            self.update(msg).await?;
        }
    }

    /// A running download is cancelled and awaited so it removes its partial file.
    async fn quit(mut self) -> anyhow::Result<()> {
        if let Some(running) = self.download.take() {
            running.handle.cancel();
            // The user is leaving, so the outcome (normally the cancellation
            // error) is dropped; only a panicked task is reported.
            let _ = running.task.await?;
        }
        Ok(())
    }

    fn draw(&mut self) -> std::io::Result<()> {
        let state = &self.state;
        let chrome = Chrome {
            title: match &state.mode {
                Mode::Info { entry } => Some(entry.name.as_str()),
                _ => None,
            },
            footer: &footer(state),
            toasts: Some(&state.toasts),
        };
        session::draw(
            &mut self.session,
            &mut self.ratcn,
            state,
            chrome,
            |ctx, body| declare(ctx, body, state),
        )
    }

    async fn update(&mut self, msg: Msg) -> anyhow::Result<()> {
        let state = &mut self.state;
        match msg {
            Msg::Focus(focus) => state.apply_focus(focus),
            Msg::DialogMoved(offset) => state.dialog_offset = offset,
            Msg::Url(input) => state.url_input = input,
            Msg::Id(input) => state.id_input = input,
            Msg::Name(input) => state.name_input = input,
            Msg::SwitchTab(tab) => state.switch_tab(tab),
            Msg::PrevTab => {
                let prev = state.tab.prev();
                state.switch_tab(prev);
            }
            Msg::NextTab => {
                let next = state.tab.next();
                state.switch_tab(next);
            }
            Msg::FocusList => {
                if !state.tab_entry_indices(state.tab).is_empty() {
                    state.focus = FocusState::intent(["models"]);
                }
            }
            Msg::Select(index) => {
                state.selected = Some(index);
                state.tab_selections[state.tab.index()] = Some(index);
            }
            Msg::Activate(index) => {
                state.selected = Some(index);
                state.tab_selections[state.tab.index()] = Some(index);
                self.activate_selected().await?;
            }
            Msg::Info => state.show_info(),
            Msg::Custom => state.show_custom_url(),
            Msg::Delete => state.confirm_delete(),
            Msg::ToggleDaemon => self.toggle_daemon(),
            Msg::Accept => match state.mode.clone() {
                Mode::CustomUrl => self.resolve_custom_url().await,
                Mode::CustomDetails { resolved_entry } => {
                    self.start_custom_download(resolved_entry)
                }
                Mode::ConfirmDownload { entry } => {
                    tracing::info!("Starting download for local model '{}'", entry.id);
                    self.start_download(entry.registry_entry(), false);
                }
                Mode::ConfirmDelete { entry } => self.delete(&entry)?,
                Mode::ConfirmStartDaemon { entry } => {
                    self.state.set_mode(Mode::Browse);
                    self.start_daemon(entry.id);
                }
                Mode::Downloading(_) => self.cancel_download(),
                Mode::Error { .. } => state.set_mode(Mode::Browse),
                // The loop draws before routing, so the dialogs on screen match the mode.
                Mode::Browse | Mode::Info { .. } => unreachable!("only dialogs accept"),
            },
            Msg::Dismiss => match state.mode {
                Mode::Downloading(_) => self.cancel_download(),
                _ => state.set_mode(Mode::Browse),
            },
        }
        Ok(())
    }

    async fn activate_selected(&mut self) -> anyhow::Result<()> {
        let Some(entry) = self.state.selected_entry().cloned() else {
            return Ok(());
        };
        tracing::debug!("Selected local model '{}'", entry.id);

        if crate::transcription::TranscriptionProvider::is_local_id(&entry.provider_id)
            && !entry.is_downloaded
        {
            if entry.is_available_in_registry {
                self.state.set_mode(Mode::ConfirmDownload { entry });
            } else {
                self.state.set_mode(Mode::Error {
                    message: "Custom models must be added through [c]".to_string(),
                });
            }
            return Ok(());
        }

        match activate_entry(&entry) {
            Ok(()) => {
                tracing::info!("Activated local model '{}'", entry.id);
                self.state
                    .toast(Toast::success(format!("Activated {}", entry.name)));
                self.state.refresh(&load_state(), &self.registry)?;
                if should_prompt_start_daemon(&entry, &self.state.daemon) {
                    self.state.set_mode(Mode::ConfirmStartDaemon { entry });
                } else {
                    self.follow_selection_with_daemon();
                }
            }
            Err(error) => {
                tracing::error!("Failed to activate local model '{}': {}", entry.id, error);
                self.state.toast(Toast::error(error.to_string()));
            }
        }
        Ok(())
    }

    async fn resolve_custom_url(&mut self) {
        match resolve_custom_model(self.state.url_input.value()).await {
            Ok(entry) => {
                tracing::debug!("Resolved custom local model '{}'", entry.id);
                self.state.id_input = InputState::new(entry.id.clone());
                self.state.name_input = InputState::new(entry.name.clone());
                self.state.set_mode(Mode::CustomDetails {
                    resolved_entry: entry,
                });
            }
            Err(error) => {
                tracing::error!("Failed to resolve custom local model input: {}", error);
                self.state.toast(Toast::error(error.to_string()));
            }
        }
    }

    fn start_custom_download(&mut self, mut entry: RegistryEntry) {
        let id = self.state.id_input.value().trim();
        let name = self.state.name_input.value().trim();
        let error = custom_model_error(&self.state.entries, id, name).or_else(|| {
            entry.id = id.to_string();
            entry.name = name.to_string();
            validate_custom_model_registration(&entry)
                .err()
                .map(|error| error.to_string())
        });
        if let Some(error) = error {
            self.state.toast(Toast::error(error));
            return;
        }
        tracing::info!("Starting download for custom local model '{}'", entry.id);
        self.start_download(entry, true);
    }

    fn start_download(&mut self, entry: RegistryEntry, is_custom: bool) {
        let running = spawn_download(entry, is_custom);
        sync_download_progress(&mut self.state, &running);
        self.download = Some(running);
    }

    fn cancel_download(&mut self) {
        if let Some(running) = &self.download {
            tracing::info!("Cancelling local model download");
            running.handle.cancel();
            if let Ok(mut state) = running.state.lock() {
                state.status = "Cancelling download".to_string();
            }
        }
    }

    async fn finish_download(&mut self) -> anyhow::Result<()> {
        let Some(running) = &self.download else {
            return Ok(());
        };
        sync_download_progress(&mut self.state, running);
        if !running.task.is_finished() {
            return Ok(());
        }

        let running = self.download.take().expect("running download");
        let downloaded_custom = running
            .state
            .lock()
            .ok()
            .filter(|state| state.is_custom)
            .map(|state| (state.provider_id.clone(), state.model_id.clone()));
        self.state.set_mode(Mode::Browse);
        match running.task.await? {
            Ok(()) => {
                tracing::info!("Local model download completed");
                let local_state = load_state();
                self.state.refresh(&local_state, &self.registry)?;
                if let Some((_, model_id)) = downloaded_custom {
                    if let Some(custom) = local_state
                        .custom_models
                        .iter()
                        .find(|entry| entry.id == model_id)
                    {
                        self.state
                            .select_model_by_id(&custom.provider_id, &custom.id);
                    }
                }
                self.state.toast(Toast::success("Download complete"));
            }
            Err(error) if error.to_string() == "model download cancelled" => {
                tracing::debug!("Local model download cancelled");
            }
            Err(error) => {
                tracing::error!("Local model download failed: {}", error);
                self.state.set_mode(Mode::Error {
                    message: error.to_string(),
                });
            }
        }
        Ok(())
    }

    fn delete(&mut self, entry: &ModelEntry) -> anyhow::Result<()> {
        self.state.set_mode(Mode::Browse);
        match delete_entry(entry) {
            Ok(()) => {
                tracing::info!("Deleted local model '{}'", entry.id);
                if self.state.daemon.loaded_model_id() == Some(entry.id.as_str()) {
                    tracing::info!("Stopping daemon after deleting its model '{}'", entry.id);
                    self.stop_daemon();
                }
                self.state
                    .toast(Toast::success(format!("Deleted {}", entry.name)));
                self.state.refresh(&load_state(), &self.registry)?;
            }
            Err(error) => {
                tracing::error!("Failed to delete local model '{}': {}", entry.id, error);
                self.state.set_mode(Mode::Error {
                    message: error.to_string(),
                });
            }
        }
        Ok(())
    }

    fn toggle_daemon(&mut self) {
        match self.state.daemon_toggle() {
            DaemonToggle::Start(model_id) => self.start_daemon(model_id),
            DaemonToggle::Stop => self.stop_daemon(),
            DaemonToggle::Busy => {}
            DaemonToggle::NoLocalModel => self
                .state
                .toast(Toast::error("Select a local model to run the daemon")),
        }
    }

    fn follow_selection_with_daemon(&mut self) {
        if let Some(model_id) = self.state.daemon_follow_target() {
            self.start_daemon(model_id);
        }
    }

    fn start_daemon(&mut self, model_id: String) {
        tracing::info!("Starting daemon for model '{model_id}' from the model screen");
        self.state.daemon = DaemonStatus::Starting;
        self.daemon_task = Some(tokio::spawn(async move {
            transcription::daemon_client::ensure_daemon(&model_id, None).await
        }));
    }

    fn stop_daemon(&mut self) {
        tracing::info!("Stopping daemon from the model screen");
        self.state.daemon = DaemonStatus::Stopping;
        self.daemon_task = Some(tokio::spawn(transcription::daemon_client::shutdown_daemon()));
    }

    async fn finish_daemon_task(&mut self) -> anyhow::Result<()> {
        if !self
            .daemon_task
            .as_ref()
            .is_some_and(|task| task.is_finished())
        {
            return Ok(());
        }
        let task = self.daemon_task.take().expect("finished daemon task");
        if let Err(error) = task.await? {
            tracing::error!("Daemon start/stop failed: {error}");
            self.state.toast(Toast::error(error.to_string()));
        }
        // A stopping daemon can still accept a probe for a moment, so trust the request.
        self.state.daemon = match self.state.daemon {
            DaemonStatus::Stopping => DaemonStatus::Off,
            _ => {
                let daemon = transcription::daemon_client::probe_daemon().await;
                DaemonStatus::from_probe(daemon.as_ref())
            }
        };
        // The selection may have changed while the daemon was loading.
        self.follow_selection_with_daemon();
        Ok(())
    }
}

fn declare(ctx: &mut DeclareCtx<'_, State, Msg>, body: ratatui::layout::Rect, state: &State) {
    match &state.mode {
        Mode::Info { entry } => ctx.paint_widget(info::paragraph(entry), body),
        _ => {
            let [tabs_area, _spacer, list_area] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(0),
            ])
            .areas(body);
            let tabs = Tabs::new(
                ModelTab::ALL
                    .into_iter()
                    .map(|tab| Tab::new(tab, tab.label())),
            )
            .activation(TabsActivation::Automatic)
            .selection(|s: &State| Some(s.tab), Msg::SwitchTab);
            ctx.component("tabs", tabs, tabs_area);
            list::declare(ctx, list_area);
        }
    }
    if let (Some(id), Some(dialog)) = (state.mode.modal_id(), dialogs::dialog(state)) {
        ctx.modal(id, dialog, ctx.area());
    }
}

fn should_prompt_start_daemon(entry: &ModelEntry, daemon: &DaemonStatus) -> bool {
    entry.streaming
        && crate::transcription::TranscriptionProvider::is_local_id(&entry.provider_id)
        && matches!(daemon, DaemonStatus::Off)
}

/// The ID becomes a file path, so it must be safe and unused among local models.
fn custom_model_error(entries: &[ModelEntry], id: &str, name: &str) -> Option<String> {
    if !is_safe_model_id(id) {
        Some("Model ID must use lowercase letters, numbers, '.', '_' or '-'".to_string())
    } else if entries.iter().any(|entry| {
        crate::transcription::TranscriptionProvider::is_local_id(&entry.provider_id)
            && entry.id == id
    }) {
        Some(format!("Model ID '{id}' already exists"))
    } else if name.is_empty() {
        Some("Model name is required".to_string())
    } else {
        None
    }
}

fn footer(state: &State) -> String {
    match state.mode {
        // Status first, so a narrow terminal cuts the key hints instead.
        Mode::Browse => format!("{} │ {}", state.daemon.label(), footer_keys(&state.mode)),
        _ => footer_keys(&state.mode).to_string(),
    }
}

fn footer_keys(mode: &Mode) -> &'static str {
    match mode {
        Mode::Browse => {
            "↑↓ nav, ←→ tabs, ↵ activate/download, s daemon, x/del delete, i info, c custom, esc/q back"
        }
        Mode::Info { .. } => "esc/q back",
        Mode::CustomUrl => "↵ next, esc cancel",
        Mode::CustomDetails { .. } => "↵ download, tab switch, esc cancel",
        Mode::ConfirmDownload { .. }
        | Mode::ConfirmDelete { .. }
        | Mode::ConfirmStartDaemon { .. } => "y/↵ confirm, n/esc cancel",
        Mode::Downloading(_) => "esc cancel",
        Mode::Error { .. } => "↵/esc close",
    }
}

/// Confirmation keys answer the open dialog before its buttons see them.
fn dialog_shortcut(mode: &Mode, event: &Event) -> Option<Msg> {
    let Event::Key(key) = event else {
        return None;
    };
    match (mode, key.code) {
        (
            Mode::ConfirmDownload { .. }
            | Mode::ConfirmDelete { .. }
            | Mode::ConfirmStartDaemon { .. },
            KeyCode::Char('y' | 'Y'),
        ) => Some(Msg::Accept),
        (
            Mode::ConfirmDownload { .. }
            | Mode::ConfirmDelete { .. }
            | Mode::ConfirmStartDaemon { .. },
            KeyCode::Char('n' | 'N'),
        ) => Some(Msg::Dismiss),
        _ => None,
    }
}

/// Keys no component wanted.
fn shortcut(mode: &Mode, event: &Event) -> Option<Msg> {
    let Event::Key(key) = event else {
        return None;
    };
    match (mode, key.code) {
        (Mode::Browse, KeyCode::Left | KeyCode::Char('h')) => Some(Msg::PrevTab),
        (Mode::Browse, KeyCode::Right | KeyCode::Char('l')) => Some(Msg::NextTab),
        (Mode::Browse, KeyCode::Down | KeyCode::Up) => Some(Msg::FocusList),
        (Mode::Browse, KeyCode::Char('i')) => Some(Msg::Info),
        (Mode::Browse, KeyCode::Char('c')) => Some(Msg::Custom),
        (Mode::Browse, KeyCode::Char('s')) => Some(Msg::ToggleDaemon),
        (Mode::Browse, KeyCode::Char('x' | 'd') | KeyCode::Delete) => Some(Msg::Delete),
        (Mode::Info { .. }, _) if session::is_cancel(event) => Some(Msg::Dismiss),
        _ => None,
    }
}

fn activate_entry(entry: &ModelEntry) -> anyhow::Result<()> {
    if !crate::transcription::TranscriptionProvider::is_local_id(&entry.provider_id) {
        config::save_selected_model(&entry.provider_id, &entry.id)?;
        return Ok(());
    }
    if !model_destination(&entry.registry_entry()).exists() {
        anyhow::bail!("Model file not found");
    }
    config::save_selected_model(&entry.provider_id, &entry.id)
}

fn build_model_entries(
    config: &config::OsttConfig,
    authorized_provider_ids: &[String],
    local_state: &LocalModelState,
    registry: &[RegistryEntry],
    selected_model: Option<&SelectedModel>,
) -> Vec<ModelEntry> {
    let custom_local_keys: std::collections::HashSet<(&str, &str)> = local_state
        .custom_models
        .iter()
        .map(|entry| (entry.provider_id.as_str(), entry.id.as_str()))
        .collect();
    let filtered_registry: Vec<RegistryEntry> = registry
        .iter()
        .filter(|entry| {
            !custom_local_keys.contains(&(entry.provider_id.as_str(), entry.id.as_str()))
        })
        .cloned()
        .collect();
    let mut entries = Vec::new();
    entries.extend(build_custom_model_entries(
        config,
        local_state,
        selected_model,
    ));
    entries.extend(build_cloud_model_entries(
        authorized_provider_ids,
        selected_model,
    ));
    entries.extend(build_local_model_entries(
        &filtered_registry,
        selected_model,
    ));
    entries
}

fn build_custom_model_entries(
    config: &config::OsttConfig,
    local_state: &LocalModelState,
    selected_model: Option<&SelectedModel>,
) -> Vec<ModelEntry> {
    let mut entries: Vec<ModelEntry> = local_state
        .custom_models
        .iter()
        .map(|entry| local_model_entry_from_registry_entry(entry, &[], selected_model))
        .map(|mut entry| {
            entry.group_id = Some("Custom models".to_string());
            entry
        })
        .collect();

    for provider_id in ["command", "http"] {
        let Some(provider_config) = config.provider_configs.get(provider_id) else {
            continue;
        };
        for (profile_id, profile) in &provider_config.models {
            let description = match provider_id {
                "command" => profile
                    .settings
                    .command
                    .clone()
                    .unwrap_or_else(|| "External command backend".to_string()),
                "http" => profile
                    .settings
                    .endpoint
                    .clone()
                    .unwrap_or_else(|| "OpenAI-compatible HTTP endpoint".to_string()),
                _ => String::new(),
            };
            entries.push(ModelEntry {
                id: profile_id.clone(),
                provider_id: provider_id.to_string(),
                name: profile
                    .settings
                    .display_name
                    .clone()
                    .unwrap_or_else(|| profile_id.clone()),
                description,
                size_mb: 0,
                is_downloaded: true,
                is_active: selected_model
                    .map(|selected| {
                        selected.provider_id == provider_id && selected.model_id == *profile_id
                    })
                    .unwrap_or(false),
                is_available_in_registry: false,
                languages: vec!["Configured".to_string()],
                url: String::new(),
                recommended_hardware: None,
                category: None,
                sha256: None,
                group_id: Some("Custom models".to_string()),
                streaming: false,
            });
        }
    }

    entries
}

fn build_cloud_model_entries(
    authorized_provider_ids: &[String],
    selected_model: Option<&SelectedModel>,
) -> Vec<ModelEntry> {
    let authorized: std::collections::HashSet<&str> =
        authorized_provider_ids.iter().map(String::as_str).collect();

    TranscriptionProvider::all()
        .iter()
        .filter(|provider| provider.requires_auth())
        .filter(|provider| authorized.contains(provider.id()))
        .flat_map(|provider| {
            transcription::models_for_provider(provider)
                .into_iter()
                .map(move |model| (provider.name(), model))
        })
        .map(|(provider_name, model)| ModelEntry {
            id: model.model_id.to_string(),
            provider_id: model.provider_id.to_string(),
            name: model.display_name.to_string(),
            description: model.description.to_string(),
            size_mb: 0,
            is_downloaded: true,
            is_active: selected_model
                .map(|selected| {
                    selected.provider_id == model.provider_id && selected.model_id == model.model_id
                })
                .unwrap_or(false),
            is_available_in_registry: false,
            languages: model
                .languages
                .iter()
                .map(|language| language.to_string())
                .collect(),
            url: String::new(),
            recommended_hardware: None,
            category: None,
            sha256: None,
            group_id: Some(provider_name.to_string()),
            streaming: false,
        })
        .collect()
}

fn build_local_model_entries(
    registry: &[RegistryEntry],
    selected_model: Option<&SelectedModel>,
) -> Vec<ModelEntry> {
    registry
        .iter()
        .map(|entry| local_model_entry_from_registry_entry(entry, registry, selected_model))
        .collect()
}

fn local_model_entry_from_registry_entry(
    entry: &RegistryEntry,
    registry: &[RegistryEntry],
    selected_model: Option<&SelectedModel>,
) -> ModelEntry {
    let is_downloaded = model_destination(entry).exists();
    let is_active = selected_model
        .map(|selected| selected.provider_id == entry.provider_id && selected.model_id == entry.id)
        .unwrap_or(false);

    ModelEntry {
        id: entry.id.clone(),
        provider_id: entry.provider_id.clone(),
        name: entry.name.clone(),
        description: entry.description.clone(),
        size_mb: entry.size_mb,
        is_downloaded,
        is_active,
        is_available_in_registry: registry.iter().any(|registry_entry| {
            registry_entry.provider_id == entry.provider_id && registry_entry.id == entry.id
        }),
        languages: entry.languages.clone(),
        url: entry.url.clone(),
        recommended_hardware: entry.recommended_hardware.clone(),
        category: entry.category.clone(),
        sha256: entry.sha256.clone(),
        group_id: entry
            .group_id
            .clone()
            .or_else(|| Some("Local models".to_string())),
        streaming: entry.streaming,
    }
}

fn spawn_download(entry: RegistryEntry, is_custom: bool) -> RunningDownload {
    let state = Arc::new(Mutex::new(DownloadState {
        model_id: entry.id.clone(),
        provider_id: entry.provider_id.clone(),
        downloaded_bytes: 0,
        total_bytes: u64::from(entry.size_mb) * 1024 * 1024,
        progress: 0.0,
        speed_mbps: 0.0,
        status: "Starting download".to_string(),
        is_custom,
    }));
    let progress_state = state.clone();
    let status_state = state.clone();
    let handle = DownloadHandle::new();
    let task_handle = handle.clone();
    let task_entry = entry.clone();
    tracing::debug!("Spawning local model download task for '{}'", entry.id);
    let task = tokio::spawn(async move {
        let destination = model_destination(&task_entry);
        // Progress is shared with the TUI loop through a small mutex-protected snapshot.
        if let Err(error) = crate::transcription::local_models::download_model(
            &task_entry.url,
            &destination,
            task_entry.sha256.as_deref(),
            Some(Box::new(
                move |downloaded_bytes, total_bytes, speed_mbps| {
                    if let Ok(mut state) = progress_state.lock() {
                        state.downloaded_bytes = downloaded_bytes;
                        state.total_bytes = total_bytes;
                        state.speed_mbps = speed_mbps;
                        state.progress = if total_bytes > 0 {
                            downloaded_bytes as f64 / total_bytes as f64
                        } else {
                            0.0
                        };
                        state.status = "Downloading".to_string();
                    }
                },
            )),
            Some(task_handle.clone()),
        )
        .await
        {
            tracing::error!(
                "Failed to download local model '{}' from '{}': {}",
                task_entry.id,
                crate::transcription::local_models::redact_url_for_log(&task_entry.url),
                error
            );
            return Err(error);
        }
        if is_custom {
            if task_handle.is_cancelled() {
                let _ = std::fs::remove_file(&destination);
                anyhow::bail!("model download cancelled");
            }
            if let Ok(mut state) = status_state.lock() {
                state.status = "Verifying".to_string();
            }
            // Custom URLs do not say which engine family they hold or whether they stream.
            let path = destination.clone();
            let inspection = tokio::task::spawn_blocking(move || {
                crate::transcription::engine::inspect_model_file(&path)
            })
            .await?;
            if task_handle.is_cancelled() {
                let _ = std::fs::remove_file(&destination);
                anyhow::bail!("model download cancelled");
            }
            let inspection = match inspection {
                Ok(inspection) => inspection,
                Err(error) => {
                    let _ = std::fs::remove_file(&destination);
                    return Err(error);
                }
            };
            let mut task_entry = task_entry;
            task_entry.provider_id = inspection.provider_id.to_string();
            task_entry.streaming = inspection.streaming;
            tracing::info!(
                "Registered downloaded custom model '{}/{}' (streaming: {})",
                task_entry.provider_id,
                task_entry.id,
                task_entry.streaming
            );
            register_downloaded_custom_model(task_entry)?;
        } else {
            tracing::info!("Marked registry model '{}' as downloaded", task_entry.id);
            mark_downloaded_registry_model(&task_entry)?;
        }
        Ok(())
    });

    RunningDownload {
        state,
        handle,
        task,
    }
}

fn sync_download_progress(state: &mut State, running: &RunningDownload) {
    if let Ok(download) = running.state.lock() {
        state.set_mode(Mode::Downloading(download.clone()));
    }
}

fn delete_entry(entry: &ModelEntry) -> anyhow::Result<()> {
    match delete_model_for_provider(Some(&entry.provider_id), &entry.id) {
        Ok(()) => Ok(()),
        Err(err)
            if err
                .downcast_ref::<crate::transcription::local_models::ModelError>()
                .is_some_and(|model_err| {
                    matches!(
                        model_err,
                        crate::transcription::local_models::ModelError::NotFound(_)
                    )
                }) =>
        {
            let path = model_destination(&entry.registry_entry());
            std::fs::remove_file(&path)?;
            if config::get_selected_model_entry()?.is_some_and(|selected| {
                selected.provider_id == entry.provider_id && selected.model_id == entry.id
            }) {
                config::clear_selected_model()?;
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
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
    use crate::transcription::local_models::{
        model_files_dir, set_test_models_dir, LocalModelState, RegistryEntry, TEST_ENV_LOCK,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn with_isolated_models_dir(test: impl FnOnce(PathBuf)) {
        let _guard = test_env_lock();
        let previous_home = std::env::var_os("HOME");
        let previous_xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ostt-models-tui-test-{unique}"));
        let models_dir = dir.join("models");
        set_test_models_dir(Some(models_dir.clone()));
        std::env::set_var("HOME", &dir);
        std::env::set_var("XDG_CONFIG_HOME", dir.join(".config"));

        test(models_dir);

        set_test_models_dir(None);
        if let Some(previous_home) = previous_home {
            std::env::set_var("HOME", previous_home);
        } else {
            std::env::remove_var("HOME");
        }
        if let Some(previous_xdg_config_home) = previous_xdg_config_home {
            std::env::set_var("XDG_CONFIG_HOME", previous_xdg_config_home);
        } else {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        let _ = fs::remove_dir_all(dir);
    }

    fn registry_entry(id: &str) -> RegistryEntry {
        RegistryEntry {
            id: id.to_string(),
            provider_id: "whisper".to_string(),
            name: format!("{id} model"),
            description: "Test model".to_string(),
            languages: vec!["en".to_string()],
            size_mb: 1,
            url: format!("https://example.com/{id}.bin"),
            recommended_hardware: Some("cpu".to_string()),
            sha256: None,
            category: None,
            group_id: None,
            streaming: false,
        }
    }

    #[test]
    fn model_picker_opens_on_active_model() {
        let entries = vec![
            ModelEntry {
                id: "whisper-1".to_string(),
                provider_id: "openai".to_string(),
                name: "Whisper".to_string(),
                description: String::new(),
                size_mb: 0,
                is_downloaded: true,
                is_active: false,
                is_available_in_registry: false,
                languages: Vec::new(),
                url: String::new(),
                recommended_hardware: None,
                category: None,
                sha256: None,
                group_id: Some("OpenAI".to_string()),
                streaming: false,
            },
            ModelEntry {
                id: "base".to_string(),
                provider_id: "whisper".to_string(),
                name: "Base".to_string(),
                description: String::new(),
                size_mb: 0,
                is_downloaded: true,
                is_active: true,
                is_available_in_registry: true,
                languages: Vec::new(),
                url: String::new(),
                recommended_hardware: None,
                category: None,
                sha256: None,
                group_id: Some("Local models".to_string()),
                streaming: false,
            },
        ];

        let tui = State::new(entries);

        assert_eq!(tui.tab, ModelTab::Local);
        assert_eq!(
            tui.selected_entry().map(|entry| entry.id.as_str()),
            Some("base")
        );
    }

    #[test]
    fn model_picker_opens_on_streaming_tab_and_switches_tabs_preserving_selection() {
        let mut local_a = entry("whisper-base");
        local_a.group_id = Some("ggerganov".to_string());
        let mut local_b = entry("whisper-small");
        local_b.group_id = Some("ggerganov".to_string());
        let mut streaming = entry("nemotron-3.5-asr-streaming-0.6b");
        streaming.provider_id = "parakeet".to_string();
        streaming.streaming = true;
        streaming.is_active = true;
        let mut cloud = entry("whisper-1");
        cloud.provider_id = "openai".to_string();

        let mut tui = State::new(vec![local_a, local_b, streaming, cloud]);
        assert_eq!(tui.tab, ModelTab::LocalStreaming);
        assert_eq!(
            tui.selected_entry().map(|e| e.id.as_str()),
            Some("nemotron-3.5-asr-streaming-0.6b")
        );

        tui.switch_tab(ModelTab::Local);
        assert_eq!(tui.tab, ModelTab::Local);
        assert_eq!(
            tui.selected_entry().map(|e| e.id.as_str()),
            Some("whisper-base")
        );
        // Move to second item in Local tab, switch to Cloud, then back to Local.
        tui.selected = Some(1);
        tui.tab_selections[ModelTab::Local.index()] = Some(1);
        tui.switch_tab(ModelTab::Cloud);
        assert_eq!(
            tui.selected_entry().map(|e| e.id.as_str()),
            Some("whisper-1")
        );
        tui.switch_tab(ModelTab::Local);
        assert_eq!(
            tui.selected_entry().map(|e| e.id.as_str()),
            Some("whisper-small")
        );
    }

    #[test]
    fn streaming_activation_prompts_to_start_daemon_only_when_daemon_is_off() {
        let mut streaming = entry("nemotron");
        streaming.provider_id = "parakeet".to_string();
        streaming.streaming = true;

        let non_streaming = entry("base");

        assert!(should_prompt_start_daemon(&streaming, &DaemonStatus::Off));
        assert!(!should_prompt_start_daemon(
            &streaming,
            &daemon_on("nemotron")
        ));
        assert!(!should_prompt_start_daemon(
            &streaming,
            &DaemonStatus::Starting
        ));
        assert!(!should_prompt_start_daemon(
            &streaming,
            &DaemonStatus::Stopping
        ));
        assert!(!should_prompt_start_daemon(
            &non_streaming,
            &DaemonStatus::Off
        ));
    }

    #[test]
    fn build_model_entries_orders_custom_before_local_entries() {
        with_isolated_models_dir(|_| {
            let registry = vec![RegistryEntry {
                group_id: Some("nbailab".to_string()),
                ..registry_entry("turbo")
            }];
            let state = LocalModelState {
                version: 1,
                custom_models: vec![RegistryEntry {
                    category: Some("custom".to_string()),
                    group_id: Some("Custom".to_string()),
                    ..registry_entry("custom")
                }],
            };
            let config = config::OsttConfig::default();

            let entries = build_model_entries(&config, &[], &state, &registry, None);

            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].id, "custom");
            assert_eq!(entries[0].group_id.as_deref(), Some("Custom models"));
            assert_eq!(entries[1].id, "turbo");
            assert_eq!(entries[1].group_id.as_deref(), Some("nbailab"));
            assert!(entries.iter().any(|entry| {
                entry.id == "turbo" && entry.is_available_in_registry && !entry.is_downloaded
            }));
            assert!(entries.iter().any(|entry| {
                entry.id == "custom"
                    && !entry.is_available_in_registry
                    && entry.category.as_deref() == Some("custom")
            }));
        });
    }

    #[test]
    fn build_model_entries_groups_cloud_models_by_provider_name() {
        with_isolated_models_dir(|_| {
            let config = config::OsttConfig::default();
            let entries = build_model_entries(
                &config,
                &["openai".to_string(), "deepgram".to_string()],
                &LocalModelState::default(),
                &[],
                None,
            );

            assert!(entries.iter().any(|entry| {
                entry.provider_id == "openai" && entry.group_id.as_deref() == Some("OpenAI")
            }));
            assert!(entries.iter().any(|entry| {
                entry.provider_id == "deepgram" && entry.group_id.as_deref() == Some("Deepgram")
            }));
        });
    }

    #[test]
    fn build_local_model_entries_marks_downloaded_and_active_from_filesystem_and_selection() {
        with_isolated_models_dir(|_| {
            let registry = vec![registry_entry("turbo")];
            fs::create_dir_all(model_files_dir()).expect("create files dir");
            fs::write(model_files_dir().join("turbo.bin"), [1, 2, 3]).expect("write model");
            let selected = SelectedModel {
                provider_id: "whisper".to_string(),
                model_id: "turbo".to_string(),
            };

            let entries = build_local_model_entries(&registry, Some(&selected));

            assert_eq!(entries.len(), 1);
            assert!(entries[0].is_downloaded);
            assert!(entries[0].is_active);
        });
    }

    #[test]
    fn confirm_delete_only_opens_for_downloaded_models() {
        let mut entries = vec![ModelEntry {
            id: "missing".to_string(),
            provider_id: "whisper".to_string(),
            name: "Missing".to_string(),
            description: String::new(),
            size_mb: 1,
            is_downloaded: false,
            is_active: false,
            is_available_in_registry: true,
            languages: Vec::new(),
            url: "https://example.com/missing.bin".to_string(),
            recommended_hardware: None,
            category: None,
            sha256: None,
            group_id: None,
            streaming: false,
        }];
        let mut tui = State::new(entries.clone());

        tui.confirm_delete();
        assert!(matches!(tui.mode, Mode::Browse));

        entries[0].is_downloaded = true;
        let mut tui = State::new(entries);
        tui.confirm_delete();
        assert!(matches!(
            tui.mode,
            Mode::ConfirmDelete { ref entry, .. } if entry.id == "missing"
        ));
    }

    fn entry(id: &str) -> ModelEntry {
        ModelEntry {
            id: id.to_string(),
            provider_id: "whisper".to_string(),
            name: id.to_string(),
            description: String::new(),
            size_mb: 1,
            is_downloaded: true,
            is_active: false,
            is_available_in_registry: true,
            languages: Vec::new(),
            url: String::new(),
            recommended_hardware: None,
            category: None,
            sha256: None,
            group_id: None,
            streaming: false,
        }
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(code.into())
    }

    /// Entries `local-a`, `local-b` and `cloud`, with `active` selected.
    fn daemon_state(active: &str, daemon: DaemonStatus) -> State {
        let mut cloud = entry("cloud");
        cloud.provider_id = "openai".to_string();
        let mut entries = vec![entry("local-a"), entry("local-b"), cloud];
        for entry in &mut entries {
            entry.is_active = entry.id == active;
        }
        let mut state = State::new(entries);
        state.daemon = daemon;
        state
    }

    fn daemon_on(model_id: &str) -> DaemonStatus {
        DaemonStatus::On {
            model_id: model_id.to_string(),
            backend: Some("CUDA0".to_string()),
        }
    }

    /// The daemon is turned on once and then follows the selected local model,
    /// so users never re-enable it after switching models.
    #[test]
    fn running_daemon_follows_local_selection_but_keeps_its_model_for_cloud() {
        assert_eq!(
            daemon_state("local-b", daemon_on("local-a")).daemon_follow_target(),
            Some("local-b".to_string())
        );
        assert_eq!(
            daemon_state("local-a", daemon_on("local-a")).daemon_follow_target(),
            None
        );
        // Keeping the local model loaded makes switching back to it instant.
        assert_eq!(
            daemon_state("cloud", daemon_on("local-a")).daemon_follow_target(),
            None
        );
        // A stopped daemon stays stopped; selecting a model never starts one.
        assert_eq!(
            daemon_state("local-b", DaemonStatus::Off).daemon_follow_target(),
            None
        );
    }

    #[test]
    fn daemon_key_starts_the_selected_local_model_or_stops_the_daemon() {
        assert_eq!(
            daemon_state("local-b", DaemonStatus::Off).daemon_toggle(),
            DaemonToggle::Start("local-b".to_string())
        );
        assert_eq!(
            daemon_state("cloud", daemon_on("local-a")).daemon_toggle(),
            DaemonToggle::Stop
        );
        // The daemon only hosts local models.
        assert_eq!(
            daemon_state("cloud", DaemonStatus::Off).daemon_toggle(),
            DaemonToggle::NoLocalModel
        );
        // A second press while loading must not spawn a second daemon.
        assert_eq!(
            daemon_state("local-a", DaemonStatus::Starting).daemon_toggle(),
            DaemonToggle::Busy
        );
    }

    /// The footer is where users check that the daemon runs on the GPU, and
    /// the status comes first so a narrow terminal cuts key hints, not it.
    #[test]
    fn browse_footer_leads_with_daemon_model_and_backend() {
        let state = daemon_state("cloud", daemon_on("local-a"));
        assert!(
            footer(&state).starts_with("daemon on · local-a · CUDA0 │ "),
            "{}",
            footer(&state)
        );
        let state = daemon_state("local-a", DaemonStatus::Off);
        assert!(footer(&state).starts_with("daemon off │ "));
    }

    fn downloading() -> Mode {
        Mode::Downloading(DownloadState {
            model_id: "base".to_string(),
            provider_id: "whisper".to_string(),
            downloaded_bytes: 0,
            total_bytes: 0,
            progress: 0.0,
            speed_mbps: 0.0,
            status: String::new(),
            is_custom: false,
        })
    }

    /// What `run` makes of a key press, short of performing it.
    enum Handled {
        Msg(Msg),
        Leave,
        Nothing,
    }

    /// Route a key as `run` does: dialog keys, then components, then shortcuts.
    fn press(state: &State, code: KeyCode) -> Handled {
        let event = key(code);
        if let Some(msg) = dialog_shortcut(&state.mode, &event) {
            return Handled::Msg(msg);
        }
        let mut ratcn = runtime();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| {
                session::render(
                    frame,
                    &mut ratcn,
                    state,
                    &ratcn::Theme::default_dark(),
                    Chrome {
                        title: None,
                        footer: "",
                        toasts: None,
                    },
                    |ctx, body| declare(ctx, body, state),
                )
            })
            .unwrap();
        match ratcn.handle_event(event.clone(), state) {
            ratcn::runtime::EventResult::Emit(msg) => Handled::Msg(msg),
            ratcn::runtime::EventResult::Consumed => Handled::Nothing,
            ratcn::runtime::EventResult::Ignored
                if matches!(state.mode, Mode::Browse) && session::is_cancel(&event) =>
            {
                Handled::Leave
            }
            ratcn::runtime::EventResult::Ignored => {
                shortcut(&state.mode, &event).map_or(Handled::Nothing, Handled::Msg)
            }
        }
    }

    /// Every key a footer advertises does what it says, and every footer item
    /// is covered here, so the footer and the handlers cannot drift apart.
    #[test]
    fn footer_keys_are_handled_in_every_mode() {
        use KeyCode::{Char, Delete, Down, Enter, Esc, Left, Right, Tab, Up};
        type Case = (&'static str, &'static [KeyCode], fn(&Handled) -> bool);
        let accept: fn(&Handled) -> bool = |h| matches!(h, Handled::Msg(Msg::Accept));
        let dismiss: fn(&Handled) -> bool = |h| matches!(h, Handled::Msg(Msg::Dismiss));
        let modes: Vec<(Mode, Vec<Case>)> = vec![
            (
                Mode::Browse,
                vec![
                    ("↑↓", &[Up, Down], |h| {
                        matches!(h, Handled::Msg(Msg::Select(_)))
                    }),
                    ("←→", &[Left, Right], |h| {
                        matches!(h, Handled::Msg(Msg::PrevTab | Msg::NextTab))
                    }),
                    ("↵", &[Enter], |h| {
                        matches!(h, Handled::Msg(Msg::Activate(_)))
                    }),
                    ("s", &[Char('s')], |h| {
                        matches!(h, Handled::Msg(Msg::ToggleDaemon))
                    }),
                    ("x/del", &[Char('x'), Delete], |h| {
                        matches!(h, Handled::Msg(Msg::Delete))
                    }),
                    ("i", &[Char('i')], |h| matches!(h, Handled::Msg(Msg::Info))),
                    ("c", &[Char('c')], |h| {
                        matches!(h, Handled::Msg(Msg::Custom))
                    }),
                    ("esc/q", &[Esc, Char('q')], |h| matches!(h, Handled::Leave)),
                ],
            ),
            (
                Mode::Info { entry: entry("b") },
                vec![("esc/q", &[Esc, Char('q')], dismiss)],
            ),
            (
                Mode::CustomUrl,
                vec![("↵", &[Enter], accept), ("esc", &[Esc], dismiss)],
            ),
            (
                Mode::CustomDetails {
                    resolved_entry: entry("b").registry_entry(),
                },
                vec![
                    ("↵", &[Enter], accept),
                    ("tab", &[Tab], |h| matches!(h, Handled::Msg(Msg::Focus(_)))),
                    ("esc", &[Esc], dismiss),
                ],
            ),
            (
                Mode::ConfirmDownload { entry: entry("b") },
                vec![
                    ("y/↵", &[Char('y'), Enter], accept),
                    ("n/esc", &[Char('n'), Esc], dismiss),
                ],
            ),
            (
                Mode::ConfirmDelete { entry: entry("b") },
                vec![
                    ("y/↵", &[Char('y'), Enter], accept),
                    ("n/esc", &[Char('n'), Esc], dismiss),
                ],
            ),
            (
                Mode::ConfirmStartDaemon { entry: entry("b") },
                vec![
                    ("y/↵", &[Char('y'), Enter], accept),
                    ("n/esc", &[Char('n'), Esc], dismiss),
                ],
            ),
            (downloading(), vec![("esc", &[Esc], dismiss)]),
            (
                Mode::Error {
                    message: "failed".to_string(),
                },
                vec![("↵/esc", &[Enter, Esc], accept_or_dismiss)],
            ),
        ];
        for (mode, cases) in modes {
            let advertised: Vec<_> = footer_keys(&mode)
                .split(", ")
                .map(|item| item.split(' ').next().unwrap())
                .collect();
            let tested: Vec<_> = cases.iter().map(|(label, _, _)| *label).collect();
            assert_eq!(advertised, tested, "footer of {mode:?}");

            let mut state = State::new(vec![entry("a"), entry("b"), entry("c")]);
            state.selected = Some(1);
            state.set_mode(mode.clone());
            for (label, codes, expected) in cases {
                for code in codes {
                    assert!(
                        expected(&press(&state, *code)),
                        "{label} ({code:?}) in {mode:?}"
                    );
                }
            }
        }
    }

    fn accept_or_dismiss(handled: &Handled) -> bool {
        matches!(handled, Handled::Msg(Msg::Accept | Msg::Dismiss))
    }

    /// A failed delete must show its error in place of the confirmation, at
    /// the default position, and returning to the list must close any dialog.
    #[test]
    fn set_mode_swaps_and_closes_the_modal() {
        let mut state = State::new(vec![entry("a")]);
        state.set_mode(Mode::ConfirmDelete { entry: entry("a") });
        state.dialog_offset = CellOffset { x: 3, y: 2 };

        state.set_mode(Mode::Error {
            message: "failed".to_string(),
        });
        assert_eq!(state.modals.top().map(|id| id.as_str()), Some("error"));
        assert_eq!(state.dialog_offset, CellOffset::default());

        state.set_mode(Mode::Browse);
        assert_eq!(state.modals.top(), None);
    }

    /// Progress ticks re-set the same mode; they must not snap a dragged dialog back.
    #[test]
    fn set_mode_with_the_same_modal_keeps_the_dragged_dialog_offset() {
        let mut state = State::new(vec![entry("a")]);
        state.set_mode(downloading());
        state.dialog_offset = CellOffset { x: 3, y: 2 };

        state.set_mode(downloading());
        assert_eq!(state.modals.top().map(|id| id.as_str()), Some("progress"));
        assert_eq!(state.dialog_offset, CellOffset { x: 3, y: 2 });
    }

    /// The ID becomes a file path, so unsafe or taken IDs and missing names are refused.
    #[test]
    fn custom_model_error_refuses_unsafe_taken_or_unnamed_models() {
        let entries = vec![ModelEntry {
            name: "Base".to_string(),
            ..entry("base")
        }];
        assert!(custom_model_error(&entries, "a/b", "Evil").is_some());
        assert!(custom_model_error(&entries, "base", "Other").is_some());
        assert!(custom_model_error(&entries, "mine", "").is_some());
        assert_eq!(custom_model_error(&entries, "mine", "Mine"), None);
    }

    #[test]
    fn unified_model_entries_include_only_authenticated_cloud_providers() {
        let config = crate::config::OsttConfig::default();
        let entries = build_model_entries(
            &config,
            &["openai".to_string(), "local".to_string()],
            &LocalModelState::default(),
            &[],
            None,
        );

        assert!(entries.iter().any(|entry| entry.provider_id == "openai"));
        assert!(entries.iter().all(|entry| entry.provider_id != "local"));
    }

    #[test]
    fn unified_model_entries_mark_only_selected_provider_model_active() {
        let selected = crate::config::SelectedModel {
            provider_id: "openai".to_string(),
            model_id: "whisper-1".to_string(),
        };
        let config = crate::config::OsttConfig::default();

        let entries = build_model_entries(
            &config,
            &["openai".to_string(), "groq".to_string()],
            &LocalModelState::default(),
            &[],
            Some(&selected),
        );

        let active_entries: Vec<_> = entries.iter().filter(|entry| entry.is_active).collect();
        assert_eq!(active_entries.len(), 1);
        assert_eq!(active_entries[0].provider_id, "openai");
        assert_eq!(active_entries[0].id, selected.model_id);
    }

    #[test]
    fn unified_model_entries_include_configured_profiles_first() {
        let mut config = crate::config::OsttConfig::default();
        let mut http_profile = crate::config::ProviderModelConfig::default();
        http_profile.settings.display_name = Some("Speaches".to_string());
        http_profile.settings.endpoint =
            Some("http://localhost:8000/v1/audio/transcriptions".to_string());
        config
            .provider_configs
            .entry("http".to_string())
            .or_default()
            .models
            .insert("speaches".to_string(), http_profile);
        let selected = crate::config::SelectedModel {
            provider_id: "http".to_string(),
            model_id: "speaches".to_string(),
        };

        let entries = build_model_entries(
            &config,
            &[],
            &LocalModelState::default(),
            &[],
            Some(&selected),
        );

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].group_id.as_deref(), Some("Custom models"));
        assert_eq!(entries[0].provider_id, "http");
        assert_eq!(entries[0].id, "speaches");
        assert!(entries[0].is_active);
    }

    #[test]
    fn selection_save_helpers_persist_provider_aware_state() {
        use crate::config;
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};

        let _guard = crate::transcription::local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous_home = std::env::var_os("HOME");
        let previous_xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("ostt-model-test-{unique}"));
        fs::create_dir_all(&dir).expect("create temp dir");
        std::env::set_var("HOME", &dir);
        std::env::set_var("XDG_CONFIG_HOME", dir.join(".config"));
        crate::transcription::local_models::set_test_models_dir(Some(dir.join("models")));

        config::save_selected_model("openai", "whisper-1").expect("save cloud selection");
        let config = config::OsttConfig::load().expect("load config");
        assert_eq!(config.transcription.provider.as_deref(), Some("openai"));
        assert_eq!(config.transcription.model.as_deref(), Some("whisper-1"));
        let selected = config::get_selected_model_entry()
            .expect("load selection")
            .expect("selected cloud model");
        assert_eq!(selected.provider_id, "openai");
        assert_eq!(selected.model_id, "whisper-1");

        crate::transcription::local_models::set_test_models_dir(None);
        if let Some(previous_home) = previous_home {
            std::env::set_var("HOME", previous_home);
        } else {
            std::env::remove_var("HOME");
        }
        if let Some(previous_xdg_config_home) = previous_xdg_config_home {
            std::env::set_var("XDG_CONFIG_HOME", previous_xdg_config_home);
        } else {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clicking_tab_or_pressing_tab_keeps_models_list_focused_for_enter_and_navigation() {
        use ratcn::runtime::{Modifiers, MouseButton, MouseEvent, MouseKind};

        let local_a = entry("whisper-a");
        let local_b = entry("whisper-b");
        let mut streaming_a = entry("nemotron");
        streaming_a.provider_id = "parakeet".to_string();
        streaming_a.streaming = true;
        let mut streaming_b = entry("moonshine-tiny");
        streaming_b.provider_id = "moonshine".to_string();
        streaming_b.streaming = true;

        let mut state = State::new(vec![local_a, local_b, streaming_a, streaming_b]);
        let mut ratcn = runtime();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();

        let render_and_dispatch =
            |state: &mut State,
             ratcn: &mut Ratcn<State, Msg>,
             terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
             event: Event|
             -> Option<Msg> {
                terminal
                    .draw(|frame| {
                        session::render(
                            frame,
                            ratcn,
                            state,
                            &ratcn::Theme::default_dark(),
                            Chrome {
                                title: None,
                                footer: "",
                                toasts: None,
                            },
                            |ctx, body| declare(ctx, body, state),
                        )
                    })
                    .unwrap();
                match ratcn.handle_event(event.clone(), state) {
                    ratcn::runtime::EventResult::Emit(msg) => Some(msg),
                    ratcn::runtime::EventResult::Ignored => shortcut(&state.mode, &event),
                    ratcn::runtime::EventResult::Consumed => None,
                }
            };

        // 1. Pressing Tab in Mode::Browse must not strand focus on "tabs".
        if let Some(Msg::Focus(focus)) =
            render_and_dispatch(&mut state, &mut ratcn, &mut terminal, key(KeyCode::Tab))
        {
            state.apply_focus(focus);
        }
        assert!(state.focus.contains_path(["models"]));
        assert!(matches!(
            render_and_dispatch(&mut state, &mut ratcn, &mut terminal, key(KeyCode::Enter)),
            Some(Msg::Activate(0))
        ));

        // 2. Clicking the "Local Streaming" tab (find its cell in the rendered buffer).
        let buf = terminal.backend().buffer();
        let mut streaming_pos = None;
        for y in 0..buf.area.height {
            let row_text: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            if let Some(col) = row_text.find("Local Streaming") {
                streaming_pos = Some((col as u16 + 1, y));
                break;
            }
        }
        let (x, y) = streaming_pos.expect("Local Streaming tab rendered");
        let down = Event::Mouse(MouseEvent {
            kind: MouseKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: Modifiers::NONE,
        });
        if let Some(Msg::Focus(focus)) =
            render_and_dispatch(&mut state, &mut ratcn, &mut terminal, down)
        {
            state.apply_focus(focus);
        }
        let click = Event::Mouse(MouseEvent {
            kind: MouseKind::Up(MouseButton::Left),
            column: x,
            row: y,
            modifiers: Modifiers::NONE,
        });
        if let Some(Msg::SwitchTab(tab)) =
            render_and_dispatch(&mut state, &mut ratcn, &mut terminal, click)
        {
            state.switch_tab(tab);
        }
        assert_eq!(state.tab, ModelTab::LocalStreaming);
        assert!(state.focus.contains_path(["models"]));

        // Enter immediately activates the selected streaming model, and Down moves to the next one.
        assert!(matches!(
            render_and_dispatch(&mut state, &mut ratcn, &mut terminal, key(KeyCode::Enter)),
            Some(Msg::Activate(2))
        ));
        assert!(matches!(
            render_and_dispatch(&mut state, &mut ratcn, &mut terminal, key(KeyCode::Down)),
            Some(Msg::Select(3))
        ));

        // 3. Switching to the empty Cloud tab and back to Local Streaming restores list focus.
        state.switch_tab(ModelTab::Cloud);
        assert_eq!(state.selected, None);
        assert!(matches!(
            render_and_dispatch(&mut state, &mut ratcn, &mut terminal, key(KeyCode::Left)),
            Some(Msg::PrevTab | Msg::SwitchTab(ModelTab::LocalStreaming))
        ));
        state.switch_tab(ModelTab::LocalStreaming);
        assert!(state.focus.contains_path(["models"]));
    }

    #[test]
    fn custom_model_error_allows_reusing_cloud_or_external_profile_ids() {
        let mut cloud = entry("whisper-1");
        cloud.provider_id = "openai".to_string();
        let mut cmd = entry("my-script");
        cmd.provider_id = "command".to_string();
        let local = entry("base");

        let entries = vec![cloud, cmd, local];
        assert_eq!(
            custom_model_error(&entries, "whisper-1", "My Whisper"),
            None
        );
        assert_eq!(custom_model_error(&entries, "my-script", "My Local"), None);
        assert!(custom_model_error(&entries, "base", "Duplicate Local").is_some());
    }

    #[test]
    fn refresh_preserves_selections_across_all_tabs() {
        with_isolated_models_dir(|models_dir| {
            let config_dir = models_dir.parent().unwrap().join(".config/ostt");
            fs::create_dir_all(&config_dir).expect("create config dir");
            fs::write(
                config_dir.join("ostt.toml"),
                "[audio]\ndevice = \"default\"\n",
            )
            .expect("write ostt.toml");

            let mut local_a = registry_entry("local-a");
            local_a.group_id = Some("ggerganov".to_string());
            let mut local_b = registry_entry("local-b");
            local_b.group_id = Some("ggerganov".to_string());
            let mut stream_a = registry_entry("stream-a");
            stream_a.provider_id = "parakeet".to_string();
            stream_a.streaming = true;
            let registry = vec![local_a, local_b, stream_a];

            let entries = build_local_model_entries(&registry, None);
            let mut state = State::new(entries);
            assert_eq!(state.tab, ModelTab::Local);
            // Move selection in Local to local-b (index 1), then switch to LocalStreaming.
            state.selected = Some(1);
            state.tab_selections[ModelTab::Local.index()] = Some(1);
            state.switch_tab(ModelTab::LocalStreaming);
            assert_eq!(
                state.selected_entry().map(|e| e.id.as_str()),
                Some("stream-a")
            );

            state
                .refresh(&LocalModelState::default(), &registry)
                .expect("refresh");
            assert_eq!(state.tab, ModelTab::LocalStreaming);
            assert_eq!(
                state.selected_entry().map(|e| e.id.as_str()),
                Some("stream-a")
            );
            state.switch_tab(ModelTab::Local);
            assert_eq!(
                state.selected_entry().map(|e| e.id.as_str()),
                Some("local-b")
            );
        });
    }
}
