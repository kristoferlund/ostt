//! End-to-end contract tests for `ostt transcribe -` (stdin audio) and
//! `--input-format s16le` / `--sample-rate`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{Cursor, ErrorKind, Write};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct CapturedUpload {
    filename: String,
    content_type: String,
    bytes: Vec<u8>,
}

struct TestEnv {
    root: tempfile::TempDir,
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
}

impl TestEnv {
    fn new(http_endpoint: &str, fail_endpoint: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let data = root.path().join("data");
        let state = root.path().join("state");
        let runtime = root.path().join("runtime");
        std::fs::create_dir_all(config.join("ostt")).unwrap();
        std::fs::create_dir_all(data.join("ostt")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&runtime).unwrap();

        let toml = format!(
            r#"
[audio]
device = "default"

[transcription]
provider = "http"
model = "mock"

[http.mock]
endpoint = {http_endpoint:?}

[http.mock.params]
model = "mock-whisper"

[http.fail]
endpoint = {fail_endpoint:?}

[http.fail.params]
model = "mock-whisper"

[command.inspect-path]
command = "printf '%s|' \"$OSTT_AUDIO_PATH\"; ls -l \"$OSTT_AUDIO_PATH\" | cut -c1-10"

[command.slow]
command = "printf '%s\\n' \"$OSTT_AUDIO_PATH\" > \"$OSTT_SIGNAL_READY\"; sleep 30"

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

    fn runtime_ostt_dir(&self) -> PathBuf {
        self.runtime.join("ostt")
    }

    fn assert_no_leftover_temp_files(&self) {
        let dir = self.runtime_ostt_dir();
        if !dir.exists() {
            return;
        }
        let remaining: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert!(
            remaining.is_empty(),
            "expected no leftover temp files in {}, found {:?}",
            dir.display(),
            remaining
        );
    }

    async fn run(&self, args: &[&str], stdin_bytes: Option<&[u8]>) -> Output {
        self.run_with_env(args, stdin_bytes, None, None).await
    }

    async fn run_with_env(
        &self,
        args: &[&str],
        stdin_bytes: Option<&[u8]>,
        xdg_runtime_override: Option<&str>,
        cwd: Option<PathBuf>,
    ) -> Output {
        let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let stdin_bytes = stdin_bytes.map(|b| b.to_vec());
        let home = self.root.path().to_path_buf();
        let config = self.config.clone();
        let data = self.data.clone();
        let state = self.state.clone();
        let runtime = self.runtime.clone();
        let xdg_runtime_override = xdg_runtime_override.map(str::to_string);

        tokio::task::spawn_blocking(move || {
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_ostt"));
            cmd.args(&args)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", &config)
                .env("XDG_DATA_HOME", &data)
                .env("XDG_STATE_HOME", &state)
                .env_remove("HTTP_PROXY")
                .env_remove("http_proxy")
                .env_remove("HTTPS_PROXY")
                .env_remove("https_proxy")
                .env_remove("ALL_PROXY")
                .env_remove("all_proxy")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            if let Some(override_val) = xdg_runtime_override {
                cmd.env("XDG_RUNTIME_DIR", override_val);
            } else {
                cmd.env("XDG_RUNTIME_DIR", &runtime);
            }
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }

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

fn build_wav_bytes(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    {
        let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
        for &sample in samples {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
    }
    cursor.into_inner()
}

fn samples_to_s16le(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for &sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_multipart_file_part(headers_str: &str, body: &[u8]) -> CapturedUpload {
    let boundary = headers_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if !name.eq_ignore_ascii_case("content-type") {
                return None;
            }
            val.split(';').find_map(|param| {
                let (k, v) = param.trim().split_once('=')?;
                if k.eq_ignore_ascii_case("boundary") {
                    Some(v.trim().trim_matches('"'))
                } else {
                    None
                }
            })
        })
        .expect("multipart boundary in Content-Type");

    let first_delim = format!("--{boundary}");
    let next_delim = format!("\r\n--{boundary}");
    let first_delim_bytes = first_delim.as_bytes();
    let next_delim_bytes = next_delim.as_bytes();

    let mut pos = find_subslice(body, first_delim_bytes).expect("opening multipart boundary")
        + first_delim_bytes.len();
    while pos < body.len() {
        if body[pos..].starts_with(b"--") {
            break;
        }
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        }
        let next_rel =
            find_subslice(&body[pos..], next_delim_bytes).expect("closing multipart boundary");
        let part = &body[pos..pos + next_rel];

        let header_end = find_subslice(part, b"\r\n\r\n").expect("part headers terminator");
        let part_headers = std::str::from_utf8(&part[..header_end]).unwrap();
        let part_body = &part[header_end + 4..];

        if part_headers.contains("name=\"file\"") {
            let filename = part_headers
                .lines()
                .find_map(|line| {
                    let idx = line.find("filename=\"")?;
                    let rest = &line[idx + "filename=\"".len()..];
                    let end = rest.find('"')?;
                    Some(rest[..end].to_string())
                })
                .unwrap_or_default();
            let content_type = part_headers
                .lines()
                .find_map(|line| {
                    let (name, val) = line.split_once(':')?;
                    if name.eq_ignore_ascii_case("content-type") {
                        Some(val.trim().to_string())
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            return CapturedUpload {
                filename,
                content_type,
                bytes: part_body.to_vec(),
            };
        }

        pos += next_rel + next_delim_bytes.len();
    }

    panic!("no file part found in multipart body");
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (String, Vec<u8>) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let header_end;
    loop {
        let n = socket.read(&mut buf).await.unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP headers");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }

    let headers_str = String::from_utf8(raw[..header_end].to_vec()).unwrap();
    let content_length: usize = headers_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                val.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    let body_start = header_end + 4;
    while raw.len() < body_start + content_length {
        let n = socket.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body_end = (body_start + content_length).min(raw.len());
    let body = raw[body_start..body_end].to_vec();
    (headers_str, body)
}

async fn spawn_mock_transcription_server(fail: bool) -> (String, Arc<Mutex<Vec<CapturedUpload>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let captured = Arc::clone(&captured_clone);
            tokio::spawn(async move {
                let (headers, body) = read_http_request(&mut socket).await;
                if fail {
                    let resp_body = r#"{"error":"upstream boom"}"#;
                    let response = format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    return;
                }

                let upload = parse_multipart_file_part(&headers, &body);
                let text = if let Ok(mut wav) = hound::WavReader::new(Cursor::new(&upload.bytes)) {
                    let spec = wav.spec();
                    let samples: Vec<i16> = wav.samples::<i16>().map(Result::unwrap).collect();
                    format!(
                        "wav rate={} ch={} bits={} samples={:?}",
                        spec.sample_rate, spec.channels, spec.bits_per_sample, samples
                    )
                } else {
                    format!(
                        "raw filename={} mime={} len={}",
                        upload.filename,
                        upload.content_type,
                        upload.bytes.len()
                    )
                };
                captured.lock().unwrap().push(upload);

                let resp_body = serde_json::json!({ "text": text }).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_body.len(),
                    resp_body
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });

    (format!("http://{addr}/v1/audio/transcriptions"), captured)
}

fn keys_of(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .expect("expected JSON object")
        .keys()
        .map(String::as_str)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcribe_stdin_wav_and_raw_pcm_produce_identical_text_to_file() {
    let (ok_url, captured) = spawn_mock_transcription_server(false).await;
    let (fail_url, _) = spawn_mock_transcription_server(true).await;
    let env = TestEnv::new(&ok_url, &fail_url);

    // Pre-create runtime_ostt_dir with overly broad 0755 permissions to verify it gets tightened to 0700.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(env.runtime_ostt_dir()).unwrap();
        std::fs::set_permissions(
            env.runtime_ostt_dir(),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }

    let samples: Vec<i16> = vec![0, 1200, -3400, 16384, -16384, 42, -1];
    let wav_bytes = build_wav_bytes(16_000, &samples);
    let raw_pcm = samples_to_s16le(&samples);

    let wav_path = env.root.path().join("clip.wav");
    std::fs::write(&wav_path, &wav_bytes).unwrap();
    let pcm_path = env.root.path().join("clip.pcm");
    std::fs::write(&pcm_path, &raw_pcm).unwrap();

    // 1. Baseline: transcribe WAV from file.
    let from_file = env
        .run(&["transcribe", wav_path.to_str().unwrap()], None)
        .await;
    assert_eq!(
        from_file.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&from_file.stderr)
    );
    let file_text = String::from_utf8(from_file.stdout).unwrap();
    assert!(
        file_text.contains("wav rate=16000 ch=1 bits=16"),
        "unexpected text: {file_text}"
    );

    // 2. Pipe the WAV file on stdin.
    let from_stdin_wav = env.run(&["transcribe", "-"], Some(&wav_bytes)).await;
    assert_eq!(
        from_stdin_wav.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&from_stdin_wav.stderr)
    );
    let stdin_wav_text = String::from_utf8(from_stdin_wav.stdout).unwrap();
    assert_eq!(stdin_wav_text, file_text);
    env.assert_no_leftover_temp_files();

    // 3. Pipe raw s16le PCM on stdin (default 16 kHz mono).
    let from_stdin_pcm = env
        .run(
            &["transcribe", "-", "--input-format", "s16le"],
            Some(&raw_pcm),
        )
        .await;
    assert_eq!(
        from_stdin_pcm.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&from_stdin_pcm.stderr)
    );
    let stdin_pcm_text = String::from_utf8(from_stdin_pcm.stdout).unwrap();
    assert_eq!(stdin_pcm_text, file_text);
    env.assert_no_leftover_temp_files();

    // 4. Raw s16le PCM from a regular file produces the same text too.
    let from_file_pcm = env
        .run(
            &[
                "transcribe",
                pcm_path.to_str().unwrap(),
                "--input-format",
                "s16le",
            ],
            None,
        )
        .await;
    assert_eq!(from_file_pcm.status.code(), Some(0));
    assert_eq!(String::from_utf8(from_file_pcm.stdout).unwrap(), file_text);
    env.assert_no_leftover_temp_files();

    // 5. Custom --sample-rate is reflected in the generated WAV header.
    let from_stdin_48k = env
        .run(
            &[
                "transcribe",
                "-",
                "--input-format",
                "s16le",
                "--sample-rate",
                "48000",
            ],
            Some(&raw_pcm),
        )
        .await;
    assert_eq!(
        from_stdin_48k.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&from_stdin_48k.stderr)
    );
    let text_48k = String::from_utf8(from_stdin_48k.stdout).unwrap();
    assert!(
        text_48k.contains("wav rate=48000 ch=1 bits=16"),
        "unexpected 48k text: {text_48k}"
    );
    assert!(text_48k.contains(&format!("samples={samples:?}")));
    env.assert_no_leftover_temp_files();

    // Verify all uploads used .wav filename and audio/wav MIME type.
    let uploads = captured.lock().unwrap();
    assert_eq!(uploads.len(), 5);
    for upload in uploads.iter() {
        assert!(
            upload.filename.ends_with(".wav"),
            "expected .wav upload filename, got {}",
            upload.filename
        );
        assert_eq!(upload.content_type, "audio/wav");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(env.runtime_ostt_dir())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcribe_stdin_preserves_encoded_container_bytes_and_extensions() {
    let (ok_url, captured) = spawn_mock_transcription_server(false).await;
    let (fail_url, _) = spawn_mock_transcription_server(true).await;
    let env = TestEnv::new(&ok_url, &fail_url);

    let cases: &[(&[u8], &str, &str)] = &[
        (b"OggS\x00\x02synthetic-ogg-stream", ".ogg", "audio/ogg"),
        (b"ID3\x04\x00synthetic-mp3-stream", ".mp3", "audio/mpeg"),
        (&[0xFF, 0xFB, 0x90, 0x64, 0x00, 0x01], ".mp3", "audio/mpeg"),
        (&[0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F], ".aac", "audio/aac"),
        (b"fLaC\x00\x00synthetic-flac-stream", ".flac", "audio/flac"),
        (
            b"\x00\x00\x00\x18ftypM4A synthetic-m4a-stream",
            ".m4a",
            "audio/mp4",
        ),
        (
            b"\x00\x00\x00\x18ftypisomsynthetic-mp4-stream",
            ".mp4",
            "video/mp4",
        ),
        (
            b"\x00\x00\x00\x1cftypiso5synthetic-fmp4-stream",
            ".mp4",
            "video/mp4",
        ),
        (
            b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81\x01\x42\x82\x84webm-stream",
            ".webm",
            "audio/webm",
        ),
        // Short (< 16 byte) unknown container falls back to .audio / application/octet-stream.
        (b"short-raw", ".audio", "application/octet-stream"),
    ];

    for (payload, expected_ext, expected_mime) in cases {
        let out = env.run(&["transcribe", "-"], Some(payload)).await;
        assert_eq!(
            out.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        env.assert_no_leftover_temp_files();
        let uploads = captured.lock().unwrap();
        let last = uploads.last().unwrap();
        assert!(
            last.filename.ends_with(expected_ext),
            "expected filename ending with {expected_ext}, got {}",
            last.filename
        );
        assert_eq!(last.content_type, *expected_mime);
        assert_eq!(last.bytes, *payload);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcribe_stdin_works_with_process_json_output_file_and_cleans_up_on_error() {
    let (ok_url, _) = spawn_mock_transcription_server(false).await;
    let (fail_url, _) = spawn_mock_transcription_server(true).await;
    let env = TestEnv::new(&ok_url, &fail_url);

    let samples: Vec<i16> = vec![10, -20, 30];
    let wav_bytes = build_wav_bytes(16_000, &samples);
    let raw_pcm = samples_to_s16le(&samples);

    // 1. Verify temp file is placed inside $XDG_RUNTIME_DIR/ostt with mode 0600, and deleted after run.
    let inspect = env
        .run(
            &["transcribe", "-", "-m", "command/inspect-path"],
            Some(&wav_bytes),
        )
        .await;
    assert_eq!(inspect.status.code(), Some(0));
    let inspect_out = String::from_utf8(inspect.stdout).unwrap();
    let (raw_path, ls_mode) = inspect_out
        .trim()
        .split_once('|')
        .expect("path|mode output");
    let observed_path = PathBuf::from(raw_path);
    assert!(
        observed_path.starts_with(env.runtime_ostt_dir()),
        "expected temp file inside {}, got {}",
        env.runtime_ostt_dir().display(),
        observed_path.display()
    );
    #[cfg(unix)]
    assert!(
        ls_mode.starts_with("-rw-------"),
        "expected 0600 temp file mode, got {ls_mode}"
    );
    assert!(
        !observed_path.exists(),
        "temp file {} should be deleted after transcribe returns",
        observed_path.display()
    );
    env.assert_no_leftover_temp_files();

    // 2. Empty XDG_RUNTIME_DIR must fall back to per-user temp dir, never creating ./ostt in CWD.
    let cwd = tempfile::tempdir().unwrap();
    let empty_xdg = env
        .run_with_env(
            &["transcribe", "-"],
            Some(&wav_bytes),
            Some(""),
            Some(cwd.path().to_path_buf()),
        )
        .await;
    assert_eq!(
        empty_xdg.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&empty_xdg.stderr)
    );
    assert!(
        !cwd.path().join("ostt").exists(),
        "empty XDG_RUNTIME_DIR must not create ./ostt in CWD"
    );

    // 3. Stdin + -p upper + --format json.
    let processed = env
        .run(
            &["transcribe", "-", "-p", "upper", "--format", "json"],
            Some(&wav_bytes),
        )
        .await;
    assert_eq!(
        processed.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&processed.stderr)
    );
    let json: Value = serde_json::from_slice(&processed.stdout).unwrap();
    let expected_keys: BTreeSet<&str> = [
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
    assert_eq!(keys_of(&json), expected_keys);
    assert_eq!(json["model"], "http/mock");
    assert_eq!(json["provider"], "http");
    assert_eq!(json["model_id"], "mock");
    assert_eq!(json["process"]["action"], "upper");
    assert_eq!(json["process"]["status"], "ok");
    assert!(json["process"]["error"].is_null());
    assert_eq!(
        json["text"].as_str().unwrap(),
        json["raw_text"].as_str().unwrap().to_uppercase()
    );
    env.assert_no_leftover_temp_files();

    // 4. Raw PCM stdin + failed action (-p fail) + -o file + --format json -> exit 3.
    let out_file = env.root.path().join("transcript.txt");
    let failed_action = env
        .run(
            &[
                "transcribe",
                "-",
                "--input-format",
                "s16le",
                "-p",
                "fail",
                "-o",
                out_file.to_str().unwrap(),
                "--format",
                "json",
            ],
            Some(&raw_pcm),
        )
        .await;
    assert_eq!(
        failed_action.status.code(),
        Some(3),
        "stderr: {}",
        String::from_utf8_lossy(&failed_action.stderr)
    );
    let failed_json: Value = serde_json::from_slice(&failed_action.stdout).unwrap();
    assert_eq!(failed_json["process"]["action"], "fail");
    assert_eq!(failed_json["process"]["status"], "failed");
    assert!(failed_json["process"]["error"].is_string());
    assert_eq!(failed_json["text"], failed_json["raw_text"]);
    assert_eq!(
        std::fs::read_to_string(&out_file).unwrap(),
        failed_json["raw_text"].as_str().unwrap()
    );
    env.assert_no_leftover_temp_files();

    // 5. Provider failure cleans up temp file and emits provider_error JSON on stderr.
    let provider_fail = env
        .run(
            &["transcribe", "-", "-m", "http/fail", "--format", "json"],
            Some(&wav_bytes),
        )
        .await;
    assert_eq!(provider_fail.status.code(), Some(1));
    assert!(provider_fail.stdout.is_empty());
    let err_json: Value = serde_json::from_slice(&provider_fail.stderr).unwrap();
    assert_eq!(err_json["error"]["kind"], "provider_error");
    env.assert_no_leftover_temp_files();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcribe_stdin_error_cases_and_json_error_kinds() {
    let (ok_url, _) = spawn_mock_transcription_server(false).await;
    let (fail_url, _) = spawn_mock_transcription_server(true).await;
    let env = TestEnv::new(&ok_url, &fail_url);

    // Empty encoded stdin -> exit 1, error.kind = other.
    let empty = env
        .run(&["transcribe", "-", "--format", "json"], Some(b""))
        .await;
    assert_eq!(empty.status.code(), Some(1));
    assert!(empty.stdout.is_empty());
    let err: Value = serde_json::from_slice(&empty.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "other");
    assert!(err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("No audio data"));
    env.assert_no_leftover_temp_files();

    // Empty s16le stdin -> exit 1, error.kind = other.
    let empty_pcm = env
        .run(
            &[
                "transcribe",
                "-",
                "--input-format",
                "s16le",
                "--format",
                "json",
            ],
            Some(b""),
        )
        .await;
    assert_eq!(empty_pcm.status.code(), Some(1));
    assert!(empty_pcm.stdout.is_empty());
    let err: Value = serde_json::from_slice(&empty_pcm.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "other");
    env.assert_no_leftover_temp_files();

    // Odd byte counts (1 byte and 3 bytes) for s16le -> exit 1, error.kind = other, no leftover temp file.
    for odd_input in [&[0x01u8][..], &[0x01, 0x02, 0x03][..]] {
        let odd_pcm = env
            .run(
                &[
                    "transcribe",
                    "-",
                    "--input-format",
                    "s16le",
                    "--format",
                    "json",
                ],
                Some(odd_input),
            )
            .await;
        assert_eq!(odd_pcm.status.code(), Some(1));
        assert!(odd_pcm.stdout.is_empty());
        let err: Value = serde_json::from_slice(&odd_pcm.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "other");
        assert!(err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("odd byte count"));
        env.assert_no_leftover_temp_files();
    }

    // Empty and odd regular .pcm files with --input-format s16le.
    let empty_file = env.root.path().join("empty.pcm");
    std::fs::write(&empty_file, b"").unwrap();
    let out = env
        .run(
            &[
                "transcribe",
                empty_file.to_str().unwrap(),
                "--input-format",
                "s16le",
                "--format",
                "json",
            ],
            None,
        )
        .await;
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "other");
    env.assert_no_leftover_temp_files();

    let odd_file = env.root.path().join("odd.pcm");
    std::fs::write(&odd_file, [0x01, 0x02, 0x03]).unwrap();
    let out = env
        .run(
            &[
                "transcribe",
                odd_file.to_str().unwrap(),
                "--input-format",
                "s16le",
                "--format",
                "json",
            ],
            None,
        )
        .await;
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "other");
    assert!(err["error"]["message"]
        .as_str()
        .unwrap()
        .contains("odd byte count"));
    env.assert_no_leftover_temp_files();

    // Usage errors (exit 2, invalid_arguments in JSON mode).
    for bad_args in [
        &[
            "transcribe",
            "-",
            "--sample-rate",
            "16000",
            "--format",
            "json",
        ][..],
        &[
            "transcribe",
            "-",
            "--input-format",
            "s16le",
            "--sample-rate",
            "0",
            "--format",
            "json",
        ][..],
        &[
            "transcribe",
            "-",
            "--input-format",
            "s16le",
            "--sample-rate",
            "3000000000",
            "--format",
            "json",
        ][..],
        &[
            "transcribe",
            "-",
            "--input-format",
            "mp3",
            "--format",
            "json",
        ][..],
        &["transcribe", "-", "-p", "--format", "json"][..],
    ] {
        let out = env.run(bad_args, Some(b"ignored")).await;
        assert_eq!(out.status.code(), Some(2), "args: {bad_args:?}");
        assert!(out.stdout.is_empty());
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "invalid_arguments");
    }

    // Picker with stdin in human mode also exits 2 without hanging on stdin.
    let picker_human = env.run(&["transcribe", "-", "-p"], Some(b"ignored")).await;
    assert_eq!(picker_human.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&picker_human.stderr).contains("interactive action picker"));

    // Missing file with --input-format s16le reports audio_file_not_found.
    let missing_path = env.root.path().join("does-not-exist.pcm");
    let missing = env
        .run(
            &[
                "transcribe",
                missing_path.to_str().unwrap(),
                "--input-format",
                "s16le",
                "--format",
                "json",
            ],
            None,
        )
        .await;
    assert_eq!(missing.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "audio_file_not_found");

    // Local model that is not downloaded fails fast with model_not_downloaded before reading stdin.
    let not_downloaded = env
        .run(
            &["transcribe", "-", "-m", "whisper/turbo", "--format", "json"],
            Some(b"ID3\x04\x00not-even-wav"),
        )
        .await;
    assert_eq!(not_downloaded.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&not_downloaded.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "model_not_downloaded");
    env.assert_no_leftover_temp_files();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_during_transcribe_stdin_removes_temp_audio_file() {
    let (ok_url, _) = spawn_mock_transcription_server(false).await;
    let (fail_url, _) = spawn_mock_transcription_server(true).await;
    let env = TestEnv::new(&ok_url, &fail_url);

    let wav_bytes = build_wav_bytes(16_000, &[1, -2, 3, -4]);
    let ready_file = env.root.path().join("ready.txt");

    let mut child = Command::new(env!("CARGO_BIN_EXE_ostt"))
        .args(["transcribe", "-", "-m", "command/slow"])
        .env("HOME", env.root.path())
        .env("XDG_CONFIG_HOME", &env.config)
        .env("XDG_DATA_HOME", &env.data)
        .env("XDG_STATE_HOME", &env.state)
        .env("XDG_RUNTIME_DIR", &env.runtime)
        .env("OSTT_SIGNAL_READY", &ready_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    {
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(&wav_bytes).unwrap();
    }

    // Wait until the external command is running and has recorded the temp file path.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let temp_path = loop {
        if let Ok(contents) = std::fs::read_to_string(&ready_file) {
            let trimmed = contents.trim();
            if !trimmed.is_empty() {
                break PathBuf::from(trimmed);
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for command/slow to start"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(
        temp_path.exists(),
        "temp audio file should exist while running"
    );

    // Send SIGTERM to ostt; signal handler must kill the child and delete the temp file.
    // SAFETY: sending SIGTERM to our own child process.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait().unwrap();

    assert!(
        !temp_path.exists(),
        "temp audio file {} must be deleted on SIGTERM",
        temp_path.display()
    );
    env.assert_no_leftover_temp_files();
}

/// Audio on stdin exists nowhere else, so it is saved as it came, before any
/// conversion, and raw PCM as WAV.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcribe_stdin_saves_the_audio_when_asked() {
    let (ok_url, _) = spawn_mock_transcription_server(false).await;
    let (fail_url, _) = spawn_mock_transcription_server(true).await;
    let samples = [1, -2, 3, -4];
    let wav = build_wav_bytes(16_000, &samples);
    let pcm = samples_to_s16le(&samples);
    let ogg = [b"OggS".as_slice(), &[7; 100]].concat();
    for (args, stdin, name, saved) in [
        (vec!["-"], &wav, ".wav", &wav),
        (vec!["-", "--input-format", "s16le"], &pcm, ".wav", &wav),
        (vec!["-"], &ogg, ".ogg", &ogg),
        (vec!["-", "-m", "http/fail"], &wav, ".wav", &wav),
    ] {
        let env = TestEnv::new(&ok_url, &fail_url);
        let args = [&["transcribe", "--save-recording"], &args[..]].concat();
        env.run(&args, Some(stdin)).await;
        let files: Vec<PathBuf> = std::fs::read_dir(env.data.join("ostt/recordings"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1, "{args:?}");
        assert!(files[0].to_str().unwrap().ends_with(name), "{files:?}");
        assert_eq!(&std::fs::read(&files[0]).unwrap(), saved, "{args:?}");
        env.assert_no_leftover_temp_files();
    }
}
