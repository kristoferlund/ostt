//! End-to-end contract tests for `ostt transcribe - --stream --format jsonl`.

#[cfg(unix)]
mod unix_tests {
    use serde_json::Value;
    use std::collections::BTreeSet;
    use std::io::{BufRead, BufReader, ErrorKind, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    #[derive(Clone)]
    enum MockDaemonMode {
        Stream {
            partials: Vec<(String, String)>,
            final_text: String,
        },
        /// Emits a unique partial (`chunk-1`, `chunk-2`, ...) for every PCM
        /// frame received, independent of OS pipe chunking (`PIPE_BUF`).
        PartialPerChunk,
        ErrorAfterFirstChunk(String),
        StreamingNotSupported,
        OlderDaemonDisconnect,
    }

    #[derive(Debug, Default)]
    struct RecordedDaemonState {
        pcm_streams: Vec<Vec<u8>>,
        stream_begin_configs: Vec<Value>,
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

        fn base_command(&self, args: &[&str]) -> Command {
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

        async fn run(&self, args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
            let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
            let stdin_bytes = stdin_bytes.map(|b| b.to_vec());
            let mut cmd = self.base_command(&args.iter().map(String::as_str).collect::<Vec<_>>());

            tokio::task::spawn_blocking(move || {
                if let Some(bytes) = stdin_bytes {
                    cmd.stdin(Stdio::piped());
                    let mut child = cmd.spawn().unwrap();
                    {
                        let mut stdin = child.stdin.take().unwrap();
                        if let Err(err) = stdin.write_all(&bytes) {
                            assert_eq!(
                                err.kind(),
                                ErrorKind::BrokenPipe,
                                "unexpected error writing stdin: {err}"
                            );
                        }
                    }
                    child.wait_with_output().unwrap()
                } else {
                    cmd.stdin(Stdio::null());
                    cmd.output().unwrap()
                }
            })
            .await
            .unwrap()
        }
    }

    async fn read_frame(stream: &mut tokio::net::UnixStream) -> Option<Vec<u8>> {
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await.ok()?;
        let len = u32::from_le_bytes(len_buf) as usize;
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await.ok()?;
        Some(buf)
    }

    async fn write_json_frame(stream: &mut tokio::net::UnixStream, value: &Value) {
        let payload = serde_json::to_vec(value).unwrap();
        let len = payload.len() as u32;
        let _ = stream.write_all(&len.to_le_bytes()).await;
        let _ = stream.write_all(&payload).await;
        let _ = stream.flush().await;
    }

    type SharedDaemonState = Arc<Mutex<RecordedDaemonState>>;

    fn spawn_mock_daemon(
        socket_path: &Path,
        model_id: &str,
        mode: MockDaemonMode,
    ) -> (tokio::task::JoinHandle<()>, SharedDaemonState) {
        let _ = std::fs::remove_file(socket_path);
        let listener = UnixListener::bind(socket_path).unwrap();
        let model_id = model_id.to_string();
        let recorded: SharedDaemonState = Arc::new(Mutex::new(RecordedDaemonState::default()));
        let recorded_clone = Arc::clone(&recorded);

        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let model_id = model_id.clone();
                let mode = mode.clone();
                let recorded = Arc::clone(&recorded_clone);
                tokio::spawn(async move {
                    let Some(req_bytes) = read_frame(&mut stream).await else {
                        return;
                    };
                    let req: Value = serde_json::from_slice(&req_bytes).unwrap();
                    match req["type"].as_str() {
                        Some("ping") => {
                            write_json_frame(
                                &mut stream,
                                &serde_json::json!({
                                    "ok": true,
                                    "model_id": model_id,
                                    "backend": "CPU",
                                    "device": "Mock"
                                }),
                            )
                            .await;
                        }
                        Some("stream_begin") => {
                            recorded
                                .lock()
                                .unwrap()
                                .stream_begin_configs
                                .push(req["config"].clone());
                            match mode {
                                MockDaemonMode::OlderDaemonDisconnect => {}
                                MockDaemonMode::StreamingNotSupported => {
                                    write_json_frame(
                                        &mut stream,
                                        &serde_json::json!({
                                            "ok": false,
                                            "model_id": model_id,
                                            "error_kind": "streaming_not_supported",
                                            "error": format!("Model '{model_id}' does not support streaming transcription.")
                                        }),
                                    )
                                    .await;
                                }
                                MockDaemonMode::ErrorAfterFirstChunk(msg) => {
                                    write_json_frame(
                                        &mut stream,
                                        &serde_json::json!({"ok": true, "model_id": model_id}),
                                    )
                                    .await;
                                    let mut len_buf = [0u8; 4];
                                    if stream.read_exact(&mut len_buf).await.is_ok() {
                                        let len = u32::from_le_bytes(len_buf) as usize;
                                        if len > 0 {
                                            let mut chunk = vec![0u8; len];
                                            let _ = stream.read_exact(&mut chunk).await;
                                        }
                                    }
                                    write_json_frame(
                                        &mut stream,
                                        &serde_json::json!({
                                            "type": "error",
                                            "error": msg
                                        }),
                                    )
                                    .await;
                                }
                                MockDaemonMode::PartialPerChunk => {
                                    write_json_frame(
                                        &mut stream,
                                        &serde_json::json!({
                                            "ok": true,
                                            "model_id": model_id
                                        }),
                                    )
                                    .await;

                                    let mut chunk_idx = 0usize;
                                    loop {
                                        let mut len_buf = [0u8; 4];
                                        if stream.read_exact(&mut len_buf).await.is_err() {
                                            break;
                                        }
                                        let len = u32::from_le_bytes(len_buf) as usize;
                                        if len == 0 {
                                            break;
                                        }
                                        let mut chunk = vec![0u8; len];
                                        if stream.read_exact(&mut chunk).await.is_err() {
                                            break;
                                        }
                                        chunk_idx += 1;
                                        write_json_frame(
                                            &mut stream,
                                            &serde_json::json!({
                                                "type": "partial",
                                                "committed": format!("chunk-{chunk_idx}"),
                                                "tentative": ""
                                            }),
                                        )
                                        .await;
                                    }
                                }
                                MockDaemonMode::Stream {
                                    partials,
                                    final_text,
                                } => {
                                    write_json_frame(
                                        &mut stream,
                                        &serde_json::json!({
                                            "ok": true,
                                            "model_id": model_id
                                        }),
                                    )
                                    .await;

                                    let mut pcm_all = Vec::new();
                                    let mut partials_iter = partials.into_iter();
                                    let mut saw_eof = false;
                                    loop {
                                        let mut len_buf = [0u8; 4];
                                        if stream.read_exact(&mut len_buf).await.is_err() {
                                            break;
                                        }
                                        let len = u32::from_le_bytes(len_buf) as usize;
                                        if len == 0 {
                                            saw_eof = true;
                                            break;
                                        }
                                        let mut chunk = vec![0u8; len];
                                        if stream.read_exact(&mut chunk).await.is_err() {
                                            break;
                                        }
                                        pcm_all.extend_from_slice(&chunk);
                                        if let Some((committed, tentative)) = partials_iter.next() {
                                            write_json_frame(
                                                &mut stream,
                                                &serde_json::json!({
                                                    "type": "partial",
                                                    "committed": committed,
                                                    "tentative": tentative
                                                }),
                                            )
                                            .await;
                                        }
                                    }

                                    if saw_eof {
                                        for (committed, tentative) in partials_iter {
                                            write_json_frame(
                                                &mut stream,
                                                &serde_json::json!({
                                                    "type": "partial",
                                                    "committed": committed,
                                                    "tentative": tentative
                                                }),
                                            )
                                            .await;
                                        }
                                        recorded.lock().unwrap().pcm_streams.push(pcm_all);
                                        write_json_frame(
                                            &mut stream,
                                            &serde_json::json!({
                                                "type": "final",
                                                "text": final_text
                                            }),
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                });
            }
        });

        (handle, recorded)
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
        let mut out = Vec::with_capacity(num_samples * 2);
        for i in 0..num_samples {
            let sample = ((i as i32 * 37) % 10_000 - 5_000) as i16;
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_jsonl_emits_partials_and_workstream_a_final_with_replace_and_process() {
        let env = TestEnv::new();
        let (daemon_handle, recorded) = spawn_mock_daemon(
            &env.socket_path(),
            "stream-mock",
            MockDaemonMode::Stream {
                partials: vec![
                    ("hej".into(), " ostt".into()),
                    // Duplicate snapshot must be deduplicated by the emitter.
                    ("hej".into(), " ostt".into()),
                    ("hej ostt".into(), " test".into()),
                ],
                final_text: "  hej ostt test  ".into(),
            },
        );

        let pcm = sample_pcm_bytes(4800); // 300 ms @ 16 kHz

        // 1. Default streaming JSONL without processing action, with --param language=sv.
        let out = env
            .run(
                &[
                    "transcribe",
                    "-",
                    "--stream",
                    "--param",
                    "language=sv",
                    "--format",
                    "jsonl",
                ],
                Some(&pcm),
            )
            .await;
        assert_eq!(
            out.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let lines: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            lines.len(),
            3,
            "expected 2 deduplicated partials + 1 final: {lines:?}"
        );

        let partial_keys: BTreeSet<&str> =
            ["event", "committed", "tentative"].into_iter().collect();
        assert_eq!(keys_of(&lines[0]), partial_keys);
        assert_eq!(
            lines[0],
            serde_json::json!({"event": "partial", "committed": "hej", "tentative": " ostt"})
        );
        assert_eq!(
            lines[1],
            serde_json::json!({"event": "partial", "committed": "hej ostt", "tentative": " test"})
        );

        let final_keys: BTreeSet<&str> = [
            "event",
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
        let final_ev = &lines[2];
        assert_eq!(keys_of(final_ev), final_keys);
        assert_eq!(final_ev["event"], "final");
        assert_eq!(final_ev["raw_text"], "hej OSTT test");
        assert_eq!(final_ev["text"], "hej OSTT test");
        assert_eq!(final_ev["model"], "parakeet/stream-mock");
        assert_eq!(final_ev["provider"], "parakeet");
        assert_eq!(final_ev["model_id"], "stream-mock");
        let hid = final_ev["history_id"].as_i64().expect("history_id saved");
        assert_eq!(env.history_text(hid), "hej OSTT test");
        assert!(final_ev["process"].is_null());
        assert!(final_ev["timing"]["transcription_ms"].is_u64());
        assert!(final_ev["timing"]["process_ms"].is_null());

        // Exact PCM byte parity, --param language=sv, and saved keywords reached the daemon.
        {
            let state = recorded.lock().unwrap();
            assert_eq!(state.pcm_streams[0], pcm);
            assert_eq!(state.stream_begin_configs[0]["language"], "sv");
            assert_eq!(
                state.stream_begin_configs[0]["vocabulary"],
                serde_json::json!(["OSTT", "Parakeet"])
            );
        }

        // 2. Processing action (`-p upper`) runs on final text only.
        let processed = env
            .run(
                &[
                    "transcribe",
                    "-",
                    "--stream",
                    "--input-format",
                    "s16le",
                    "--sample-rate",
                    "16000",
                    "-p",
                    "upper",
                    "--format",
                    "jsonl",
                ],
                Some(&pcm),
            )
            .await;
        assert_eq!(
            processed.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&processed.stderr)
        );
        let p_lines: Vec<Value> = String::from_utf8(processed.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(p_lines[0]["event"], "partial");
        assert_eq!(p_lines[0]["committed"], "hej");
        let p_final = p_lines.last().unwrap();
        assert_eq!(p_final["event"], "final");
        assert_eq!(p_final["raw_text"], "hej OSTT test");
        assert_eq!(p_final["text"], "HEJ OSTT TEST");
        assert_eq!(p_final["process"]["action"], "upper");
        assert_eq!(p_final["process"]["status"], "ok");
        assert!(p_final["process"]["error"].is_null());
        assert!(p_final["timing"]["process_ms"].is_u64());

        // 3. Failed processing action (`-p fail`) with `-o file`: delivers raw text, emits final, exits 3.
        let out_file = env.root.path().join("streamed.txt");
        let failed = env
            .run(
                &[
                    "transcribe",
                    "-",
                    "--stream",
                    "-p",
                    "fail",
                    "-o",
                    out_file.to_str().unwrap(),
                    "--format",
                    "jsonl",
                ],
                Some(&pcm),
            )
            .await;
        assert_eq!(failed.status.code(), Some(3));
        let f_lines: Vec<Value> = String::from_utf8(failed.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let f_final = f_lines.last().unwrap();
        assert_eq!(f_final["event"], "final");
        assert_eq!(f_final["text"], "hej OSTT test");
        assert_eq!(f_final["raw_text"], "hej OSTT test");
        assert_eq!(f_final["process"]["action"], "fail");
        assert_eq!(f_final["process"]["status"], "failed");
        assert!(f_final["process"]["error"].is_string());
        assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "hej OSTT test");
        let err_json: Value = serde_json::from_slice(&failed.stderr).unwrap();
        assert_eq!(err_json["error"]["kind"], "process_failed");

        // 4. Explicit output delivery failure (`-o /nonexistent/...`): suppresses `final` and exits 1.
        let bad_out = env.root.path().join("no-such-dir/out.txt");
        let bad_delivery = env
            .run(
                &[
                    "transcribe",
                    "-",
                    "--stream",
                    "-o",
                    bad_out.to_str().unwrap(),
                    "--format",
                    "jsonl",
                ],
                Some(&pcm),
            )
            .await;
        assert_eq!(bad_delivery.status.code(), Some(1));
        let delivery_lines: Vec<Value> = String::from_utf8(bad_delivery.stdout)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            delivery_lines.iter().all(|l| l["event"] != "final"),
            "final event must not be emitted when explicit output delivery fails: {delivery_lines:?}"
        );

        // 5. `--format text` with `--stream` outputs only the final text (no JSONL partials).
        let text_out = env
            .run(
                &["transcribe", "-", "--stream", "--format", "text"],
                Some(&pcm),
            )
            .await;
        assert_eq!(text_out.status.code(), Some(0));
        assert_eq!(
            String::from_utf8(text_out.stdout).unwrap().trim(),
            "hej OSTT test"
        );

        daemon_handle.abort();

        // 6. Empty final transcript skips `-p` processing (even `-p fail` exits 0 with process: null).
        let (empty_handle, _) = spawn_mock_daemon(
            &env.socket_path(),
            "stream-mock",
            MockDaemonMode::Stream {
                partials: vec![],
                final_text: "   ".into(),
            },
        );
        let empty_tx = env
            .run(
                &[
                    "transcribe",
                    "-",
                    "--stream",
                    "-p",
                    "fail",
                    "--format",
                    "jsonl",
                ],
                Some(&pcm),
            )
            .await;
        assert_eq!(empty_tx.status.code(), Some(0));
        let empty_final: Value = serde_json::from_slice(&empty_tx.stdout).unwrap();
        assert_eq!(empty_final["event"], "final");
        assert_eq!(empty_final["text"], "");
        assert_eq!(empty_final["raw_text"], "");
        assert!(empty_final["process"].is_null());
        assert!(empty_final["timing"]["process_ms"].is_null());
        empty_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_not_supported_and_error_kinds_through_real_binary() {
        let env = TestEnv::new();
        let (daemon_handle, _) = spawn_mock_daemon(
            &env.socket_path(),
            "stream-mock",
            MockDaemonMode::StreamingNotSupported,
        );

        // 1. Local model whose daemon reports `streaming_not_supported` -> exit 1, structured JSON error.
        let local_unsupported = env
            .run(
                &["transcribe", "-", "--stream", "--format", "jsonl"],
                Some(&[0u8; 64]),
            )
            .await;
        assert_eq!(local_unsupported.status.code(), Some(1));
        assert!(local_unsupported.stdout.is_empty());
        let err: Value = serde_json::from_slice(&local_unsupported.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "streaming_not_supported");

        // 2. Cloud WITHOUT saved API key -> streaming_not_supported (not missing_api_key).
        let cloud_no_key = env
            .run(
                &[
                    "transcribe",
                    "-",
                    "--stream",
                    "-m",
                    "openai/whisper-1",
                    "--format",
                    "jsonl",
                ],
                Some(&[0u8; 64]),
            )
            .await;
        assert_eq!(cloud_no_key.status.code(), Some(1));
        let err: Value = serde_json::from_slice(&cloud_no_key.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "streaming_not_supported");

        // 3. Cloud WITH saved API key, plus external command and HTTP -> streaming_not_supported.
        env.write_credentials("openai = \"sk-test-dummy\"\n");
        for model in ["openai/whisper-1", "command/mock-cmd", "http/mock-http"] {
            let out = env
                .run(
                    &[
                        "transcribe",
                        "-",
                        "--stream",
                        "-m",
                        model,
                        "--format",
                        "jsonl",
                    ],
                    Some(&[0u8; 64]),
                )
                .await;
            assert_eq!(out.status.code(), Some(1), "model: {model}");
            assert!(out.stdout.is_empty());
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(
                err["error"]["kind"], "streaming_not_supported",
                "model: {model}"
            );
        }

        // 4. Unknown provider/model -> model_not_found (NOT streaming_not_supported).
        for unknown in ["foo/bar", "openai/does-not-exist", "command/does-not-exist"] {
            let out = env
                .run(
                    &[
                        "transcribe",
                        "-",
                        "--stream",
                        "-m",
                        unknown,
                        "--format",
                        "jsonl",
                    ],
                    Some(&[0u8; 64]),
                )
                .await;
            assert_eq!(out.status.code(), Some(1), "model: {unknown}");
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(err["error"]["kind"], "model_not_found", "model: {unknown}");
        }

        // 5. No model selected -> no_model_selected.
        let no_model_env = TestEnv::with_selected_model(None);
        let no_model = no_model_env
            .run(
                &["transcribe", "-", "--stream", "--format", "jsonl"],
                Some(&[0u8; 64]),
            )
            .await;
        assert_eq!(no_model.status.code(), Some(1));
        let err: Value = serde_json::from_slice(&no_model.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "no_model_selected");

        // 6. Uninstalled local model -> model_not_downloaded.
        let missing_model = env
            .run(
                &[
                    "transcribe",
                    "-",
                    "--stream",
                    "-m",
                    "parakeet/parakeet-ultra",
                    "--format",
                    "jsonl",
                ],
                Some(&[0u8; 64]),
            )
            .await;
        assert_eq!(missing_model.status.code(), Some(1));
        let err: Value = serde_json::from_slice(&missing_model.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "model_not_downloaded");

        // 7. Usage errors -> exit 2, invalid_arguments.
        for bad_args in [
            &["transcribe", "-", "--format", "jsonl"][..],
            &["transcribe", "clip.wav", "--stream", "--format", "jsonl"][..],
            &["transcribe", "-", "--stream", "--format", "json"][..],
            &[
                "transcribe",
                "-",
                "--stream",
                "--sample-rate",
                "48000",
                "--format",
                "jsonl",
            ][..],
            &["transcribe", "-", "--stream", "-p", "--format", "jsonl"][..],
        ] {
            let out = env.run(bad_args, Some(&[0u8; 64])).await;
            assert_eq!(out.status.code(), Some(2), "args: {bad_args:?}");
            assert!(out.stdout.is_empty());
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(
                err["error"]["kind"], "invalid_arguments",
                "args: {bad_args:?}"
            );
        }

        // Picker + --format jsonl error message accurately names `--format jsonl`.
        let picker_jsonl = env
            .run(
                &["transcribe", "-", "--stream", "-p", "--format", "jsonl"],
                Some(&[0u8; 64]),
            )
            .await;
        let err: Value = serde_json::from_slice(&picker_jsonl.stderr).unwrap();
        assert!(
            err["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--format jsonl"),
            "stderr: {err}"
        );

        daemon_handle.abort();

        // 8. Empty and odd-byte stdin against a streaming daemon -> exit 1, kind = other.
        let (stream_handle, _) = spawn_mock_daemon(
            &env.socket_path(),
            "stream-mock",
            MockDaemonMode::Stream {
                partials: vec![],
                final_text: "unused".into(),
            },
        );
        for (input, expected_substr) in [
            (&[][..], "No audio data"),
            (&[0x01, 0x02, 0x03][..], "odd byte count"),
        ] {
            let out = env
                .run(
                    &["transcribe", "-", "--stream", "--format", "jsonl"],
                    Some(input),
                )
                .await;
            assert_eq!(out.status.code(), Some(1));
            assert!(out.stdout.is_empty());
            let err: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(err["error"]["kind"], "other");
            assert!(
                err["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(expected_substr),
                "stderr: {err}"
            );
        }
        stream_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_exits_promptly_on_daemon_error_or_broken_pipe_while_stdin_stays_open() {
        let env = TestEnv::new();

        // 1. Daemon returns a mid-stream error while child stdin pipe remains OPEN.
        let (err_handle, _) = spawn_mock_daemon(
            &env.socket_path(),
            "stream-mock",
            MockDaemonMode::ErrorAfterFirstChunk("mid-stream inference failure".into()),
        );

        let mut cmd = env.base_command(&["transcribe", "-", "--stream", "--format", "jsonl"]);
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // Write 1 chunk and deliberately KEEP `stdin` open!
        stdin.write_all(&sample_pcm_bytes(320)).unwrap();
        stdin.flush().unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(
                Instant::now() < deadline,
                "ostt hung on mid-stream daemon error while stdin stayed open"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        drop(stdin);
        assert_eq!(status.code(), Some(1));
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
        let err: Value = serde_json::from_str(&stderr).unwrap();
        assert_eq!(err["error"]["kind"], "provider_error");
        err_handle.abort();

        // 2. Reader closes stdout early (BrokenPipe) after first partial while stdin stays OPEN.
        // Use PartialPerChunk + writes below POSIX PIPE_BUF (512 bytes on macOS) so pipe chunk
        // splitting can never exhaust the daemon's partials before stdout is closed.
        let (bp_handle, _) = spawn_mock_daemon(
            &env.socket_path(),
            "stream-mock",
            MockDaemonMode::PartialPerChunk,
        );
        let mut cmd = env.base_command(&["transcribe", "-", "--stream", "--format", "jsonl"]);
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();

        stdin.write_all(&sample_pcm_bytes(64)).unwrap();
        stdin.flush().unwrap();

        // Read the first partial line, then close stdout to trigger BrokenPipe on the next partial.
        let mut reader = BufReader::new(stdout);
        let mut first_line = String::new();
        reader.read_line(&mut first_line).unwrap();
        let parsed: Value = serde_json::from_str(&first_line).unwrap();
        assert_eq!(parsed["event"], "partial");
        assert_eq!(parsed["committed"], "chunk-1");
        drop(reader);

        // Send a second chunk (triggering a fresh partial write to closed stdout), while STILL keeping stdin open!
        let _ = stdin.write_all(&sample_pcm_bytes(64));
        let _ = stdin.flush();

        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("ostt hung on BrokenPipe while stdin stayed open");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        drop(stdin);
        assert_eq!(status.code(), Some(1));
        bp_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streaming_falls_back_in_process_when_older_daemon_disconnects_on_stream_begin() {
        let env = TestEnv::new();
        let (daemon_handle, _) = spawn_mock_daemon(
            &env.socket_path(),
            "stream-mock",
            MockDaemonMode::OlderDaemonDisconnect,
        );

        let out = env
            .run(
                &["transcribe", "-", "--stream", "--format", "jsonl"],
                Some(&[0u8; 64]),
            )
            .await;
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "provider_error");
        let combined = format!(
            "{} {:?}",
            err["error"]["message"].as_str().unwrap_or(""),
            err["error"]["causes"]
        );
        assert!(
            combined.contains("Failed to load model"),
            "expected in-process Model::load fallback failure, got: {err}"
        );

        daemon_handle.abort();
    }
}
