//! Configuration management for ostt.
//!
//! This module handles loading and saving application configuration from TOML files,
//! as well as secure storage of API credentials. Configuration is stored in the
//! user's config directory, while credentials are stored with restricted permissions
//! in the user's local data directory.

pub mod agents;
pub(crate) mod edit;
pub mod file;
pub mod secrets;
pub mod selection;

pub use file::{
    ActionDetails, ActionInput, InputContent, InputRole, InputSource, ProcessAction, ProcessConfig,
};
pub use file::{
    AudioConfig, ModelOptionValue, OsttConfig, OutputConfig, ParamsConfig, PasteConfig,
    PopupConfig, ProviderConfig, ProviderConfigs, ProviderModelConfig, ProviderSettings,
    ReferenceLevel, TextConfig, TranscriptionSelectionConfig, VisualizationType,
};
pub use secrets::{clear_api_key, get_api_key, get_authorized_providers, save_api_key};
pub(crate) use selection::clear_selected_model_if;
pub use selection::{
    clear_selected_model, get_selected_model, get_selected_model_entry, parse_provider_model,
    save_selected_model, SelectedModel,
};

pub use file::{
    add_process_action, is_local_transcription_audio_compatible, resolve_output_format,
    save_config, show_process_action,
};
