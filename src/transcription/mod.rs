//! Transcription service for audio-to-text conversion.
//!
//! This module provides support for multiple transcription providers and models through a
//! unified interface. Each provider has its own API endpoint and authentication method.

pub mod animation;
pub mod api;
pub(crate) mod context;
pub mod daemon;
pub mod daemon_client;
pub(crate) mod engine;
pub mod local_models;
pub(crate) mod long_audio;
pub mod model;
pub mod provider;

pub use animation::TranscriptionAnimation;
pub use api::{transcribe, TranscriptionConfig, TranscriptionResponse};
pub(crate) use context::{build_context, build_preflight_context, selected_provider};
pub use model::{all_models, find_model, models_for_provider, ModelOptionKind, ModelSpec};
pub use provider::TranscriptionProvider;

pub fn config_for_selected_model(
    ostt_config: &crate::config::OsttConfig,
    selected_model: &crate::config::SelectedModel,
    keywords: Vec<String>,
    params: indexmap::IndexMap<String, crate::config::ModelOptionValue>,
) -> anyhow::Result<TranscriptionConfig> {
    let provider = provider_for(selected_model)?;

    if provider.is_local() {
        return Ok(TranscriptionConfig::new_local(
            provider,
            selected_model.model_id.clone(),
            keywords,
            params,
        ));
    }

    let resolved_timeout = resolved_timeout_secs(ostt_config, selected_model);

    if provider == TranscriptionProvider::Command {
        let profile = external_profile_config(ostt_config, selected_model)?;
        return Ok(TranscriptionConfig::new_external(
            provider,
            selected_model.model_id.clone(),
            profile.settings.command.clone().unwrap_or_default(),
            None,
            resolved_timeout,
            keywords,
            params,
        ));
    }

    if provider == TranscriptionProvider::Http {
        let profile = external_profile_config(ostt_config, selected_model)?;
        return Ok(TranscriptionConfig::new_external(
            provider,
            selected_model.model_id.clone(),
            profile.settings.endpoint.clone().unwrap_or_default(),
            profile.settings.api_key.clone(),
            resolved_timeout,
            keywords,
            params,
        ));
    }

    let model = find_model(&selected_model.provider_id, &selected_model.model_id).ok_or_else(|| {
        crate::error::ModelNotFound(format!(
            "Unknown model '{}' for provider '{}'. Please run 'ostt model' to select a supported model.",
            selected_model.model_id,
            selected_model.provider_id
        ))
    })?;

    let api_key = crate::config::get_api_key(&selected_model.provider_id)?
        .ok_or_else(|| crate::error::MissingApiKey(missing_api_key_guidance(provider.name())))?;

    let mut config = TranscriptionConfig::new_cloud(
        provider,
        selected_model.model_id.clone(),
        model.endpoint,
        api_key,
        keywords,
        params,
    );
    config.timeout_secs = resolved_timeout;
    Ok(config)
}

pub(crate) fn provider_for(
    selected_model: &crate::config::SelectedModel,
) -> anyhow::Result<TranscriptionProvider> {
    TranscriptionProvider::from_id(&selected_model.provider_id).ok_or_else(|| {
        crate::error::ModelNotFound(format!(
            "Unknown provider '{}'. Supported providers: {}.",
            selected_model.provider_id,
            TranscriptionProvider::supported_ids().join(", ")
        ))
        .into()
    })
}

/// Resolves `timeout_secs` hierarchically: model-specific override first, then
/// provider-level default.
fn resolved_timeout_secs(
    ostt_config: &crate::config::OsttConfig,
    selected_model: &crate::config::SelectedModel,
) -> Option<u64> {
    let provider_config = ostt_config
        .provider_configs
        .get(&selected_model.provider_id)?;
    provider_config
        .models
        .get(&selected_model.model_id)
        .and_then(|model| model.settings.timeout_secs)
        .or(provider_config.settings.timeout_secs)
}

fn external_profile_config<'a>(
    ostt_config: &'a crate::config::OsttConfig,
    selected_model: &crate::config::SelectedModel,
) -> anyhow::Result<&'a crate::config::ProviderModelConfig> {
    ostt_config
        .provider_configs
        .get(&selected_model.provider_id)
        .and_then(|provider| provider.models.get(&selected_model.model_id))
        .ok_or_else(|| {
            crate::error::ModelNotFound(format!(
                "Unknown external profile: {}/{}",
                selected_model.provider_id, selected_model.model_id
            ))
        })
        .map_err(Into::into)
}

fn missing_api_key_guidance(provider_name: &str) -> String {
    format!(
        "No API key for {provider_name}. Run 'ostt auth' to add an API key, then 'ostt model' to confirm or choose a model."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolved_timeout_secs_prefers_model_over_provider_setting() {
        let config: crate::config::OsttConfig = toml::from_str(
            r#"
            [audio]
            device = "default"

            [openai]
            timeout_secs = 90

            [openai."gpt-4o-transcribe"]
            timeout_secs = 45
            "#,
        )
        .unwrap();
        let model_override = crate::config::SelectedModel {
            provider_id: "openai".to_string(),
            model_id: "gpt-4o-transcribe".to_string(),
        };
        let provider_fallback = crate::config::SelectedModel {
            provider_id: "openai".to_string(),
            model_id: "whisper-1".to_string(),
        };
        assert_eq!(resolved_timeout_secs(&config, &model_override), Some(45));
        assert_eq!(resolved_timeout_secs(&config, &provider_fallback), Some(90));
    }

    #[test]
    fn missing_api_key_guidance_mentions_auth_and_model_steps() {
        let message = missing_api_key_guidance("OpenAI");

        assert!(message.contains("No API key for OpenAI"));
        assert!(message.contains("ostt auth"));
        assert!(message.contains("add an API key"));
        assert!(message.contains("ostt model"));
        assert!(message.contains("confirm or choose a model"));
    }
}
