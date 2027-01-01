//! Post-process a transcription from history, or text read from stdin.
//!
//! Loads the text, optionally shows the action picker, executes the selected
//! action, and outputs the result.

use super::output;
use crate::config;
use crate::history::HistoryManager;
use crate::keywords;
use crate::process;

use anyhow::Context;

use std::io::Read;

/// Where `ostt process` gets the text it processes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessSource {
    /// A history entry: 1 = most recent, None = most recent.
    History(Option<usize>),
    /// Text read from stdin (`ostt process - ACTION`). History is not read,
    /// so text that another transcription saved meanwhile cannot be
    /// processed by mistake.
    Stdin,
}

/// Handles post-processing of a transcription from history or of text on stdin.
///
/// Loads the text, selects a processing action (via picker or direct ID),
/// executes the action, and outputs the result.
///
/// # Arguments
/// * `source` - A history entry, or stdin
/// * `action_id` - Optional positional action ID to skip the picker
/// * `clipboard` - If true, copy result to clipboard instead of stdout
/// * `output_file` - Optional file path to write result to instead of stdout
/// * `attachment` - Optional image passed to an AI action along with the text
pub async fn handle_process(
    config_data: &config::OsttConfig,
    source: ProcessSource,
    action_id: Option<String>,
    clipboard: bool,
    paste: bool,
    output_file: Option<String>,
    attachment: Option<&std::path::Path>,
) -> Result<(), anyhow::Error> {
    tracing::info!("=== ostt Process Command ===");

    if config_data.process.actions.is_empty() {
        return Err(anyhow::anyhow!(
            "No process actions configured. Add actions to ~/.config/ostt/ostt.toml"
        ));
    }

    let (text, described) = match source {
        ProcessSource::History(index) => {
            let data_dir = crate::app_dirs::data_dir();
            let mut history_manager = HistoryManager::new(&data_dir)?;
            let n = index.unwrap_or(1);
            let transcription = history_manager
                .get_transcription_by_index(n)?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "No transcription found at index {n}. Use 'ostt history' to see available transcriptions."
                    )
                })?;
            (transcription.text, format!("transcription #{n}"))
        }
        ProcessSource::Stdin => {
            let mut input = String::new();
            std::io::stdin()
                .read_to_string(&mut input)
                .map_err(|e| anyhow::anyhow!("Could not read the text from stdin: {e}"))?;
            (stdin_text(input)?, "text from stdin".to_string())
        }
    };

    // Determine which action to use and whether the picker was shown
    let (action, picker_was_shown) = if let Some(ref id) = action_id {
        let a = config_data
            .process
            .get_action(id)
            .ok_or_else(|| {
                crate::error::InvalidArguments::new(format!(
                    "Unknown action '{id}'. Use 'ostt process list' to see available actions."
                ))
            })?
            .clone();
        (a, false)
    } else {
        // Show action picker
        match process::process_view::show_action_picker(&config_data.process.actions)? {
            process::process_view::PickerResult::Selected(selected_id) => {
                let a = config_data
                    .process
                    .get_action(&selected_id)
                    .expect("Picker returned an ID not in config")
                    .clone();
                (a, true)
            }
            process::process_view::PickerResult::Cancelled => {
                return Ok(());
            }
        }
    };

    tracing::info!("Executing action '{}' on {described}", action.id);

    // Load keywords
    let keywords = keywords::load_keywords()?;

    // Use animation if the picker was shown (we're in a TUI flow),
    // otherwise execute directly (no TUI was started)
    let result = if picker_was_shown {
        match process::execute_action_with_animation(
            &config_data.process.agents,
            &action,
            &text,
            &keywords,
            attachment,
        )
        .await?
        {
            Some(r) => r,
            None => {
                // User cancelled during processing
                return Ok(());
            }
        }
    } else {
        process::execute_action(
            &config_data.process.agents,
            &action,
            &text,
            &keywords,
            attachment,
        )
        .await?
    };

    output::write_text(
        &result,
        output_file,
        clipboard,
        paste,
        &config_data.output.paste,
        "Processed result",
    )?;

    tracing::info!("=== ostt Process Command Completed ===");
    Ok(())
}

pub fn handle_process_list(
    config_data: &config::OsttConfig,
    json: bool,
) -> Result<(), anyhow::Error> {
    let process = &config_data.process;

    // A JSON list is empty rather than an error, for programs reading it.
    if json {
        let actions: Vec<_> = process
            .actions
            .iter()
            .map(|action| {
                let mut entry = serde_json::json!({
                    "id": action.id,
                    "name": action.name,
                    "description": action.description,
                    "images": process.takes_images(action),
                    "prompt_in_args": false,
                });
                if let crate::config::ActionDetails::Ai {
                    tool: Some(tool), ..
                } = &action.details
                {
                    // The agent as ostt runs it, with process.default_tool
                    // applied, so callers need not read the config.
                    match process.agents.resolve(tool) {
                        Ok(agent) => entry["prompt_in_args"] = agent.prompt_in_args().into(),
                        Err(error) => entry["error"] = error.to_string().into(),
                    }
                }
                entry
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&actions)?);
        return Ok(());
    }

    if process.actions.is_empty() {
        return Err(anyhow::anyhow!(
            "No process actions configured. Add actions to ~/.config/ostt/ostt.toml"
        ));
    }
    for action in &process.actions {
        println!("{} — {}", action.id, action.name);
    }

    Ok(())
}

/// Adds the action defined in `file`, or on stdin, to `ostt.toml`.
pub fn handle_process_add(
    id: &str,
    file: Option<&std::path::Path>,
    replace: bool,
) -> Result<(), anyhow::Error> {
    let definition = match file.filter(|file| *file != std::path::Path::new("-")) {
        Some(file) => std::fs::read_to_string(file)
            .with_context(|| format!("Could not read {}", file.display()))?,
        None => std::io::read_to_string(std::io::stdin().lock())
            .context("Could not read the action from stdin")?,
    };
    config::add_process_action(id, &definition, replace)
}

pub fn handle_process_show(
    config_data: &config::OsttConfig,
    id: &str,
) -> Result<(), anyhow::Error> {
    let action = config_data.process.get_action(id).ok_or_else(|| {
        anyhow::anyhow!("Unknown action '{id}'. Use 'ostt process list' to see available actions.")
    })?;
    println!(
        "{}",
        serde_json::to_string_pretty(&action.definition()).context("Could not print the action")?
    );
    Ok(())
}

/// The text to process from what was read on stdin: without the trailing
/// newline a shell pipeline adds, and an error if nothing is left.
fn stdin_text(mut input: String) -> Result<String, anyhow::Error> {
    while input.ends_with('\n') || input.ends_with('\r') {
        input.pop();
    }
    if input.trim().is_empty() {
        return Err(anyhow::anyhow!("No text to process: stdin was empty."));
    }
    Ok(input)
}

#[cfg(test)]
mod tests {
    use super::stdin_text;

    #[test]
    fn stdin_text_drops_trailing_newlines_only() {
        assert_eq!(
            stdin_text("  Hello\nworld\n\r\n".into()).unwrap(),
            "  Hello\nworld"
        );
        assert_eq!(stdin_text("Hello".into()).unwrap(), "Hello");
    }

    #[test]
    fn stdin_text_rejects_empty_input() {
        assert!(stdin_text(String::new()).is_err());
        assert!(stdin_text(" \n\n".into()).is_err());
    }
}
