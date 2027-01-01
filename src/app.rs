//! Application orchestration and command routing.
//!
//! Handles command-line argument parsing and delegates to appropriate command handlers.

use crate::commands;
use crate::logging;
use anyhow::anyhow;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};
use clap_complete::{generate, Shell};
use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

/// Suppress ALSA library warnings that are not relevant to the user.
/// These warnings come from the cpal audio library and don't indicate actual errors.
#[allow(dead_code)]
fn suppress_alsa_warnings() {
    // Set ALSA_CARD to a dummy value to suppress "Unknown PCM" warnings
    if env::var("ALSA_CARD").is_err() {
        env::set_var("ALSA_CARD", "dummy");
    }
}

/// Creates the default config on first run and moves older config content
/// into place. Called early in the startup sequence, before command handling.
///
/// An existing config is never rewritten on upgrade: unknown or retired
/// content is skipped when the config loads, so there is nothing to migrate.
async fn check_and_run_setup() -> Result<(), anyhow::Error> {
    let config_path = crate::app_dirs::config_path()?;
    if !config_path.exists() {
        tracing::info!("No config found; creating {}", config_path.display());
        crate::setup::run_setup().map_err(|e| {
            tracing::error!("Setup failed: {e}");
            anyhow!("Setup failed: {e}")
        })?;
    }

    // A failed move leaves keywords.txt in place for the next run; it must not
    // stop the command the user asked for.
    if let Err(error) = crate::keywords::migrate_keywords_file(&crate::app_dirs::config_dir()) {
        tracing::warn!("Could not move keywords.txt into ostt.toml: {error}");
    }

    Ok(())
}

fn load_config() -> anyhow::Result<crate::config::OsttConfig> {
    crate::config::OsttConfig::load().map_err(|err| {
        tracing::error!("Failed to load configuration: {err}");
        anyhow!("Configuration error: {err}\nPlease check your ~/.config/ostt/ostt.toml file and try again.")
    })
}

/// Package version plus the build-variant suffix (`-cuda`, `-cuda13`,
/// `-vulkan`), assembled by `build.rs`.
const VERSION: &str = env!("OSTT_VERSION");

/// A terminal-based speech-to-text recorder with real-time waveform visualization
#[derive(Parser)]
#[command(name = "ostt")]
#[command(version = VERSION)]
#[command(about = "\n\n┏┓┏╋╋ \n┗┛┛┗┗")]
#[command(
    long_about = "\n\n┏┓┏╋╋ \n┗┛┛┗┗\n\nA terminal-based speech-to-text recorder with real-time waveform visualization\nand automatic transcription support.\n\nDEFAULT COMMAND:\n    If no command is specified, 'record' is used by default.\n    Record options (-c, --paste, -o, -p, -m, --format, --param) can be used\n    without explicitly saying 'record'.\n\nEXAMPLES:\n    ostt -c                                    Record and copy to clipboard\n    ostt --paste                               Record and paste into the focused app\n    ostt -p clean -c                           Record, run a processing action, and copy\n    ostt transcribe meeting.mp3                Transcribe an audio file\n    ostt transcribe - --stream --format jsonl  Stream live 16 kHz PCM from stdin\n    ostt retry -m whisper/turbo                Re-transcribe last recording with another model\n    ostt model                                 Choose or download local and cloud models\n    ostt daemon start                          Keep the active local model loaded in memory\n    ostt launch --paste                        Open the global hotkey popup recorder"
)]
#[command(
    after_help = "CONFIGURATION:\n    Config file:        ~/.config/ostt/ostt.toml\n    Logs:               ~/.local/state/ostt/ostt.log.*\n\nRun 'ostt <command> --help' for command options and examples.\nDocs: https://ostt.ai"
)]
struct Cli {
    /// Copy transcription to clipboard instead of stdout
    #[arg(short, long)]
    clipboard: bool,

    /// Paste transcription into the focused app
    #[arg(long)]
    paste: bool,

    /// Write transcription to file instead of stdout
    #[arg(short, long, value_name = "FILE", value_hint = ValueHint::FilePath)]
    output: Option<String>,

    /// Enable processing after transcription. If the action fails, the unprocessed
    /// transcription is output instead and ostt exits with status 3.
    #[arg(short = 'p', long = "process", value_name = "ACTION", num_args = 0..=1, default_missing_value = "")]
    process: Option<String>,

    /// Image to send to the processing action (AI actions get the image,
    /// bash actions its path in OSTT_ATTACHMENT)
    #[arg(long, value_name = "FILE", requires = "process", value_parser = parse_attachment)]
    attach: Option<PathBuf>,

    /// Override transcription model for this run
    #[arg(short = 'm', long = "model", value_name = "PROVIDER/MODEL")]
    model: Option<String>,

    /// Output format (record default command, defaults to text)
    #[arg(long, value_enum)]
    format: Option<OutputFormat>,

    /// Override a transcription param for this run, as key=value
    #[arg(long = "param", value_name = "KEY=VALUE", global = true)]
    params: Vec<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

impl OutputFormat {
    fn is_json(self) -> bool {
        matches!(self, Self::Json)
    }

    fn as_arg(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ListFormat {
    Table,
    Json,
}

impl ListFormat {
    fn is_json(self) -> bool {
        matches!(self, Self::Json)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum DownloadFormat {
    Text,
    Jsonl,
}

impl DownloadFormat {
    fn is_jsonl(self) -> bool {
        matches!(self, Self::Jsonl)
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Record audio with real-time visualization (default)
    ///
    /// Press Enter to transcribe, Space to pause/resume, Escape/q to cancel.
    /// By default, transcription outputs to stdout for piping to other commands.
    #[command(visible_alias = "r")]
    Record {
        /// Copy transcription to clipboard instead of stdout
        #[arg(short, long)]
        clipboard: bool,

        /// Paste transcription into the focused app
        #[arg(long)]
        paste: bool,

        /// Write transcription to file instead of stdout
        #[arg(short, long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        output: Option<String>,

        /// Enable processing after transcription. Optionally specify action ID to skip picker.
        /// If the action fails, the unprocessed transcription is output instead and ostt exits with status 3.
        #[arg(short = 'p', long = "process", value_name = "ACTION", num_args = 0..=1, default_missing_value = "")]
        process: Option<String>,

        /// Image to send to the processing action (AI actions get the image,
        /// bash actions its path in OSTT_ATTACHMENT)
        #[arg(long, value_name = "FILE", requires = "process", value_parser = parse_attachment)]
        attach: Option<PathBuf>,

        /// Override transcription model for this run
        #[arg(short = 'm', long = "model", value_name = "PROVIDER/MODEL")]
        model: Option<String>,

        /// Output format (defaults to text)
        #[arg(long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Retry transcription of a previous recording
    ///
    /// Re-transcribe a recording using the current model/provider settings.
    /// Useful when transcription failed or you want to try a different model.
    Retry {
        /// Recording index (1 = most recent, 2 = second most recent, etc.)
        #[arg(value_name = "N")]
        index: Option<usize>,

        /// Copy transcription to clipboard instead of stdout
        #[arg(short, long)]
        clipboard: bool,

        /// Paste transcription into the focused app
        #[arg(long)]
        paste: bool,

        /// Write transcription to file instead of stdout
        #[arg(short, long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        output: Option<String>,

        /// Enable processing after transcription. Optionally specify action ID to skip picker.
        /// If the action fails, the unprocessed transcription is output instead and ostt exits with status 3.
        #[arg(short = 'p', long = "process", value_name = "ACTION", num_args = 0..=1, default_missing_value = "")]
        process: Option<String>,

        /// Image to send to the processing action (AI actions get the image,
        /// bash actions its path in OSTT_ATTACHMENT)
        #[arg(long, value_name = "FILE", requires = "process", value_parser = parse_attachment)]
        attach: Option<PathBuf>,

        /// Override transcription model for this run
        #[arg(short = 'm', long = "model", value_name = "PROVIDER/MODEL")]
        model: Option<String>,

        /// Output format
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        format: OutputFormat,
    },

    /// Transcribe a pre-recorded audio file or audio on stdin
    ///
    /// Transcribe an existing audio file, or pass '-' to read audio from stdin,
    /// using the configured provider/model. Supports the same output options as
    /// record and retry.
    #[command(
        visible_alias = "t",
        after_help = "EXAMPLES:\n    ostt transcribe recording.ogg\n    ostt transcribe voice-memo.mp3 -c\n    ostt transcribe meeting.wav -o transcript.txt\n    ostt transcribe - < recording.wav\n    ostt transcribe - --input-format s16le --sample-rate 16000 < raw.pcm\n    ostt transcribe - --stream --format jsonl < raw.pcm"
    )]
    Transcribe {
        /// Path to the audio file to transcribe, or '-' to read audio from stdin
        #[arg(value_name = "FILE")]
        file: PathBuf,

        /// Raw audio input format (omit for encoded container formats like WAV, MP3, OGG)
        #[arg(long, value_enum)]
        input_format: Option<commands::transcribe::AudioInputFormat>,

        /// Sample rate in Hz for raw PCM input (default: 16000, mono)
        #[arg(
            long,
            value_name = "HZ",
            requires = "input_format",
            value_parser = parse_sample_rate
        )]
        sample_rate: Option<u32>,

        /// Keep a copy of the audio with OSTT's recordings, where `ostt retry` and
        /// `ostt replay` find it. Only the newest recordings are kept.
        #[arg(long)]
        save_recording: bool,

        /// Transcribe 16 kHz mono s16le PCM from stdin as it arrives, printing
        /// partial and final results as JSON lines (requires `-` and `--format jsonl`)
        #[arg(long)]
        stream: bool,

        /// Copy transcription to clipboard instead of stdout
        #[arg(short, long)]
        clipboard: bool,

        /// Paste transcription into the focused app
        #[arg(long)]
        paste: bool,

        /// Write transcription to file instead of stdout
        #[arg(short, long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        output: Option<String>,

        /// Enable processing after transcription. Optionally specify action ID to skip picker.
        /// If the action fails, the unprocessed transcription is output instead and ostt exits with status 3.
        #[arg(short = 'p', long = "process", value_name = "ACTION", num_args = 0..=1, default_missing_value = "")]
        process: Option<String>,

        /// Image to send to the processing action (AI actions get the image,
        /// bash actions its path in OSTT_ATTACHMENT)
        #[arg(long, value_name = "FILE", requires = "process", value_parser = parse_attachment)]
        attach: Option<PathBuf>,

        /// Override transcription model for this run
        #[arg(short = 'm', long = "model", value_name = "PROVIDER/MODEL")]
        model: Option<String>,

        /// Output format (jsonl requires --stream)
        #[arg(
            long,
            value_enum,
            default_value_t = commands::transcribe::TranscribeFormat::Text,
            requires_if("jsonl", "stream")
        )]
        format: commands::transcribe::TranscribeFormat,
    },

    /// Replay a previous recording using system audio player
    ///
    /// Play back the audio of a previous recording without transcribing.
    /// Uses open (macOS) or mpv/cvlc/ffplay/paplay/xdg-open (Linux).
    #[command(visible_alias = "rp")]
    Replay {
        /// Recording index (1 = most recent, 2 = second most recent, etc.)
        #[arg(value_name = "N")]
        index: Option<usize>,
    },

    /// Manage cloud provider credentials
    ///
    /// Configure or remove AI provider credentials.
    #[command(visible_alias = "a")]
    Auth {
        #[command(subcommand)]
        command: Option<AuthCommand>,
    },

    /// Choose and manage cloud or local transcription models
    ///
    /// Opens an interactive model picker with Local, Local Streaming, and Cloud
    /// tabs. Download and activate local models, start or stop the daemon, select
    /// cloud models from authenticated providers, or add a custom local model.
    #[command(name = "model")]
    Model {
        #[command(subcommand)]
        command: Option<ModelCommand>,
    },

    /// View and browse transcription history
    ///
    /// Browse previous transcriptions, select one to copy to clipboard.
    /// Use arrow keys to navigate, Enter to copy, Esc to exit.
    #[command(visible_alias = "h")]
    History {
        #[command(subcommand)]
        command: Option<HistoryCommand>,
    },

    /// Manage keywords for improved transcription accuracy
    ///
    /// Add technical terms, names, or domain-specific vocabulary to help
    /// the AI transcribe more accurately.
    #[command(visible_alias = "k")]
    #[command(name = "keyword")]
    Keyword {
        #[command(subcommand)]
        command: Option<KeywordCommand>,
    },

    /// Manage deterministic text replace rules
    ///
    /// Configure final-text replace rules for casing, acronyms, product names,
    /// and common transcription corrections.
    Replace,

    /// List the agents AI processing actions can run
    ///
    /// Built-in agents, and those added or replaced in [process.agents] in
    /// ostt.toml. An AI action names one with `tool = "<id>"`.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },

    /// Open configuration file in your preferred editor
    ///
    /// Edit audio settings, provider options, and other configuration.
    /// Uses $EDITOR environment variable or falls back to nano/vim.
    #[command(visible_alias = "c")]
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },

    /// Show recent log entries from the application
    ///
    /// Display the last 50 lines of the most recent log file.
    /// Useful for troubleshooting issues.
    Logs {
        #[command(subcommand)]
        command: Option<LogsCommand>,
    },

    /// Post-process a transcription from history
    ///
    /// Run a processing action on an existing transcription.
    /// Shows the action picker if no action is specified.
    ///
    #[command(
        after_help = "EXAMPLES:\n    ostt process                      Process most recent, show picker\n    ostt process clean                Process most recent with the clean action\n    ostt process 5                    Process #5, show picker\n    ostt process 5 clean -c           Process #5 with clean, copy to clipboard\n    ostt process - clean              Process text read from stdin\n    ostt process list                 List configured actions\n    ostt process add clean clean.toml Add the action in clean.toml as 'clean'\n    ostt process show clean           Show an action as JSON"
    )]
    #[command(visible_alias = "p", args_conflicts_with_subcommands = true)]
    Process {
        #[command(subcommand)]
        command: Option<ProcessCommand>,

        /// History index, action ID, or - to read the text from stdin (then
        /// ACTION is required)
        #[arg(value_name = "INDEX_OR_ACTION")]
        index_or_action: Option<String>,

        /// Action ID when the first argument is a history index
        #[arg(value_name = "ACTION")]
        action: Option<String>,

        /// Copy result to clipboard instead of stdout (shadows global -c)
        #[arg(short, long)]
        clipboard: bool,

        /// Paste result into the focused app
        #[arg(long)]
        paste: bool,

        /// Write result to file instead of stdout (shadows global -o)
        #[arg(short, long, value_name = "FILE", value_hint = ValueHint::FilePath)]
        output: Option<String>,

        /// Image to send to the action (AI actions get the image, bash actions
        /// its path in OSTT_ATTACHMENT)
        #[arg(long, value_name = "FILE", value_parser = parse_attachment)]
        attach: Option<PathBuf>,

        /// Output format for `ostt process list`
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },

    /// Launch ostt in a popup terminal window
    ///
    /// Spawns a terminal emulator with ostt running inside it. Pressing the
    /// same hotkey again (re-running `ostt launch`) sends SIGUSR1 to the
    /// running ostt process, which finishes recording and triggers transcription.
    ///
    /// Configure window settings in ~/.config/ostt/ostt.toml under [popup].
    #[command(
        visible_alias = "l",
        after_help = "EXAMPLES:\n    ostt launch --paste             Record, transcribe, paste into focused app\n    ostt launch -c                  Record, transcribe, copy to clipboard\n    ostt launch -c -p clean         Record, transcribe, clean, copy\n    ostt launch -- -c -p translate  Pass flags through to the popup instance"
    )]
    Launch {
        /// Arguments to pass to the ostt instance (e.g. "-c", "-p clean")
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Generate shell completion script
    ///
    /// Generate completion script for your shell. Save the output to your
    /// shell's completion directory or source it directly.
    #[command(
        after_help = "EXAMPLES:\n    ostt completions bash > ostt.bash\n    ostt completions zsh > _ostt\n    ostt completions fish > ostt.fish\n    ostt completions install bash"
    )]
    Completions {
        /// The shell to generate completions for
        #[arg(value_enum)]
        shell: Option<Shell>,
        #[command(subcommand)]
        command: Option<CompletionsCommand>,
    },

    /// Paste text read from stdin into the focused application
    ///
    /// Uses `[output.paste]` from ostt.toml (paste_key, clipboard restore, and
    /// Wayland/X11/macOS paste backend). Intended for integrations that check
    /// window focus before pasting.
    Paste,

    /// Manage the local model daemon
    ///
    /// The daemon keeps a local model (Whisper, Parakeet, Moonshine, or Voxtral)
    /// loaded in memory so transcriptions start instantly instead of reloading the
    /// model on every call. It always serves the currently active model
    /// (configured with `ostt model`).
    #[command(
        visible_alias = "d",
        after_help = "EXAMPLES:\n    ostt daemon start        Start the daemon for the active local model\n    ostt daemon stop         Stop the running daemon\n    ostt daemon restart      Restart with the current active local model\n    ostt daemon status       Show running status and service info\n    ostt daemon install      Install as a login service (auto-start)\n    ostt daemon uninstall    Remove the login service"
    )]
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },
}

#[derive(Subcommand)]
enum ModelCommand {
    /// List available transcription models
    List {
        /// Filter by provider ID
        #[arg(long)]
        provider: Option<String>,
        /// Show only downloaded local models
        #[arg(long)]
        installed: bool,
        /// Output format
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },
    /// Show the currently selected transcription model
    Current {
        /// Output format
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },
    /// List supported transcription params for a transcription model
    Params {
        /// Model to inspect. Defaults to the currently selected model.
        #[arg(value_name = "PROVIDER/MODEL")]
        model: Option<String>,
        /// Output format
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },
    /// Select the active transcription model
    Select {
        #[arg(value_name = "PROVIDER/MODEL")]
        model: String,
    },
    /// Manage local transcription models
    Local {
        #[command(subcommand)]
        command: LocalModelCommand,
    },
}

#[derive(Subcommand)]
enum LocalModelCommand {
    /// Download a local model
    Download {
        #[arg(value_name = "MODEL_ID|PROVIDER/MODEL")]
        model_id: String,
        /// Output format
        #[arg(long, value_enum, default_value_t = DownloadFormat::Text)]
        format: DownloadFormat,
    },
    /// Remove a downloaded local model
    Remove {
        #[arg(value_name = "MODEL_ID|PROVIDER/MODEL")]
        model_id: String,
    },
}

#[derive(Subcommand)]
enum AgentCommand {
    /// List agents, whether each is installed and takes images
    List {
        /// Output format
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },
    /// List the models an agent offers, one per line, if it can list them
    Models {
        /// Agent id, as in `ostt agent list`
        id: String,
    },
}

#[derive(Subcommand)]
enum KeywordCommand {
    /// List transcription keywords
    List {
        /// Output format
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },
    /// Add transcription keywords
    Add {
        #[arg(value_name = "KEYWORD", required = true)]
        keywords: Vec<String>,
    },
    /// Remove transcription keywords
    Remove {
        #[arg(value_name = "KEYWORD", required = true)]
        keywords: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ProcessCommand {
    /// Add a processing action to ostt.toml
    ///
    /// The definition has the keys of a [process.actions.<id>] table in
    /// ostt.toml, as TOML without that header or as JSON.
    Add {
        /// ID of the action, as in `ostt process <ID>`
        #[arg(value_name = "ID")]
        id: String,

        /// File with the definition; stdin if it is left out or -
        #[arg(value_name = "FILE", value_hint = ValueHint::FilePath)]
        file: Option<PathBuf>,

        /// Replace the action if it already exists
        #[arg(long)]
        replace: bool,
    },
    /// Show an action's definition as JSON, which `add` reads
    Show {
        #[arg(value_name = "ID")]
        id: String,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Print the config file path
    Path,
    /// List audio input devices for config selection
    ListDevices,
}

#[derive(Subcommand)]
enum LogsCommand {
    /// Follow the latest log file
    Follow,
    /// Print the latest log file path
    Path,
}

#[derive(Subcommand)]
enum HistoryCommand {
    /// List transcription history
    List {
        /// Limit to N most recent entries
        #[arg(long)]
        limit: Option<usize>,
        /// Output format
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },
    /// Show a transcription from history
    Show {
        /// History index (1 = most recent)
        #[arg(value_name = "N")]
        index: Option<usize>,
    },
    /// Copy a transcription from history to clipboard
    Copy {
        /// History index (1 = most recent)
        #[arg(value_name = "N")]
        index: Option<usize>,
    },
}

#[derive(Subcommand)]
enum CompletionsCommand {
    /// Install completions to the standard system directory
    Install {
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(clap::Subcommand)]
enum DaemonCommand {
    /// Start the daemon for the active local model
    Start,
    /// Stop the running daemon
    Stop,
    /// Restart the daemon with the currently active local model
    Restart,
    /// Show daemon status (running, model, PID, service)
    Status,
    /// Install daemon as a login service (auto-start on login)
    Install,
    /// Remove the daemon login service
    Uninstall,
    /// [Internal] Run the daemon process — used by the service manager and daemon start
    #[command(hide = true)]
    Run {
        /// Model ID to load (defaults to the currently active local model)
        #[arg(long)]
        model_id: Option<String>,
        /// Exit after this many seconds of inactivity (omit for no timeout)
        #[arg(long)]
        idle_timeout_secs: Option<u64>,
    },
}

#[derive(Subcommand)]
enum AuthCommand {
    /// Add or update a cloud provider credential
    Login {
        /// Provider ID to log in to
        provider: Option<String>,
    },
    /// Remove a cloud provider credential
    Logout {
        /// Provider ID to log out from
        provider: Option<String>,
    },
    /// List authenticated providers
    List {
        /// Output format
        #[arg(long, value_enum, default_value_t = ListFormat::Table)]
        format: ListFormat,
    },
    /// Show authentication status
    Status,
}

fn parse_sample_rate(value: &str) -> Result<u32, String> {
    let rate: u32 = value
        .parse()
        .map_err(|_| format!("invalid sample rate '{value}': expected a positive integer in Hz"))?;
    if rate == 0 || rate > commands::transcribe::MAX_PCM_SAMPLE_RATE {
        return Err(format!(
            "sample rate must be between 1 and {} Hz",
            commands::transcribe::MAX_PCM_SAMPLE_RATE
        ));
    }
    Ok(rate)
}

/// Parses `--attach`: the file must exist and be a supported image. The path
/// is made absolute, as `ostt launch` passes it to a popup that may start in
/// another directory.
fn parse_attachment(value: &str) -> Result<PathBuf, String> {
    let path = std::path::absolute(value).map_err(|e| format!("invalid path {value}: {e}"))?;
    if !path.is_file() {
        return Err(format!("file not found: {value}"));
    }
    crate::process::image_media_type(&path).map_err(|e| e.to_string())?;
    Ok(path)
}

/// A top-level `--attach` belongs to the default record command (or `launch`);
/// before another subcommand it would be silently ignored.
fn check_top_level_attach(cli: &Cli) -> anyhow::Result<()> {
    if cli.attach.is_some() && !matches!(cli.command, None | Some(Commands::Launch { .. })) {
        return Err(crate::error::InvalidArguments::new(
            "Put --attach after the subcommand, next to its --process.",
        )
        .into());
    }
    Ok(())
}

/// Gives `retry`, `transcribe` and `process` the output and processing flags
/// written before them, as `record` and `--model` already work. A flag after
/// the subcommand wins over the same one before it.
fn merge_top_level_flags(cli: &mut Cli) {
    let (clipboard, paste, output) = match &mut cli.command {
        Some(
            Commands::Retry {
                clipboard,
                paste,
                output,
                process,
                ..
            }
            | Commands::Transcribe {
                clipboard,
                paste,
                output,
                process,
                ..
            },
        ) => {
            *process = process.take().or(cli.process.take());
            (clipboard, paste, output)
        }
        Some(Commands::Process {
            clipboard,
            paste,
            output,
            ..
        }) => (clipboard, paste, output),
        _ => return,
    };
    *clipboard |= cli.clipboard;
    *paste |= cli.paste;
    *output = output.take().or(cli.output.take());
}

/// Reconstructs the argument list forwarded to the spawned `ostt` instance by
/// `ostt launch`. Top-level flags are consumed by clap before reaching `Launch`'s
/// `args`, so they are re-injected here.
fn build_launch_args(cli: &Cli, args: &[String]) -> Vec<String> {
    let mut full_args = Vec::with_capacity(args.len() + 8);
    for param in &cli.params {
        full_args.push("--param".to_string());
        full_args.push(param.clone());
    }
    if let Some(format) = cli.format {
        full_args.push("--format".to_string());
        full_args.push(format.as_arg().to_string());
    }
    if let Some(ref model) = cli.model {
        full_args.push("-m".to_string());
        full_args.push(model.clone());
    }
    if let Some(ref out) = cli.output {
        full_args.push("-o".to_string());
        full_args.push(out.clone());
    }
    if cli.paste {
        full_args.push("--paste".to_string());
    }
    if cli.clipboard {
        full_args.push("-c".to_string());
    }
    if let Some(ref attach) = cli.attach {
        full_args.push("--attach".to_string());
        full_args.push(attach.to_string_lossy().into_owned());
    }
    if let Some(ref process) = cli.process {
        if process.is_empty() {
            // Use `--process=` instead of bare `-p` so a following subcommand
            // (e.g. `record`) is not consumed as an action ID.
            full_args.push("--process=".to_string());
        } else {
            full_args.push("-p".to_string());
            full_args.push(process.clone());
        }
    }
    full_args.extend(args.iter().cloned());
    full_args
}

/// Validates CLI argument combinations that clap attributes cannot express
/// directly, returning a clap error (exit code 2) on conflict.
fn validate_cli(cli: &Cli) -> Result<(), clap::Error> {
    validate_cli_inner(cli, true)
}

fn validate_cli_inner(cli: &Cli, validate_launch: bool) -> Result<(), clap::Error> {
    if cli.format.is_some()
        && !matches!(
            cli.command,
            None | Some(Commands::Record { .. } | Commands::Launch { .. })
        )
    {
        return Err(Cli::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            "Put --format after the subcommand.",
        ));
    }

    if cli.process.is_some()
        && matches!(&cli.command, Some(Commands::Process { index_or_action, .. })
            if index_or_action.as_deref() != Some("list"))
    {
        return Err(Cli::command().error(
            clap::error::ErrorKind::ArgumentConflict,
            "'ostt process' takes the action without -p, e.g. 'ostt process 1 clean'.",
        ));
    }

    if let Some(Commands::Launch { args }) = &cli.command {
        if validate_launch {
            let full_args = build_launch_args(cli, args);
            match Cli::try_parse_from(
                std::iter::once("ostt").chain(full_args.iter().map(String::as_str)),
            ) {
                Ok(mut launched) => {
                    merge_top_level_flags(&mut launched);
                    return validate_cli_inner(&launched, false);
                }
                Err(err) if err.exit_code() != 0 => return Err(err),
                Err(_) => return Ok(()),
            }
        }
        return Ok(());
    }

    let (json_format_flag, process) = match &cli.command {
        None => (
            cli.format
                .unwrap_or(OutputFormat::Text)
                .is_json()
                .then_some("--format json"),
            cli.process.as_deref(),
        ),
        Some(Commands::Record {
            format, process, ..
        }) => (
            (*format)
                .or(cli.format)
                .unwrap_or(OutputFormat::Text)
                .is_json()
                .then_some("--format json"),
            process.as_deref().or(cli.process.as_deref()),
        ),
        Some(Commands::Retry {
            format, process, ..
        }) => (
            format.is_json().then_some("--format json"),
            process.as_deref(),
        ),
        Some(Commands::Transcribe {
            format, process, ..
        }) => (format.json_flag(), process.as_deref()),
        _ => (None, None),
    };

    if let Some(flag) = json_format_flag {
        if process == Some("") {
            return Err(Cli::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                format!("Cannot combine {flag} with the interactive action picker (-p without an action). Pass an action ID, e.g. '-p clean'."),
            ));
        }
    }

    if let Some(Commands::Transcribe {
        file,
        sample_rate,
        stream,
        format,
        ..
    }) = &cli.command
    {
        let from_stdin = file == std::path::Path::new("-");
        if from_stdin && process == Some("") {
            return Err(Cli::command().error(
                clap::error::ErrorKind::ArgumentConflict,
                "Cannot combine stdin audio ('-') with the interactive action picker (-p without an action). Pass an action ID, e.g. '-p clean'.",
            ));
        }
        if *stream {
            if !from_stdin {
                return Err(Cli::command().error(
                    clap::error::ErrorKind::ArgumentConflict,
                    "--stream reads audio from stdin; pass '-' as the file.",
                ));
            }
            if *format != commands::transcribe::TranscribeFormat::Jsonl {
                return Err(Cli::command().error(
                    clap::error::ErrorKind::MissingRequiredArgument,
                    "--stream requires --format jsonl.",
                ));
            }
            if let Some(rate) =
                sample_rate.filter(|rate| *rate != commands::transcribe::DEFAULT_PCM_SAMPLE_RATE)
            {
                return Err(Cli::command().error(
                    clap::error::ErrorKind::InvalidValue,
                    format!(
                        "Streaming requires {} Hz mono s16le PCM (got {rate} Hz).",
                        commands::transcribe::DEFAULT_PCM_SAMPLE_RATE
                    ),
                ));
            }
        }
    }

    Ok(())
}

/// Detects whether raw CLI arguments requested `--format json` or `--format jsonl`
/// before any `--` separator. Used only when `Cli::try_parse()` fails so usage
/// errors can still be formatted as structured JSON on stderr.
fn raw_args_request_json<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut requested = false;
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        let Some(s) = arg.as_ref().to_str() else {
            continue;
        };
        if s == "--" {
            break;
        }
        if let Some(value) = s.strip_prefix("--format=") {
            match value {
                "json" | "jsonl" => requested = true,
                "text" | "table" => requested = false,
                _ => {}
            }
        } else if s == "--format" {
            if let Some(next) = iter
                .next()
                .and_then(|v| v.as_ref().to_str().map(str::to_owned))
            {
                match next.as_str() {
                    "json" | "jsonl" => requested = true,
                    "text" | "table" => requested = false,
                    _ => {}
                }
            }
        }
    }
    requested
}

/// Returns whether the parsed CLI command requested JSON output.
fn cli_uses_json(cli: &Cli) -> bool {
    cli_uses_json_inner(cli, true)
}

fn cli_uses_json_inner(cli: &Cli, inspect_launch: bool) -> bool {
    match &cli.command {
        None => cli.format.is_some_and(OutputFormat::is_json),
        Some(Commands::Record { format, .. }) => {
            (*format).or(cli.format).is_some_and(OutputFormat::is_json)
        }
        Some(Commands::Retry { format, .. }) => {
            format.is_json() || cli.format.is_some_and(OutputFormat::is_json)
        }
        Some(Commands::Transcribe { format, .. }) => {
            format.json_flag().is_some() || cli.format.is_some_and(OutputFormat::is_json)
        }
        Some(Commands::Model { command }) => {
            cli.format.is_some_and(OutputFormat::is_json)
                || matches!(
                    command,
                    Some(
                        ModelCommand::List {
                            format: ListFormat::Json,
                            ..
                        } | ModelCommand::Current {
                            format: ListFormat::Json
                        } | ModelCommand::Params {
                            format: ListFormat::Json,
                            ..
                        } | ModelCommand::Local {
                            command: LocalModelCommand::Download {
                                format: DownloadFormat::Jsonl,
                                ..
                            }
                        }
                    )
                )
        }
        Some(Commands::Agent {
            command: AgentCommand::List { format },
        }) => format.is_json() || cli.format.is_some_and(OutputFormat::is_json),
        Some(Commands::Keyword {
            command: Some(KeywordCommand::List { format }),
        }) => format.is_json() || cli.format.is_some_and(OutputFormat::is_json),
        Some(Commands::History {
            command: Some(HistoryCommand::List { format, .. }),
        }) => format.is_json() || cli.format.is_some_and(OutputFormat::is_json),
        Some(Commands::Auth {
            command: Some(AuthCommand::List { format }),
        }) => format.is_json() || cli.format.is_some_and(OutputFormat::is_json),
        Some(Commands::Process {
            index_or_action,
            action,
            format,
            ..
        }) => {
            (index_or_action.as_deref() == Some("list") && action.is_none() && format.is_json())
                || cli.format.is_some_and(OutputFormat::is_json)
        }
        Some(Commands::Launch { args }) => {
            if inspect_launch {
                let full_args = build_launch_args(cli, args);
                match Cli::try_parse_from(
                    std::iter::once("ostt").chain(full_args.iter().map(String::as_str)),
                ) {
                    Ok(launched) => return cli_uses_json_inner(&launched, false),
                    Err(err) if err.exit_code() != 0 => {
                        return raw_args_request_json(
                            std::iter::once("ostt").chain(full_args.iter().map(String::as_str)),
                        );
                    }
                    Err(_) => return false,
                }
            }
            cli.format.is_some_and(OutputFormat::is_json)
        }
        _ => cli.format.is_some_and(OutputFormat::is_json),
    }
}

fn resolve_process_args(
    index_or_action: Option<String>,
    action: Option<String>,
) -> Result<(commands::process::ProcessSource, Option<String>), anyhow::Error> {
    use commands::process::ProcessSource;
    match (index_or_action, action) {
        (None, None) => Ok((ProcessSource::History(None), None)),
        // The action picker needs the terminal, which stdin no longer is.
        (Some(first), None) if first == "-" => Err(crate::error::InvalidArguments::new(
            "Processing text from stdin needs an action: 'ostt process - ACTION'.",
        )
        .into()),
        (Some(first), None) => match first.parse::<usize>() {
            Ok(index) => Ok((ProcessSource::History(Some(index)), None)),
            Err(_) => Ok((ProcessSource::History(None), Some(first))),
        },
        (Some(first), Some(action)) if first == "-" => Ok((ProcessSource::Stdin, Some(action))),
        (Some(first), Some(action)) => {
            let index = first.parse::<usize>().map_err(|_| {
                crate::error::InvalidArguments::new(
                    "Invalid process arguments. Use 'ostt process [INDEX] [ACTION]', 'ostt process [ACTION]' or 'ostt process - ACTION'.",
                )
            })?;
            Ok((ProcessSource::History(Some(index)), Some(action)))
        }
        (None, Some(_)) => unreachable!("clap cannot populate the second positional first"),
    }
}

/// Runs the main application based on command-line arguments.
///
/// # Exit Codes
/// - 0: Success
/// - 1: General error
/// - 2: Usage error (invalid arguments)
///
/// # Errors
/// - If setup fails
/// - If logging initialization fails
/// - If command execution fails (e.g., authentication, recording, history viewing)
pub async fn run() -> Result<(), anyhow::Error> {
    crate::error::set_json_errors(false);

    // OSTT runs itself as a detached helper to finish a paste after the
    // command that started it has exited.
    let helper: Option<fn(&crate::config::OsttConfig) -> anyhow::Result<()>> = match env::args_os()
        .nth(1)
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
    {
        Some(crate::paste::PASTE_HELPER) => Some(crate::paste::handle_paste_helper),
        Some(crate::paste::RESTORE_CLIPBOARD_HELPER) => {
            Some(crate::paste::handle_restore_clipboard_helper)
        }
        _ => None,
    };
    if let Some(helper) = helper {
        crate::app_dirs::make_private()?;
        let _log_guard = logging::init_logging()?;
        check_and_run_setup().await?;
        let config_data = load_config()?;
        return helper(&config_data);
    }

    let mut cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if err.exit_code() != 0 && raw_args_request_json(env::args_os()) {
                crate::error::set_json_errors(true);
                return Err(crate::error::InvalidArguments::from_clap(&err).into());
            }
            err.exit();
        }
    };
    merge_top_level_flags(&mut cli);
    crate::error::set_json_errors(cli_uses_json(&cli));
    if let Err(err) = validate_cli(&cli) {
        if crate::error::json_errors_enabled() {
            return Err(crate::error::InvalidArguments::from_clap(&err).into());
        }
        err.exit();
    }
    check_top_level_attach(&cli)?;

    // Generate or install shell completions before setting umask(0o077):
    // system completion files (e.g. via `sudo ostt completions install`) must
    // keep the caller's normal permissions so all users can read them.
    match &cli.command {
        Some(Commands::Completions {
            command: Some(CompletionsCommand::Install { shell }),
            ..
        }) => {
            let dir = completion_dir(*shell);
            let filename = completion_filename(*shell);
            fs::create_dir_all(&dir).map_err(|e| anyhow!("Failed to create {dir:?}: {e}"))?;
            let path = dir.join(&filename);
            let file =
                fs::File::create(&path).map_err(|e| anyhow!("Failed to create {path:?}: {e}"))?;
            generate(
                *shell,
                &mut completion_command(),
                "ostt",
                &mut io::BufWriter::new(file),
            );
            println!("Completions installed to {}", path.display());
            return Ok(());
        }
        Some(Commands::Completions {
            shell: Some(shell),
            command: None,
        }) => {
            generate(*shell, &mut completion_command(), "ostt", &mut io::stdout());
            return Ok(());
        }
        Some(Commands::Completions {
            shell: None,
            command: None,
        }) => {
            return Err(anyhow!(
                "Use 'ostt completions <SHELL>' or 'ostt completions install <SHELL>'."
            ));
        }
        _ => {}
    }

    crate::app_dirs::make_private()?;

    // Handle commands that don't need logging or config setup
    // The `daemon run` subcommand is the long-running daemon process itself.
    // It must use daemon-specific logging and skip the normal setup flow.
    if let Some(Commands::Daemon {
        command:
            DaemonCommand::Run {
                ref model_id,
                idle_timeout_secs,
            },
    }) = cli.command
    {
        let _log_guard = logging::init_logging()?;
        return commands::daemon::handle_daemon_run(model_id.clone(), idle_timeout_secs).await;
    }

    match &cli.command {
        Some(Commands::Logs { command: None }) => {
            return commands::handle_logs();
        }
        Some(Commands::Logs {
            command: Some(LogsCommand::Path),
        }) => return commands::logs::handle_logs_path(),
        Some(Commands::Logs {
            command: Some(LogsCommand::Follow),
        }) => return commands::logs::handle_logs_follow(),
        Some(Commands::Config { command: None }) => {
            check_and_run_setup().await?;
            return commands::handle_config();
        }
        Some(Commands::Config {
            command: Some(ConfigCommand::Path),
        }) => return commands::config::handle_config_path(),
        _ => {}
    }

    // Initialize logging for all other commands; keep `_log_guard` alive until
    // `run()` returns so buffered log records flush cleanly before process exit.
    let _log_guard = logging::init_logging()?;

    // Check if setup is needed (version check or missing config)
    check_and_run_setup().await?;

    let config_data = load_config()?;

    // Route to appropriate command handler
    match cli.command {
        None | Some(Commands::Record { .. }) => {
            // Default command is record
            // Merge top-level options with explicit record command options
            // If both are specified, the explicit record command options take precedence
            let (clipboard, paste, output, process, attach, model, format) = match cli.command {
                Some(Commands::Record {
                    clipboard,
                    paste,
                    output,
                    process,
                    attach,
                    model,
                    format,
                }) => (
                    clipboard || cli.clipboard,
                    paste || cli.paste,
                    output.or(cli.output),
                    process.or(cli.process),
                    attach.or(cli.attach),
                    model.or(cli.model),
                    format.or(cli.format).unwrap_or(OutputFormat::Text),
                ),
                None => (
                    cli.clipboard,
                    cli.paste,
                    cli.output,
                    cli.process,
                    cli.attach,
                    cli.model,
                    cli.format.unwrap_or(OutputFormat::Text),
                ),
                _ => unreachable!(),
            };
            ensure_single_output_mode(clipboard, paste, output.as_ref())?;
            let model_override = model
                .as_deref()
                .map(crate::config::parse_provider_model)
                .transpose()?;
            commands::handle_record(
                &config_data,
                commands::record::RecordOptions {
                    clipboard,
                    paste,
                    output_file: output,
                    process,
                    attachment: attach.as_deref(),
                    model_override,
                    param_overrides: &cli.params,
                    json: format.is_json(),
                },
            )
            .await?;
        }
        Some(Commands::Retry {
            index,
            clipboard,
            paste,
            output,
            process,
            attach,
            model,
            format,
        }) => {
            ensure_single_output_mode(clipboard, paste, output.as_ref())?;
            let model_override = model
                .or(cli.model)
                .as_deref()
                .map(crate::config::parse_provider_model)
                .transpose()?;
            commands::handle_retry(
                &config_data,
                commands::retry::RetryOptions {
                    recording_index: index,
                    clipboard,
                    paste,
                    output_file: output,
                    process,
                    attachment: attach.as_deref(),
                    model_override,
                    param_overrides: &cli.params,
                    json: format.is_json(),
                },
            )
            .await?;
        }
        Some(Commands::Transcribe {
            file,
            input_format,
            sample_rate,
            save_recording,
            stream,
            clipboard,
            paste,
            output,
            process,
            attach,
            model,
            format,
        }) => {
            ensure_single_output_mode(clipboard, paste, output.as_ref())?;
            let model_override = model
                .or(cli.model)
                .as_deref()
                .map(crate::config::parse_provider_model)
                .transpose()?;
            commands::handle_transcribe(
                &config_data,
                commands::transcribe::TranscribeOptions {
                    file,
                    input_format,
                    sample_rate,
                    save_recording,
                    stream,
                    clipboard,
                    paste,
                    output_file: output,
                    process,
                    attachment: attach.as_deref(),
                    model_override,
                    param_overrides: &cli.params,
                    format,
                },
            )
            .await?;
        }
        Some(Commands::Replay { index }) => {
            commands::handle_replay(index).await?;
        }
        Some(Commands::Auth { command }) => {
            let result = match command.unwrap_or(AuthCommand::Login { provider: None }) {
                AuthCommand::Login { provider } => {
                    commands::auth::handle_auth_login(provider).await
                }
                AuthCommand::Logout { provider } => commands::auth::handle_logout(provider).await,
                AuthCommand::List { format } => commands::auth::handle_auth_list(format.is_json()),
                AuthCommand::Status => commands::auth::handle_auth_status(),
            };

            if let Err(e) = result {
                if commands::auth::is_cancelled(&e) {
                    // Silent exit - cliclack already showed "Operation cancelled"
                    return Ok(());
                } else {
                    return Err(e);
                }
            }
        }
        Some(Commands::Model { command }) => match command {
            None => commands::handle_model().await?,
            Some(ModelCommand::List {
                provider,
                installed,
                format,
            }) => commands::model::handle_model_list(provider, installed, format.is_json()).await?,
            Some(ModelCommand::Current { format }) => {
                commands::model::handle_model_current(format.is_json())?
            }
            Some(ModelCommand::Params { model, format }) => {
                commands::model::handle_model_params(model, format.is_json())?
            }
            Some(ModelCommand::Select { model }) => {
                commands::model::handle_model_select(model).await?
            }
            Some(ModelCommand::Local { command }) => match command {
                LocalModelCommand::Download { model_id, format } => {
                    commands::model::handle_model_local_download(model_id, format.is_jsonl())
                        .await?
                }
                LocalModelCommand::Remove { model_id } => {
                    commands::model::handle_model_local_remove(model_id).await?
                }
            },
        },
        Some(Commands::History { command }) => match command {
            None => commands::handle_history().await?,
            Some(HistoryCommand::List { limit, format }) => {
                commands::history::handle_history_list(limit, format.is_json())?
            }
            Some(HistoryCommand::Show { index }) => commands::history::handle_history_show(index)?,
            Some(HistoryCommand::Copy { index }) => commands::history::handle_history_copy(index)?,
        },
        Some(Commands::Keyword { command }) => match command {
            None => commands::handle_keywords().await?,
            Some(KeywordCommand::List { format }) => {
                commands::keywords::handle_keyword_list(format.is_json())?
            }
            Some(KeywordCommand::Add { keywords }) => {
                commands::keywords::handle_keyword_add(keywords)?
            }
            Some(KeywordCommand::Remove { keywords }) => {
                commands::keywords::handle_keyword_remove(keywords)?
            }
        },
        Some(Commands::Replace) => commands::handle_replace().await?,
        Some(Commands::Agent { command }) => match command {
            AgentCommand::List { format } => {
                commands::agent::handle_agent_list(&config_data, format.is_json())?
            }
            AgentCommand::Models { id } => {
                commands::agent::handle_agent_models(&config_data, &id).await?
            }
        },
        Some(Commands::Config {
            command: Some(ConfigCommand::ListDevices),
        }) => commands::handle_list_devices()?,
        Some(Commands::Config { .. }) => unreachable!("handled before logging setup"),
        Some(Commands::Paste) => crate::paste::handle_paste_command(&config_data.output.paste)?,
        Some(Commands::Process {
            command: Some(ProcessCommand::Add { id, file, replace }),
            ..
        }) => commands::process::handle_process_add(&id, file.as_deref(), replace)?,
        Some(Commands::Process {
            command: Some(ProcessCommand::Show { id }),
            ..
        }) => commands::process::handle_process_show(&config_data, &id)?,
        Some(Commands::Process {
            index_or_action,
            action,
            format,
            ..
        }) if index_or_action.as_deref() == Some("list") && action.is_none() => {
            commands::process::handle_process_list(&config_data, format.is_json())?;
        }
        Some(Commands::Process {
            index_or_action,
            action,
            clipboard,
            paste,
            output,
            attach,
            ..
        }) => {
            ensure_single_output_mode(clipboard, paste, output.as_ref())?;
            let (source, action) = resolve_process_args(index_or_action, action)?;
            commands::handle_process(
                &config_data,
                source,
                action,
                clipboard,
                paste,
                output,
                attach.as_deref(),
            )
            .await?;
        }
        Some(Commands::Launch { ref args }) => {
            ensure_single_output_mode(cli.clipboard, cli.paste, cli.output.as_ref())?;
            let full_args = build_launch_args(&cli, args);
            commands::handle_launch(&config_data, full_args).await?;
        }
        Some(Commands::Daemon { command }) => match command {
            DaemonCommand::Start => commands::daemon::handle_daemon_start(&config_data).await?,
            DaemonCommand::Stop => commands::daemon::handle_daemon_stop().await?,
            DaemonCommand::Restart => commands::daemon::handle_daemon_restart(&config_data).await?,
            DaemonCommand::Status => commands::daemon::handle_daemon_status(&config_data).await?,
            DaemonCommand::Install => commands::daemon::handle_daemon_install()?,
            DaemonCommand::Uninstall => commands::daemon::handle_daemon_uninstall()?,
            DaemonCommand::Run { .. } => {
                unreachable!("daemon run is handled before logging init")
            }
        },
        Some(Commands::Completions { .. }) | Some(Commands::Logs { .. }) => {
            unreachable!("These commands are handled earlier")
        }
    }

    Ok(())
}

/// Returns the CLI command definition without hidden subcommands (such as
/// `daemon run`), so shell completion scripts only suggest public commands.
fn completion_command() -> clap::Command {
    without_hidden_subcommands(Cli::command())
}

/// Removes hidden subcommands from `cmd` at every depth. clap cannot remove a
/// subcommand, so a command that has hidden ones is rebuilt from what the
/// completion generators read: its name, help, aliases, arguments and
/// remaining subcommands.
fn without_hidden_subcommands(cmd: clap::Command) -> clap::Command {
    if !cmd.get_subcommands().any(clap::Command::is_hide_set) {
        return cmd.mut_subcommands(without_hidden_subcommands);
    }
    use clap::builder::{Resettable, Str};
    clap::Command::new(cmd.get_name().to_owned())
        .about(Resettable::from(cmd.get_about().cloned()))
        .long_about(Resettable::from(cmd.get_long_about().cloned()))
        .version(Resettable::from(
            cmd.get_version().map(|v| Str::from(v.to_owned())),
        ))
        .visible_aliases(cmd.get_visible_aliases().map(str::to_owned))
        .args(cmd.get_arguments().cloned())
        .groups(cmd.get_groups().cloned())
        .subcommand_required(cmd.is_subcommand_required_set())
        .subcommands(
            cmd.get_subcommands()
                .filter(|sub| !sub.is_hide_set())
                .cloned()
                .map(without_hidden_subcommands),
        )
}

fn completion_dir(shell: Shell) -> PathBuf {
    match shell {
        Shell::Bash => PathBuf::from("/etc/bash_completion.d"),
        // /usr/local, not /usr/share: the OSTT packages ship
        // /usr/share/zsh/site-functions/_ostt, and a copy there that no
        // package owns makes pacman refuse to install them. zsh searches
        // /usr/local/share/zsh/site-functions by default.
        Shell::Zsh => PathBuf::from("/usr/local/share/zsh/site-functions"),
        Shell::Fish => {
            let home = env::var("HOME").unwrap_or_else(|_| "/root".to_string());
            PathBuf::from(home).join(".config/fish/completions")
        }
        Shell::PowerShell => {
            // PowerShell uses a different mechanism; users can still
            // redirect manually: ostt completions powershell > profile.ps1
            env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        }
        _ => env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

fn completion_filename(shell: Shell) -> String {
    match shell {
        Shell::Bash => "ostt".to_string(),
        Shell::Zsh => "_ostt".to_string(),
        Shell::Fish => "ostt.fish".to_string(),
        Shell::PowerShell => "ostt.ps1".to_string(),
        _ => "ostt".to_string(),
    }
}

fn ensure_single_output_mode(
    clipboard: bool,
    paste: bool,
    output: Option<&String>,
) -> anyhow::Result<()> {
    let selected = usize::from(clipboard) + usize::from(paste) + usize::from(output.is_some());
    if selected > 1 {
        return Err(crate::error::InvalidArguments::new(
            "Choose one output mode: stdout, --clipboard, --output, or --paste.",
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zsh_completions_install_outside_package_owned_folders() {
        assert_eq!(
            completion_dir(Shell::Zsh),
            PathBuf::from("/usr/local/share/zsh/site-functions")
        );
    }

    /// Runs `test` with an isolated, empty config directory.
    fn with_config_dir(test: impl FnOnce(&std::path::Path)) {
        let _guard = crate::transcription::local_models::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time")
            .as_nanos();
        let root = std::env::temp_dir().join(format!("ostt-setup-test-{unique}"));
        std::env::set_var("XDG_CONFIG_HOME", &root);
        let dir = crate::app_dirs::config_dir();
        std::fs::create_dir_all(&dir).unwrap();

        test(&dir);

        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    fn run_setup_hook() {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(check_and_run_setup())
            .unwrap();
    }

    /// Upgrades used to rewrite the first line of every user's config with the
    /// new version; an existing config must be left exactly as the user wrote it.
    #[test]
    fn startup_leaves_an_existing_config_untouched() {
        with_config_dir(|dir| {
            let content = "# mine\nconfig_version = \"0.0.12\"\n[audio]\ndevice = \"default\"\n";
            std::fs::write(dir.join("ostt.toml"), content).unwrap();
            run_setup_hook();
            assert_eq!(
                std::fs::read_to_string(dir.join("ostt.toml")).unwrap(),
                content
            );
        });
    }

    #[test]
    fn first_run_creates_a_loadable_config_without_a_version_line() {
        with_config_dir(|dir| {
            run_setup_hook();
            let content = std::fs::read_to_string(dir.join("ostt.toml")).unwrap();
            assert!(!content.contains("config_version"), "{content}");
            crate::config::OsttConfig::load().expect("default config loads");
        });
    }

    #[test]
    fn cli_accepts_model_override_for_default_record() {
        let cli = Cli::try_parse_from(["ostt", "-m", "deepgram/nova-3"]).expect("parse cli");
        assert_eq!(cli.model.as_deref(), Some("deepgram/nova-3"));
        assert!(cli.command.is_none());
    }

    #[test]
    fn cli_accepts_model_override_for_transcribe() {
        let cli = Cli::try_parse_from([
            "ostt",
            "transcribe",
            "audio.ogg",
            "-m",
            "berget/openai/whisper-large-v3",
        ])
        .expect("parse cli");

        match cli.command {
            Some(Commands::Transcribe { model, .. }) => {
                assert_eq!(model.as_deref(), Some("berget/openai/whisper-large-v3"));
            }
            _ => panic!("expected transcribe command"),
        }
    }

    #[test]
    fn cli_accepts_model_override_for_retry() {
        let cli = Cli::try_parse_from(["ostt", "retry", "-m", "groq/whisper-large-v3"])
            .expect("parse cli");

        match cli.command {
            Some(Commands::Retry { model, .. }) => {
                assert_eq!(model.as_deref(), Some("groq/whisper-large-v3"));
            }
            _ => panic!("expected retry command"),
        }
    }

    #[test]
    fn cli_accepts_model_override_for_launch() {
        let cli = Cli::try_parse_from(["ostt", "launch", "-m", "deepgram/nova-3", "-c"])
            .expect("parse cli");
        match cli.command {
            Some(Commands::Launch { args }) => {
                assert_eq!(args, ["-m", "deepgram/nova-3", "-c"]);
            }
            _ => panic!("expected launch command"),
        }
    }

    #[test]
    fn cli_accepts_model_params_listing_format() {
        let cli = Cli::try_parse_from([
            "ostt",
            "model",
            "params",
            "openai/gpt-4o-transcribe",
            "--format",
            "json",
        ])
        .expect("parse cli");

        match cli.command {
            Some(Commands::Model {
                command:
                    Some(ModelCommand::Params {
                        model: Some(model),
                        format,
                    }),
            }) => {
                assert_eq!(model, "openai/gpt-4o-transcribe");
                assert_eq!(format, ListFormat::Json);
            }
            _ => panic!("expected model params command"),
        }
    }

    #[test]
    fn cli_uses_singular_keyword_command() {
        assert!(Cli::try_parse_from(["ostt", "keywords"]).is_err());

        let cli = Cli::try_parse_from(["ostt", "keyword", "list", "--format", "json"])
            .expect("parse cli");
        match cli.command {
            Some(Commands::Keyword {
                command: Some(KeywordCommand::List { format }),
            }) => assert_eq!(format, ListFormat::Json),
            _ => panic!("expected keyword list command"),
        }
    }

    #[test]
    fn cli_uses_replace_command() {
        let cli = Cli::try_parse_from(["ostt", "replace"]).expect("parse cli");
        match cli.command {
            Some(Commands::Replace) => {}
            _ => panic!("expected replace command"),
        }
    }

    #[test]
    fn cli_accepts_paste_for_output_commands() {
        let cli = Cli::try_parse_from(["ostt", "--paste"]).expect("parse cli");
        assert!(cli.paste);

        let cli = Cli::try_parse_from(["ostt", "record", "--paste"]).expect("parse cli");
        match cli.command {
            Some(Commands::Record { paste, .. }) => assert!(paste),
            _ => panic!("expected record command"),
        }

        let cli =
            Cli::try_parse_from(["ostt", "transcribe", "audio.ogg", "--paste"]).expect("parse cli");
        match cli.command {
            Some(Commands::Transcribe { paste, .. }) => assert!(paste),
            _ => panic!("expected transcribe command"),
        }

        let cli = Cli::try_parse_from(["ostt", "retry", "--paste"]).expect("parse cli");
        match cli.command {
            Some(Commands::Retry { paste, .. }) => assert!(paste),
            _ => panic!("expected retry command"),
        }

        let cli = Cli::try_parse_from(["ostt", "process", "clean", "--paste"]).expect("parse cli");
        match cli.command {
            Some(Commands::Process { paste, .. }) => assert!(paste),
            _ => panic!("expected process command"),
        }
    }

    #[test]
    fn cli_forwards_paste_for_launch() {
        let cli =
            Cli::try_parse_from(["ostt", "launch", "--paste", "-p", "clean"]).expect("parse cli");

        match cli.command {
            Some(Commands::Launch { args }) => {
                assert_eq!(args, ["--paste", "-p", "clean"]);
            }
            _ => panic!("expected launch command"),
        }
    }

    #[test]
    fn process_reads_stdin_with_a_dash_and_an_action() {
        use commands::process::ProcessSource;
        let cli =
            Cli::try_parse_from(["ostt", "process", "-", "clean", "--paste"]).expect("parse cli");
        let Some(Commands::Process {
            index_or_action,
            action,
            ..
        }) = cli.command
        else {
            panic!("expected process command");
        };
        assert_eq!(
            resolve_process_args(index_or_action, action).unwrap(),
            (ProcessSource::Stdin, Some("clean".to_string()))
        );
        assert!(resolve_process_args(Some("-".into()), None).is_err());
        assert_eq!(
            resolve_process_args(Some("3".into()), Some("clean".into())).unwrap(),
            (ProcessSource::History(Some(3)), Some("clean".to_string()))
        );
        assert_eq!(
            resolve_process_args(Some("clean".into()), None).unwrap(),
            (ProcessSource::History(None), Some("clean".to_string()))
        );
    }

    #[test]
    fn output_mode_validation_rejects_ambiguous_modes() {
        assert!(ensure_single_output_mode(true, true, None).is_err());
        assert!(ensure_single_output_mode(false, true, Some(&"out.txt".to_string())).is_err());
        assert!(ensure_single_output_mode(true, false, Some(&"out.txt".to_string())).is_err());
        assert!(ensure_single_output_mode(false, true, None).is_ok());
    }

    #[test]
    fn cli_moves_device_listing_under_config() {
        assert!(Cli::try_parse_from(["ostt", "list-devices"]).is_err());

        let cli = Cli::try_parse_from(["ostt", "config", "list-devices"]).expect("parse cli");
        match cli.command {
            Some(Commands::Config {
                command: Some(ConfigCommand::ListDevices),
            }) => {}
            _ => panic!("expected config list-devices command"),
        }
    }

    #[test]
    fn cli_uses_subcommands_for_process_and_completion_listing_actions() {
        assert!(Cli::try_parse_from(["ostt", "process", "--list"]).is_err());
        assert!(Cli::try_parse_from(["ostt", "completions", "bash", "--install"]).is_err());

        let cli = Cli::try_parse_from(["ostt", "process", "list", "--format", "json"])
            .expect("parse cli");
        match cli.command {
            Some(Commands::Process {
                index_or_action,
                format,
                ..
            }) => {
                assert_eq!(index_or_action.as_deref(), Some("list"));
                assert_eq!(format, ListFormat::Json);
            }
            _ => panic!("expected process list command"),
        }

        let cli =
            Cli::try_parse_from(["ostt", "completions", "install", "bash"]).expect("parse cli");
        match cli.command {
            Some(Commands::Completions {
                command: Some(CompletionsCommand::Install { shell }),
                ..
            }) => assert_eq!(shell, Shell::Bash),
            _ => panic!("expected completions install command"),
        }
    }

    #[test]
    fn cli_generates_shell_completions_without_panicking() {
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let mut output = Vec::new();
            generate(shell, &mut completion_command(), "ostt", &mut output);
            assert!(!output.is_empty());
            let output = String::from_utf8_lossy(&output);
            assert!(!output.contains(crate::paste::PASTE_HELPER));
            assert!(!output.contains(crate::paste::RESTORE_CLIPBOARD_HELPER));
            // Streaming and headless flags must be present in completions.
            let flag_prefix = if shell == Shell::Fish { "-l " } else { "--" };
            assert!(output.contains(&format!("{flag_prefix}stream")));
            assert!(output.contains(&format!("{flag_prefix}input-format")));
            assert!(output.contains(&format!("{flag_prefix}sample-rate")));
            assert!(output.contains("jsonl"));
            assert!(output.contains("paste"));
            if shell == Shell::Zsh {
                assert!(output.contains(
                    "--output=[Write transcription to file instead of stdout]:FILE:_files"
                ));
            }
        }
    }

    #[test]
    fn completion_command_omits_hidden_subcommands_at_every_depth() {
        /// Every subcommand path below `cmd`, and whether it is hidden or
        /// below a hidden subcommand.
        fn subcommand_paths(cmd: &clap::Command, path: &str, hidden: bool) -> Vec<(String, bool)> {
            cmd.get_subcommands()
                .flat_map(|sub| {
                    let sub_path = format!("{path} {}", sub.get_name());
                    let sub_hidden = hidden || sub.is_hide_set();
                    let mut paths = vec![(sub_path.clone(), sub_hidden)];
                    paths.extend(subcommand_paths(sub, &sub_path, sub_hidden));
                    paths
                })
                .collect()
        }

        let full = Cli::command();
        let all = subcommand_paths(&full, "ostt", false);
        assert!(
            all.iter().any(|(_, hidden)| *hidden),
            "the CLI should have hidden subcommands for this test to check"
        );
        let expected: Vec<_> = all
            .into_iter()
            .filter(|(_, hidden)| !hidden)
            .map(|(path, _)| path)
            .collect();
        let pruned = completion_command();
        let public: Vec<_> = subcommand_paths(&pruned, "ostt", false)
            .into_iter()
            .map(|(path, _)| path)
            .collect();
        assert_eq!(public, expected);

        // The rebuilt `daemon` keeps what completions show for it.
        let full_daemon = full.find_subcommand("daemon").unwrap();
        let daemon = pruned.find_subcommand("daemon").unwrap();
        assert_eq!(daemon.get_about(), full_daemon.get_about());
        assert_eq!(
            daemon.get_visible_aliases().collect::<Vec<_>>(),
            full_daemon.get_visible_aliases().collect::<Vec<_>>()
        );
        assert!(daemon.is_subcommand_required_set());
    }

    #[test]
    fn cli_help_is_concise_and_points_to_docs() {
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains("https://ostt.ai"));
        assert!(help.contains("ostt <command> --help"));
        assert!(help.contains("ostt transcribe - --stream --format jsonl"));
        let example_lines = help
            .lines()
            .skip_while(|line| line.trim() != "EXAMPLES:")
            .skip(1)
            .take_while(|line| !line.trim().is_empty())
            .count();
        assert!(
            example_lines <= 10,
            "top-level help should have at most 10 examples, got {example_lines}"
        );
    }

    #[test]
    fn cli_accepts_repeatable_params_for_default_record() {
        let cli = Cli::try_parse_from([
            "ostt",
            "--param",
            "detect_language=false",
            "--param",
            "smart_format=true",
        ])
        .expect("parse cli");

        assert_eq!(
            cli.params,
            vec!["detect_language=false", "smart_format=true"]
        );
    }

    #[test]
    fn cli_accepts_params_for_transcribe() {
        let cli =
            Cli::try_parse_from(["ostt", "transcribe", "audio.ogg", "--param", "language=sv"])
                .expect("parse cli");

        assert_eq!(cli.params, vec!["language=sv"]);
        match cli.command {
            Some(Commands::Transcribe { .. }) => {}
            _ => panic!("expected transcribe command"),
        }
    }

    #[test]
    fn cli_collects_params_once_for_subcommands() {
        let cli = Cli::try_parse_from([
            "ostt",
            "transcribe",
            "audio.ogg",
            "--param",
            "diarize=true",
            "--param",
            "language=sv",
        ])
        .expect("parse cli");

        assert_eq!(cli.params, vec!["diarize=true", "language=sv"]);
    }

    #[test]
    fn cli_accepts_params_for_launch() {
        let cli =
            Cli::try_parse_from(["ostt", "launch", "--param", "language=sv"]).expect("parse cli");

        assert_eq!(cli.params, vec!["language=sv"]);
    }

    #[test]
    fn cli_accepts_global_params_before_subcommand() {
        let cli =
            Cli::try_parse_from(["ostt", "--param", "language=sv", "transcribe", "audio.ogg"])
                .expect("parse cli");

        assert_eq!(cli.params, vec!["language=sv"]);
    }

    /// An image file in a temp dir that is removed when dropped.
    fn temp_image() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        fs::write(&path, b"png").unwrap();
        (dir, path)
    }

    #[test]
    fn cli_accepts_attach_with_process_on_default_record_and_transcribe() {
        let (_dir, image) = temp_image();
        let image_arg = image.to_str().unwrap();

        let cli =
            Cli::try_parse_from(["ostt", "-p", "ctx", "--attach", image_arg]).expect("parse cli");
        assert_eq!(cli.attach.as_deref(), Some(image.as_path()));

        let cli = Cli::try_parse_from([
            "ostt",
            "transcribe",
            "audio.wav",
            "-p",
            "ctx",
            "--attach",
            image_arg,
        ])
        .expect("parse cli");
        match cli.command {
            Some(Commands::Transcribe { attach, .. }) => {
                assert_eq!(attach.as_deref(), Some(image.as_path()));
            }
            _ => panic!("expected transcribe command"),
        }
    }

    fn parse_error(args: &[&str]) -> String {
        match Cli::try_parse_from(args) {
            Ok(_) => panic!("expected {args:?} to be rejected"),
            Err(e) => e.to_string(),
        }
    }

    /// An attachment without an action would be silently ignored.
    #[test]
    fn cli_rejects_attach_without_process() {
        let (_dir, image) = temp_image();
        let err = parse_error(&[
            "ostt",
            "transcribe",
            "audio.wav",
            "--attach",
            image.to_str().unwrap(),
        ]);
        assert!(err.contains("--process"), "got: {err}");
    }

    /// Bad attachments fail before recording or transcribing, not after.
    #[test]
    fn cli_rejects_missing_or_non_image_attachment() {
        let err = parse_error(&["ostt", "-p", "ctx", "--attach", "/nonexistent/a.png"]);
        assert!(err.contains("file not found"), "got: {err}");

        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("notes.txt");
        fs::write(&text, b"text").unwrap();
        let err = parse_error(&["ostt", "-p", "ctx", "--attach", text.to_str().unwrap()]);
        assert!(err.contains("Unsupported attachment type"), "got: {err}");
    }

    fn merged(args: &[&str]) -> Cli {
        let mut cli = Cli::try_parse_from(args).expect("parse cli");
        merge_top_level_flags(&mut cli);
        cli
    }

    /// `ostt -o out.txt transcribe a.wav` used to drop the -o and exit 0.
    #[test]
    fn output_and_process_flags_work_before_the_subcommand() {
        for command in [&["transcribe", "a.wav"][..], &["retry"]] {
            let cli = merged(&[&["ostt", "-c", "--paste", "-o", "f", "-p", "x"], command].concat());
            let Some(
                Commands::Transcribe {
                    clipboard,
                    paste,
                    output,
                    process,
                    ..
                }
                | Commands::Retry {
                    clipboard,
                    paste,
                    output,
                    process,
                    ..
                },
            ) = cli.command
            else {
                panic!("expected {command:?}");
            };
            assert!(clipboard && paste);
            assert_eq!(output.as_deref(), Some("f"));
            assert_eq!(process.as_deref(), Some("x"));
        }
        let cli = merged(&["ostt", "-c", "--paste", "-o", "f", "process", "1", "x"]);
        let Some(Commands::Process {
            clipboard,
            paste,
            output,
            ..
        }) = cli.command
        else {
            panic!("expected process command");
        };
        assert!(clipboard && paste);
        assert_eq!(output.as_deref(), Some("f"));
    }

    #[test]
    fn flags_after_the_subcommand_win_over_those_before_it() {
        let cli = merged(&[
            "ostt", "-o", "before", "-p", "one", "retry", "-o", "after", "-p", "two",
        ]);
        let Some(Commands::Retry {
            output, process, ..
        }) = cli.command
        else {
            panic!("expected retry command");
        };
        assert_eq!(output.as_deref(), Some("after"));
        assert_eq!(process.as_deref(), Some("two"));
    }

    /// The action picker cannot run where its output or input is taken, also
    /// when -p comes first, and `ostt process` takes its action by position.
    #[test]
    fn process_flag_before_the_subcommand_is_checked_like_one_after_it() {
        for args in [
            &["ostt", "-p=", "retry", "--format", "json"][..],
            &["ostt", "-p=", "transcribe", "-"],
            &["ostt", "-p=", "launch", "retry", "--format", "json"],
            &["ostt", "-p", "x", "process", "1"],
        ] {
            assert!(validate_cli(&merged(args)).is_err(), "{args:?}");
        }
        for args in [
            &["ostt", "-p", "x", "retry", "--format", "json"][..],
            &["ostt", "-p", "x", "process", "list"],
        ] {
            assert!(validate_cli(&merged(args)).is_ok(), "{args:?}");
        }
    }

    /// Before a subcommand, a top-level --attach would be silently ignored.
    #[test]
    fn top_level_attach_is_rejected_before_a_subcommand() {
        let (_dir, image) = temp_image();
        let image_arg = image.to_str().unwrap();
        let before_transcribe = Cli::try_parse_from([
            "ostt",
            "--attach",
            image_arg,
            "-p",
            "ctx",
            "transcribe",
            "a.wav",
        ])
        .expect("parse cli");
        let default_record =
            Cli::try_parse_from(["ostt", "--attach", image_arg, "-p", "ctx"]).expect("parse cli");

        assert!(check_top_level_attach(&before_transcribe).is_err());
        assert!(check_top_level_attach(&default_record).is_ok());
    }

    /// `ostt launch` hands the path to a popup that may start elsewhere.
    #[test]
    fn attachment_path_is_made_absolute() {
        // A relative path needs a file under the working directory: a uniquely
        // named temp dir there, removed when dropped.
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();
        let image = dir.path().join("image.png");
        fs::write(&image, b"png").unwrap();
        let relative = image.strip_prefix(&cwd).unwrap();
        assert!(relative.is_relative());
        assert_eq!(parse_attachment(relative.to_str().unwrap()).unwrap(), image);
    }

    #[test]
    fn cli_accepts_output_format_for_record_retry_and_transcribe() {
        let cli = Cli::try_parse_from(["ostt", "--format", "json"]).expect("parse cli");
        assert_eq!(cli.format, Some(OutputFormat::Json));
        assert!(validate_cli(&cli).is_ok());

        let cli = Cli::try_parse_from(["ostt", "record", "--format", "json"]).expect("parse cli");
        match &cli.command {
            Some(Commands::Record { format, .. }) => assert_eq!(*format, Some(OutputFormat::Json)),
            _ => panic!("expected record command"),
        }
        assert!(validate_cli(&cli).is_ok());

        let cli = Cli::try_parse_from(["ostt", "--format", "json", "record"]).expect("parse cli");
        assert_eq!(cli.format, Some(OutputFormat::Json));
        assert!(validate_cli(&cli).is_ok());

        let cli = Cli::try_parse_from(["ostt", "retry", "--format", "json"]).expect("parse cli");
        match &cli.command {
            Some(Commands::Retry { format, .. }) => assert_eq!(*format, OutputFormat::Json),
            _ => panic!("expected retry command"),
        }
        assert!(validate_cli(&cli).is_ok());

        let cli = Cli::try_parse_from(["ostt", "transcribe", "a.wav", "--format", "json"])
            .expect("parse cli");
        match &cli.command {
            Some(Commands::Transcribe { format, .. }) => {
                assert_eq!(*format, commands::transcribe::TranscribeFormat::Json);
            }
            _ => panic!("expected transcribe command"),
        }
        assert!(validate_cli(&cli).is_ok());

        // Named action with --format json is valid in either flag order.
        for args in [
            vec![
                "ostt",
                "transcribe",
                "a.wav",
                "-p",
                "clean",
                "--format",
                "json",
            ],
            vec![
                "ostt",
                "transcribe",
                "a.wav",
                "--format",
                "json",
                "-p",
                "clean",
            ],
            vec!["ostt", "retry", "-p", "clean", "--format", "json"],
            vec!["ostt", "record", "-p", "clean", "--format", "json"],
            vec!["ostt", "-p", "clean", "--format", "json"],
        ] {
            let cli = Cli::try_parse_from(&args).expect("parse cli");
            assert!(validate_cli(&cli).is_ok(), "args should be valid: {args:?}");
        }
    }

    #[test]
    fn cli_rejects_action_picker_combined_with_json_format_as_usage_error() {
        for args in [
            vec!["ostt", "transcribe", "a.wav", "-p", "--format", "json"],
            vec!["ostt", "transcribe", "a.wav", "--format", "json", "-p"],
            vec!["ostt", "retry", "-p", "--format", "json"],
            vec!["ostt", "retry", "--format", "json", "-p"],
            vec!["ostt", "record", "-p", "--format", "json"],
            vec!["ostt", "record", "--format", "json", "-p"],
            vec!["ostt", "-p", "--format", "json"],
            vec!["ostt", "--format", "json", "-p"],
            vec!["ostt", "--format", "json", "record", "-p"],
            vec!["ostt", "-p", "", "record", "--format", "json"],
            vec!["ostt", "-p", "--format", "json", "launch"],
            vec!["ostt", "--format", "json", "launch", "-p"],
            vec!["ostt", "launch", "-p", "--format", "json"],
            vec!["ostt", "launch", "--format", "json", "-p"],
            vec!["ostt", "launch", "--", "-p", "--format", "json"],
            vec!["ostt", "-p", "", "launch", "--format", "json"],
            vec!["ostt", "--format", "json", "launch", "transcribe", "a.wav"],
        ] {
            let cli = Cli::try_parse_from(&args).expect("parse cli");
            let err = validate_cli(&cli).expect_err(&format!("expected conflict for {args:?}"));
            assert_eq!(err.exit_code(), 2, "expected exit code 2 for {args:?}");
        }

        // Explicit `record --format text` overrides top-level `--format json`, so `-p` is allowed.
        let cli = Cli::try_parse_from([
            "ostt", "--format", "json", "record", "--format", "text", "-p",
        ])
        .expect("parse cli");
        assert!(validate_cli(&cli).is_ok());

        // `ostt -p "" launch record` must forward `--process=` so `record` is not consumed as an action ID.
        let cli = Cli::try_parse_from(["ostt", "-p", "", "launch", "record"]).expect("parse cli");
        assert!(validate_cli(&cli).is_ok());
        let Some(Commands::Launch { ref args }) = cli.command else {
            panic!("expected launch");
        };
        assert_eq!(build_launch_args(&cli, args), ["--process=", "record"]);
    }

    #[test]
    fn cli_rejects_top_level_format_before_non_record_subcommands() {
        let cli = Cli::try_parse_from(["ostt", "--format", "json", "transcribe", "a.wav"])
            .expect("parse cli");
        let err = validate_cli(&cli).expect_err("expected conflict");
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("--format"), "{err}");
    }

    #[test]
    fn raw_args_and_cli_json_detection_handle_edge_cases() {
        assert!(raw_args_request_json([
            "ostt",
            "transcribe",
            "--format",
            "json",
            "--bogus"
        ]));
        assert!(raw_args_request_json([
            "ostt",
            "transcribe",
            "--format=json",
            "--bogus"
        ]));
        assert!(raw_args_request_json([
            "ostt", "model", "local", "download", "x", "--format", "jsonl"
        ]));
        assert!(raw_args_request_json([
            "ostt",
            "transcribe",
            "--format",
            "json",
            "--format",
            "invalid"
        ]));
        assert!(!raw_args_request_json([
            "ostt",
            "transcribe",
            "--format",
            "json",
            "--format",
            "text"
        ]));
        assert!(!raw_args_request_json([
            "ostt",
            "transcribe",
            "--",
            "--format",
            "json"
        ]));
        assert!(!raw_args_request_json(["ostt", "transcribe", "--bogus"]));

        // `record --format text` overrides top-level `--format json` (also through `launch`).
        let cli = Cli::try_parse_from(["ostt", "--format", "json", "record", "--format", "text"])
            .expect("parse cli");
        assert!(!cli_uses_json(&cli));

        let cli = Cli::try_parse_from([
            "ostt", "--format", "json", "launch", "record", "--format", "text",
        ])
        .expect("parse cli");
        assert!(!cli_uses_json(&cli));

        // `process list --format json` uses JSON, while `process 1 clean --format json` does not.
        let cli = Cli::try_parse_from(["ostt", "process", "list", "--format", "json"])
            .expect("parse cli");
        assert!(cli_uses_json(&cli));

        let cli = Cli::try_parse_from(["ostt", "process", "1", "clean", "--format", "json"])
            .expect("parse cli");
        assert!(!cli_uses_json(&cli));

        let cli = Cli::try_parse_from([
            "ostt",
            "model",
            "local",
            "download",
            "parakeet-ultra",
            "--format",
            "jsonl",
        ])
        .expect("parse cli");
        assert!(cli_uses_json(&cli));
    }

    #[test]
    fn cli_transcribe_accepts_stdin_and_raw_pcm_flags() {
        let cli = Cli::try_parse_from(["ostt", "transcribe", "-"]).expect("parse stdin transcribe");
        validate_cli(&cli).expect("stdin without picker is valid");
        match cli.command {
            Some(Commands::Transcribe {
                file,
                input_format,
                sample_rate,
                ..
            }) => {
                assert_eq!(file, PathBuf::from("-"));
                assert_eq!(input_format, None);
                assert_eq!(sample_rate, None);
            }
            _ => panic!("expected transcribe command"),
        }

        let cli = Cli::try_parse_from([
            "ostt",
            "transcribe",
            "-",
            "--input-format",
            "s16le",
            "--sample-rate",
            "48000",
            "-p",
            "clean",
            "--format",
            "json",
        ])
        .expect("parse raw pcm transcribe");
        validate_cli(&cli).expect("raw pcm transcribe with named action is valid");
        match cli.command {
            Some(Commands::Transcribe {
                file,
                input_format,
                sample_rate,
                process,
                format,
                ..
            }) => {
                assert_eq!(file, PathBuf::from("-"));
                assert_eq!(
                    input_format,
                    Some(commands::transcribe::AudioInputFormat::S16le)
                );
                assert_eq!(sample_rate, Some(48_000));
                assert_eq!(process.as_deref(), Some("clean"));
                assert_eq!(format, commands::transcribe::TranscribeFormat::Json);
            }
            _ => panic!("expected transcribe command"),
        }

        // `--sample-rate` requires `--input-format`.
        assert!(
            Cli::try_parse_from(["ostt", "transcribe", "-", "--sample-rate", "16000"]).is_err()
        );
        // `--sample-rate 0` and excessively high rates are rejected.
        assert!(Cli::try_parse_from([
            "ostt",
            "transcribe",
            "-",
            "--input-format",
            "s16le",
            "--sample-rate",
            "0",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "ostt",
            "transcribe",
            "-",
            "--input-format",
            "s16le",
            "--sample-rate",
            "3000000000",
        ])
        .is_err());
        // Unknown `--input-format` is rejected.
        assert!(Cli::try_parse_from(["ostt", "transcribe", "-", "--input-format", "mp3"]).is_err());
        // Interactive action picker (`-p` with no action) is rejected with stdin.
        let cli = Cli::try_parse_from(["ostt", "transcribe", "-", "-p"]).expect("parse cli");
        assert!(validate_cli(&cli).is_err());
    }

    /// The handlers rely on this check alone.
    #[test]
    fn json_output_with_the_action_picker_is_rejected_for_every_command() {
        for args in [
            &["ostt", "-p", "--format", "json"][..],
            &["ostt", "record", "-p", "--format", "json"],
            &["ostt", "retry", "-p", "--format", "json"],
            &["ostt", "transcribe", "a.wav", "-p", "--format", "json"],
        ] {
            let cli = Cli::try_parse_from(args).expect("parse cli");
            let err = validate_cli(&cli).expect_err("picker with JSON must be rejected");
            assert_eq!(err.exit_code(), 2, "{args:?}");
            assert!(err.to_string().contains("--format json"), "{args:?}: {err}");
        }
    }
}
