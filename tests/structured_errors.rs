//! Contract tests for structured JSON errors on stderr (Workstream B).

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Output};

struct TestEnv {
    root: tempfile::TempDir,
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    audio: PathBuf,
}

impl TestEnv {
    fn with_config(toml: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let data = root.path().join("data");
        let state = root.path().join("state");
        std::fs::create_dir_all(config.join("ostt")).unwrap();
        std::fs::create_dir_all(data.join("ostt/recordings")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(config.join("ostt/ostt.toml"), toml).unwrap();

        let audio = root.path().join("clip.wav");
        std::fs::write(&audio, b"fake audio").unwrap();

        Self {
            root,
            config,
            data,
            state,
            audio,
        }
    }

    fn add_recording(&self) {
        let recording = self
            .data
            .join("ostt/recordings/ostt-recording-20261203-100000.wav");
        std::fs::write(recording, b"fake audio").unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ostt"))
            .args(args)
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", &self.state)
            .output()
            .unwrap()
    }
}

fn keys_of(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("expected JSON object")
        .keys()
        .map(String::as_str)
        .collect()
}

fn assert_error_contract(output: &Output, expected_kind: &str) -> Value {
    let stderr = String::from_utf8(output.stderr.clone()).expect("utf8 stderr");
    let parsed: Value = serde_json::from_str(&stderr).unwrap_or_else(|err| {
        panic!(
            "stderr was not valid JSON: {err}\nstderr: {stderr:?}\nstdout: {:?}",
            String::from_utf8_lossy(&output.stdout)
        )
    });

    let expected_root: BTreeSet<&str> = ["error"].into_iter().collect();
    assert_eq!(keys_of(&parsed), expected_root, "root keys: {parsed}");

    let error = &parsed["error"];
    let expected_error: BTreeSet<&str> = ["kind", "message", "causes"].into_iter().collect();
    assert_eq!(keys_of(error), expected_error, "error keys: {parsed}");

    assert_eq!(
        error["kind"].as_str(),
        Some(expected_kind),
        "unexpected error kind in {parsed}"
    );
    assert!(
        error["message"].as_str().is_some_and(|m| !m.is_empty()),
        "error.message must be non-empty: {parsed}"
    );
    let causes = error["causes"]
        .as_array()
        .expect("error.causes must be an array");
    for cause in causes {
        assert!(cause.is_string(), "every cause must be a string: {parsed}");
    }
    parsed
}

#[test]
fn no_model_selected_kind_through_real_commands() {
    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    env.add_recording();
    let audio = env.audio.to_str().unwrap();

    for args in [
        vec!["transcribe", audio, "--format", "json"],
        vec!["retry", "--format", "json"],
        vec!["model", "current", "--format", "json"],
        vec!["model", "params", "--format", "json"],
    ] {
        let output = env.run(&args);
        assert_eq!(output.status.code(), Some(1), "args: {args:?}");
        assert!(output.stdout.is_empty(), "args: {args:?}");
        assert_error_contract(&output, "no_model_selected");
    }
}

#[test]
fn model_not_found_and_model_not_downloaded_kinds_through_real_commands() {
    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    let audio = env.audio.to_str().unwrap();

    // Unknown cloud model, unknown external profile, unknown model in `model params`.
    for args in [
        vec![
            "transcribe",
            audio,
            "-m",
            "openai/does-not-exist",
            "--format",
            "json",
        ],
        vec![
            "transcribe",
            audio,
            "-m",
            "command/no-such-profile",
            "--format",
            "json",
        ],
        vec![
            "model",
            "params",
            "openai/does-not-exist",
            "--format",
            "json",
        ],
    ] {
        let output = env.run(&args);
        assert_eq!(output.status.code(), Some(1), "args: {args:?}");
        assert!(output.stdout.is_empty(), "args: {args:?}");
        assert_error_contract(&output, "model_not_found");
    }

    // Valid local model ID that is not downloaded.
    let output = env.run(&[
        "transcribe",
        audio,
        "-m",
        "whisper/turbo",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let parsed = assert_error_contract(&output, "model_not_downloaded");
    assert!(
        parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not downloaded")
            || parsed["error"]["causes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains("not downloaded")),
        "parsed: {parsed}"
    );
}

#[test]
fn missing_api_key_kind_through_real_command() {
    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    let audio = env.audio.to_str().unwrap();

    let output = env.run(&[
        "transcribe",
        audio,
        "-m",
        "openai/whisper-1",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let parsed = assert_error_contract(&output, "missing_api_key");
    assert!(parsed["error"]["message"]
        .as_str()
        .unwrap()
        .contains("No API key for OpenAI"));
}

#[test]
fn audio_file_not_found_kind_through_real_command() {
    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    let missing = env.root.path().join("missing.wav");

    let output = env.run(&["transcribe", missing.to_str().unwrap(), "--format", "json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let parsed = assert_error_contract(&output, "audio_file_not_found");
    assert!(parsed["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Audio file not found"));
}

#[test]
fn audio_device_kind_through_real_audio_recorder() {
    let config: ostt::config::OsttConfig =
        toml::from_str("[audio]\ndevice = \"ostt-definitely-missing-audio-device-xyz\"\n").unwrap();
    let mut recorder = ostt::recording::AudioRecorder::new(&config);
    let err = recorder
        .start_recording()
        .expect_err("missing audio device should fail")
        .context("failed to start audio recording");
    assert_eq!(
        ostt::error::classify(&err),
        ostt::error::ErrorKind::AudioDevice
    );

    let serialized = ostt::error::format_error_json(&err);
    let json: Value = serde_json::from_str(&serialized).unwrap();
    let expected_root: BTreeSet<&str> = ["error"].into_iter().collect();
    assert_eq!(keys_of(&json), expected_root);
    let expected_error: BTreeSet<&str> = ["kind", "message", "causes"].into_iter().collect();
    assert_eq!(keys_of(&json["error"]), expected_error);
    assert_eq!(json["error"]["kind"], "audio_device");
    assert_eq!(json["error"]["message"], "failed to start audio recording");
    assert!(json["error"]["causes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c.as_str().unwrap().contains("not found")));
}

#[test]
fn provider_error_and_process_failed_kinds_through_real_commands() {
    // Failing provider -> provider_error (exit 1, empty stdout).
    let failing_provider = TestEnv::with_config(
        r#"
[audio]
device = "default"

[transcription]
provider = "command"
model = "broken"

[command.broken]
command = "echo 'backend exploded' >&2; exit 1"
"#,
    );
    failing_provider.add_recording();
    let audio = failing_provider.audio.to_str().unwrap();

    for args in [
        vec!["transcribe", audio, "--format", "json"],
        vec!["retry", "--format", "json"],
    ] {
        let output = failing_provider.run(&args);
        assert_eq!(output.status.code(), Some(1), "args: {args:?}");
        assert!(output.stdout.is_empty(), "args: {args:?}");
        let parsed = assert_error_contract(&output, "provider_error");
        assert!(
            parsed["error"]["causes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains("backend exploded")),
            "parsed: {parsed}"
        );
    }

    // Failing processing action -> process_failed (exit 3, valid JSON on both stdout and stderr).
    let failing_action = TestEnv::with_config(
        r#"
[audio]
device = "default"

[transcription]
provider = "command"
model = "ok"

[command.ok]
command = "printf 'hello world'"

[process.actions.fail]
name = "Fail"
type = "bash"
command = "echo 'action crashed' >&2; exit 1"
"#,
    );
    failing_action.add_recording();
    let audio = failing_action.audio.to_str().unwrap();

    for args in [
        vec!["transcribe", audio, "-p", "fail", "--format", "json"],
        vec!["retry", "-p", "fail", "--format", "json"],
    ] {
        let output = failing_action.run(&args);
        assert_eq!(output.status.code(), Some(3), "args: {args:?}");
        let stdout_json: Value =
            serde_json::from_slice(&output.stdout).expect("stdout must still be valid JSON");
        assert_eq!(stdout_json["text"], "hello world");
        assert_eq!(stdout_json["process"]["status"], "failed");
        let parsed = assert_error_contract(&output, "process_failed");
        assert!(
            parsed["error"]["causes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().contains("action crashed")),
            "parsed: {parsed}"
        );
    }
}

#[test]
fn invalid_arguments_kind_through_real_commands_for_exit_2_and_exit_1() {
    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    env.add_recording();
    let audio = env.audio.to_str().unwrap();

    // Clap/usage conflicts (including ValueValidation) -> exit 2 + clean JSON without Usage/help footer.
    for args in [
        vec!["transcribe", audio, "-p", "--format", "json"],
        vec!["transcribe", audio, "--unknown-flag", "--format", "json"],
        vec!["transcribe", audio, "--format=json", "--unknown-flag"],
        vec!["transcribe", audio, "--format", "json", "--format", "bogus"],
        vec!["--format", "json", "transcribe", audio],
        vec!["launch", "-p", "--format", "json"],
        vec![
            "transcribe",
            audio,
            "-p",
            "clean",
            "--attach",
            "/nonexistent/img.png",
            "--format",
            "json",
        ],
        vec!["history", "list", "--limit", "abc", "--format", "json"],
    ] {
        let output = env.run(&args);
        assert_eq!(output.status.code(), Some(2), "args: {args:?}");
        assert!(output.stdout.is_empty(), "args: {args:?}");
        let parsed = assert_error_contract(&output, "invalid_arguments");
        let message = parsed["error"]["message"].as_str().unwrap();
        assert!(
            !message.contains("Usage:"),
            "args: {args:?}, msg: {message}"
        );
        assert!(
            !message.contains("For more information"),
            "args: {args:?}, msg: {message}"
        );
    }

    // Runtime argument & --param validation errors -> exit 1 + invalid_arguments JSON on stderr.
    for args in [
        vec!["transcribe", audio, "-p", "bogus", "--format", "json"],
        vec![
            "transcribe",
            audio,
            "-c",
            "-o",
            "out.txt",
            "--format",
            "json",
        ],
        vec!["transcribe", audio, "-m", "not-a-model", "--format", "json"],
        vec![
            "transcribe",
            audio,
            "-m",
            "whisper/bad/id",
            "--format",
            "json",
        ],
        vec![
            "transcribe",
            audio,
            "-m",
            "openai/gpt-4o-transcribe",
            "--param",
            "temperature=99",
            "--format",
            "json",
        ],
        vec![
            "transcribe",
            audio,
            "-m",
            "elevenlabs/scribe_v3",
            "--param",
            "numbers_format=roman",
            "--format",
            "json",
        ],
        vec![
            "transcribe",
            audio,
            "-m",
            "elevenlabs/scribe_v3",
            "--param",
            "secondary_language_codes=sv",
            "--format",
            "json",
        ],
        vec!["retry", "0", "--format", "json"],
        vec!["retry", "99", "--format", "json"],
        vec!["model", "list", "--provider", "bogus", "--format", "json"],
    ] {
        let output = env.run(&args);
        assert_eq!(output.status.code(), Some(1), "args: {args:?}");
        assert!(output.stdout.is_empty(), "args: {args:?}");
        assert_error_contract(&output, "invalid_arguments");
    }
}

#[test]
fn launch_failure_under_format_json_prints_only_json_on_stderr() {
    let env =
        TestEnv::with_config("[audio]\ndevice = \"default\"\n\n[popup]\nterminal = \"bogus\"\n");
    let output = env.run(&["launch", "--format", "json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_error_contract(&output, "other");
}

#[test]
fn other_kind_and_json_errors_for_every_command_supporting_format_json() {
    // No recordings in history -> other.
    let clean_env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    let output = clean_env.run(&["retry", "--format", "json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_error_contract(&output, "other");

    // Invalid config forces every command supporting `--format json` to fail after CLI parsing.
    let broken_cfg = TestEnv::with_config("this is not valid toml = = =");
    let audio = broken_cfg.audio.to_str().unwrap();

    for args in [
        vec!["--format", "json"],
        vec!["record", "--format", "json"],
        vec!["retry", "--format", "json"],
        vec!["transcribe", audio, "--format", "json"],
        vec!["model", "list", "--format", "json"],
        vec!["model", "current", "--format", "json"],
        vec!["model", "params", "--format", "json"],
        vec!["agent", "list", "--format", "json"],
        vec!["keyword", "list", "--format", "json"],
        vec!["history", "list", "--format", "json"],
        vec!["auth", "list", "--format", "json"],
        vec!["process", "list", "--format", "json"],
    ] {
        let output = broken_cfg.run(&args);
        assert_eq!(output.status.code(), Some(1), "args: {args:?}");
        assert!(output.stdout.is_empty(), "args: {args:?}");
        assert_error_contract(&output, "other");
    }
}

#[test]
fn human_mode_stderr_and_help_remain_unchanged() {
    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    let missing = env.root.path().join("missing.wav");

    let output = env.run(&["transcribe", missing.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("Error: Audio file not found:"),
        "{stderr}"
    );
    assert!(serde_json::from_str::<Value>(&stderr).is_err());

    let output = env.run(&["model", "current"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("Error: No model selected."), "{stderr}");

    let output = env.run(&["transcribe", "--unknown-flag"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("error: "), "{stderr}");

    // `--help` and `--version` must still succeed normally even alongside `--format json`.
    let output = env.run(&["transcribe", "--format", "json", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Usage:"));
    assert!(output.stderr.is_empty());

    let output = env.run(&["--format", "json", "--version"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).starts_with("ostt "));
    assert!(output.stderr.is_empty());

    // Human-mode provider failure must keep `Error: Transcription failed: <reason>` on line 1.
    let failing = TestEnv::with_config(
        r#"
[audio]
device = "default"

[transcription]
provider = "command"
model = "broken"

[command.broken]
command = "echo 'backend exploded' >&2; exit 1"
"#,
    );
    let output = failing.run(&["transcribe", failing.audio.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let first_line = stderr.lines().next().unwrap_or("");
    assert!(
        first_line.starts_with("Error: Transcription failed:"),
        "line 1 must keep legacy layout, got: {stderr:?}"
    );
    assert!(
        stderr.contains("backend exploded"),
        "stderr must include provider error, got: {stderr:?}"
    );
}
