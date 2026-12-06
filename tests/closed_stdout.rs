//! A reader that closes ostt's stdout early, as `ostt … | head` does, ends
//! ostt quietly instead of with a panic.

use std::process::{Command, Stdio};

#[test]
fn closed_stdout_exits_quietly_instead_of_panicking() {
    let root = tempfile::tempdir().unwrap();
    for _ in 0..20 {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ostt"))
            .args(["daemon", "status"])
            .env("HOME", root.path())
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_STATE_HOME", root.path().join("state"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Close the read end before ostt writes its first line.
        drop(child.stdout.take());
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("panicked"), "{stderr}");
        assert!(output.status.success(), "{:?}: {stderr}", output.status);
    }
}
