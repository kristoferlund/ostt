//! Provider credential authentication.

use crate::{config, transcription};
use cliclack::{confirm, intro, note, outro, password, select};
use console::style;
use std::collections::HashSet;
use std::sync::{atomic::AtomicBool, Arc};

/// Ctrl-C must not kill the process mid-prompt: cliclack reads it as a key,
/// cancels the prompt and restores the cursor itself.
fn ignore_ctrl_c() -> std::io::Result<()> {
    signal_hook::flag::register(
        signal_hook::consts::SIGINT,
        Arc::new(AtomicBool::new(false)),
    )
    .map(drop)
}

/// The error for a prompt that got no answer. Only the user cancelling it is a
/// cancellation, which ends quietly; without a terminal to ask in nothing was
/// done, and a script must be told so.
fn prompt_error(what: &str, error: std::io::Error) -> anyhow::Error {
    let problem = match error.kind() {
        std::io::ErrorKind::Interrupted => "was cancelled",
        _ => "needs a terminal",
    };
    anyhow::Error::new(error).context(format!("{what} {problem}"))
}

/// Whether `error` is the user cancelling a prompt, from [`prompt_error`].
pub(crate) fn is_cancelled(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|error| error.kind() == std::io::ErrorKind::Interrupted)
}

/// Handles cloud provider API key management.
pub async fn handle_auth() -> Result<(), anyhow::Error> {
    handle_auth_login(None).await
}

pub async fn handle_auth_login(provider_id: Option<String>) -> Result<(), anyhow::Error> {
    tracing::info!("=== ostt Authentication ===");

    ignore_ctrl_c()?;

    intro(style(" auth ").on_white().black())?;

    let providers = cloud_providers();
    if providers.is_empty() {
        return Err(anyhow::anyhow!("No cloud providers available"));
    }

    let selected_provider = match provider_id {
        Some(provider_id) => provider_by_id(&provider_id, &providers)?,
        None => select_provider("Select provider:", &providers)?,
    };
    let current_api_key = config::get_api_key(selected_provider.id()).ok().flatten();

    let api_key = if current_api_key.is_some() {
        let api_key_prompt = format!(
            "Enter API key for {} (press Enter to keep current):",
            selected_provider.name()
        );
        password(&api_key_prompt)
            .allow_empty()
            .interact()
            .map_err(|e| prompt_error("API key input", e))?
    } else {
        let api_key_prompt = format!("Enter API key for {}:", selected_provider.name());
        password(&api_key_prompt)
            .interact()
            .map_err(|e| prompt_error("API key input", e))?
    };

    let api_key_to_save = if api_key.is_empty() {
        if let Some(key) = current_api_key {
            key
        } else {
            return Err(anyhow::anyhow!("API key cannot be empty"));
        }
    } else {
        api_key
    };

    config::save_api_key(selected_provider.id(), &api_key_to_save)?;

    outro("Credential saved. Run `ostt model` to choose a transcription model.")?;

    tracing::info!(
        "Authentication completed: provider={}",
        selected_provider.id()
    );

    Ok(())
}

pub async fn handle_logout(provider_id: Option<String>) -> Result<(), anyhow::Error> {
    tracing::info!("=== ostt Logout ===");

    ignore_ctrl_c()?;

    intro(style(" auth logout ").on_white().black())?;

    let authorized = config::get_authorized_providers()?;
    let providers = authorized_cloud_providers(&authorized);
    if providers.is_empty() {
        note(
            "No cloud credentials found",
            "Run `ostt auth login` to add credentials.",
        )?;
        return Ok(());
    }

    let selected_provider = match provider_id {
        Some(provider_id) => provider_by_id(&provider_id, &providers)?,
        None => select_provider("Select provider to log out:", &providers)?,
    };
    let confirmed = confirm(format!(
        "Remove stored credential for {}?",
        selected_provider.name()
    ))
    .interact()
    .map_err(|e| prompt_error("Confirmation", e))?;

    if !confirmed {
        outro("Logout cancelled.")?;
        return Ok(());
    }

    config::clear_api_key(selected_provider.id())?;
    let cleared_selection =
        config::clear_selected_model_if(|selected| selected.provider_id == selected_provider.id())?;

    if cleared_selection {
        outro("Credential removed. Active model cleared; run `ostt model` to choose a model.")?;
    } else {
        outro("Credential removed.")?;
    }

    tracing::info!("Logged out provider={}", selected_provider.id());

    Ok(())
}

pub fn handle_auth_list(json: bool) -> Result<(), anyhow::Error> {
    let provider_ids = config::get_authorized_providers()?;

    if json {
        println!("{}", serde_json::to_string_pretty(&provider_ids)?);
        return Ok(());
    }

    if provider_ids.is_empty() {
        println!("No cloud credentials found.");
        return Ok(());
    }

    for provider_id in provider_ids {
        println!("{provider_id}");
    }

    Ok(())
}

pub fn handle_auth_status() -> Result<(), anyhow::Error> {
    let provider_ids = config::get_authorized_providers()?;
    if provider_ids.is_empty() {
        println!("No cloud credentials found.");
    } else {
        println!("Authenticated providers: {}", provider_ids.join(", "));
    }
    Ok(())
}

fn select_provider(
    prompt: &str,
    providers: &[transcription::TranscriptionProvider],
) -> Result<transcription::TranscriptionProvider, anyhow::Error> {
    let mut select_prompt = select(prompt);
    for (i, provider) in providers.iter().enumerate() {
        select_prompt = select_prompt.item(i, provider.name(), "");
    }
    let selected_idx: usize = select_prompt
        .interact()
        .map_err(|e| prompt_error("Selection", e))?;

    Ok(providers[selected_idx].clone())
}

fn provider_by_id(
    provider_id: &str,
    providers: &[transcription::TranscriptionProvider],
) -> Result<transcription::TranscriptionProvider, anyhow::Error> {
    providers
        .iter()
        .find(|provider| provider.id() == provider_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Unknown or unavailable provider: {provider_id}"))
}

fn cloud_providers() -> Vec<transcription::TranscriptionProvider> {
    transcription::TranscriptionProvider::all()
        .iter()
        .filter(|provider| provider.requires_auth())
        .cloned()
        .collect()
}

fn authorized_cloud_providers(
    authorized_provider_ids: &[String],
) -> Vec<transcription::TranscriptionProvider> {
    let authorized: HashSet<&str> = authorized_provider_ids.iter().map(String::as_str).collect();
    cloud_providers()
        .into_iter()
        .filter(|provider| authorized.contains(provider.id()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::transcription::local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct TestHome {
        previous_home: Option<std::ffi::OsString>,
        previous_xdg_config_home: Option<std::ffi::OsString>,
        previous_xdg_data_home: Option<std::ffi::OsString>,
        dir: std::path::PathBuf,
    }

    impl TestHome {
        fn new() -> Self {
            let previous_home = std::env::var_os("HOME");
            let previous_xdg_config_home = std::env::var_os("XDG_CONFIG_HOME");
            let previous_xdg_data_home = std::env::var_os("XDG_DATA_HOME");
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time")
                .as_nanos();
            let dir = std::env::temp_dir().join(format!("ostt-auth-test-{unique}"));
            fs::create_dir_all(&dir).expect("create temp home");
            std::env::set_var("HOME", &dir);
            std::env::set_var("XDG_CONFIG_HOME", dir.join(".config"));
            std::env::set_var("XDG_DATA_HOME", dir.join(".local").join("share"));

            Self {
                previous_home,
                previous_xdg_config_home,
                previous_xdg_data_home,
                dir,
            }
        }
    }

    impl Drop for TestHome {
        fn drop(&mut self) {
            if let Some(previous_home) = self.previous_home.take() {
                std::env::set_var("HOME", previous_home);
            } else {
                std::env::remove_var("HOME");
            }
            if let Some(previous_xdg_config_home) = self.previous_xdg_config_home.take() {
                std::env::set_var("XDG_CONFIG_HOME", previous_xdg_config_home);
            } else {
                std::env::remove_var("XDG_CONFIG_HOME");
            }
            if let Some(previous_xdg_data_home) = self.previous_xdg_data_home.take() {
                std::env::set_var("XDG_DATA_HOME", previous_xdg_data_home);
            } else {
                std::env::remove_var("XDG_DATA_HOME");
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// A cancelled prompt ends quietly with exit 0, so nothing else may count
    /// as one, whatever its message says.
    #[test]
    fn only_a_prompt_the_user_cancelled_counts_as_cancelled() {
        use std::io::ErrorKind;
        let error = |kind: ErrorKind| prompt_error("Confirmation", kind.into());
        assert!(is_cancelled(&error(ErrorKind::Interrupted)));
        assert!(!is_cancelled(&error(ErrorKind::NotConnected)));
        let unknown = provider_by_id("cancelled", &[]).unwrap_err();
        assert!(!is_cancelled(&unknown), "{unknown}");
        assert_eq!(
            error(ErrorKind::NotConnected).to_string(),
            "Confirmation needs a terminal"
        );
    }

    #[test]
    fn login_provider_options_exclude_local() {
        let providers = cloud_providers();

        assert!(!providers.contains(&transcription::TranscriptionProvider::Whisper));
        assert!(providers.contains(&transcription::TranscriptionProvider::OpenAI));
    }

    #[test]
    fn logout_provider_options_include_only_authorized_cloud_providers() {
        let authorized = vec![
            "local".to_string(),
            "openai".to_string(),
            "unknown".to_string(),
        ];

        let providers = authorized_cloud_providers(&authorized);

        assert_eq!(
            providers,
            vec![transcription::TranscriptionProvider::OpenAI]
        );
    }

    #[test]
    fn saving_api_key_preserves_unrelated_credentials() {
        let _guard = test_env_lock();
        let _home = TestHome::new();

        config::save_api_key("openai", "old-openai").expect("save openai");
        config::save_api_key("groq", "groq-key").expect("save groq");
        config::save_api_key("openai", "new-openai").expect("update openai");

        assert_eq!(
            config::get_api_key("openai").expect("get openai"),
            Some("new-openai".to_string())
        );
        assert_eq!(
            config::get_api_key("groq").expect("get groq"),
            Some("groq-key".to_string())
        );
    }

    #[test]
    fn api_keys_saved_at_the_same_time_are_all_kept() {
        let _guard = test_env_lock();
        let _home = TestHome::new();

        std::thread::scope(|scope| {
            for thread in 0..4 {
                scope.spawn(move || {
                    for key in 0..10 {
                        config::save_api_key(&format!("p{thread}-{key}"), "sk").expect("save");
                    }
                });
            }
        });
        let saved = config::get_authorized_providers().expect("list providers");
        assert_eq!(saved.len(), 40, "{saved:?}");
        // `auth list` prints them in this order, the same on every run.
        assert!(saved.is_sorted(), "{saved:?}");
    }

    #[test]
    fn logout_clears_selected_model_only_for_matching_provider() {
        let _guard = test_env_lock();
        let _home = TestHome::new();

        config::save_selected_model("openai", "whisper-1").expect("save selected model");

        let log_out = |provider: &str| {
            config::clear_selected_model_if(|selected| selected.provider_id == provider)
                .expect("clear selection")
        };
        assert!(!log_out("groq"));
        assert!(config::get_selected_model_entry()
            .expect("load selected model")
            .is_some());

        assert!(log_out("openai"));
        assert!(config::get_selected_model_entry()
            .expect("load selected model")
            .is_none());
    }
}
