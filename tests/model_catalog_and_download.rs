//! Contract tests for Workstream C:
//! - Part 1: `ostt model list --format json` catalog fields
//! - Part 2: `ostt model local download <id> --format jsonl` event stream

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Output};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct TestEnv {
    root: tempfile::TempDir,
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
}

impl TestEnv {
    fn with_config(toml: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let data = root.path().join("data");
        let state = root.path().join("state");
        std::fs::create_dir_all(config.join("ostt")).unwrap();
        std::fs::create_dir_all(data.join("ostt/models")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(config.join("ostt/ostt.toml"), toml).unwrap();
        let env = Self {
            root,
            config,
            data,
            state,
        };
        // Seed an empty registry cache so offline runs never depend on live GitHub.
        env.write_registry_cache(&[]);
        env
    }

    fn write_registry_cache(&self, entries: &[Value]) {
        std::fs::write(
            self.data.join("ostt/models/registry.json"),
            serde_json::to_vec_pretty(entries).unwrap(),
        )
        .unwrap();
    }

    fn write_custom_models(&self, entries: &[Value]) {
        let doc = serde_json::json!({
            "version": 1,
            "custom_models": entries,
        });
        std::fs::write(
            self.data.join("ostt/models/models.json"),
            serde_json::to_vec_pretty(&doc).unwrap(),
        )
        .unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with_https_proxy(args, "http://127.0.0.1:9")
    }

    fn run_with_https_proxy(&self, args: &[&str], https_proxy: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ostt"))
            .args(args)
            .env("HOME", self.root.path())
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_STATE_HOME", &self.state)
            // Block outbound HTTPS (remote registry) immediately so tests stay 100%
            // offline and deterministic while still reaching 127.0.0.1 test servers.
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .env_remove("https_proxy")
            .env_remove("no_proxy")
            .env("HTTPS_PROXY", https_proxy)
            .env("NO_PROXY", "127.0.0.1,localhost")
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

fn assert_catalog_entry_contract(entry: &Value) {
    let expected: BTreeSet<&str> = [
        "provider",
        "model",
        "name",
        "installed",
        "active",
        "local",
        "streaming",
        "description",
        "languages",
        "size_mb",
        "category",
        "group_id",
        "recommended_hardware",
    ]
    .into_iter()
    .collect();
    assert_eq!(keys_of(entry), expected, "entry keys: {entry}");

    assert!(entry["provider"].is_string());
    assert!(entry["model"].is_string());
    assert!(entry["name"].is_string());
    assert!(entry["active"].is_boolean());
    let local = entry["local"].as_bool().expect("local bool");
    let streaming = entry["streaming"].as_bool().expect("streaming bool");
    if !local {
        assert!(!streaming);
    }
    assert!(entry["description"].is_string() || entry["description"].is_null());
    assert!(entry["languages"].is_array() || entry["languages"].is_null());
    if let Some(langs) = entry["languages"].as_array() {
        assert!(!langs.is_empty());
        for lang in langs {
            assert!(lang.is_string());
        }
    }

    if local {
        assert!(entry["installed"].is_boolean());
        assert!(entry["size_mb"].is_u64() || entry["size_mb"].is_null());
        assert!(entry["category"].is_string() || entry["category"].is_null());
        assert!(entry["group_id"].is_string() || entry["group_id"].is_null());
        assert!(
            entry["recommended_hardware"].is_string() || entry["recommended_hardware"].is_null()
        );
    } else {
        assert!(entry["installed"].is_null());
        assert!(entry["size_mb"].is_null());
        assert!(entry["category"].is_null());
        assert!(entry["group_id"].is_null());
        assert!(entry["recommended_hardware"].is_null());
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

async fn read_http_request_headers(socket: &mut tokio::net::TcpStream) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
}

/// Spawns a local HTTP/1.1 test server that serves `chunks` on one request.
async fn spawn_test_model_server(chunks: Vec<Vec<u8>>, include_content_length: bool) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        read_http_request_headers(&mut socket).await;

        let total_len: usize = chunks.iter().map(Vec::len).sum();
        if include_content_length {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(header.as_bytes()).await;
            for chunk in chunks {
                let _ = socket.write_all(&chunk).await;
                let _ = socket.flush().await;
            }
        } else {
            let header =
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(header.as_bytes()).await;
            for chunk in chunks {
                if chunk.is_empty() {
                    continue;
                }
                let prefix = format!("{:x}\r\n", chunk.len());
                let _ = socket.write_all(prefix.as_bytes()).await;
                let _ = socket.write_all(&chunk).await;
                let _ = socket.write_all(b"\r\n").await;
                let _ = socket.flush().await;
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
        }
        let _ = socket.shutdown().await;
    });
    format!("http://{addr}/test-model.gguf")
}

async fn spawn_error_server(status_line: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        read_http_request_headers(&mut socket).await;
        let response =
            format!("HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    });
    format!("http://{addr}/missing.gguf")
}

#[test]
fn model_list_json_contract_covers_cloud_external_and_local_entries() {
    let env = TestEnv::with_config(
        r#"
[audio]
device = "default"

[transcription]
provider = "openai"
model = "whisper-1"

[command.local-cmd]
command = "curl -H 'Authorization: Bearer sk-secret-token' -F 'file=@{audio_path}' https://stt.example.com"

[http.my-http]
endpoint = "https://example.com/v1/transcribe?token=topsecret"
"#,
    );

    // Cloud provider (OpenAI)
    let output = env.run(&["model", "list", "--provider", "openai", "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let entries: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert!(!entries.is_empty());
    for entry in &entries {
        assert_catalog_entry_contract(entry);
        assert_eq!(entry["provider"], "openai");
        assert_eq!(entry["local"], false);
        assert_eq!(entry["languages"], serde_json::json!(["multi"]));
    }
    let whisper = entries
        .iter()
        .find(|e| e["model"] == "whisper-1")
        .expect("openai/whisper-1");
    assert_eq!(whisper["active"], true);

    // Cloud provider with language-specific models (Berget)
    let output = env.run(&["model", "list", "--provider", "berget", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0));
    let entries: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    for entry in &entries {
        assert_catalog_entry_contract(entry);
    }
    let kb = entries
        .iter()
        .find(|e| e["model"] == "KBLab/kb-whisper-large")
        .expect("kb-whisper-large");
    assert_eq!(kb["languages"], serde_json::json!(["sv"]));

    // External command provider must not leak secrets from the shell command.
    let output = env.run(&["model", "list", "--provider", "command", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0));
    let entries: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(entries.len(), 1);
    assert_catalog_entry_contract(&entries[0]);
    assert_eq!(entries[0]["local"], false);
    assert!(entries[0]["languages"].is_null());
    assert_eq!(entries[0]["description"], "External command backend");
    assert!(!entries[0]["description"]
        .as_str()
        .unwrap()
        .contains("sk-secret-token"));

    // External HTTP provider must redact query tokens.
    let output = env.run(&["model", "list", "--provider", "http", "--format", "json"]);
    assert_eq!(output.status.code(), Some(0));
    let entries: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(entries.len(), 1);
    assert_catalog_entry_contract(&entries[0]);
    assert_eq!(entries[0]["local"], false);
    assert!(entries[0]["languages"].is_null());
    assert!(!entries[0]["description"]
        .as_str()
        .unwrap()
        .contains("topsecret"));

    // Local registry models (both installed and uninstalled) via deterministic offline cache.
    let installed_file = env.data.join("ostt/models/installed-model.gguf");
    std::fs::write(&installed_file, b"model bytes").unwrap();
    env.write_registry_cache(&[
        serde_json::json!({
            "id": "installed-model",
            "provider_id": "parakeet",
            "name": "Installed Parakeet",
            "description": "Installed local model",
            "languages": ["sv", "en"],
            "size_mb": 512,
            "url": "https://example.com/installed-model.gguf",
            "recommended_hardware": "8GB+ RAM",
            "sha256": "a".repeat(64),
            "category": "canonical",
            "group_id": "test-group",
            "streaming": true
        }),
        serde_json::json!({
            "id": "uninstalled-model",
            "provider_id": "parakeet",
            "name": "Uninstalled Parakeet",
            "description": "Not downloaded yet",
            "languages": ["multi"],
            "size_mb": 740,
            "url": "https://example.com/uninstalled-model.gguf",
            "recommended_hardware": null,
            "sha256": "b".repeat(64),
            "category": null,
            "group_id": null
        }),
        serde_json::json!({
            "id": "moonshine-streaming-tiny",
            "provider_id": "moonshine",
            "name": "Moonshine Streaming Tiny",
            "description": "Compact streaming English model",
            "languages": ["en"],
            "size_mb": 49,
            "url": "https://example.com/moonshine-streaming-tiny.gguf",
            "recommended_hardware": "Any supported machine",
            "sha256": "c".repeat(64),
            "category": "canonical",
            "group_id": "moonshine",
            "streaming": true
        }),
        serde_json::json!({
            "id": "voxtral-mini-4b-realtime-q4",
            "provider_id": "voxtral",
            "name": "Voxtral Mini 4B Realtime Q4_K_M",
            "description": "Multilingual realtime streaming model",
            "languages": ["en", "fr", "de"],
            "size_mb": 2700,
            "url": "https://example.com/voxtral-mini-4b-realtime-q4.gguf",
            "recommended_hardware": "GPU or Apple Silicon",
            "sha256": "d".repeat(64),
            "category": "canonical",
            "group_id": "voxtral",
            "streaming": true
        }),
    ]);

    let output = env.run(&[
        "model",
        "list",
        "--provider",
        "parakeet",
        "--format",
        "json",
    ]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let entries: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(entries.len(), 2);

    let installed = entries
        .iter()
        .find(|e| e["model"] == "installed-model")
        .expect("installed local model");
    assert_catalog_entry_contract(installed);
    assert_eq!(installed["local"], true);
    assert_eq!(installed["streaming"], true);
    assert_eq!(installed["installed"], true);
    assert_eq!(installed["size_mb"], 512);
    assert_eq!(installed["languages"], serde_json::json!(["sv", "en"]));
    assert_eq!(installed["category"], "canonical");
    assert_eq!(installed["group_id"], "test-group");
    assert_eq!(installed["recommended_hardware"], "8GB+ RAM");
    assert_eq!(installed["description"], "Installed local model");

    let uninstalled = entries
        .iter()
        .find(|e| e["model"] == "uninstalled-model")
        .expect("uninstalled local model");
    assert_catalog_entry_contract(uninstalled);
    assert_eq!(uninstalled["local"], true);
    assert_eq!(uninstalled["streaming"], false);
    assert_eq!(uninstalled["installed"], false);
    assert_eq!(uninstalled["size_mb"], 740);
    assert_eq!(uninstalled["languages"], serde_json::json!(["multi"]));
    assert!(uninstalled["category"].is_null());
    assert!(uninstalled["group_id"].is_null());
    assert!(uninstalled["recommended_hardware"].is_null());

    // `--installed` restricts JSON output to installed local models only.
    let installed_only = env.run(&["model", "list", "--installed", "--format", "json"]);
    assert_eq!(installed_only.status.code(), Some(0));
    let installed_entries: Vec<Value> = serde_json::from_slice(&installed_only.stdout).unwrap();
    assert_eq!(installed_entries.len(), 1);
    assert_eq!(installed_entries[0]["model"], "installed-model");
    assert_eq!(installed_entries[0]["installed"], true);

    // Unfiltered `model list --format json` covers cloud, external, and local entries.
    let all = env.run(&["model", "list", "--format", "json"]);
    assert_eq!(all.status.code(), Some(0));
    let all_entries: Vec<Value> = serde_json::from_slice(&all.stdout).unwrap();
    assert!(all_entries.iter().any(|e| e["provider"] == "openai"));
    assert!(all_entries.iter().any(|e| e["provider"] == "command"));
    assert!(all_entries.iter().any(|e| e["provider"] == "http"));
    assert!(all_entries.iter().any(|e| e["provider"] == "parakeet"));
    assert!(all_entries
        .iter()
        .any(|e| e["provider"] == "moonshine" && e["streaming"] == true));
    assert!(all_entries
        .iter()
        .any(|e| e["provider"] == "voxtral" && e["streaming"] == true));
    for entry in &all_entries {
        assert_catalog_entry_contract(entry);
    }

    // Human `model list` stays plain text (not JSON).
    let human = env.run(&["model", "list", "--provider", "parakeet"]);
    assert_eq!(human.status.code(), Some(0));
    let human_stdout = String::from_utf8(human.stdout).unwrap();
    assert!(human_stdout.contains("parakeet/installed-model"));
    assert!(human_stdout.contains("[installed]"));
    assert!(serde_json::from_str::<Value>(&human_stdout).is_err());
}

/// The Omarchy plugin chooses stream mode from `streaming` in
/// `ostt model current --format json`.
#[test]
fn model_current_json_contract_reports_streaming_for_local_models() {
    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    let registry_entry = |provider: &str, id: &str, streaming: bool| {
        serde_json::json!({
            "id": id,
            "provider_id": provider,
            "name": id,
            "description": "",
            "languages": ["en"],
            "size_mb": 49,
            "url": format!("https://example.com/{id}.gguf"),
            "recommended_hardware": null,
            "sha256": "c".repeat(64),
            "category": null,
            "group_id": null,
            "streaming": streaming
        })
    };
    env.write_registry_cache(&[
        registry_entry("moonshine", "moonshine-streaming-tiny", true),
        registry_entry("parakeet", "parakeet-ultra", false),
    ]);

    for (provider, model_id, local, streaming) in [
        ("moonshine", "moonshine-streaming-tiny", true, true),
        ("parakeet", "parakeet-ultra", true, false),
        ("openai", "whisper-1", false, false),
    ] {
        std::fs::write(
            env.config.join("ostt/ostt.toml"),
            format!(
                "[audio]\ndevice = \"default\"\n\n\
                 [transcription]\nprovider = \"{provider}\"\nmodel = \"{model_id}\"\n"
            ),
        )
        .unwrap();

        let output = env.run(&["model", "current", "--format", "json"]);

        assert_eq!(
            output.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let current: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            current,
            serde_json::json!({
                "model": format!("{provider}/{model_id}"),
                "provider": provider,
                "model_id": model_id,
                "local": local,
                "streaming": streaming,
            })
        );
    }
}

/// A registry cached by ostt 0.0.37 or older does not record `streaming`.
/// `model current` resolves it from the installed file, offline, and saves
/// the answer instead of fetching the registry.
#[test]
fn model_current_json_resolves_streaming_from_an_older_registry_cache_offline() {
    let env = TestEnv::with_config(
        "[audio]\ndevice = \"default\"\n\n[transcription]\nprovider = \"parakeet\"\nmodel = \"old-cache\"\n",
    );
    env.write_registry_cache(&[serde_json::json!({
        "id": "old-cache",
        "provider_id": "parakeet",
        "name": "Old cache",
        "description": "",
        "languages": ["en"],
        "size_mb": 1,
        "url": "https://example.com/old-cache.gguf",
        "recommended_hardware": null,
        "sha256": "c".repeat(64),
        "category": null,
        "group_id": null
    })]);
    // Not a loadable model, so inspecting it fails and it is saved as not
    // streaming.
    std::fs::write(env.data.join("ostt/models/old-cache.gguf"), b"not a model").unwrap();

    // Every HTTPS request would go through this proxy, so a connection to it
    // means `model current` went to the network.
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let output = env.run_with_https_proxy(&["model", "current", "--format", "json"], &proxy_url);

    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let current: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(current["streaming"], false);
    assert!(
        proxy.accept().is_err(),
        "model current must not fetch the registry"
    );
    let cache: Vec<Value> =
        serde_json::from_slice(&std::fs::read(env.data.join("ostt/models/registry.json")).unwrap())
            .unwrap();
    assert_eq!(cache[0]["streaming"], false);
}

#[tokio::test]
async fn model_local_download_jsonl_emits_progress_verifying_and_done() {
    let payload: Vec<u8> = (0..64 * 1024).map(|i| (i % 251) as u8).collect();
    let checksum = sha256_hex(&payload);
    let chunks: Vec<Vec<u8>> = payload.chunks(16 * 1024).map(|c| c.to_vec()).collect();
    let url = spawn_test_model_server(chunks, true).await;

    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    env.write_custom_models(&[serde_json::json!({
        "id": "test-jsonl-model",
        "provider_id": "parakeet",
        "name": "Test JSONL Model",
        "description": "Test model",
        "languages": ["multi"],
        "size_mb": 1,
        "url": url,
        "recommended_hardware": null,
        "sha256": checksum,
        "category": null,
        "group_id": null
    })]);

    let (env, first, second) = tokio::task::spawn_blocking(move || {
        let first = env.run(&[
            "model",
            "local",
            "download",
            "parakeet/test-jsonl-model",
            "--format",
            "jsonl",
        ]);
        let second = env.run(&[
            "model",
            "local",
            "download",
            "parakeet/test-jsonl-model",
            "--format",
            "jsonl",
        ]);
        (env, first, second)
    })
    .await
    .unwrap();

    assert_eq!(
        first.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        first.stderr.is_empty(),
        "stderr must be empty on jsonl download, got: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    let events: Vec<Value> = String::from_utf8(first.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid jsonl line"))
        .collect();
    assert!(
        events.len() >= 3,
        "expected progress + verifying + done: {events:?}"
    );

    let done = events.last().unwrap();
    assert_eq!(
        keys_of(done),
        ["event", "model", "path"].into_iter().collect()
    );
    assert_eq!(done["event"], "done");
    assert_eq!(done["model"], "parakeet/test-jsonl-model");
    let installed_path = PathBuf::from(done["path"].as_str().unwrap());
    assert!(installed_path.exists());
    assert_eq!(std::fs::read(&installed_path).unwrap(), payload);

    let verifying = &events[events.len() - 2];
    assert_eq!(keys_of(verifying), ["event"].into_iter().collect());
    assert_eq!(verifying["event"], "verifying");

    let progress_events = &events[..events.len() - 2];
    assert!(!progress_events.is_empty());
    let mut last_bytes = 0u64;
    for ev in progress_events {
        assert_eq!(
            keys_of(ev),
            ["event", "bytes", "total"].into_iter().collect()
        );
        assert_eq!(ev["event"], "progress");
        let bytes = ev["bytes"].as_u64().expect("bytes u64");
        assert!(bytes >= last_bytes);
        last_bytes = bytes;
        assert_eq!(ev["total"], payload.len() as u64);
    }
    assert_eq!(last_bytes, payload.len() as u64);

    // Second run when already downloaded emits a single `done` event.
    assert_eq!(second.status.code(), Some(0));
    assert!(second.stderr.is_empty());
    let second_events: Vec<Value> = String::from_utf8(second.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(second_events.len(), 1);
    assert_eq!(second_events[0]["event"], "done");
    assert_eq!(second_events[0]["model"], "parakeet/test-jsonl-model");
    assert_eq!(
        second_events[0]["path"],
        env.data
            .join("ostt/models/test-jsonl-model.gguf")
            .to_string_lossy()
            .as_ref()
    );
}

#[tokio::test]
async fn model_local_download_jsonl_handles_missing_content_length_and_no_checksum() {
    let payload = b"chunked payload without content length or checksum".to_vec();
    let url =
        spawn_test_model_server(vec![payload[..12].to_vec(), payload[12..].to_vec()], false).await;

    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    env.write_custom_models(&[serde_json::json!({
        "id": "test-chunked-model",
        "provider_id": "whisper",
        "name": "Test Chunked",
        "description": "Test",
        "languages": ["en"],
        "size_mb": 1,
        "url": url,
        "recommended_hardware": null,
        "sha256": null,
        "category": null,
        "group_id": null
    })]);

    let output = tokio::task::spawn_blocking(move || {
        env.run(&[
            "model",
            "local",
            "download",
            "whisper/test-chunked-model",
            "--format",
            "jsonl",
        ])
    })
    .await
    .unwrap();

    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let events: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.len() >= 2, "{events:?}");
    // No sha256 => no `verifying` event; final progress flushed directly before `done`.
    assert!(!events.iter().any(|e| e["event"] == "verifying"));
    let progress = &events[..events.len() - 1];
    for ev in progress {
        assert_eq!(ev["event"], "progress");
        assert!(ev["total"].is_null(), "expected null total: {ev}");
    }
    assert_eq!(
        progress.last().unwrap()["bytes"].as_u64(),
        Some(payload.len() as u64)
    );
    assert_eq!(events.last().unwrap()["event"], "done");
}

#[tokio::test]
async fn model_local_download_jsonl_reports_checksum_http_not_found_and_usage_errors_in_json() {
    let payload = b"corrupted bytes".to_vec();
    let wrong_checksum = "0".repeat(64);
    let bad_sha_url = spawn_test_model_server(vec![payload], true).await;
    let http_404_url = spawn_error_server("404 Not Found").await;

    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    env.write_custom_models(&[
        serde_json::json!({
            "id": "test-bad-sha",
            "provider_id": "parakeet",
            "name": "Bad SHA",
            "description": "Test",
            "languages": ["multi"],
            "size_mb": 1,
            "url": bad_sha_url,
            "recommended_hardware": null,
            "sha256": wrong_checksum,
            "category": null,
            "group_id": null
        }),
        serde_json::json!({
            "id": "test-http-404",
            "provider_id": "parakeet",
            "name": "HTTP 404",
            "description": "Test",
            "languages": ["multi"],
            "size_mb": 1,
            "url": http_404_url,
            "recommended_hardware": null,
            "sha256": null,
            "category": null,
            "group_id": null
        }),
    ]);

    let (env, bad_sha, http_404, missing, bad_format, help) =
        tokio::task::spawn_blocking(move || {
            let bad_sha = env.run(&[
                "model",
                "local",
                "download",
                "parakeet/test-bad-sha",
                "--format",
                "jsonl",
            ]);
            let http_404 = env.run(&[
                "model",
                "local",
                "download",
                "parakeet/test-http-404",
                "--format",
                "jsonl",
            ]);
            let missing = env.run(&[
                "model",
                "local",
                "download",
                "nonexistent-model-xyz",
                "--format",
                "jsonl",
            ]);
            let bad_format = env.run(&[
                "model",
                "local",
                "download",
                "parakeet/test-bad-sha",
                "--format",
                "json",
            ]);
            let help = env.run(&["model", "local", "download", "--format", "jsonl", "--help"]);
            (env, bad_sha, http_404, missing, bad_format, help)
        })
        .await
        .unwrap();

    // Checksum mismatch: exit 1, verifying emitted, NO done emitted, no .tmp left, JSON error on stderr.
    assert_eq!(bad_sha.status.code(), Some(1));
    assert!(!env.data.join("ostt/models/test-bad-sha.gguf").exists());
    assert!(!env.data.join("ostt/models/test-bad-sha.tmp").exists());
    let events: Vec<Value> = String::from_utf8(bad_sha.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().any(|e| e["event"] == "verifying"));
    assert!(!events.iter().any(|e| e["event"] == "done"));
    let stderr: Value = serde_json::from_slice(&bad_sha.stderr).expect("JSON error on stderr");
    assert_eq!(stderr["error"]["kind"], "other");
    assert!(stderr["error"]["message"]
        .as_str()
        .unwrap()
        .contains("checksum mismatch"));

    // HTTP 404: exit 1, empty stdout, no file/tmp left, JSON error on stderr.
    assert_eq!(http_404.status.code(), Some(1));
    assert!(http_404.stdout.is_empty());
    assert!(!env.data.join("ostt/models/test-http-404.gguf").exists());
    assert!(!env.data.join("ostt/models/test-http-404.tmp").exists());
    let stderr: Value = serde_json::from_slice(&http_404.stderr).expect("JSON error on stderr");
    assert_eq!(stderr["error"]["kind"], "other");
    assert!(stderr["error"]["message"].as_str().unwrap().contains("404"));

    // Unknown local model (offline with cached registry): exit 1, empty stdout, `model_not_found`.
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    let stderr: Value = serde_json::from_slice(&missing.stderr).expect("JSON error on stderr");
    assert_eq!(stderr["error"]["kind"], "model_not_found");

    // Invalid `--format json` on `model local download`: exit 2, empty stdout, `invalid_arguments`.
    assert_eq!(bad_format.status.code(), Some(2));
    assert!(bad_format.stdout.is_empty());
    let stderr: Value = serde_json::from_slice(&bad_format.stderr).expect("JSON error on stderr");
    assert_eq!(stderr["error"]["kind"], "invalid_arguments");

    // `--help` with `--format jsonl` exits 0 with help text.
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage:"));
    assert!(help.stderr.is_empty());
}

#[tokio::test]
async fn model_local_download_human_output_stays_unchanged() {
    let payload = b"human download test".to_vec();
    let checksum = sha256_hex(&payload);
    let url_default = spawn_test_model_server(vec![payload.clone()], true).await;
    let url_text = spawn_test_model_server(vec![payload], true).await;

    let env = TestEnv::with_config("[audio]\ndevice = \"default\"\n");
    env.write_custom_models(&[
        serde_json::json!({
            "id": "test-human-default",
            "provider_id": "whisper",
            "name": "Human Test Default",
            "description": "Test",
            "languages": ["en"],
            "size_mb": 1,
            "url": url_default,
            "recommended_hardware": null,
            "sha256": checksum,
            "category": null,
            "group_id": null
        }),
        serde_json::json!({
            "id": "test-human-text",
            "provider_id": "whisper",
            "name": "Human Test Text",
            "description": "Test",
            "languages": ["en"],
            "size_mb": 1,
            "url": url_text,
            "recommended_hardware": null,
            "sha256": checksum,
            "category": null,
            "group_id": null
        }),
    ]);

    let (default_out, text_out) = tokio::task::spawn_blocking(move || {
        let default_out = env.run(&["model", "local", "download", "whisper/test-human-default"]);
        let text_out = env.run(&[
            "model",
            "local",
            "download",
            "whisper/test-human-text",
            "--format",
            "text",
        ]);
        (default_out, text_out)
    })
    .await
    .unwrap();

    assert_eq!(default_out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&default_out.stdout)
        .contains("Downloaded local model: whisper/test-human-default"));
    assert!(String::from_utf8_lossy(&default_out.stderr)
        .contains("Downloading local model: whisper/test-human-default"));

    assert_eq!(text_out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&text_out.stdout)
        .contains("Downloaded local model: whisper/test-human-text"));
    assert!(String::from_utf8_lossy(&text_out.stderr)
        .contains("Downloading local model: whisper/test-human-text"));
}
