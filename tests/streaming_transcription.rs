//! End-to-end contract tests for `ostt transcribe - --stream --format jsonl`.

#[cfg(unix)]
mod unix_tests {
    use serde_json::Value;
    use std::collections::BTreeSet;
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::os::unix::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Output, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    const STREAM_ARGS: [&str; 5] = ["transcribe", "-", "--stream", "--format", "jsonl"];

    #[derive(Clone)]
    enum MockDaemonMode {
        /// Sends the next of `partials` after each audio frame, the rest after
        /// the end of audio, then `final_text` once `final_delay` has passed.
        Stream {
            partials: Vec<(String, String)>,
            final_text: String,
            final_delay: Duration,
        },
        /// Sends a partial (`chunk-1`, `chunk-2`, ...) for every audio frame.
        PartialPerChunk,
        /// After the end of audio, sends many large partials, then the final.
        Flood,
        /// Never sends a final, and keeps the connection open.
        NoFinal,
        /// Never answers `stream_begin`.
        NoAnswer,
        ErrorAfterFirstChunk(String),
        /// Refuses `stream_begin` with this `error_kind`.
        Refuse(&'static str),
        OlderDaemonDisconnect,
    }

    impl MockDaemonMode {
        fn stream(partials: &[(&str, &str)], final_text: &str) -> Self {
            Self::Stream {
                partials: partials
                    .iter()
                    .map(|(c, t)| ((*c).to_string(), (*t).to_string()))
                    .collect(),
                final_text: final_text.to_string(),
                final_delay: Duration::ZERO,
            }
        }
    }

    #[derive(Debug, Default)]
    struct RecordedDaemonState {
        pcm_streams: Vec<Vec<u8>>,
        stream_begin_configs: Vec<Value>,
        /// Audio frames received by `NoFinal`, and whether the audio ended.
        audio_frames: usize,
        audio_ended: bool,
    }

    type SharedDaemonState = Arc<Mutex<RecordedDaemonState>>;

    struct MockDaemon {
        handle: tokio::task::JoinHandle<()>,
        recorded: SharedDaemonState,
        /// Set once the daemon has sent every event of a `Flood`.
        flood_sent: Arc<AtomicBool>,
    }

    impl Drop for MockDaemon {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    struct TestEnv {
        root: tempfile::TempDir,
        config: PathBuf,
        data: PathBuf,
        state: PathBuf,
        runtime: PathBuf,
    }

    impl TestEnv {
        fn new() -> Self {
            Self::with_selected_model(Some(("parakeet", "stream-mock")))
        }

        fn with_selected_model(selected: Option<(&str, &str)>) -> Self {
            let root = tempfile::tempdir().unwrap();
            let config = root.path().join("config");
            let data = root.path().join("data");
            let state = root.path().join("state");
            let runtime = root.path().join("runtime");
            std::fs::create_dir_all(config.join("ostt")).unwrap();
            std::fs::create_dir_all(data.join("ostt/models")).unwrap();
            std::fs::create_dir_all(&state).unwrap();
            std::fs::create_dir_all(&runtime).unwrap();

            // Register a dummy installed local parakeet model so preflight passes.
            let model_file = data.join("ostt/models/stream-mock.gguf");
            std::fs::write(&model_file, b"not-a-real-gguf").unwrap();
            let models_json = serde_json::json!({
                "installed": [{
                    "id": "stream-mock",
                    "provider_id": "parakeet",
                    "name": "Stream Mock",
                    "filename": "stream-mock.gguf",
                    "size_bytes": 15,
                    "downloaded_at": "2026-12-03T00:00:00Z"
                }],
                "custom_models": [{
                    "id": "stream-mock",
                    "provider_id": "parakeet",
                    "name": "Stream Mock",
                    "description": "Mock streaming model",
                    "languages": ["en", "sv"],
                    "size_mb": 1,
                    "url": "https://example.invalid/stream-mock.gguf"
                }]
            });
            std::fs::write(
                data.join("ostt/models/models.json"),
                serde_json::to_vec_pretty(&models_json).unwrap(),
            )
            .unwrap();

            let transcription_section = match selected {
                Some((provider, model)) => {
                    format!(
                        "[transcription]\nprovider = {provider:?}\nmodel = {model:?}\nkeywords = [\"OSTT\", \"Parakeet\"]\n"
                    )
                }
                None => "[transcription]\nkeywords = [\"OSTT\", \"Parakeet\"]\n".to_string(),
            };

            let toml = format!(
                r#"
[audio]
device = "default"

{transcription_section}

[command.mock-cmd]
command = "printf 'hello'"

[http.mock-http]
endpoint = "http://127.0.0.1:9/v1/audio/transcriptions"

[http.mock-http.params]
model = "mock"

[text.replace]
ostt = "OSTT"

[process.actions.upper]
name = "Upper"
type = "bash"
command = "tr '[:lower:]' '[:upper:]'"

[process.actions.fail]
name = "Fail"
type = "bash"
command = "echo 'action failed' >&2; exit 1"
"#
            );
            std::fs::write(config.join("ostt/ostt.toml"), toml).unwrap();

            Self {
                root,
                config,
                data,
                state,
                runtime,
            }
        }

        fn write_credentials(&self, content: &str) {
            std::fs::write(self.data.join("ostt/credentials"), content).unwrap();
        }

        fn socket_path(&self) -> PathBuf {
            self.data.join("ostt/ostt-daemon.sock")
        }

        fn history_text(&self, id: i64) -> String {
            let conn = rusqlite::Connection::open(self.data.join("ostt/transcription_history.db"))
                .expect("open history db");
            conn.query_row(
                "SELECT text FROM transcriptions WHERE id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .expect("history row")
        }

        fn mock_daemon(&self, mode: MockDaemonMode) -> MockDaemon {
            spawn_mock_daemon(&self.socket_path(), "stream-mock", mode)
        }

        fn command(&self, args: &[&str]) -> Command {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_ostt"));
            cmd.args(args)
                .env("HOME", self.root.path())
                .env("XDG_CONFIG_HOME", &self.config)
                .env("XDG_DATA_HOME", &self.data)
                .env("XDG_STATE_HOME", &self.state)
                .env("XDG_RUNTIME_DIR", &self.runtime)
                .env("HTTPS_PROXY", "http://127.0.0.1:9")
                .env("NO_PROXY", "127.0.0.1,localhost")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd
        }

        /// Starts ostt with stdin open for the test to write to.
        fn spawn(&self, args: &[&str]) -> Child {
            let mut cmd = self.command(args);
            cmd.stdin(Stdio::piped());
            cmd.spawn().unwrap()
        }

        /// Runs ostt to completion with `stdin_bytes` on stdin.
        async fn run(&self, args: &[&str], stdin_bytes: &[u8]) -> Output {
            let mut child = self.spawn(args);
            let stdin_bytes = stdin_bytes.to_vec();
            tokio::task::spawn_blocking(move || {
                if let Err(err) = child.stdin.take().unwrap().write_all(&stdin_bytes) {
                    assert_eq!(err.kind(), ErrorKind::BrokenPipe, "writing stdin: {err}");
                }
                child.wait_with_output().unwrap()
            })
            .await
            .unwrap()
        }
    }

    /// Reads one audio frame: `None` at EOF, `Some(None)` at the end of audio.
    async fn read_pcm_frame(stream: &mut UnixStream) -> Option<Option<Vec<u8>>> {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await.ok()?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 {
            return Some(None);
        }
        let mut chunk = vec![0u8; len];
        stream.read_exact(&mut chunk).await.ok()?;
        Some(Some(chunk))
    }

    async fn read_json_frame(stream: &mut UnixStream) -> Option<Value> {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await.ok()?;
        let mut buf = vec![0u8; u32::from_le_bytes(len_buf) as usize];
        stream.read_exact(&mut buf).await.ok()?;
        serde_json::from_slice(&buf).ok()
    }

    async fn write_json_frame(stream: &mut UnixStream, value: &Value) {
        let payload = serde_json::to_vec(value).unwrap();
        let _ = stream
            .write_all(&(payload.len() as u32).to_le_bytes())
            .await;
        let _ = stream.write_all(&payload).await;
        let _ = stream.flush().await;
    }

    fn partial(committed: &str, tentative: &str) -> Value {
        serde_json::json!({"type": "partial", "committed": committed, "tentative": tentative})
    }

    fn spawn_mock_daemon(socket_path: &Path, model_id: &str, mode: MockDaemonMode) -> MockDaemon {
        let _ = std::fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path).unwrap();
        let model_id = model_id.to_string();
        let recorded: SharedDaemonState = Arc::default();
        let flood_sent = Arc::new(AtomicBool::new(false));
        let (state, flood) = (Arc::clone(&recorded), Arc::clone(&flood_sent));

        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve_connection(
                    stream,
                    model_id.clone(),
                    mode.clone(),
                    Arc::clone(&state),
                    Arc::clone(&flood),
                ));
            }
        });
        MockDaemon {
            handle,
            recorded,
            flood_sent,
        }
    }

    async fn serve_connection(
        mut stream: UnixStream,
        model_id: String,
        mode: MockDaemonMode,
        recorded: SharedDaemonState,
        flood_sent: Arc<AtomicBool>,
    ) {
        let Some(req) = read_json_frame(&mut stream).await else {
            return;
        };
        match req["type"].as_str() {
            Some("ping") => {
                let pong = serde_json::json!({"ok": true, "model_id": model_id, "backend": "CPU", "device": "Mock"});
                write_json_frame(&mut stream, &pong).await;
                return;
            }
            Some("stream_begin") => {}
            _ => return,
        }
        recorded
            .lock()
            .unwrap()
            .stream_begin_configs
            .push(req["config"].clone());
        match mode {
            MockDaemonMode::OlderDaemonDisconnect => return,
            MockDaemonMode::NoAnswer => {
                std::future::pending::<()>().await;
            }
            MockDaemonMode::Refuse(kind) => {
                // As if the model loads first, so that the audio has ended.
                tokio::time::sleep(Duration::from_millis(200)).await;
                let refusal = serde_json::json!({"ok": false, "error_kind": kind, "error": format!("mock daemon: {kind}")});
                write_json_frame(&mut stream, &refusal).await;
                return;
            }
            _ => write_json_frame(&mut stream, &serde_json::json!({"ok": true})).await,
        }

        match mode {
            MockDaemonMode::Stream {
                partials,
                final_text,
                final_delay,
            } => {
                let mut pcm = Vec::new();
                let mut partials = partials.into_iter();
                while let Some(frame) = read_pcm_frame(&mut stream).await {
                    let Some(chunk) = frame else {
                        for (c, t) in partials.by_ref() {
                            write_json_frame(&mut stream, &partial(&c, &t)).await;
                        }
                        recorded.lock().unwrap().pcm_streams.push(pcm);
                        tokio::time::sleep(final_delay).await;
                        let fin = serde_json::json!({"type": "final", "text": final_text});
                        write_json_frame(&mut stream, &fin).await;
                        return;
                    };
                    pcm.extend_from_slice(&chunk);
                    if let Some((c, t)) = partials.next() {
                        write_json_frame(&mut stream, &partial(&c, &t)).await;
                    }
                }
            }
            MockDaemonMode::PartialPerChunk => {
                let mut index = 0;
                while let Some(Some(_)) = read_pcm_frame(&mut stream).await {
                    index += 1;
                    write_json_frame(&mut stream, &partial(&format!("chunk-{index}"), "")).await;
                }
            }
            MockDaemonMode::Flood => {
                while let Some(Some(_)) = read_pcm_frame(&mut stream).await {}
                let words = "word ".repeat(800);
                for index in 0..2_000 {
                    write_json_frame(&mut stream, &partial(&format!("{index} {words}"), "")).await;
                }
                write_json_frame(
                    &mut stream,
                    &serde_json::json!({"type": "final", "text": "flooded"}),
                )
                .await;
                flood_sent.store(true, Ordering::SeqCst);
            }
            MockDaemonMode::NoFinal => {
                while let Some(frame) = read_pcm_frame(&mut stream).await {
                    let mut state = recorded.lock().unwrap();
                    match frame {
                        Some(_) => state.audio_frames += 1,
                        None => {
                            state.audio_ended = true;
                            break;
                        }
                    }
                }
                // Keep the connection open, as a daemon still finishing would.
                std::future::pending::<()>().await;
            }
            MockDaemonMode::ErrorAfterFirstChunk(message) => {
                read_pcm_frame(&mut stream).await;
                let error = serde_json::json!({"type": "error", "error": message});
                write_json_frame(&mut stream, &error).await;
            }
            MockDaemonMode::Refuse(_)
            | MockDaemonMode::OlderDaemonDisconnect
            | MockDaemonMode::NoAnswer => unreachable!(),
        }
    }

    fn parse_jsonl(stdout: &[u8]) -> Vec<Value> {
        String::from_utf8(stdout.to_vec())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
            .collect()
    }

    /// Asserts that ostt exited with `code` and a JSON error of `kind` on
    /// stderr, and returns the error object.
    fn assert_json_error(output: &Output, code: i32, kind: &str) -> Value {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "stderr: {stderr}");
        let error: Value = serde_json::from_str(&stderr)
            .unwrap_or_else(|err| panic!("stderr is not one JSON object ({err}): {stderr}"));
        assert_eq!(error["error"]["kind"], kind, "stderr: {stderr}");
        error["error"].clone()
    }

    fn assert_success(output: &Output) {
        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn wait_exit(child: &mut Child, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ostt did not exit within {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until the mock daemon's recorded state satisfies `done`.
    async fn wait_for_daemon(daemon: &MockDaemon, done: impl Fn(&RecordedDaemonState) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(&daemon.recorded.lock().unwrap()) {
            assert!(
                Instant::now() < deadline,
                "the mock daemon did not get there"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Asserts that ostt was ended by SIGINT and printed nothing.
    fn assert_aborted(child: &mut Child, status: ExitStatus) {
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
        let mut stdout = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut stdout)
            .unwrap();
        assert!(stdout.is_empty(), "{}", String::from_utf8_lossy(&stdout));
    }

    fn keys_of(value: &Value) -> BTreeSet<&str> {
        value
            .as_object()
            .expect("JSON object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    fn sample_pcm_bytes(num_samples: usize) -> Vec<u8> {
        (0..num_samples)
            .flat_map(|i| (((i as i32 * 37) % 10_000 - 5_000) as i16).to_le_bytes())
            .collect()
    }

    const FINAL_KEYS: [&str; 9] = [
        "event",
        "text",
        "raw_text",
        "model",
        "provider",
        "model_id",
        "history_id",
        "process",
        "timing",
    ];

    /// Splits stream output into its partials and its final, checking the
    /// documented fields of every event.
    fn split_events(lines: &[Value]) -> (Vec<(String, String)>, &Value) {
        let (last, partials) = lines.split_last().expect("at least the final event");
        assert_eq!(keys_of(last), FINAL_KEYS.into_iter().collect());
        assert_eq!(last["event"], "final");
        let partials: Vec<(String, String)> = partials
            .iter()
            .map(|line| {
                assert_eq!(
                    keys_of(line),
                    ["event", "committed", "tentative"].into_iter().collect()
                );
                assert_eq!(line["event"], "partial");
                (
                    line["committed"].as_str().unwrap().to_string(),
                    line["tentative"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        (partials, last)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_prints_partials_and_a_final_in_the_documented_shape() {
        let env = TestEnv::new();
        let daemon = env.mock_daemon(MockDaemonMode::stream(
            &[("hej", " ostt"), ("hej", " ostt"), ("hej ostt", " test")],
            "  hej ostt test  ",
        ));
        let pcm = sample_pcm_bytes(4800); // 300 ms @ 16 kHz

        let mut args = STREAM_ARGS.to_vec();
        args.extend(["--param", "language=sv"]);
        let out = env.run(&args, &pcm).await;
        assert_success(&out);
        let lines = parse_jsonl(&out.stdout);
        let (partials, last) = split_events(&lines);

        // Partials may be skipped, but come in order and never repeat.
        let snapshots = [("hej", " ostt"), ("hej ostt", " test")];
        let mut expected = snapshots.iter();
        for (committed, tentative) in &partials {
            assert!(
                expected.any(|(c, t)| c == committed && t == tentative),
                "unexpected or out-of-order partial in {partials:?}"
            );
        }

        assert_eq!(last["raw_text"], "hej OSTT test");
        assert_eq!(last["text"], "hej OSTT test");
        assert_eq!(last["model"], "parakeet/stream-mock");
        assert_eq!(last["provider"], "parakeet");
        assert_eq!(last["model_id"], "stream-mock");
        let history_id = last["history_id"].as_i64().expect("history_id saved");
        assert_eq!(env.history_text(history_id), "hej OSTT test");
        assert!(last["process"].is_null());
        assert!(last["timing"]["transcription_ms"].is_u64());
        assert!(last["timing"]["process_ms"].is_null());

        // The audio arrives byte for byte, with `--param` and saved keywords.
        let state = daemon.recorded.lock().unwrap();
        assert_eq!(state.pcm_streams[0], pcm);
        assert_eq!(state.stream_begin_configs[0]["language"], "sv");
        assert_eq!(
            state.stream_begin_configs[0]["vocabulary"],
            serde_json::json!(["OSTT", "Parakeet"])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_runs_the_action_on_the_final_text_only() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::stream(&[("hej", " ostt")], "hej ostt"));
        let mut args = STREAM_ARGS.to_vec();
        args.extend([
            "--input-format",
            "s16le",
            "--sample-rate",
            "16000",
            "-p",
            "upper",
        ]);
        let out = env.run(&args, &sample_pcm_bytes(4800)).await;
        assert_success(&out);
        let lines = parse_jsonl(&out.stdout);
        let (partials, last) = split_events(&lines);
        assert!(partials.iter().all(|(c, _)| c == "hej"));
        assert_eq!(last["raw_text"], "hej OSTT");
        assert_eq!(last["text"], "HEJ OSTT");
        assert_eq!(last["process"]["action"], "upper");
        assert_eq!(last["process"]["status"], "ok");
        assert!(last["process"]["error"].is_null());
        assert!(last["timing"]["process_ms"].is_u64());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_with_a_failed_action_delivers_the_raw_text_and_exits_3() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::stream(&[], "hej ostt"));
        let out_file = env.root.path().join("streamed.txt");
        let mut args = STREAM_ARGS.to_vec();
        args.extend(["-p", "fail", "-o", out_file.to_str().unwrap()]);
        let out = env.run(&args, &sample_pcm_bytes(4800)).await;
        assert_json_error(&out, 3, "process_failed");
        let lines = parse_jsonl(&out.stdout);
        let (_, last) = split_events(&lines);
        assert_eq!(last["text"], "hej OSTT");
        assert_eq!(last["raw_text"], "hej OSTT");
        assert_eq!(last["process"]["action"], "fail");
        assert_eq!(last["process"]["status"], "failed");
        assert!(last["process"]["error"].is_string());
        assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "hej OSTT");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_prints_no_final_when_explicit_delivery_fails() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::stream(&[], "hej"));
        let bad_out = env.root.path().join("no-such-dir/out.txt");
        let mut args = STREAM_ARGS.to_vec();
        args.extend(["-o", bad_out.to_str().unwrap()]);
        let out = env.run(&args, &sample_pcm_bytes(4800)).await;
        assert_json_error(&out, 1, "other");
        let lines = parse_jsonl(&out.stdout);
        assert!(
            lines.iter().all(|line| line["event"] != "final"),
            "{lines:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_with_an_empty_transcript_skips_the_action() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::stream(&[], "   "));
        let mut args = STREAM_ARGS.to_vec();
        args.extend(["-p", "fail"]);
        let out = env.run(&args, &sample_pcm_bytes(4800)).await;
        assert_success(&out);
        let lines = parse_jsonl(&out.stdout);
        let (partials, last) = split_events(&lines);
        assert!(partials.is_empty());
        assert_eq!(last["text"], "");
        assert_eq!(last["raw_text"], "");
        assert!(last["process"].is_null());
        assert!(last["timing"]["process_ms"].is_null());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_drops_a_dangling_odd_byte_and_still_finishes() {
        let env = TestEnv::new();
        let daemon = env.mock_daemon(MockDaemonMode::stream(&[], "hej"));
        let out = env.run(&STREAM_ARGS, &[1, 2, 3]).await;
        assert_success(&out);
        assert!(out.stderr.is_empty());
        let lines = parse_jsonl(&out.stdout);
        assert_eq!(split_events(&lines).1["text"], "hej");
        assert_eq!(daemon.recorded.lock().unwrap().pcm_streams[0], [1, 2]);
    }

    /// `transcription_ms` is the time from the end of audio to the final
    /// result, not the length of the dictation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_transcription_ms_measures_finishing_after_the_end_of_audio() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::Stream {
            partials: Vec::new(),
            final_text: "paced".into(),
            final_delay: Duration::from_millis(300),
        });
        let mut child = env.spawn(&STREAM_ARGS);
        let mut stdin = child.stdin.take().unwrap();
        // 1.5 s of audio, delivered in real time.
        for _ in 0..15 {
            stdin.write_all(&sample_pcm_bytes(1600)).unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        drop(stdin);
        let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
            .await
            .unwrap();
        assert_success(&out);
        let lines = parse_jsonl(&out.stdout);
        let ms = split_events(&lines).1["timing"]["transcription_ms"]
            .as_u64()
            .unwrap();
        assert!((300..1_000).contains(&ms), "transcription_ms = {ms}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_stdout_reader_still_gets_the_final() {
        let env = TestEnv::new();
        let daemon = env.mock_daemon(MockDaemonMode::Flood);
        let mut child = env.spawn(&STREAM_ARGS);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&sample_pcm_bytes(1600))
            .unwrap();

        // Nobody reads stdout yet. The daemon must still be able to send
        // everything, far more than the pipes hold.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !daemon.flood_sent.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the daemon was blocked by a reader that did not keep up"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let out = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
            .await
            .unwrap();
        assert_success(&out);
        let lines = parse_jsonl(&out.stdout);
        let (partials, last) = split_events(&lines);
        assert_eq!(last["text"], "flooded");
        assert!(partials.len() < 2_000, "partials were not coalesced");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_first_signal_ends_the_audio_and_the_stream_still_finishes() {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let env = TestEnv::new();
            let daemon = env.mock_daemon(MockDaemonMode::stream(&[("hej", "")], "hej då"));
            let mut child = env.spawn(&STREAM_ARGS);
            let mut stdin = child.stdin.take().unwrap();
            let pcm = sample_pcm_bytes(1600);
            stdin.write_all(&pcm).unwrap();

            // The first partial shows the stream is running; stdin stays open.
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap()["event"],
                "partial"
            );
            unsafe { libc::kill(child.id() as libc::pid_t, signal) };

            let status = wait_exit(&mut child, Duration::from_secs(5)).await;
            drop(stdin);
            assert_eq!(status.code(), Some(0), "signal {signal}");
            let mut rest = Vec::new();
            stdout.read_to_end(&mut rest).unwrap();
            let lines = parse_jsonl(&rest);
            let last = lines.last().expect("a final event");
            assert_eq!(last["event"], "final");
            assert_eq!(last["text"], "hej då");
            assert_eq!(
                env.history_text(last["history_id"].as_i64().unwrap()),
                "hej då"
            );
            assert_eq!(daemon.recorded.lock().unwrap().pcm_streams[0], pcm);
        }
    }

    const SAVE_ARGS: [&str; 6] = [
        "transcribe",
        "-",
        "--stream",
        "--format",
        "jsonl",
        "--save-recording",
    ];

    /// The samples of every saved recording, as s16le bytes.
    fn saved_audio(env: &TestEnv) -> Vec<Vec<u8>> {
        let Ok(dir) = std::fs::read_dir(env.data.join("ostt/recordings")) else {
            return Vec::new();
        };
        dir.map(|entry| entry.unwrap().path())
            .filter(|path| !path.to_str().unwrap().contains("/.ostt-"))
            .map(|path| {
                let mut wav = hound::WavReader::open(path).unwrap();
                assert_eq!((wav.spec().sample_rate, wav.spec().channels), (16_000, 1));
                wav.samples::<i16>()
                    .flat_map(|sample| sample.unwrap().to_le_bytes())
                    .collect()
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stream_saves_its_audio_when_asked() {
        let pcm = sample_pcm_bytes(4000);
        for (mode, args, code, saved) in [
            (MockDaemonMode::stream(&[], "hej"), &STREAM_ARGS[..], 0, 0),
            (MockDaemonMode::stream(&[], "hej"), &SAVE_ARGS[..], 0, 1),
            // Kept for a retry.
            (
                MockDaemonMode::ErrorAfterFirstChunk("broke".into()),
                &SAVE_ARGS[..],
                1,
                1,
            ),
            (MockDaemonMode::Refuse("busy"), &SAVE_ARGS[..], 1, 1),
            // The caller passes it again without `--stream`.
            (
                MockDaemonMode::Refuse("streaming_not_supported"),
                &SAVE_ARGS[..],
                1,
                0,
            ),
        ] {
            let env = TestEnv::new();
            let _daemon = env.mock_daemon(mode);
            let out = env.run(args, &pcm).await;
            assert_eq!(out.status.code(), Some(code));
            let audio = saved_audio(&env);
            assert_eq!(audio.len(), saved);
            if code == 0 && saved == 1 {
                assert_eq!(audio[0], pcm);
            }
        }
    }

    /// Ending the audio with a signal is how `mic | ostt transcribe -` stops,
    /// so it is saved with the text. Ending ostt before that discards it, as
    /// cancelling a recording does, but not once the audio was complete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_aborted_stream_saves_only_audio_that_was_complete() {
        for (close_stdin, signals, saved) in [(false, 1, 1), (false, 2, 0), (true, 1, 1)] {
            let env = TestEnv::new();
            let daemon = env.mock_daemon(if signals == 1 && !close_stdin {
                MockDaemonMode::stream(&[], "hej")
            } else {
                MockDaemonMode::NoFinal
            });
            let mut child = env.spawn(&SAVE_ARGS);
            let mut stdin = child.stdin.take();
            stdin
                .as_mut()
                .unwrap()
                .write_all(&sample_pcm_bytes(1600))
                .unwrap();
            if close_stdin {
                stdin = None;
                wait_for_daemon(&daemon, |state| state.audio_ended).await;
            } else if signals == 2 {
                wait_for_daemon(&daemon, |state| state.audio_frames > 0).await;
            } else {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            for signal in 0..signals {
                if signal == 1 {
                    wait_for_daemon(&daemon, |state| state.audio_ended).await;
                }
                unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
            }
            wait_exit(&mut child, Duration::from_secs(5)).await;
            drop(stdin);
            assert_eq!(saved_audio(&env).len(), saved, "{close_stdin} {signals}");
        }
    }

    /// Loading a model can take seconds. Audio that waited in the pipe until
    /// then filled it, so a microphone writing to it lost what was said next.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn audio_is_read_and_saved_while_the_stream_opens() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::NoAnswer);
        let mut child = env.spawn(&SAVE_ARGS);
        let mut stdin = child.stdin.take().unwrap();
        // More than a pipe holds: ten seconds.
        let pcm = sample_pcm_bytes(160_000);
        let expected = pcm.clone();
        let written = tokio::task::spawn_blocking(move || stdin.write_all(&pcm));
        tokio::time::timeout(Duration::from_secs(3), written)
            .await
            .expect("ostt takes the audio without waiting for the model")
            .unwrap()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while saved_audio(&env).is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(child.try_wait().unwrap().is_none());
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        let status = wait_exit(&mut child, Duration::from_secs(2)).await;
        assert_aborted(&mut child, status);
        assert_eq!(saved_audio(&env), [expected]);
    }

    /// `ostt transcribe - --stream < long.pcm` must not read it all into memory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn input_faster_than_the_model_has_to_wait() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::NoAnswer);
        let mut child = env.spawn(&STREAM_ARGS);
        let mut stdin = child.stdin.take().unwrap();
        let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&written);
        std::thread::spawn(move || {
            while stdin.write_all(&[0; 32_000]).is_ok() {
                counter.fetch_add(32_000, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let so_far = || written.load(std::sync::atomic::Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut before = 0;
        loop {
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(so_far() < 25_000_000, "takes audio without a limit");
            if so_far() == before && before > 0 {
                break;
            }
            assert!(Instant::now() < deadline);
            before = so_far();
        }
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_signal_aborts_the_stream() {
        let env = TestEnv::new();
        let daemon = env.mock_daemon(MockDaemonMode::NoFinal);
        let mut child = env.spawn(&STREAM_ARGS);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&sample_pcm_bytes(1600)).unwrap();
        wait_for_daemon(&daemon, |state| state.audio_frames > 0).await;

        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        wait_for_daemon(&daemon, |state| state.audio_ended).await;
        assert!(
            child.try_wait().unwrap().is_none(),
            "the first signal only ends the audio"
        );
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        let status = wait_exit(&mut child, Duration::from_secs(5)).await;
        drop(stdin);
        assert_aborted(&mut child, status);
    }

    /// A signal while the stream opens ends ostt at once, rather than after
    /// the daemon's handshake timeout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_signal_while_the_stream_opens_ends_ostt() {
        let env = TestEnv::new();
        let daemon = env.mock_daemon(MockDaemonMode::NoAnswer);
        let mut child = env.spawn(&STREAM_ARGS);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&sample_pcm_bytes(1600)).unwrap();
        wait_for_daemon(&daemon, |state| !state.stream_begin_configs.is_empty()).await;

        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        let status = wait_exit(&mut child, Duration::from_secs(2)).await;
        drop(stdin);
        assert_aborted(&mut child, status);
    }

    /// A signal before any audio has arrived, or after it ended while the
    /// final is made, ends ostt: there is no empty `final` and no history.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_signal_without_audio_arriving_ends_ostt_without_a_final() {
        // Before any audio.
        let env = TestEnv::new();
        let daemon = env.mock_daemon(MockDaemonMode::NoFinal);
        let mut child = env.spawn(&STREAM_ARGS);
        wait_for_daemon(&daemon, |state| !state.stream_begin_configs.is_empty()).await;
        // Give ostt time to start reading stdin; nothing arrives there.
        tokio::time::sleep(Duration::from_millis(200)).await;
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        let status = wait_exit(&mut child, Duration::from_secs(2)).await;
        assert_aborted(&mut child, status);
        assert_eq!(daemon.recorded.lock().unwrap().audio_frames, 0);
        assert!(!env.data.join("ostt/transcription_history.db").exists());

        // After the end of audio, while the final is made.
        let env = TestEnv::new();
        let daemon = env.mock_daemon(MockDaemonMode::NoFinal);
        let mut child = env.spawn(&STREAM_ARGS);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&sample_pcm_bytes(1600))
            .unwrap();
        wait_for_daemon(&daemon, |state| state.audio_ended).await;
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        let status = wait_exit(&mut child, Duration::from_secs(2)).await;
        assert_aborted(&mut child, status);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_fails_for_models_that_do_not_stream() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::Refuse("streaming_not_supported"));
        let out = env.run(&STREAM_ARGS, &[0u8; 64]).await;
        assert_json_error(&out, 1, "streaming_not_supported");
        assert!(out.stdout.is_empty());

        // Cloud and external models fail the same way, with or without an API key.
        let without_key = env
            .run(
                &[&STREAM_ARGS[..], &["-m", "openai/whisper-1"]].concat(),
                &[0u8; 64],
            )
            .await;
        assert_json_error(&without_key, 1, "streaming_not_supported");
        env.write_credentials("openai = \"sk-test-dummy\"\n");
        // External profiles never stream, so an unknown one fails the same way.
        for model in [
            "openai/whisper-1",
            "command/mock-cmd",
            "http/mock-http",
            "command/does-not-exist",
        ] {
            let out = env
                .run(&[&STREAM_ARGS[..], &["-m", model]].concat(), &[0u8; 64])
                .await;
            assert_json_error(&out, 1, "streaming_not_supported");
            assert!(out.stdout.is_empty(), "model: {model}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_reports_model_selection_errors() {
        let env = TestEnv::new();
        for model in ["foo/bar", "openai/does-not-exist"] {
            let unknown = env
                .run(&[&STREAM_ARGS[..], &["-m", model]].concat(), &[0u8; 64])
                .await;
            assert_json_error(&unknown, 1, "model_not_found");
        }

        let no_model = TestEnv::with_selected_model(None)
            .run(&STREAM_ARGS, &[0u8; 64])
            .await;
        assert_json_error(&no_model, 1, "no_model_selected");

        let missing = env
            .run(
                &[&STREAM_ARGS[..], &["-m", "parakeet/parakeet-ultra"]].concat(),
                &[0u8; 64],
            )
            .await;
        assert_json_error(&missing, 1, "model_not_downloaded");
    }

    /// A busy daemon fails the stream instead of loading a second copy of
    /// the model in-process.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_fails_with_daemon_busy_when_the_daemon_is_busy() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::Refuse("busy"));
        let out = env.run(&STREAM_ARGS, &sample_pcm_bytes(1600)).await;
        let error = assert_json_error(&out, 1, "daemon_busy");
        assert!(out.stdout.is_empty());
        assert!(
            !format!("{error}").contains("Failed to load model"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_rejects_invalid_arguments() {
        let env = TestEnv::new();
        for args in [
            &["transcribe", "-", "--format", "jsonl"][..],
            &["transcribe", "clip.wav", "--stream", "--format", "jsonl"],
            &["transcribe", "-", "--stream", "--format", "json"],
            &[
                "transcribe",
                "-",
                "--stream",
                "--input-format",
                "s16le",
                "--sample-rate",
                "48000",
                "--format",
                "jsonl",
            ],
        ] {
            let out = env.run(args, &[0u8; 64]).await;
            assert_json_error(&out, 2, "invalid_arguments");
            assert!(out.stdout.is_empty(), "args: {args:?}");
        }

        let picker = env
            .run(
                &["transcribe", "-", "--stream", "-p", "--format", "jsonl"],
                &[0u8; 64],
            )
            .await;
        let error = assert_json_error(&picker, 2, "invalid_arguments");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("--format jsonl"),
            "{error}"
        );

        // Without JSON output the errors are clap's human ones.
        for args in [
            &["transcribe", "-", "--stream"][..],
            &["transcribe", "-", "--stream", "--format", "text"],
        ] {
            let out = env.run(args, &[0u8; 64]).await;
            assert_eq!(out.status.code(), Some(2), "args: {args:?}");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.starts_with("error: ")
                    && stderr.contains("--stream requires --format jsonl"),
                "{stderr}"
            );
        }
        let out = env
            .run(&["transcribe", "-", "--sample-rate", "16000"], &[0u8; 64])
            .await;
        assert_eq!(out.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.starts_with("error: the following required arguments were not provided:")
                && stderr.contains("--input-format <INPUT_FORMAT>"),
            "{stderr}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_fails_on_empty_stdin() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::stream(&[], "unused"));
        let out = env.run(&STREAM_ARGS, &[]).await;
        let error = assert_json_error(&out, 1, "other");
        assert!(out.stdout.is_empty());
        assert!(
            error["message"].as_str().unwrap().contains("No audio data"),
            "{error}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_daemon_error_ends_the_stream_while_stdin_stays_open() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::ErrorAfterFirstChunk(
            "mid-stream inference failure".into(),
        ));
        let mut child = env.spawn(&STREAM_ARGS);
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&sample_pcm_bytes(320)).unwrap();

        let status = wait_exit(&mut child, Duration::from_secs(3)).await;
        drop(stdin);
        let mut stderr = Vec::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        let out = Output {
            status,
            stdout: Vec::new(),
            stderr,
        };
        let error = assert_json_error(&out, 1, "provider_error");
        assert!(
            format!("{error}").contains("mid-stream inference failure"),
            "{error}"
        );
    }

    /// The reader of stdout going away ends the stream quietly, even while
    /// stdin stays open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_closed_stdout_ends_the_stream_quietly() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::PartialPerChunk);
        let mut child = env.spawn(&STREAM_ARGS);
        let mut stdin = child.stdin.take().unwrap();
        // Writes below POSIX PIPE_BUF (512 bytes on macOS) arrive as one frame
        // each, so every write produces a new partial.
        stdin.write_all(&sample_pcm_bytes(64)).unwrap();

        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut first_line = String::new();
        stdout.read_line(&mut first_line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&first_line).unwrap()["committed"],
            "chunk-1"
        );
        drop(stdout);

        // Keep the audio coming, as a recorder would. A child that another
        // test in this process spawns at this moment holds a copy of the read
        // end until it calls exec, so one write may still succeed; a later
        // one fails.
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("ostt did not exit after its stdout was closed");
            }
            let _ = stdin.write_all(&sample_pcm_bytes(64));
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        drop(stdin);
        assert_eq!(status.code(), Some(0));
        let mut stderr = Vec::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        assert!(stderr.is_empty(), "{}", String::from_utf8_lossy(&stderr));
    }

    /// An older daemon closes the connection on `stream_begin`; ostt then
    /// loads the model itself (here a placeholder file, so loading fails).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream_falls_back_in_process_when_an_older_daemon_disconnects() {
        let env = TestEnv::new();
        let _daemon = env.mock_daemon(MockDaemonMode::OlderDaemonDisconnect);
        let out = env.run(&STREAM_ARGS, &[0u8; 64]).await;
        let error = assert_json_error(&out, 1, "provider_error");
        assert!(out.stdout.is_empty());
        assert!(
            format!("{error}").contains("Failed to load model"),
            "expected the in-process model load to be attempted, got: {error}"
        );
    }

    /// The in-process fallback transcribing for real. Needs a streaming GGUF
    /// in `OSTT_TEST_STREAMING_MODEL` and 16 kHz mono s16le speech in
    /// `OSTT_TEST_STREAMING_PCM`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs a streaming model; set OSTT_TEST_STREAMING_MODEL and OSTT_TEST_STREAMING_PCM"]
    async fn stream_falls_back_in_process_and_transcribes_with_a_real_model() {
        let model = std::env::var("OSTT_TEST_STREAMING_MODEL").expect("OSTT_TEST_STREAMING_MODEL");
        let pcm = std::fs::read(
            std::env::var("OSTT_TEST_STREAMING_PCM").expect("OSTT_TEST_STREAMING_PCM"),
        )
        .unwrap();
        let env = TestEnv::new();
        std::fs::copy(model, env.data.join("ostt/models/stream-mock.gguf")).unwrap();
        let _daemon = env.mock_daemon(MockDaemonMode::OlderDaemonDisconnect);
        let out = env.run(&STREAM_ARGS, &pcm).await;
        assert_success(&out);
        let lines = parse_jsonl(&out.stdout);
        let (partials, last) = split_events(&lines);
        assert!(!partials.is_empty());
        assert!(!last["text"].as_str().unwrap().is_empty(), "{last}");
    }

    /// The real-model test environment, `OSTT_TEST_STREAMING_PCM`, and that
    /// speech after 85 s of silence: it starts past the 81.92 s Moonshine
    /// Streaming takes per decode. (Moonshine's decoder repeats or skips
    /// sentences of the same speech repeated back to back, so the speech is
    /// used once.)
    fn long_audio_env() -> (TestEnv, Vec<u8>, Vec<u8>) {
        let model = std::env::var("OSTT_TEST_STREAMING_MODEL").expect("OSTT_TEST_STREAMING_MODEL");
        let pcm = std::fs::read(
            std::env::var("OSTT_TEST_STREAMING_PCM").expect("OSTT_TEST_STREAMING_PCM"),
        )
        .unwrap();
        let env = TestEnv::new();
        std::fs::copy(model, env.data.join("ostt/models/stream-mock.gguf")).unwrap();
        let long = [vec![0u8; 2 * 16_000 * 85], pcm.clone()].concat();
        (env, pcm, long)
    }

    fn word_count(text: &Value) -> usize {
        text.as_str().unwrap().split_whitespace().count()
    }

    /// Before the fix, transcribe.cpp aborted the process on this; with only
    /// its 0.4.1 cap, a stream dropped the speech.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs a streaming model; set OSTT_TEST_STREAMING_MODEL and OSTT_TEST_STREAMING_PCM"]
    async fn a_stream_longer_than_the_model_limit_is_transcribed_in_full_with_a_real_model() {
        let (env, pcm, long) = long_audio_env();
        let out = env.run(&STREAM_ARGS, &pcm).await;
        assert_success(&out);
        let once = word_count(&split_events(&parse_jsonl(&out.stdout)).1["text"]);

        let out = env.run(&STREAM_ARGS, &long).await;
        assert_success(&out);
        let lines = parse_jsonl(&out.stdout);
        let last = split_events(&lines).1;
        assert!(word_count(&last["text"]) + 2 >= once, "{last}");
    }

    /// The batch counterpart: before the fix, transcribe.cpp aborted the
    /// process; with only its 0.4.1 cap, it failed with "input too long".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs a streaming model; set OSTT_TEST_STREAMING_MODEL and OSTT_TEST_STREAMING_PCM"]
    async fn a_recording_longer_than_the_model_limit_is_transcribed_in_full_with_a_real_model() {
        let (env, pcm, long) = long_audio_env();
        let args = [
            "transcribe",
            "-",
            "--input-format",
            "s16le",
            "--format",
            "json",
        ];
        let out = env.run(&args, &pcm).await;
        assert_success(&out);
        let once = word_count(&serde_json::from_slice::<Value>(&out.stdout).unwrap()["text"]);

        let out = env.run(&args, &long).await;
        assert_success(&out);
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(word_count(&result["text"]) + 2 >= once, "{result}");
    }
}
