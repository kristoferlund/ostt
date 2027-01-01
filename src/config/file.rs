//! Configuration file management for ostt.
//!
//! This module handles loading and saving application configuration from TOML files.
//! Configuration is stored in the user's config directory.

use indexmap::IndexMap;

use super::agents::{AgentError, UserAgents};
use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::transcription::{api, model};

/// Visualization type for recording display.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum VisualizationType {
    /// Time-domain waveform showing amplitude over time
    Waveform,
    /// Frequency spectrum showing energy distribution across frequencies
    #[default]
    Spectrum,
}

impl std::fmt::Display for VisualizationType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Waveform => write!(f, "waveform"),
            Self::Spectrum => write!(f, "spectrum"),
        }
    }
}

/// Audio recording and processing configuration.
#[derive(Debug, Serialize, Deserialize)]
pub struct AudioConfig {
    /// Audio device to use. Options:
    /// - "default" for system default device
    /// - numeric index (0, 1, 2, etc.) from `ostt config list-devices`
    /// - device name from `ostt config list-devices`
    #[serde(default = "default_device")]
    pub device: String,
    /// Peak volume threshold for visual indicator (0-100, percentage of reference level).
    /// Only used with a fixed reference level; in "auto" mode the red indicator
    /// means actual clipping.
    #[serde(default = "default_peak_volume_threshold")]
    pub peak_volume_threshold: u8,
    /// Reference level for 100% meter display: "auto" (adapt to the observed
    /// speech level, default) or a fixed dBFS value (typical: -20 to -6)
    #[serde(default = "default_reference_level_db")]
    pub reference_level_db: ReferenceLevel,
    /// Output audio format string: "codec [ffmpeg_options]" (e.g., "libopus -b:a 24k -ar 16000").
    /// See [`crate::audio::output_format`] for what OSTT encodes without ffmpeg.
    #[serde(default = "default_output_format")]
    pub output_format: String,
    /// Visualization type: "spectrum" (frequency-based) or "waveform" (time-based amplitude)
    #[serde(default)]
    pub visualization: VisualizationType,
}

fn default_device() -> String {
    "default".to_string()
}

fn default_output_format() -> String {
    crate::audio::output_format::DEFAULT_OUTPUT_FORMAT.to_string()
}

const LOCAL_TRANSCRIPTION_OUTPUT_FORMAT: &str = "pcm_s16le -ar 16000";

pub fn is_local_transcription_audio_compatible(audio: &AudioConfig) -> bool {
    audio.output_format == LOCAL_TRANSCRIPTION_OUTPUT_FORMAT
}

fn default_peak_volume_threshold() -> u8 {
    90
}

fn default_reference_level_db() -> ReferenceLevel {
    ReferenceLevel::Auto
}

/// Reference level for the volume meter: adaptive or a fixed dBFS value.
///
/// Serialized as the string `"auto"` or a plain integer, so existing configs
/// with `reference_level_db = -20` keep working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceLevel {
    /// Adapt the meter scale to the observed speech level (default)
    Auto,
    /// Fixed reference in dBFS
    Db(i8),
}

impl Serialize for ReferenceLevel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ReferenceLevel::Auto => serializer.serialize_str("auto"),
            ReferenceLevel::Db(v) => serializer.serialize_i8(*v),
        }
    }
}

impl<'de> Deserialize<'de> for ReferenceLevel {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Db(i8),
            Text(String),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Db(v) => Ok(ReferenceLevel::Db(v)),
            Raw::Text(s) if s.eq_ignore_ascii_case("auto") => Ok(ReferenceLevel::Auto),
            Raw::Text(s) => Err(serde::de::Error::custom(format!(
                "invalid reference_level_db '{s}': expected \"auto\" or a dBFS number"
            ))),
        }
    }
}

impl std::fmt::Display for ReferenceLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReferenceLevel::Auto => write!(f, "auto"),
            ReferenceLevel::Db(v) => write!(f, "{v} dBFS"),
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ModelOptionValue {
    Bool(bool),
    Integer(i64),
    Number(f64),
    String(String),
    StringList(Vec<String>),
}

pub type ParamsConfig = IndexMap<String, ModelOptionValue>;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderModelConfig {
    #[serde(flatten)]
    pub settings: ProviderSettings,
    #[serde(default)]
    pub params: ParamsConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderConfig {
    #[serde(flatten)]
    pub settings: ProviderSettings,
    #[serde(default)]
    pub params: ParamsConfig,
    #[serde(default)]
    pub models: IndexMap<String, ProviderModelConfig>,
}

pub type ProviderConfigs = IndexMap<String, ProviderConfig>;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TextConfig {
    #[serde(default)]
    pub replace: IndexMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PasteConfig {
    pub paste_key: String,
    pub restore_clipboard: bool,
    pub restore_delay_ms: u64,
    pub post_popup_delay_ms: u64,
}

impl Default for PasteConfig {
    fn default() -> Self {
        Self {
            paste_key: default_paste_key(),
            restore_clipboard: true,
            restore_delay_ms: 750,
            post_popup_delay_ms: 1000,
        }
    }
}

fn default_paste_key() -> String {
    if cfg!(target_os = "macos") {
        "cmd+v".to_string()
    } else if is_omarchy() {
        "shift+insert".to_string()
    } else {
        "ctrl+v".to_string()
    }
}

fn is_omarchy() -> bool {
    std::env::var_os("HOME")
        .is_some_and(|home| PathBuf::from(home).join(".local/share/omarchy").exists())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    pub paste: PasteConfig,
}

/// Popup window configuration for the `launch` subcommand.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PopupConfig {
    /// Terminal emulator to use. If not set, auto-detects from available terminals.
    /// Preferred: "ghostty", "kitty", "alacritty"
    /// Fallbacks: "foot", "konsole", "gnome-terminal", "xfce4-terminal"
    #[serde(default)]
    pub terminal: Option<String>,
    /// Window x position in pixels
    #[serde(default = "default_popup_x")]
    pub x: u32,
    /// Window y position in pixels
    #[serde(default = "default_popup_y")]
    pub y: u32,
    /// Window width in terminal columns
    #[serde(default = "default_popup_width")]
    pub width: u32,
    /// Window height in terminal rows
    #[serde(default = "default_popup_height")]
    pub height: u32,
    /// Font size
    #[serde(default = "default_popup_font_size")]
    pub font_size: u32,
    /// Hide window decorations (titlebar, borders)
    #[serde(default = "default_true")]
    pub borderless: bool,
}

fn default_popup_x() -> u32 {
    630
}
fn default_popup_y() -> u32 {
    790
}
fn default_popup_width() -> u32 {
    90
}
fn default_popup_height() -> u32 {
    15
}
fn default_popup_font_size() -> u32 {
    6
}

impl Default for PopupConfig {
    fn default() -> Self {
        Self {
            terminal: None,
            x: default_popup_x(),
            y: default_popup_y(),
            width: default_popup_width(),
            height: default_popup_height(),
            font_size: default_popup_font_size(),
            borderless: true,
        }
    }
}

/// The role of an input message sent to an LLM.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputRole {
    System,
    User,
}

/// A special source that provides dynamic content at runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InputSource {
    /// The transcribed text from the recording
    Transcription,
    /// The user's configured keyword list
    Keywords,
}

/// The content source for an action input message.
///
/// Uses `#[serde(untagged)]` so that TOML input entries are disambiguated by
/// field name alone — the user writes `source = "transcription"`, `file = "~/prompt.txt"`,
/// or `content = "literal text"` and serde matches the correct variant.
///
/// Variant order defines precedence: if a user specifies multiple fields on the
/// same input (e.g. both `source` and `content`), serde picks the first matching
/// variant silently. Precedence: `source` > `file` > `content`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputContent {
    /// Dynamic source: transcription or keywords
    Source { source: InputSource },
    /// Path to a file whose contents become the message content
    File { file: String },
    /// Literal text content
    Literal { content: String },
}

/// A single input entry for an AI action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionInput {
    /// Message role: "system" or "user" — enforced by `InputRole` enum.
    pub role: InputRole,
    /// The content source — exactly one of: literal content, a special source, or a file path.
    /// Enforced at the type level via `InputContent` enum.
    #[serde(flatten)]
    pub input_content: InputContent,
}

/// Type-specific fields for a processing action.
///
/// Uses `#[serde(tag = "type")]` so the TOML `type` field drives which variant
/// serde expects. Required fields for each variant are enforced at deserialization
/// time — no runtime validation needed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ActionDetails {
    /// A bash command that receives transcription via stdin
    Bash {
        /// Shell command to execute
        command: String,
    },
    /// An AI chat completion action
    Ai {
        /// Id of the agent to run: a built-in one (see `agents.toml`) or one
        /// from `[process.agents]`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        /// Provider/model string (e.g. "openai/gpt-4o")
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Input messages for the LLM
        inputs: Vec<ActionInput>,
        /// Override the program path (e.g., "/usr/local/bin/claude" instead of "claude").
        /// Defaults to the program in the agent's command.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_binary: Option<String>,
        /// Extra CLI arguments appended after the required ones.
        /// Allows pro users to pass additional flags without modifying OSTT.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_args: Option<Vec<String>>,
        /// How long the agent may take, in seconds (default 300).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
}

/// A single processing action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessAction {
    /// Unique identifier for this action (used in CLI: `-p clean`)
    pub id: String,
    /// Human-readable display name (shown in action picker)
    pub name: String,
    /// Optional one-line explanation of what the action does, shown under
    /// its name in the action picker and in `ostt process list --format json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Action type and its type-specific configuration.
    /// The TOML `type` field ("bash" or "ai") determines which fields are required.
    #[serde(flatten)]
    pub details: ActionDetails,
}

/// Top-level process configuration.
#[derive(Debug, Clone, Default)]
pub struct ProcessConfig {
    /// Default agent for AI actions that omit `tool`.
    pub default_tool: Option<String>,
    /// Default model for AI actions that omit `model`.
    pub default_model: Option<String>,
    /// List of configured processing actions
    pub actions: Vec<ProcessAction>,
    /// The user's own agents from `[process.agents]`, which add to or replace
    /// the built-in ones.
    pub agents: UserAgents,
}

#[derive(Serialize, Deserialize)]
struct ProcessActionConfig {
    /// Human-readable display name (shown in action picker)
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    /// Action type and its type-specific configuration.
    #[serde(flatten)]
    details: ActionDetails,
}

#[derive(Serialize)]
struct ProcessActionConfigRef<'a> {
    /// Human-readable display name (shown in action picker)
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    /// Action type and its type-specific configuration.
    #[serde(flatten)]
    details: &'a ActionDetails,
}

impl<'de> Deserialize<'de> for ProcessConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawProcessConfig {
            #[serde(default)]
            default_tool: Option<String>,
            #[serde(default)]
            default_model: Option<String>,
            #[serde(default)]
            actions: IndexMap<String, toml::Value>,
            #[serde(default)]
            agents: Option<toml::Value>,
        }

        let raw = RawProcessConfig::deserialize(deserializer)?;
        let agents = match raw.agents {
            None => UserAgents::default(),
            Some(toml::Value::Table(table)) => {
                super::agents::parse_user_agents(table.into_iter().collect())
            }
            Some(_) => {
                tracing::warn!("Ignoring [process] agents: it must be a table of agents");
                UserAgents::default()
            }
        };
        let mut parsed = Vec::with_capacity(raw.actions.len());
        for (id, value) in raw.actions {
            // An action type this OSTT version does not know (for example one
            // from a newer release) is skipped so the rest of the config loads.
            let action_type = value.get("type").and_then(toml::Value::as_str);
            if !matches!(action_type, Some("bash" | "ai")) {
                tracing::warn!(
                    "Ignoring process action '{id}': unknown type {}. Expected \"bash\" or \"ai\".",
                    action_type.map_or("(missing)".to_string(), |t| format!("\"{t}\""))
                );
                continue;
            }
            let action: ProcessActionConfig = value
                .try_into()
                .map_err(|e| serde::de::Error::custom(format!("process action '{id}': {e}")))?;
            parsed.push((id, action));
        }
        let actions = parsed
            .into_iter()
            .map(|(id, action)| {
                let mut details = action.details;
                if let ActionDetails::Ai { tool, model, .. } = &mut details {
                    if tool.is_none() {
                        *tool = raw.default_tool.clone();
                    }
                    if model.is_none() {
                        *model = raw.default_model.clone();
                    }
                    if let Some(agent_id) = tool.as_deref() {
                        if let Err(AgentError::Unknown(_)) = agents.resolve(agent_id) {
                            tracing::warn!("Process action '{id}' uses unknown agent '{agent_id}'");
                        }
                    }
                }

                ProcessAction {
                    id,
                    name: action.name,
                    description: action.description,
                    details,
                }
            })
            .collect();

        Ok(Self {
            default_tool: raw.default_tool,
            default_model: raw.default_model,
            actions,
            agents,
        })
    }
}

// Agents are not written: ostt writes a whole config only when it creates a
// new one, and edits an existing one in place.
impl Serialize for ProcessConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        #[derive(Serialize)]
        struct RawProcessConfig<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            default_tool: &'a Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            default_model: &'a Option<String>,
            actions: IndexMap<String, ProcessActionConfigRef<'a>>,
        }

        let actions = self
            .actions
            .iter()
            .map(|action| {
                (
                    action.id.clone(),
                    ProcessActionConfigRef {
                        name: action.name.as_str(),
                        description: action.description.as_deref(),
                        details: &action.details,
                    },
                )
            })
            .collect();

        RawProcessConfig {
            default_tool: &self.default_tool,
            default_model: &self.default_model,
            actions,
        }
        .serialize(serializer)
    }
}

/// Adds the action `id` to `ostt.toml`, or with `replace` changes the one that
/// is there. `definition` holds the keys of its table, as TOML or JSON.
///
/// The config is written only if it loads with the action in it.
pub fn add_process_action(id: &str, definition: &str, replace: bool) -> anyhow::Result<()> {
    check_new_action_id(id)?;
    let table = parse_action_definition(definition)?;
    super::edit::edit_config_file(|doc| {
        super::edit::set_process_action(doc, id, table, replace)?;
        let config: OsttConfig = toml::from_str(&doc.to_string())?;
        let action = config
            .process
            .get_action(id)
            .with_context(|| format!("Process action '{id}' could not be added"))?;
        action.validate().map_err(|err| anyhow::anyhow!("{err}"))?;
        if let ActionDetails::Ai {
            tool: Some(tool), ..
        } = &action.details
        {
            config.process.agents.resolve(tool)?;
        }
        Ok(())
    })
}

/// The action `id` as JSON, which [`add_process_action`] reads. It comes from
/// the file, as a loaded action has the defaults of `[process]` filled in.
pub fn show_process_action(id: &str) -> anyhow::Result<Option<String>> {
    let config: toml::Table = fs::read_to_string(get_config_path()?)?.parse()?;
    let Some(action) = config
        .get("process")
        .and_then(|process| process.get("actions"))
        .and_then(|actions| actions.get(id))
    else {
        return Ok(None);
    };
    let action: ProcessActionConfig = action
        .clone()
        .try_into()
        .with_context(|| format!("Process action '{id}' is not valid"))?;
    Ok(Some(serde_json::to_string_pretty(&action)?))
}

/// `ostt process <ID>` must run the action, not mean something else.
fn check_new_action_id(id: &str) -> anyhow::Result<()> {
    let plain = id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'));
    if !plain || !id.starts_with(|ch: char| ch.is_ascii_alphanumeric()) {
        anyhow::bail!("'{id}' is not a valid action ID: use letters, digits, '-' and '_'.");
    }
    if id.chars().all(|ch| ch.is_ascii_digit()) {
        anyhow::bail!("'{id}' is not a valid action ID: a number means a history entry.");
    }
    if matches!(id, "list" | "add" | "show" | "help") {
        anyhow::bail!("'{id}' is not a valid action ID: it is a command of 'ostt process'.");
    }
    Ok(())
}

/// The definition as it goes in the config, with its keys in a fixed order.
fn parse_action_definition(definition: &str) -> anyhow::Result<toml_edit::Table> {
    let given: toml::Table = if definition.trim_start().starts_with('{') {
        serde_json::from_str(definition).context("The action is not valid JSON")?
    } else {
        definition.parse().context("The action is not valid TOML")?
    };
    let action: ProcessActionConfig = toml::Value::Table(given.clone())
        .try_into()
        .map_err(|err| anyhow::anyhow!("The action is not valid: {err}"))?;
    let text = toml::to_string_pretty(&action)?;
    // Serde ignores keys it does not know, such as a misspelled one.
    let understood: toml::Table = text.parse()?;
    if let Some((key, _)) = given
        .iter()
        .find(|(key, value)| understood.get(*key) != Some(*value))
    {
        if understood.contains_key(key) {
            anyhow::bail!("The action is not valid: OSTT does not know everything in '{key}'.");
        }
        anyhow::bail!("The action is not valid: unknown key '{key}'.");
    }
    Ok(text.parse::<toml_edit::DocumentMut>()?.into_table())
}

impl ProcessAction {
    /// Validates this action's configuration.
    ///
    /// Returns an error if an AI action has an empty `inputs` list.
    pub fn validate(&self) -> Result<(), Box<dyn std::error::Error>> {
        if let ActionDetails::Ai {
            tool,
            model,
            inputs,
            ..
        } = &self.details
        {
            if tool.is_none() {
                return Err(format!(
                    "AI action '{}' must set tool or inherit process.default_tool",
                    self.id
                )
                .into());
            }
            if model.is_none() {
                return Err(format!(
                    "AI action '{}' must set model or inherit process.default_model",
                    self.id
                )
                .into());
            }
            if inputs.is_empty() {
                return Err(format!("AI action '{}' must have at least one input", self.id).into());
            }
        }
        Ok(())
    }
}

impl ProcessConfig {
    /// Finds an action by its `id` field.
    pub fn get_action(&self, id: &str) -> Option<&ProcessAction> {
        self.actions.iter().find(|a| a.id == id)
    }

    /// Whether `--attach` works with the action: a bash action gets the
    /// image's path, an AI action needs an agent that takes images.
    pub fn takes_images(&self, action: &ProcessAction) -> bool {
        match &action.details {
            ActionDetails::Bash { .. } => true,
            ActionDetails::Ai { tool, .. } => tool
                .as_deref()
                .and_then(|tool| self.agents.resolve(tool).ok())
                .is_some_and(|agent| agent.takes_images()),
        }
    }
}

/// Active transcription provider/model selection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TranscriptionSelectionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Terms that improve recognition, highest priority first (`ostt keyword`)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
}

const FIXED_TOP_LEVEL_SECTIONS: &[&str] = &[
    "audio",
    "transcription",
    "text",
    "output",
    "process",
    "popup",
];
const DEPRECATED_TOP_LEVEL_SECTIONS: &[&str] = &["providers", "model_options"];

/// Complete application configuration.
#[derive(Debug)]
pub struct OsttConfig {
    pub audio: AudioConfig,
    pub transcription: TranscriptionSelectionConfig,
    pub provider_configs: ProviderConfigs,
    pub text: TextConfig,
    pub output: OutputConfig,
    pub process: ProcessConfig,
    pub popup: PopupConfig,
}

impl<'de> Deserialize<'de> for OsttConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut table = toml::Table::deserialize(deserializer)?;
        parse_config_table(&mut table).map_err(serde::de::Error::custom)
    }
}

impl OsttConfig {
    /// Loads configuration from the user's config directory.
    ///
    /// # Errors
    /// - If the config directory cannot be determined
    /// - If the config file cannot be read
    /// - If the TOML is malformed
    pub fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let config_path = get_config_path()?;
        let config_content = fs::read_to_string(&config_path)?;
        let config: OsttConfig = toml::from_str(&config_content)?;
        validate_config(&config)?;
        for action in &config.process.actions {
            action.validate()?;
        }
        Ok(config)
    }

    /// Saves configuration to the user's config directory.
    ///
    /// # Errors
    /// - If the config directory cannot be determined or created
    /// - If the file cannot be written
    pub fn save(&self) -> anyhow::Result<()> {
        let config_path = get_config_path()?;
        let config_content = toml::to_string_pretty(&config_to_table(self)?)?;
        crate::app_dirs::write_private_preserving_symlink(&config_path, config_content.as_bytes())?;
        tracing::info!("Configuration saved");
        Ok(())
    }

    /// Returns default configuration values.
    #[allow(dead_code)]
    pub(crate) fn default() -> Self {
        OsttConfig {
            audio: AudioConfig {
                device: "default".to_string(),
                peak_volume_threshold: default_peak_volume_threshold(),
                reference_level_db: default_reference_level_db(),
                output_format: default_output_format(),
                visualization: VisualizationType::default(),
            },
            transcription: TranscriptionSelectionConfig::default(),
            provider_configs: ProviderConfigs::default(),
            text: TextConfig::default(),
            output: OutputConfig::default(),
            process: ProcessConfig::default(),
            popup: PopupConfig::default(),
        }
    }
}

fn parse_config_table(table: &mut toml::Table) -> anyhow::Result<OsttConfig> {
    drop_deprecated_content(table);

    // Written by OSTT before 0.0.30; it never drove a migration.
    table.remove("config_version");
    let audio = take_required_section::<AudioConfig>(table, "audio")?;
    let transcription =
        take_optional_section::<TranscriptionSelectionConfig>(table, "transcription")?;
    let text = take_optional_section::<TextConfig>(table, "text")?;
    let output = take_optional_section::<OutputConfig>(table, "output")?;
    let process = take_optional_section::<ProcessConfig>(table, "process")?;
    let popup = take_optional_section::<PopupConfig>(table, "popup")?;

    let mut provider_configs = ProviderConfigs::new();
    let provider_tables = std::mem::take(table);
    for (provider_id, value) in provider_tables {
        if FIXED_TOP_LEVEL_SECTIONS.contains(&provider_id.as_str()) {
            anyhow::bail!("duplicate top-level section '{provider_id}'");
        }
        if crate::transcription::TranscriptionProvider::from_id(&provider_id).is_none() {
            tracing::warn!(
                "Ignoring unknown top-level config section '{}'. Expected one of: audio, transcription, text, output, process, popup, {}.",
                provider_id,
                crate::transcription::TranscriptionProvider::supported_ids().join(", ")
            );
            continue;
        }
        let toml::Value::Table(provider_table) = value else {
            anyhow::bail!("Provider config '{provider_id}' must be a table");
        };
        provider_configs.insert(
            provider_id.clone(),
            parse_provider_config(&provider_id, provider_table)?,
        );
    }

    let config = OsttConfig {
        audio,
        transcription,
        provider_configs,
        text,
        output,
        process,
        popup,
    };
    validate_config(&config)?;
    Ok(config)
}

/// Removes config content that older OSTT versions used, so an upgrade never
/// stops the config from loading. The file itself is left untouched.
fn drop_deprecated_content(table: &mut toml::Table) {
    for section in DEPRECATED_TOP_LEVEL_SECTIONS {
        if table.remove(*section).is_some() {
            tracing::warn!(
                "Ignoring deprecated config section '[{section}]'. Use top-level provider sections with '.params', for example '[whisper.params]' or '[openai.gpt-4o-transcribe.params]'."
            );
        }
    }

    if let Some(audio) = table.get_mut("audio").and_then(toml::Value::as_table_mut) {
        if audio.remove("sample_rate").is_some() {
            tracing::warn!(
                "Ignoring deprecated config key '[audio].sample_rate'. Use '[audio].output_format' instead, for example output_format = \"libopus -b:a 24k -ar 16000\"."
            );
        }
    }

    if let Some(process) = table.get_mut("process").and_then(toml::Value::as_table_mut) {
        if process.get("actions").is_some_and(toml::Value::is_array) {
            process.remove("actions");
            tracing::warn!(
                "Ignoring deprecated config table '[[process.actions]]'. Use named action tables instead, for example '[process.actions.clean]'."
            );
        }
    }
}

fn take_required_section<T>(table: &mut toml::Table, name: &str) -> anyhow::Result<T>
where
    T: serde::de::DeserializeOwned,
{
    let Some(value) = table.remove(name) else {
        anyhow::bail!("Missing required config section '[{name}]'");
    };
    Ok(value.try_into()?)
}

fn take_optional_section<T>(table: &mut toml::Table, name: &str) -> anyhow::Result<T>
where
    T: serde::de::DeserializeOwned + Default,
{
    match table.remove(name) {
        Some(value) => Ok(value.try_into()?),
        None => Ok(T::default()),
    }
}

fn parse_provider_config(provider_id: &str, table: toml::Table) -> anyhow::Result<ProviderConfig> {
    let mut config = ProviderConfig::default();

    for (key, value) in table {
        if key == "params" {
            config.params = parse_params_table(provider_id, None, value)?;
            continue;
        }

        if is_provider_setting_key(&key) {
            set_provider_setting(&mut config.settings, &key, value)?;
            continue;
        }

        let toml::Value::Table(model_table) = value else {
            tracing::warn!("Ignoring unknown setting '{key}' in provider config '[{provider_id}]'");
            continue;
        };
        // A model OSTT no longer offers must not stop the rest of the config
        // from loading.
        if let Err(error) = validate_model_id(provider_id, &key) {
            tracing::warn!("Ignoring config section '[{provider_id}.{key}]': {error}");
            continue;
        }
        config.models.insert(
            key.clone(),
            parse_provider_model_config(provider_id, &key, model_table)?,
        );
    }

    Ok(config)
}

fn parse_provider_model_config(
    provider_id: &str,
    model_id: &str,
    table: toml::Table,
) -> anyhow::Result<ProviderModelConfig> {
    let mut config = ProviderModelConfig::default();

    for (key, value) in table {
        if key == "params" {
            config.params = parse_params_table(provider_id, Some(model_id), value)?;
            continue;
        }

        if is_provider_setting_key(&key) {
            set_provider_setting(&mut config.settings, &key, value)?;
            continue;
        }

        tracing::warn!(
            "Ignoring unknown setting '{key}' in provider model config '[{provider_id}.{model_id}]'"
        );
    }

    Ok(config)
}

fn parse_params_table(
    provider_id: &str,
    model_id: Option<&str>,
    value: toml::Value,
) -> anyhow::Result<ParamsConfig> {
    let toml::Value::Table(table) = value else {
        anyhow::bail!("Params for provider '{}' must be a table", provider_id);
    };
    let mut params: ParamsConfig = toml::Value::Table(table).try_into()?;
    if let Some(model_id) = model_id {
        drop_unknown_params(provider_id, model_id, &mut params);
        validate_params_for_model(provider_id, model_id, &params)?;
    }
    Ok(params)
}

/// Drops params the model does not support, so a param OSTT stopped accepting
/// never stops the config from loading. Values of supported params are still
/// validated by the caller.
fn drop_unknown_params(provider_id: &str, model_id: &str, params: &mut ParamsConfig) {
    let full_model_id = format!("{provider_id}/{model_id}");
    let schema = api::option_schema(provider_id, model_id);
    params.retain(|option_name, _| {
        if api::is_retired_param(provider_id, option_name) {
            tracing::warn!(
                "Ignoring param '{option_name}' for '{full_model_id}': it no longer has any effect and can be removed from the config."
            );
            return false;
        }
        let supported = schema
            .as_ref()
            .is_some_and(|schema| schema.option(option_name).is_some());
        if !supported {
            tracing::warn!("Ignoring unsupported param '{option_name}' for '{full_model_id}'.");
        }
        supported
    });
}

fn is_provider_setting_key(key: &str) -> bool {
    matches!(
        key,
        "output_format" | "timeout_secs" | "command" | "endpoint" | "api_key" | "display_name"
    )
}

fn set_provider_setting(
    settings: &mut ProviderSettings,
    key: &str,
    value: toml::Value,
) -> anyhow::Result<()> {
    match key {
        "output_format" => settings.output_format = Some(value.try_into()?),
        "timeout_secs" => settings.timeout_secs = Some(value.try_into()?),
        "command" => settings.command = Some(value.try_into()?),
        "endpoint" => settings.endpoint = Some(value.try_into()?),
        "api_key" => settings.api_key = Some(value.try_into()?),
        "display_name" => settings.display_name = Some(value.try_into()?),
        _ => unreachable!("unknown provider setting was pre-filtered"),
    }
    Ok(())
}

fn config_to_table(config: &OsttConfig) -> anyhow::Result<toml::Table> {
    let mut table = toml::Table::new();
    table.insert("audio".to_string(), toml::Value::try_from(&config.audio)?);
    if config.transcription.provider.is_some()
        || config.transcription.model.is_some()
        || !config.transcription.keywords.is_empty()
    {
        table.insert(
            "transcription".to_string(),
            toml::Value::try_from(&config.transcription)?,
        );
    }
    for (provider_id, provider_config) in &config.provider_configs {
        table.insert(
            provider_id.clone(),
            provider_config_to_value(provider_config)?,
        );
    }
    if !config.text.replace.is_empty() {
        table.insert("text".to_string(), toml::Value::try_from(&config.text)?);
    }
    if config.output != OutputConfig::default() {
        table.insert("output".to_string(), toml::Value::try_from(&config.output)?);
    }
    if !config.process.actions.is_empty() {
        table.insert(
            "process".to_string(),
            toml::Value::try_from(&config.process)?,
        );
    }
    table.insert("popup".to_string(), toml::Value::try_from(&config.popup)?);
    Ok(table)
}

fn provider_config_to_value(config: &ProviderConfig) -> anyhow::Result<toml::Value> {
    let mut table = provider_settings_to_table(&config.settings)?;
    if !config.params.is_empty() {
        table.insert("params".to_string(), toml::Value::try_from(&config.params)?);
    }
    for (model_id, model_config) in &config.models {
        table.insert(
            model_id.clone(),
            provider_model_config_to_value(model_config)?,
        );
    }
    Ok(toml::Value::Table(table))
}

fn provider_model_config_to_value(config: &ProviderModelConfig) -> anyhow::Result<toml::Value> {
    let mut table = provider_settings_to_table(&config.settings)?;
    if !config.params.is_empty() {
        table.insert("params".to_string(), toml::Value::try_from(&config.params)?);
    }
    Ok(toml::Value::Table(table))
}

fn provider_settings_to_table(settings: &ProviderSettings) -> anyhow::Result<toml::Table> {
    let mut table = toml::Table::new();
    if let Some(value) = &settings.output_format {
        table.insert(
            "output_format".to_string(),
            toml::Value::String(value.clone()),
        );
    }
    if let Some(value) = settings.timeout_secs {
        table.insert("timeout_secs".to_string(), toml::Value::try_from(value)?);
    }
    if let Some(value) = &settings.command {
        table.insert("command".to_string(), toml::Value::String(value.clone()));
    }
    if let Some(value) = &settings.endpoint {
        table.insert("endpoint".to_string(), toml::Value::String(value.clone()));
    }
    if let Some(value) = &settings.api_key {
        table.insert("api_key".to_string(), toml::Value::String(value.clone()));
    }
    if let Some(value) = &settings.display_name {
        table.insert(
            "display_name".to_string(),
            toml::Value::String(value.clone()),
        );
    }
    Ok(table)
}

pub fn validate_config(config: &OsttConfig) -> anyhow::Result<()> {
    for (provider_id, provider_config) in &config.provider_configs {
        let Some(provider) = crate::transcription::TranscriptionProvider::from_id(provider_id)
        else {
            anyhow::bail!("Unknown provider config '{}'.", provider_id);
        };

        for (model_id, model_config) in &provider_config.models {
            validate_model_id(provider_id, model_id)?;
            validate_external_profile(provider.id(), model_id, model_config)?;
        }
    }

    if config.transcription.provider.as_deref() == Some("local") {
        tracing::warn!(
            "Provider 'local' is no longer supported. Run 'ostt model' or set provider = \"whisper\"."
        );
    }

    for source in config.text.replace.keys() {
        if source.trim().is_empty() {
            anyhow::bail!("Text replace source must not be empty.");
        }
    }

    validate_paste_key(&config.output.paste.paste_key)?;

    Ok(())
}

fn validate_paste_key(paste_key: &str) -> anyhow::Result<()> {
    let parts: Vec<_> = paste_key
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() < 2 {
        anyhow::bail!("[output.paste].paste_key must be a key combination like 'ctrl+v'.");
    }

    let key = parts[parts.len() - 1].to_lowercase();
    if key.len() != 1 && key != "insert" {
        anyhow::bail!("[output.paste].paste_key must end with a single key or 'insert'.");
    }

    for modifier in &parts[..parts.len() - 1] {
        match modifier.to_lowercase().as_str() {
            "ctrl" | "shift" | "alt" | "cmd" | "super" => {}
            _ => anyhow::bail!(
                "Unsupported paste_key modifier '{}'. Supported modifiers: ctrl, shift, alt, cmd, super.",
                modifier
            ),
        }
    }

    Ok(())
}

fn validate_external_profile(
    provider_id: &str,
    profile_id: &str,
    config: &ProviderModelConfig,
) -> anyhow::Result<()> {
    match provider_id {
        "command" => {
            let command = config.settings.command.as_deref().unwrap_or_default();
            if command.trim().is_empty() {
                anyhow::bail!(
                    "Command profile '{}': missing required 'command'.",
                    profile_id
                );
            }
            validate_command_template(profile_id, command)?;
        }
        "http" => {
            let endpoint = config.settings.endpoint.as_deref().unwrap_or_default();
            if endpoint.trim().is_empty() {
                anyhow::bail!(
                    "HTTP profile '{}': missing required 'endpoint'.",
                    profile_id
                );
            }
        }
        _ => {}
    }

    Ok(())
}

fn validate_command_template(profile_id: &str, command: &str) -> anyhow::Result<()> {
    let mut rest = command;
    while let Some(start) = rest.find('{') {
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('}') else {
            anyhow::bail!(
                "Command profile '{}': unclosed template placeholder.",
                profile_id
            );
        };
        let placeholder = &after_start[..end];
        if placeholder != "audio_path" {
            anyhow::bail!(
                "Command profile '{}': unknown template placeholder '{{{}}}'. Supported placeholders: {{audio_path}}.",
                profile_id,
                placeholder
            );
        }
        rest = &after_start[end + 1..];
    }

    if rest.contains('}') {
        anyhow::bail!(
            "Command profile '{}': unmatched '}}' in command.",
            profile_id
        );
    }

    Ok(())
}

pub fn resolve_output_format(
    config: &OsttConfig,
    selected_model: &crate::config::SelectedModel,
) -> String {
    if let Some(output_format) = config
        .provider_configs
        .get(&selected_model.provider_id)
        .and_then(|provider| provider.models.get(&selected_model.model_id))
        .and_then(|model| model.settings.output_format.as_deref())
    {
        return output_format.to_string();
    }

    if let Some(output_format) = config
        .provider_configs
        .get(&selected_model.provider_id)
        .and_then(|provider| provider.settings.output_format.as_deref())
    {
        return output_format.to_string();
    }

    if crate::transcription::TranscriptionProvider::is_local_id(&selected_model.provider_id) {
        return LOCAL_TRANSCRIPTION_OUTPUT_FORMAT.to_string();
    }

    config.audio.output_format.clone()
}

/// Retrieves the path to the config file.
///
/// Assumes the config file exists (created by setup if needed).
///
/// # Errors
/// - If the config directory cannot be determined
/// - If the config directory cannot be created
pub(crate) fn get_config_path() -> Result<PathBuf, std::io::Error> {
    crate::app_dirs::config_path()
}

/// Saves the configuration to the config file.
///
/// # Errors
/// - If the config directory cannot be determined or created
/// - If the config file cannot be written
pub fn save_config(config: &OsttConfig) -> anyhow::Result<()> {
    config.save()
}

pub fn validate_model_id(provider_id: &str, model_id: &str) -> anyhow::Result<()> {
    if matches!(provider_id, "command" | "http") {
        if !crate::transcription::local_models::is_safe_model_id(model_id) {
            return Err(crate::error::InvalidArguments::new(format!(
                "External profile id '{model_id}' must contain only lowercase letters, digits, '.', '_' or '-'."
            ))
            .into());
        }
        return Ok(());
    }

    if !crate::transcription::TranscriptionProvider::is_local_id(provider_id)
        && model::find_model(provider_id, model_id).is_none()
    {
        return Err(crate::error::ModelNotFound(format!(
            "Unknown model '{model_id}' for provider '{provider_id}'. Please run 'ostt model' to select a supported model."
        ))
        .into());
    }

    if crate::transcription::TranscriptionProvider::is_local_id(provider_id)
        && !crate::transcription::local_models::is_safe_model_id(model_id)
    {
        return Err(crate::error::InvalidArguments::new(format!(
            "Local model id '{model_id}' must contain only lowercase letters, digits, '.', '_' or '-'."
        ))
        .into());
    }

    Ok(())
}

pub fn validate_params_for_model(
    provider_id: &str,
    model_id: &str,
    params: &ParamsConfig,
) -> anyhow::Result<()> {
    validate_model_id(provider_id, model_id)?;
    let full_model_id = format!("{provider_id}/{model_id}");
    let Some(schema) = api::option_schema(provider_id, model_id) else {
        if params.is_empty() {
            return Ok(());
        }
        anyhow::bail!(
            "Invalid params for '{}'. No params are supported for this model.",
            full_model_id
        );
    };

    for (option_name, value) in params {
        if api::is_retired_param(provider_id, option_name) {
            tracing::warn!(
                "Ignoring param '{option_name}' for '{full_model_id}': it no longer has any effect and can be removed from the config."
            );
            continue;
        }
        let Some(spec) = schema.option(option_name) else {
            anyhow::bail!(
                "Invalid param '{}' for '{}'. Supported params: {}.",
                option_name,
                full_model_id,
                schema.option_names().join(", ")
            );
        };
        validate_model_option_type(&full_model_id, option_name, value, spec.kind)?;
    }

    api::validate_params(provider_id, &full_model_id, params)?;

    Ok(())
}

fn validate_model_option_type(
    full_model_id: &str,
    option_name: &str,
    value: &ModelOptionValue,
    expected: model::ModelOptionKind,
) -> anyhow::Result<()> {
    let matches = matches!(
        (expected, value),
        (model::ModelOptionKind::Bool, ModelOptionValue::Bool(_))
            | (
                model::ModelOptionKind::BoolOrString,
                ModelOptionValue::Bool(_)
            )
            | (
                model::ModelOptionKind::BoolOrString,
                ModelOptionValue::String(_)
            )
            | (
                model::ModelOptionKind::BoolOrStringList,
                ModelOptionValue::Bool(_),
            )
            | (
                model::ModelOptionKind::BoolOrStringList,
                ModelOptionValue::StringList(_),
            )
            | (
                model::ModelOptionKind::Integer,
                ModelOptionValue::Integer(_)
            )
            | (model::ModelOptionKind::Number, ModelOptionValue::Number(_))
            | (model::ModelOptionKind::Number, ModelOptionValue::Integer(_))
            | (model::ModelOptionKind::String, ModelOptionValue::String(_))
            | (
                model::ModelOptionKind::StringOrStringList,
                ModelOptionValue::String(_),
            )
            | (
                model::ModelOptionKind::StringOrStringList,
                ModelOptionValue::StringList(_),
            )
            | (
                model::ModelOptionKind::StringList,
                ModelOptionValue::StringList(_)
            )
    );

    if !matches {
        anyhow::bail!(
            "Invalid value for param '{}' in '{}'. Expected {}.",
            option_name,
            full_model_id,
            expected.name()
        );
    }

    if matches_empty_string(expected, value) {
        anyhow::bail!(
            "Invalid value for param '{}' in '{}'. Value must not be empty.",
            option_name,
            full_model_id,
        );
    }

    Ok(())
}

fn matches_empty_string(expected: model::ModelOptionKind, value: &ModelOptionValue) -> bool {
    match (expected, value) {
        (model::ModelOptionKind::String, ModelOptionValue::String(s))
        | (model::ModelOptionKind::BoolOrString, ModelOptionValue::String(s)) => s.is_empty(),
        (model::ModelOptionKind::StringOrStringList, ModelOptionValue::String(s)) => s.is_empty(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Helper: deserialize just a ProcessConfig from a TOML string ──

    fn parse_process_config(toml_str: &str) -> Result<ProcessConfig, toml::de::Error> {
        toml::from_str(toml_str)
    }

    fn parse_action(toml_str: &str) -> Result<ProcessAction, toml::de::Error> {
        toml::from_str(toml_str)
    }

    fn parse_input(toml_str: &str) -> Result<ActionInput, toml::de::Error> {
        toml::from_str(toml_str)
    }

    #[test]
    fn reference_level_parses_auto_numeric_and_default() {
        let auto: AudioConfig =
            toml::from_str("device = \"default\"\nreference_level_db = \"auto\"").unwrap();
        assert_eq!(auto.reference_level_db, ReferenceLevel::Auto);

        let fixed: AudioConfig =
            toml::from_str("device = \"default\"\nreference_level_db = -18").unwrap();
        assert_eq!(fixed.reference_level_db, ReferenceLevel::Db(-18));

        let missing: AudioConfig = toml::from_str("device = \"default\"").unwrap();
        assert_eq!(missing.reference_level_db, ReferenceLevel::Auto);

        let invalid =
            toml::from_str::<AudioConfig>("device = \"default\"\nreference_level_db = \"loud\"");
        assert!(invalid.is_err());
    }

    #[test]
    fn local_transcription_audio_requires_wav_16khz() {
        let mut audio = AudioConfig {
            device: "default".to_string(),
            peak_volume_threshold: default_peak_volume_threshold(),
            reference_level_db: default_reference_level_db(),
            output_format: "pcm_s16le -ar 16000".to_string(),
            visualization: VisualizationType::default(),
        };

        assert!(is_local_transcription_audio_compatible(&audio));

        audio.output_format = default_output_format();
        assert!(!is_local_transcription_audio_compatible(&audio));
    }

    fn validate_process_config(config: &ProcessConfig) -> Result<(), Box<dyn std::error::Error>> {
        for action in &config.actions {
            action.validate()?;
        }
        Ok(())
    }

    fn validate_ostt_config(config: &OsttConfig) -> anyhow::Result<()> {
        validate_config(config)?;
        for action in &config.process.actions {
            action
                .validate()
                .map_err(|err| anyhow::anyhow!(err.to_string()))?;
        }
        Ok(())
    }

    fn parse_ostt_config(toml_str: &str) -> Result<OsttConfig, toml::de::Error> {
        toml::from_str(toml_str)
    }

    /// Configs written before 0.0.30 start with a `config_version` line.
    #[test]
    fn config_version_from_older_releases_is_accepted() {
        let config =
            parse_ostt_config("config_version = \"0.0.12\"\n[audio]\ndevice = \"default\"\n");
        assert!(config.is_ok(), "{config:?}");
    }

    /// A full save must not drop keywords when no model is selected.
    #[test]
    fn full_save_keeps_keywords_without_a_selected_model() {
        let mut config = OsttConfig::default();
        config.transcription.keywords = vec!["OSTT".to_string()];
        let saved = toml::to_string(&config_to_table(&config).unwrap()).unwrap();
        assert_eq!(
            parse_ostt_config(&saved).unwrap().transcription.keywords,
            ["OSTT"]
        );
    }

    // ═══════════════════════════════════════════════════════════════════
    // 1.1.14 — Valid configurations
    // ═══════════════════════════════════════════════════════════════════

    #[test]
    fn valid_bash_action() {
        let toml_str = r#"
            id = "copy"
            name = "Copy to clipboard"
            type = "bash"
            command = "xclip -selection clipboard"
        "#;
        let action = parse_action(toml_str).unwrap();
        assert_eq!(action.id, "copy");
        assert_eq!(action.name, "Copy to clipboard");
        assert!(
            matches!(action.details, ActionDetails::Bash { ref command } if command == "xclip -selection clipboard")
        );
    }

    #[test]
    fn valid_ai_action() {
        let toml_str = r#"
            id = "clean"
            name = "Clean transcript"
            type = "ai"
            tool = "opencode"
            model = "openai/gpt-4o"

            [[inputs]]
            role = "system"
            content = "You are a helpful assistant."

            [[inputs]]
            role = "user"
            source = "transcription"
        "#;
        let action = parse_action(toml_str).unwrap();
        assert_eq!(action.id, "clean");
        assert_eq!(action.name, "Clean transcript");
        match &action.details {
            ActionDetails::Ai {
                tool,
                model,
                inputs,
                ..
            } => {
                assert_eq!(tool.as_deref(), Some("opencode"));
                assert_eq!(model.as_deref(), Some("openai/gpt-4o"));
                assert_eq!(inputs.len(), 2);
            }
            _ => panic!("expected Ai variant"),
        }
    }

    #[test]
    fn valid_mixed_actions() {
        let toml_str = r#"
            [actions.copy]
            name = "Copy"
            type = "bash"
            command = "xclip"

            [actions.clean]
            name = "Clean"
            type = "ai"
            tool = "claude-code"
            model = "openai/gpt-4o"
            inputs = [{ role = "user", source = "transcription" }]
        "#;
        let config = parse_process_config(toml_str).unwrap();
        assert_eq!(config.actions.len(), 2);
        assert!(matches!(
            config.actions[0].details,
            ActionDetails::Bash { .. }
        ));
        assert!(matches!(
            config.actions[1].details,
            ActionDetails::Ai { .. }
        ));
    }

    // The description is optional, and must survive serializing the config,
    // which is how ostt writes a whole config file.
    #[test]
    fn action_description_is_optional_and_survives_a_round_trip() {
        let toml_str = r#"
            [actions.clean]
            name = "Text cleanup"
            description = "Fixes misheard words, punctuation and filler"
            type = "bash"
            command = "cat"

            [actions.copy]
            name = "Copy"
            type = "bash"
            command = "xclip"
        "#;
        let config = parse_process_config(toml_str).unwrap();
        assert_eq!(
            config.actions[0].description.as_deref(),
            Some("Fixes misheard words, punctuation and filler")
        );
        assert_eq!(config.actions[1].description, None);

        let saved = toml::to_string(&config).unwrap();
        let reloaded = parse_process_config(&saved).unwrap();
        assert_eq!(
            reloaded.actions[0].description,
            config.actions[0].description
        );
        assert_eq!(reloaded.actions[1].description, None);
        assert!(
            !saved.contains("description = \"\""),
            "absent description must not be written as empty: {saved}"
        );
    }

    /// `agents` that is not a table must not stop ostt from starting.
    #[test]
    fn agents_that_is_not_a_table_is_ignored() {
        for value in ["agents = 5", "agents = []"] {
            let config = parse_process_config(value).unwrap();
            assert!(config.agents.is_empty(), "{value}");
        }
    }

    #[test]
    fn missing_process_section_defaults_to_empty() {
        let toml_str = r#"
            [audio]
            device = "default"
        "#;
        let config: OsttConfig = toml::from_str(toml_str).unwrap();
        assert!(config.process.actions.is_empty());
    }

    #[test]
    fn missing_text_section_defaults_to_empty_replace() {
        let toml_str = r#"
            [audio]
            device = "default"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();

        assert!(config.text.replace.is_empty());
    }

    #[test]
    fn empty_text_replace_section_parses() {
        let toml_str = r#"
            [audio]
            device = "default"

            [text.replace]
        "#;

        let config = parse_ostt_config(toml_str).unwrap();

        assert!(config.text.replace.is_empty());
    }

    #[test]
    fn text_replace_preserves_configured_values() {
        let toml_str = r#"
            [audio]
            device = "default"

            [text.replace]
            ostt = "OSTT"
            api = "API"
            typescript = "TypeScript"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();

        assert_eq!(config.text.replace["ostt"], "OSTT");
        assert_eq!(config.text.replace["api"], "API");
        assert_eq!(config.text.replace["typescript"], "TypeScript");
    }

    #[test]
    fn empty_text_replace_source_fails_validation() {
        let toml_str = r#"
            [audio]
            device = "default"

            [text.replace]
            "" = "OSTT"
        "#;

        let err = parse_ostt_config(toml_str).unwrap_err().to_string();

        assert!(err.contains("Text replace source must not be empty"));
    }

    #[test]
    fn missing_output_section_defaults_to_paste_defaults() {
        let toml_str = r#"
            [audio]
            device = "default"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();

        assert!(!config.output.paste.paste_key.is_empty());
        assert!(config.output.paste.restore_clipboard);
        assert_eq!(config.output.paste.restore_delay_ms, 750);
        assert_eq!(config.output.paste.post_popup_delay_ms, 1000);
    }

    #[test]
    fn output_paste_preserves_configured_values() {
        let toml_str = r#"
            [audio]
            device = "default"

            [output.paste]
            paste_key = "super+v"
            restore_clipboard = false
            restore_delay_ms = 300
            post_popup_delay_ms = 100
        "#;

        let config = parse_ostt_config(toml_str).unwrap();

        assert_eq!(config.output.paste.paste_key, "super+v");
        assert!(!config.output.paste.restore_clipboard);
        assert_eq!(config.output.paste.restore_delay_ms, 300);
        assert_eq!(config.output.paste.post_popup_delay_ms, 100);
    }

    #[test]
    fn invalid_output_paste_key_fails_validation() {
        let toml_str = r#"
            [audio]
            device = "default"

            [output.paste]
            paste_key = "hyper+v"
        "#;

        let err = parse_ostt_config(toml_str).unwrap_err().to_string();

        assert!(err.contains("Unsupported paste_key modifier"));
    }

    #[test]
    fn missing_whisper_provider_uses_builtin_output_format_default() {
        let toml_str = r#"
            [audio]
            device = "default"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        let selected = crate::config::SelectedModel {
            provider_id: "whisper".to_string(),
            model_id: "turbo".to_string(),
        };
        assert_eq!(
            resolve_output_format(&config, &selected),
            "pcm_s16le -ar 16000"
        );
    }

    #[test]
    fn full_whisper_params_deserialize() {
        let toml_str = r#"
            [audio]
            device = "default"

            [whisper.params]
            language = "sv"
            no_context = false
            temperature = 0.2
            no_speech_thold = 0.4
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        let params = &config.provider_configs["whisper"].params;
        assert_eq!(
            params["language"],
            ModelOptionValue::String("sv".to_string())
        );
        assert_eq!(params["no_context"], ModelOptionValue::Bool(false));
        assert_eq!(params["temperature"], ModelOptionValue::Number(0.2));
        assert_eq!(params["no_speech_thold"], ModelOptionValue::Number(0.4));
    }

    #[test]
    fn local_validation_rejects_invalid_global_values() {
        let cases = [
            ("temperature = 1.1", "temperature"),
            ("temperature = -0.1", "temperature"),
            ("no_speech_thold = 1.1", "no_speech_thold"),
        ];

        for (local_setting, expected_error) in cases {
            let toml_str = format!(
                r#"
                    [audio]
                    device = "default"

                    [whisper.turbo.params]
                    {local_setting}
                "#
            );
            let err = parse_ostt_config(&toml_str).unwrap_err().to_string();
            assert!(
                err.contains(expected_error),
                "expected '{err}' to contain '{expected_error}'"
            );
        }
    }

    #[test]
    fn local_validation_accepts_valid_values() {
        let toml_str = r#"
            [audio]
            device = "default"

            [whisper.params]
            temperature = 1.0
            no_speech_thold = 0.0
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        validate_ostt_config(&config).unwrap();
    }

    #[test]
    fn params_validate_against_model_schema() {
        let toml_str = r#"
            [audio]
            device = "default"

            [deepgram.nova-3.params]
            detect_language = ["sv", "en"]
            smart_format = true
            keyterm = ["OSTT"]
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        validate_ostt_config(&config).unwrap();
    }

    #[test]
    fn params_allow_whisper_params_per_model() {
        let toml_str = r#"
            [audio]
            device = "default"

            [whisper.tiny.params]
            language = "sv"
            no_context = false
            temperature = 0.0
            no_speech_thold = 0.6

            [whisper.turbo.params]
            language = "en"
            temperature = 0.2
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        validate_ostt_config(&config).unwrap();
    }

    #[test]
    fn params_reject_invalid_whisper_values() {
        let cases = [
            ("temperature = 1.5", "Expected 0-1"),
            ("no_speech_thold = 1.5", "Expected 0-1"),
        ];

        for (setting, expected) in cases {
            let toml_str = format!(
                r#"
                    [audio]
                    device = "default"

                    [whisper.turbo.params]
                    {setting}
                "#
            );

            let err = parse_ostt_config(&toml_str).unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn retired_whisper_params_do_not_stop_the_config_from_loading() {
        // Older versions accepted these. Rejecting them now would make an upgrade
        // fail to load the whole config over settings that have no effect.
        let toml_str = r#"
            [audio]
            device = "default"

            [whisper.params]
            no_timestamps = true
            entropy_thold = 2.4

            [whisper.turbo.params]
            no_timestamps = false
            entropy_thold = -1.0
            language = "sv"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        validate_ostt_config(&config).unwrap();
    }

    #[test]
    fn unsafe_whisper_model_id_section_is_ignored() {
        let toml_str = r#"
            [audio]
            device = "default"

            [whisper.Turbo.params]
            language = "en"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        assert!(!config.provider_configs["whisper"]
            .models
            .contains_key("Turbo"));
    }

    #[test]
    fn params_reject_wrong_value_types() {
        let cases = [
            (
                "[deepgram.nova-3.params]",
                "smart_format = \"true\"",
                "smart_format",
                "boolean",
            ),
            (
                "[openai.gpt-4o-transcribe.params]",
                "temperature = \"0.2\"",
                "temperature",
                "number",
            ),
            (
                "[openai.gpt-4o-transcribe.params]",
                "prompt = [\"OSTT\"]",
                "prompt",
                "string",
            ),
            (
                "[deepgram.nova-3.params]",
                "keyterm = \"OSTT\"",
                "keyterm",
                "string list",
            ),
            (
                "[elevenlabs.scribe_v2.params]",
                "num_speakers = \"2\"",
                "num_speakers",
                "integer",
            ),
        ];

        for (header, setting, param_name, expected_type) in cases {
            let toml_str = format!(
                r#"
                    [audio]
                    device = "default"

                    {header}
                    {setting}
                "#
            );

            let err = parse_ostt_config(&toml_str).unwrap_err().to_string();
            assert!(err.contains(param_name), "{err}");
            assert!(err.contains(expected_type), "{err}");
        }
    }

    #[test]
    fn params_parse_quoted_model_ids_with_slashes() {
        let toml_str = r#"
            [audio]
            device = "default"

            [berget."openai/whisper-large-v3".params]
            language = "sv"
            hotwords = ["OSTT", "Berget"]
            prompt = "Swedish technical dictation."
            temperature = 0.0

            [deepinfra."mistralai/Voxtral-Mini-3B-2507".params]
            task = "transcribe"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        validate_ostt_config(&config).unwrap();
    }

    #[test]
    fn external_command_profile_requires_known_audio_path_placeholder() {
        let toml_str = r#"
            [audio]
            device = "default"

            [command.parakeet-fast]
            command = "parakeet --input {file}"
        "#;

        let err = parse_ostt_config(toml_str).unwrap_err().to_string();

        assert!(err.contains("unknown template placeholder"), "{err}");
        assert!(err.contains("{audio_path}"), "{err}");
    }

    #[test]
    fn external_profiles_parse_backend_settings_and_params() {
        let toml_str = r#"
            [audio]
            device = "default"

            [command.parakeet-fast]
            display_name = "Parakeet"
            command = "parakeet {audio_path}"
            output_format = "pcm_s16le -ar 16000"
            timeout_secs = 120

            [http.speaches]
            display_name = "Speaches"
            endpoint = "http://localhost:8000/v1/audio/transcriptions"
            api_key = ""
            output_format = "mp3 -ab 16k -ar 12000"
            timeout_secs = 60

            [http.speaches.params]
            model = "Systran/faster-whisper-large-v3"
            response_format = "json"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        validate_ostt_config(&config).unwrap();

        let command = &config.provider_configs["command"].models["parakeet-fast"];
        assert_eq!(
            command.settings.command.as_deref(),
            Some("parakeet {audio_path}")
        );
        assert_eq!(command.settings.timeout_secs, Some(120));

        let http = &config.provider_configs["http"].models["speaches"];
        assert_eq!(http.settings.api_key.as_deref(), Some(""));
        assert_eq!(
            http.params["model"],
            ModelOptionValue::String("Systran/faster-whisper-large-v3".to_string())
        );
    }

    #[test]
    fn http_profile_rejects_unsupported_response_format() {
        let toml_str = r#"
            [audio]
            device = "default"

            [http.speaches]
            endpoint = "http://localhost:8000/v1/audio/transcriptions"

            [http.speaches.params]
            model = "large-v3"
            response_format = "text"
        "#;

        let err = parse_ostt_config(toml_str).unwrap_err().to_string();

        assert!(err.contains("response_format"), "{err}");
        assert!(err.contains("json"), "{err}");
    }

    #[test]
    fn unknown_param_is_dropped_and_supported_params_kept() {
        let toml_str = r#"
            [audio]
            device = "default"

            [openai.gpt-4o-transcribe.params]
            smart_format = true
            temperature = 0.2
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        let params = &config.provider_configs["openai"].models["gpt-4o-transcribe"].params;
        assert!(!params.contains_key("smart_format"));
        assert!(params.contains_key("temperature"));
    }

    // A model removed from the catalog must not lock users with params for it
    // out of OSTT: the rest of the config still loads and applies.
    #[test]
    fn section_for_removed_cloud_model_is_ignored() {
        let toml_str = r#"
            [audio]
            device = "default"

            [assemblyai."universal-3-pro".params]
            language_code = "en"

            [assemblyai."universal-3-5-pro".params]
            language_code = "sv"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        let models = &config.provider_configs["assemblyai"].models;
        assert!(!models.contains_key("universal-3-pro"));
        assert!(models["universal-3-5-pro"]
            .params
            .contains_key("language_code"));
    }

    #[test]
    fn unknown_sections_and_settings_are_ignored() {
        let toml_str = r#"
            [audio]
            device = "default"

            [future_provider]
            api_key = "x"

            [openai]
            future_setting = 1

            [openai.gpt-4o-transcribe]
            future_setting = 1

            [openai.gpt-4o-transcribe.params]
            temperature = 0.2
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        assert!(!config.provider_configs.contains_key("future_provider"));
        assert!(
            config.provider_configs["openai"].models["gpt-4o-transcribe"]
                .params
                .contains_key("temperature")
        );
    }

    #[test]
    fn broken_toml_still_fails_to_load() {
        let toml_str = "[audio\ndevice = \"default\"\n";
        assert!(parse_ostt_config(toml_str).is_err());
    }

    #[test]
    fn refreshed_models_keep_only_their_documented_controls() {
        #[derive(Debug, PartialEq)]
        enum Outcome {
            Kept,
            Dropped,
            Rejected,
        }
        use Outcome::*;

        // Undocumented controls are dropped rather than sent to the provider;
        // they never stop the config from loading. Bad values of documented
        // controls are still rejected.
        for (provider, model, param, expected) in [
            (
                "openai",
                "gpt-transcribe",
                "languages = [\"en\", \"fr\"]",
                Kept,
            ),
            ("openai", "gpt-transcribe", "keywords = [\"OSTT\"]", Kept),
            ("openai", "gpt-transcribe", "language = \"en\"", Dropped),
            (
                "openai",
                "gpt-transcribe",
                "include = [\"logprobs\"]",
                Dropped,
            ),
            (
                "openai",
                "gpt-transcribe",
                "keywords = [\"<OSTT>\"]",
                Rejected,
            ),
            (
                "openai",
                "gpt-4o-transcribe-diarize",
                "prompt = \"OSTT\"",
                Dropped,
            ),
            (
                "assemblyai",
                "universal-3-5-pro",
                "prompt = \"Technical dictation\"",
                Kept,
            ),
            (
                "assemblyai",
                "universal-2",
                "prompt = \"Technical dictation\"",
                Dropped,
            ),
            (
                "assemblyai",
                "universal-2",
                "keyterms_prompt = [\"OSTT\"]",
                Kept,
            ),
            ("elevenlabs", "scribe_v2_medical", "diarize = true", Kept),
            (
                "deepgram",
                "nova-3-medical",
                "keyterm = [\"metformin\"]",
                Kept,
            ),
            (
                "deepgram",
                "nova-3-pharma",
                "keywords = [\"metformin\"]",
                Dropped,
            ),
            (
                "deepinfra",
                "Qwen/Qwen3-ASR-1.7B",
                "chunk_level = \"word\"",
                Kept,
            ),
        ] {
            let toml = format!(
                "[audio]\ndevice = \"default\"\n[{provider}.\"{model}\".params]\n{param}\n"
            );
            let name = param.split(" =").next().unwrap();
            let outcome = match parse_ostt_config(&toml) {
                Err(_) => Rejected,
                Ok(config)
                    if config.provider_configs[provider].models[model]
                        .params
                        .contains_key(name) =>
                {
                    Kept
                }
                Ok(_) => Dropped,
            };
            assert_eq!(outcome, expected, "{provider}/{model}: {param}");
        }
    }

    #[test]
    fn deprecated_providers_section_is_ignored() {
        let toml_str = r#"
            [audio]
            device = "default"

            [providers]
        "#;

        assert!(parse_ostt_config(toml_str).is_ok());
    }

    #[test]
    fn deprecated_model_options_section_is_ignored() {
        let toml_str = r#"
            [audio]
            device = "default"

            [model_options]
        "#;

        assert!(parse_ostt_config(toml_str).is_ok());
    }

    #[test]
    fn deprecated_audio_sample_rate_is_ignored() {
        let toml_str = r#"
            [audio]
            device = "default"
            sample_rate = 16000
        "#;

        assert!(parse_ostt_config(toml_str).is_ok());
    }

    #[test]
    fn deprecated_process_actions_array_is_ignored() {
        let toml_str = r#"
            [audio]
            device = "default"

            [[process.actions]]
            id = "clean"
            name = "Clean up"
            type = "bash"
            command = "cat"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        assert!(config.process.actions.is_empty());
    }

    #[test]
    fn process_action_with_unknown_type_is_skipped() {
        // A newer OSTT may add action types; an older binary must still load
        // the config and keep the actions it can run.
        let toml_str = r#"
            [audio]
            device = "default"

            [process.actions.future]
            name = "Future"
            type = "webhook"
            url = "https://example.com"

            [process.actions.untyped]
            name = "Untyped"
            command = "cat"

            [process.actions.clean]
            name = "Clean up"
            type = "bash"
            command = "cat"
        "#;

        let config = parse_ostt_config(toml_str).unwrap();
        let ids: Vec<_> = config
            .process
            .actions
            .iter()
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(ids, ["clean"]);
    }

    #[test]
    fn process_action_of_known_type_with_missing_field_still_fails() {
        // Skipping is only for types OSTT cannot run; a broken bash action is
        // a user mistake that should be reported, not silently dropped.
        let toml_str = r#"
            [audio]
            device = "default"

            [process.actions.clean]
            name = "Clean up"
            type = "bash"
        "#;

        let err = parse_ostt_config(toml_str).unwrap_err().to_string();
        assert!(err.contains("clean"), "{err}");
    }

    #[test]
    fn deprecated_local_provider_selection_still_loads() {
        let toml_str = r#"
            [audio]
            device = "default"

            [transcription]
            provider = "local"
            model = "turbo"
        "#;

        assert!(parse_ostt_config(toml_str).is_ok());
    }

    #[test]
    fn process_defaults_apply_to_ai_actions() {
        let toml_str = r#"
            default_tool = "opencode"
            default_model = "anthropic/claude-sonnet-4-6"

            [actions.clean]
            name = "Clean"
            type = "ai"
            inputs = [{ role = "user", source = "transcription" }]
        "#;

        let config = parse_process_config(toml_str).unwrap();
        assert_eq!(
            config.default_model.as_deref(),
            Some("anthropic/claude-sonnet-4-6")
        );
        match &config.actions[0].details {
            ActionDetails::Ai { tool, model, .. } => {
                assert_eq!(tool.as_deref(), Some("opencode"));
                assert_eq!(model.as_deref(), Some("anthropic/claude-sonnet-4-6"));
            }
            _ => panic!("expected Ai variant"),
        }
    }

    #[test]
    fn ai_action_without_tool_or_default_tool_fails_validation() {
        let toml_str = r#"
            default_model = "anthropic/claude-sonnet-4-6"

            [actions.clean]
            name = "Clean"
            type = "ai"
            inputs = [{ role = "user", source = "transcription" }]
        "#;

        let config = parse_process_config(toml_str).unwrap();
        let err = validate_process_config(&config).unwrap_err().to_string();
        assert!(err.contains("process.default_tool"));
    }

    #[test]
    fn ai_action_without_model_or_default_model_fails_validation() {
        let toml_str = r#"
            default_tool = "opencode"

            [actions.clean]
            name = "Clean"
            type = "ai"
            inputs = [{ role = "user", source = "transcription" }]
        "#;

        let config = parse_process_config(toml_str).unwrap();
        let err = validate_process_config(&config).unwrap_err().to_string();
        assert!(err.contains("process.default_model"));
    }

    #[test]
    fn ai_action_without_tool_model_or_defaults_fails_validation() {
        let toml_str = r#"
            [actions.clean]
            name = "Clean"
            type = "ai"
            inputs = [{ role = "user", source = "transcription" }]
        "#;

        let config = parse_process_config(toml_str).unwrap();
        let err = validate_process_config(&config).unwrap_err().to_string();
        assert!(err.contains("process.default_tool"));
    }

    #[test]
    fn ai_action_can_override_process_defaults() {
        let toml_str = r#"
            default_tool = "opencode"
            default_model = "anthropic/claude-sonnet-4-6"

            [actions.clean]
            name = "Clean"
            type = "ai"
            tool = "claude-code"
            model = "haiku"
            inputs = [{ role = "user", source = "transcription" }]
        "#;

        let config = parse_process_config(toml_str).unwrap();
        match &config.actions[0].details {
            ActionDetails::Ai { tool, model, .. } => {
                assert_eq!(tool.as_deref(), Some("claude-code"));
                assert_eq!(model.as_deref(), Some("haiku"));
            }
            _ => panic!("expected Ai variant"),
        }
    }

    #[test]
    fn input_role_system_with_content() {
        let toml_str = r#"
            role = "system"
            content = "You are a helpful assistant."
        "#;
        let input = parse_input(toml_str).unwrap();
        assert!(matches!(input.role, InputRole::System));
        assert!(
            matches!(input.input_content, InputContent::Literal { ref content } if content == "You are a helpful assistant.")
        );
    }

    #[test]
    fn input_role_user_with_content() {
        let toml_str = r#"
            role = "user"
            content = "Hello world"
        "#;
        let input = parse_input(toml_str).unwrap();
        assert!(matches!(input.role, InputRole::User));
        assert!(
            matches!(input.input_content, InputContent::Literal { ref content } if content == "Hello world")
        );
    }

    #[test]
    fn input_source_transcription() {
        let toml_str = r#"
            role = "user"
            source = "transcription"
        "#;
        let input = parse_input(toml_str).unwrap();
        assert!(matches!(
            input.input_content,
            InputContent::Source {
                source: InputSource::Transcription
            }
        ));
    }

    #[test]
    fn input_source_keywords() {
        let toml_str = r#"
            role = "user"
            source = "keywords"
        "#;
        let input = parse_input(toml_str).unwrap();
        assert!(matches!(
            input.input_content,
            InputContent::Source {
                source: InputSource::Keywords
            }
        ));
    }

    #[test]
    fn input_file() {
        let toml_str = r#"
            role = "system"
            file = "~/prompts/clean.txt"
        "#;
        let input = parse_input(toml_str).unwrap();
        assert!(matches!(
            input.input_content,
            InputContent::File { ref file } if file == "~/prompts/clean.txt"
        ));
    }

    // ═══════════════════════════════════════════════════════════════════
    // 1.1.15 — Invalid ProcessAction configurations
    // ═══════════════════════════════════════════════════════════════════

    #[test]
    fn invalid_action_missing_type() {
        let toml_str = r#"
            id = "copy"
            name = "Copy"
            command = "xclip"
        "#;
        assert!(parse_action(toml_str).is_err());
    }

    #[test]
    fn invalid_action_unknown_type() {
        let toml_str = r#"
            id = "run"
            name = "Run"
            type = "python"
            command = "print('hi')"
        "#;
        assert!(parse_action(toml_str).is_err());
    }

    #[test]
    fn invalid_action_missing_id() {
        let toml_str = r#"
            name = "Copy"
            type = "bash"
            command = "xclip"
        "#;
        assert!(parse_action(toml_str).is_err());
    }

    #[test]
    fn invalid_action_missing_name() {
        let toml_str = r#"
            id = "copy"
            type = "bash"
            command = "xclip"
        "#;
        assert!(parse_action(toml_str).is_err());
    }

    #[test]
    fn invalid_bash_missing_command() {
        let toml_str = r#"
            id = "copy"
            name = "Copy"
            type = "bash"
        "#;
        assert!(parse_action(toml_str).is_err());
    }

    #[test]
    fn invalid_ai_missing_model() {
        let toml_str = r#"
            id = "clean"
            name = "Clean"
            type = "ai"
            tool = "opencode"

            [[inputs]]
            role = "user"
            source = "transcription"
        "#;
        let action = parse_action(toml_str).unwrap();
        assert!(action.validate().is_err());
    }

    #[test]
    fn invalid_ai_missing_inputs() {
        let toml_str = r#"
            id = "clean"
            name = "Clean"
            type = "ai"
            tool = "opencode"
            model = "openai/gpt-4o"
        "#;
        assert!(parse_action(toml_str).is_err());
    }

    #[test]
    fn invalid_ai_missing_model_and_inputs() {
        let toml_str = r#"
            id = "clean"
            name = "Clean"
            type = "ai"
            tool = "opencode"
        "#;
        assert!(parse_action(toml_str).is_err());
    }

    // ═══════════════════════════════════════════════════════════════════
    // 1.1.16 — Invalid ActionInput configurations
    // ═══════════════════════════════════════════════════════════════════

    #[test]
    fn invalid_input_missing_role() {
        let toml_str = r#"
            content = "Hello"
        "#;
        assert!(parse_input(toml_str).is_err());
    }

    #[test]
    fn invalid_input_unknown_role() {
        let toml_str = r#"
            role = "admin"
            content = "Hello"
        "#;
        assert!(parse_input(toml_str).is_err());
    }

    #[test]
    fn invalid_input_no_content_field() {
        let toml_str = r#"
            role = "user"
        "#;
        assert!(parse_input(toml_str).is_err());
    }

    #[test]
    fn invalid_input_unknown_source() {
        let toml_str = r#"
            role = "user"
            source = "bogus"
        "#;
        assert!(parse_input(toml_str).is_err());
    }

    // ═══════════════════════════════════════════════════════════════════
    // 1.1.17 — Edge cases
    // ═══════════════════════════════════════════════════════════════════

    #[test]
    fn empty_inputs_deserializes_but_fails_validate() {
        let toml_str = r#"
            id = "clean"
            name = "Clean"
            type = "ai"
            tool = "opencode"
            model = "openai/gpt-4o"
            inputs = []
        "#;
        let action = parse_action(toml_str).unwrap();
        assert!(action.validate().is_err());
    }

    #[test]
    fn multiple_content_fields_uses_highest_precedence() {
        // source > file > content — so `source` wins
        let toml_str = r#"
            role = "user"
            source = "transcription"
            content = "ignored"
        "#;
        let input = parse_input(toml_str).unwrap();
        assert!(matches!(
            input.input_content,
            InputContent::Source {
                source: InputSource::Transcription
            }
        ));
    }

    // ═══════════════════════════════════════════════════════════════════
    // 2.1.B — Agents and AI config tests
    // ═══════════════════════════════════════════════════════════════════

    fn agent_of<'a>(
        config: &'a ProcessConfig,
        id: &str,
    ) -> Result<&'a super::super::agents::AgentSpec, AgentError> {
        let ActionDetails::Ai {
            tool: Some(tool), ..
        } = &config.get_action(id).unwrap().details
        else {
            panic!("'{id}' is not an AI action with a tool");
        };
        config.agents.resolve(tool)
    }

    /// Configs written before agents became data name these four tools; they
    /// must keep loading and keep running the same programs.
    #[test]
    fn existing_tool_ids_resolve_to_builtin_agents() {
        let cases = [
            ("opencode", "opencode"),
            ("claude-code", "claude"),
            ("gemini-cli", "gemini"),
            ("codex-cli", "codex"),
        ];
        for (tool, program) in cases {
            let toml_str = format!(
                "[actions.a]\nname = \"A\"\ntype = \"ai\"\ntool = \"{tool}\"\nmodel = \"m\"\ninputs = [{{ role = \"user\", source = \"transcription\" }}]\n"
            );
            let config = parse_process_config(&toml_str).unwrap();
            assert_eq!(
                agent_of(&config, "a").unwrap().program(),
                program,
                "tool '{tool}'"
            );
        }
    }

    /// An unknown agent id must not stop the config from loading; the action
    /// fails when run instead, naming the agent.
    #[test]
    fn unknown_tool_loads_without_an_agent() {
        let config = parse_process_config(
            r#"
            [actions.a]
            name = "A"
            type = "ai"
            tool = "vim"
            model = "m"
            inputs = [{ role = "user", source = "transcription" }]
            "#,
        )
        .unwrap();
        let err = agent_of(&config, "a").unwrap_err();
        assert_eq!(err, AgentError::Unknown("vim".to_string()));
    }

    #[test]
    fn action_uses_an_agent_from_the_config() {
        let config = parse_process_config(
            r#"
            default_tool = "mine"

            [agents.mine]
            name = "Mine"
            command = ["my-llm", "--model", "{model}"]

            [actions.a]
            name = "A"
            type = "ai"
            model = "m"
            inputs = [{ role = "user", source = "transcription" }]
            "#,
        )
        .unwrap();
        assert_eq!(agent_of(&config, "a").unwrap().program(), "my-llm");
    }

    /// Integrations offer a screenshot only for actions that can use one, so
    /// an action whose agent takes no images, or has no agent, must say so.
    #[test]
    fn takes_images_follows_the_actions_agent() {
        let config = parse_process_config(
            r#"
            [actions.copy]
            name = "Copy"
            type = "bash"
            command = "cat"

            [actions.claude]
            name = "Claude"
            type = "ai"
            tool = "claude-code"
            model = "haiku"
            inputs = [{ role = "user", source = "transcription" }]

            [actions.hermes]
            name = "Hermes"
            type = "ai"
            tool = "hermes"
            model = "m"
            inputs = [{ role = "user", source = "transcription" }]

            [actions.unknown]
            name = "Unknown"
            type = "ai"
            tool = "nope"
            model = "m"
            inputs = [{ role = "user", source = "transcription" }]
            "#,
        )
        .unwrap();
        let images: Vec<bool> = config
            .actions
            .iter()
            .map(|a| config.takes_images(a))
            .collect();
        assert_eq!(images, [true, true, false, false]);
    }

    #[test]
    fn ai_action_missing_tool_fails_validation_without_default() {
        let toml_str = r#"
            id = "clean"
            name = "Clean"
            type = "ai"
            model = "openai/gpt-4o"

            [[inputs]]
            role = "user"
            source = "transcription"
        "#;
        let action = parse_action(toml_str).unwrap();
        assert!(action.validate().is_err());
    }

    #[test]
    fn ai_action_optional_fields_default_to_none() {
        let toml_str = r#"
            id = "clean"
            name = "Clean"
            type = "ai"
            tool = "opencode"
            model = "openai/gpt-4o"

            [[inputs]]
            role = "user"
            source = "transcription"
        "#;
        let action = parse_action(toml_str).unwrap();
        match &action.details {
            ActionDetails::Ai {
                tool_binary,
                tool_args,
                ..
            } => {
                assert!(tool_binary.is_none(), "tool_binary should default to None");
                assert!(tool_args.is_none(), "tool_args should default to None");
            }
            _ => panic!("expected Ai variant"),
        }
    }

    #[test]
    fn ai_action_tool_binary_and_tool_args_deserialize_correctly() {
        let toml_str = r#"
            id = "clean"
            name = "Clean"
            type = "ai"
            tool = "claude-code"
            model = "haiku"
            tool_binary = "/custom/path"
            tool_args = ["--flag", "value"]

            [[inputs]]
            role = "user"
            source = "transcription"
        "#;
        let action = parse_action(toml_str).unwrap();
        match &action.details {
            ActionDetails::Ai {
                tool_binary,
                tool_args,
                ..
            } => {
                assert_eq!(
                    tool_binary.as_deref(),
                    Some("/custom/path"),
                    "tool_binary should be /custom/path"
                );
                assert_eq!(
                    tool_args.as_deref(),
                    Some(&["--flag".to_string(), "value".to_string()][..]),
                    "tool_args should be [\"--flag\", \"value\"]"
                );
            }
            _ => panic!("expected Ai variant"),
        }
    }

    // ═══════════════════════════════════════════════════════════════════
    // 1.1.18 — get_action lookup
    // ═══════════════════════════════════════════════════════════════════

    #[test]
    fn get_action_returns_matching_action() {
        let toml_str = r#"
            [actions.clean]
            name = "Clean transcript"
            type = "bash"
            command = "sed 's/um//g'"
        "#;
        let config = parse_process_config(toml_str).unwrap();
        let action = config.get_action("clean");
        assert!(action.is_some());
        assert_eq!(action.unwrap().id, "clean");
    }

    #[test]
    fn get_action_returns_none_for_nonexistent() {
        let config = ProcessConfig::default();
        assert!(config.get_action("nonexistent").is_none());
    }
}
