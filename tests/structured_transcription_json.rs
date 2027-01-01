//! Contract tests for `--format json` on `transcribe`, `retry`, and `record`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct TestEnv {
    root: tempfile::TempDir,
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    audio: PathBuf,
}

impl TestEnv {
    fn new(command_output: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let data = root.path().join("data");
        let state = root.path().join("state");
        std::fs::create_dir_all(config.join("ostt")).unwrap();
        std::fs::create_dir_all(data.join("ostt/recordings")).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let toml = format!(
            r#"
[audio]
device = "default"

[transcription]
provider = "command"
model = "mock"

[command.mock]
command = {command_output:?}

[command.cat]
command = "cat {{audio_path}}"

[command.show-path]
command = "printf %s $OSTT_AUDIO_PATH"

[command.broken]
command = "exit 1"

[command.alt-model]
command = "printf 'alt model output'"

[text.replace]
ostt = "OSTT"
silence = ""

[process.actions.upper]
name = "Upper"
type = "bash"
command = "tr '[:lower:]' '[:upper:]'"

[process.actions.fail]
name = "Fail"
type = "bash"
command = "echo 'action broke' >&2; exit 1"
"#
        );
        std::fs::write(config.join("ostt/ostt.toml"), toml).unwrap();

        let audio = root.path().join("clip.wav");
        std::fs::write(&audio, b"fake audio").unwrap();

        let recording = data.join("ostt/recordings/ostt-recording-20261203-100000.wav");
        std::fs::write(&recording, b"fake audio").unwrap();

        Self {
            root,
            config,
            data,
            state,
            audio,
        }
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

    /// The contents of the saved recordings, except the one every test starts with.
    fn new_recordings(&self) -> Vec<(String, Vec<u8>)> {
        let mut found: Vec<_> = std::fs::read_dir(self.data.join("ostt/recordings"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .map(|entry| (entry.file_name().into_string().unwrap(), entry.path()))
            .filter(|(name, _)| name != "ostt-recording-20261203-100000.wav")
            .map(|(name, path)| (name, std::fs::read(path).unwrap()))
            .collect();
        found.sort();
        found
    }

    fn history_text(&self, id: i64) -> String {
        let conn = rusqlite::Connection::open(self.data.join("ostt/transcription_history.db"))
            .expect("open history db");
        conn.query_row(
            "SELECT text FROM transcriptions WHERE id = ?1",
            [id],
            |row| row.get::<_, String>(0),
        )
        .expect("history row for returned id")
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

/// Validates every documented field and type of the structured transcription JSON contract.
fn assert_contract(value: &Value) {
    let expected_top: BTreeSet<&str> = [
        "text",
        "raw_text",
        "model",
        "provider",
        "model_id",
        "history_id",
        "process",
        "timing",
    ]
    .into_iter()
    .collect();
    assert_eq!(keys_of(value), expected_top, "top-level keys: {value}");

    assert!(value["text"].is_string());
    assert!(value["raw_text"].is_string());
    let provider = value["provider"].as_str().expect("provider string");
    let model_id = value["model_id"].as_str().expect("model_id string");
    assert_eq!(
        value["model"].as_str(),
        Some(format!("{provider}/{model_id}").as_str())
    );
    assert!(value["history_id"].is_i64() || value["history_id"].is_null());

    let expected_timing: BTreeSet<&str> = ["transcription_ms", "process_ms"].into_iter().collect();
    assert_eq!(keys_of(&value["timing"]), expected_timing);
    assert!(value["timing"]["transcription_ms"].is_u64());

    if value["process"].is_null() {
        assert!(value["timing"]["process_ms"].is_null());
    } else {
        let expected_process: BTreeSet<&str> = ["action", "status", "error"].into_iter().collect();
        assert_eq!(keys_of(&value["process"]), expected_process);
        assert!(value["process"]["action"].is_string());
        assert!(value["timing"]["process_ms"].is_u64());
        match value["process"]["status"].as_str() {
            Some("ok") => assert!(value["process"]["error"].is_null()),
            Some("failed") => {
                assert!(value["process"]["error"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()));
                assert_eq!(value["text"], value["raw_text"]);
            }
            other => panic!("unexpected process.status: {other:?}"),
        }
    }
}

fn parse_stdout_json(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("utf8 stdout");
    serde_json::from_str(&stdout).unwrap_or_else(|err| {
        panic!(
            "stdout was not valid JSON: {err}\nstdout: {stdout:?}\nstderr: {:?}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn audio_arg(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[test]
fn transcribe_json_covers_no_action_success_and_failed_action() {
    let env = TestEnv::new("printf '  hello ostt  \\n'");
    let audio = audio_arg(&env.audio);

    // 1. No processing action
    let output = env.run(&["transcribe", audio, "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["raw_text"], "hello OSTT");
    assert_eq!(json["text"], "hello OSTT");
    assert_eq!(json["model"], "command/mock");
    assert_eq!(json["provider"], "command");
    assert_eq!(json["model_id"], "mock");
    assert!(json["process"].is_null());
    assert!(json["timing"]["process_ms"].is_null());
    let history_id = json["history_id"].as_i64().expect("history_id");
    assert_eq!(env.history_text(history_id), "hello OSTT");

    // 2. Successful processing action
    let output = env.run(&["transcribe", audio, "-p", "upper", "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["raw_text"], "hello OSTT");
    assert_eq!(json["text"], "HELLO OSTT");
    assert_eq!(json["process"]["action"], "upper");
    assert_eq!(json["process"]["status"], "ok");
    assert!(json["process"]["error"].is_null());
    assert!(json["timing"]["process_ms"].is_u64());
    let next_id = json["history_id"].as_i64().expect("history_id");
    assert!(next_id > history_id);
    assert_eq!(env.history_text(next_id), "hello OSTT");

    // 3. Failed processing action -> exit 3, JSON still valid on stdout, error on stderr
    let output = env.run(&["transcribe", audio, "-p", "fail", "--format", "json"]);
    assert_eq!(output.status.code(), Some(3));
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["raw_text"], "hello OSTT");
    assert_eq!(json["text"], "hello OSTT");
    assert_eq!(json["process"]["action"], "fail");
    assert_eq!(json["process"]["status"], "failed");
    assert!(
        json["process"]["error"]
            .as_str()
            .unwrap()
            .contains("action broke"),
        "error: {}",
        json["process"]["error"]
    );
    assert!(json["timing"]["process_ms"].is_u64());
    let stderr: Value = serde_json::from_slice(&output.stderr).expect("JSON error on stderr");
    assert_eq!(stderr["error"]["kind"], "process_failed");
}

#[test]
fn transcribe_json_with_output_file_delivers_text_to_file_and_json_to_stdout() {
    let env = TestEnv::new("printf 'hello ostt'");
    let audio = audio_arg(&env.audio);

    let out_ok = env.root.path().join("ok.txt");
    let output = env.run(&[
        "transcribe",
        audio,
        "-p",
        "upper",
        "-o",
        out_ok.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(std::fs::read_to_string(&out_ok).unwrap(), "HELLO OSTT");
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["text"], "HELLO OSTT");
    assert_eq!(json["raw_text"], "hello OSTT");

    let out_fail = env.root.path().join("fail.txt");
    let output = env.run(&[
        "transcribe",
        audio,
        "-p",
        "fail",
        "-o",
        out_fail.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(std::fs::read_to_string(&out_fail).unwrap(), "hello OSTT");
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["text"], "hello OSTT");
    assert_eq!(json["process"]["status"], "failed");
}

#[test]
fn transcribe_json_skips_processing_when_transcription_is_empty() {
    let env = TestEnv::new("printf 'silence'");
    let audio = audio_arg(&env.audio);

    let output = env.run(&["transcribe", audio, "-p", "upper", "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["text"], "");
    assert_eq!(json["raw_text"], "");
    assert!(json["process"].is_null());
    assert!(json["timing"]["process_ms"].is_null());
}

#[test]
fn transcribe_human_output_stays_unchanged() {
    let env = TestEnv::new("printf 'hello ostt'");
    let audio = audio_arg(&env.audio);

    for args in [
        vec!["transcribe", audio],
        vec!["transcribe", audio, "--format", "text"],
    ] {
        let output = env.run(&args);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "hello OSTT\n");
    }

    let output = env.run(&["transcribe", audio, "-p", "fail"]);
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "hello OSTT\n");
    assert!(String::from_utf8_lossy(&output.stderr).starts_with("Error: "));

    for args in [vec!["retry"], vec!["retry", "--format", "text"]] {
        let output = env.run(&args);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "hello OSTT\n");
    }
}

#[test]
fn transcribe_json_reflects_model_override() {
    let env = TestEnv::new("printf 'default output'");
    let audio = audio_arg(&env.audio);

    let output = env.run(&[
        "transcribe",
        audio,
        "-m",
        "command/alt-model",
        "--format",
        "json",
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["text"], "alt model output");
    assert_eq!(json["raw_text"], "alt model output");
    assert_eq!(json["model"], "command/alt-model");
    assert_eq!(json["provider"], "command");
    assert_eq!(json["model_id"], "alt-model");
}

#[test]
fn transcribe_json_emits_null_history_id_when_history_save_fails() {
    let env = TestEnv::new("printf 'hello ostt'");
    let audio = audio_arg(&env.audio);
    // Block SQLite from opening transcription_history.db by making it a directory.
    std::fs::create_dir_all(env.data.join("ostt/transcription_history.db")).unwrap();

    let output = env.run(&["transcribe", audio, "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["text"], "hello OSTT");
    assert!(json["history_id"].is_null());
}

#[test]
fn transcribe_json_exits_1_with_empty_stdout_on_unknown_action_or_missing_file() {
    let env = TestEnv::new("printf 'hello ostt'");
    let audio = audio_arg(&env.audio);

    let output = env.run(&["transcribe", audio, "-p", "nonexistent", "--format", "json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr: Value = serde_json::from_slice(&output.stderr).expect("JSON error on stderr");
    assert_eq!(stderr["error"]["kind"], "invalid_arguments");

    let missing = env.root.path().join("does-not-exist.wav");
    let output = env.run(&["transcribe", missing.to_str().unwrap(), "--format", "json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr: Value = serde_json::from_slice(&output.stderr).expect("JSON error on stderr");
    assert_eq!(stderr["error"]["kind"], "audio_file_not_found");
}

#[test]
fn retry_json_covers_no_action_success_failed_action_and_output_file() {
    let env = TestEnv::new("printf 'hello ostt'");

    // 1. No action
    let output = env.run(&["retry", "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["raw_text"], "hello OSTT");
    assert_eq!(json["text"], "hello OSTT");
    assert!(json["process"].is_null());
    let history_id = json["history_id"].as_i64().expect("history_id");
    assert_eq!(env.history_text(history_id), "hello OSTT");

    // 2. Successful action
    let output = env.run(&["retry", "1", "-p", "upper", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0));
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["raw_text"], "hello OSTT");
    assert_eq!(json["text"], "HELLO OSTT");
    assert_eq!(json["process"]["action"], "upper");
    assert_eq!(json["process"]["status"], "ok");

    // 3. Failed action -> exit 3
    let output = env.run(&["retry", "-p", "fail", "--format", "json"]);
    assert_eq!(output.status.code(), Some(3));
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["text"], "hello OSTT");
    assert_eq!(json["process"]["status"], "failed");
    assert!(json["process"]["error"]
        .as_str()
        .unwrap()
        .contains("action broke"));

    // 4. Explicit output file + JSON
    let out = env.root.path().join("retry-out.txt");
    let output = env.run(&[
        "retry",
        "-p",
        "upper",
        "-o",
        out.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "HELLO OSTT");
    let json = parse_stdout_json(&output);
    assert_contract(&json);
    assert_eq!(json["text"], "HELLO OSTT");
}

#[test]
fn action_picker_with_json_format_exits_2_for_all_commands() {
    let env = TestEnv::new("printf 'hello ostt'");
    let audio = audio_arg(&env.audio);

    for args in [
        vec!["transcribe", audio, "-p", "--format", "json"],
        vec!["transcribe", audio, "--format", "json", "-p"],
        vec!["retry", "-p", "--format", "json"],
        vec!["retry", "--format", "json", "-p"],
        vec!["record", "-p", "--format", "json"],
        vec!["record", "--format", "json", "-p"],
        vec!["-p", "--format", "json"],
        vec!["--format", "json", "-p"],
        vec!["--format", "json", "record", "-p"],
        vec!["-p", "", "record", "--format", "json"],
        vec!["--format", "json", "transcribe", audio],
        vec!["--format", "json", "launch", "-p"],
        vec!["launch", "-p", "--format", "json"],
        vec!["launch", "--format", "json", "-p"],
        vec!["launch", "--", "-p", "--format", "json"],
        vec!["-p", "", "launch", "--format", "json"],
        vec!["--format", "json", "launch", "transcribe", audio],
    ] {
        let output = env.run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, got {:?}, stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stdout.is_empty(),
            "stdout should be empty on exit 2 for {args:?}"
        );
    }
}

/// Apps that record audio themselves pass it to `ostt transcribe`. Without the
/// audio, `ostt retry` transcribed an older recording than history showed.
#[test]
fn a_saved_recording_is_what_retry_transcribes_next() {
    let env = TestEnv::new("printf 'unused'");
    std::fs::write(&env.audio, b"spoken words").unwrap();
    let cat = ["transcribe", audio_arg(&env.audio), "-m", "command/cat"];

    assert!(env.run(&cat).status.success());
    assert_eq!(env.new_recordings(), [], "audio is only kept when asked");

    let output = env.run(&[&cat[..], &["--save-recording"]].concat());
    assert_eq!(output.stdout, b"spoken words\n");
    let saved = env.new_recordings();
    assert_eq!(saved.len(), 1);
    assert!(saved[0].0.starts_with("ostt-recording-") && saved[0].0.ends_with(".wav"));
    assert_eq!(saved[0].1, b"spoken words");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = env.data.join("ostt/recordings").join(&saved[0].0);
        let mode = std::fs::metadata(path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // The app may delete its own copy.
    std::fs::remove_file(&env.audio).unwrap();
    assert_eq!(
        env.run(&["retry", "-m", "command/cat"]).stdout,
        b"spoken words\n"
    );
}

/// Retrying matters most after a failure, whatever failed.
#[test]
fn a_recording_is_saved_even_if_transcription_fails() {
    for args in [
        ["-m", "command/broken"],
        ["-m", "openai/whisper-1"],
        ["-m", "whisper/not-installed"],
        ["-p", "no-such-action"],
    ] {
        let env = TestEnv::new("printf 'unused'");
        let audio = audio_arg(&env.audio);
        let output = env.run(&[&["transcribe", audio, "--save-recording"], &args[..]].concat());
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(env.new_recordings().len(), 1, "{args:?}");
    }
}

/// Losing the transcript because the audio could not be kept would be worse.
#[test]
fn a_recording_that_cannot_be_saved_is_still_transcribed() {
    let env = TestEnv::new("printf 'words'");
    let recordings = env.data.join("ostt/recordings");
    std::fs::remove_dir_all(&recordings).unwrap();
    std::fs::write(&recordings, b"not a folder").unwrap();
    let output = env.run(&["transcribe", audio_arg(&env.audio), "--save-recording"]);
    assert_eq!(output.stdout, b"words\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Warning: Could not save the recording"),
        "{stderr}"
    );
}

#[test]
fn junk_is_not_saved_and_odd_extensions_are_dropped() {
    let env = TestEnv::new("printf 'words'");
    for (name, content, saved) in [
        ("empty.wav", &b""[..], 0),
        ("odd.w v\n", b"x", 1),
        ("none", b"x", 2),
    ] {
        let file = env.root.path().join(name);
        std::fs::write(&file, content).unwrap();
        env.run(&["transcribe", audio_arg(&file), "--save-recording"]);
        let names = env.new_recordings();
        assert_eq!(names.len(), saved, "{name:?}");
        assert!(names.iter().all(|(name, _)| name.ends_with(".audio")));
    }
}

/// Another ostt may prune the copy before this one reads it, so the original
/// is transcribed, unless reading it for the copy used it up.
#[cfg(unix)]
#[test]
fn the_original_is_transcribed_unless_it_can_only_be_read_once() {
    let env = TestEnv::new("printf 'unused'");
    let args = ["--save-recording", "-m"];
    let original = audio_arg(&env.audio);
    let output = env.run(&[&["transcribe", original], &args[..], &["command/show-path"]].concat());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), original);

    let fifo = env.root.path().join("fifo");
    let made = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(made.success());
    let target = fifo.clone();
    let writer = std::thread::spawn(move || std::fs::write(target, b"once"));
    let fifo = audio_arg(&fifo);
    let output = env.run(&[&["transcribe", fifo], &args[..], &["command/cat"]].concat());
    assert_eq!(output.stdout, b"once\n");
    writer.join().unwrap().unwrap();
}

#[test]
fn leftovers_of_an_interrupted_save_are_removed_later() {
    let env = TestEnv::new("printf 'words'");
    let dir = env.data.join("ostt/recordings");
    let hour = std::time::Duration::from_secs(3600);
    for (name, age) in [(".ostt-keep-old", 2 * hour), (".ostt-keep-new", hour / 2)] {
        let file = std::fs::File::create(dir.join(name)).unwrap();
        file.set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }
    env.run(&["transcribe", audio_arg(&env.audio), "--save-recording"]);
    assert!(!dir.join(".ostt-keep-old").exists());
    assert!(dir.join(".ostt-keep-new").exists());
}

/// The ten newest recordings are kept, and the one being transcribed is one of
/// them even if it is a copy of the oldest.
#[test]
fn saving_prunes_old_recordings_but_not_the_one_in_use() {
    let env = TestEnv::new("printf 'unused'");
    let dir = env.data.join("ostt/recordings");
    let oldest = dir.join("ostt-recording-20261203-100000.wav");
    for i in 1..10 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(
            dir.join(format!("ostt-recording-20261203-10000{i}.wav")),
            b"x",
        )
        .unwrap();
    }
    let output = env.run(&[
        "transcribe",
        audio_arg(&oldest),
        "--save-recording",
        "-m",
        "command/cat",
    ]);
    assert_eq!(output.stdout, b"fake audio\n");
    assert!(!oldest.exists());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 10);
}
