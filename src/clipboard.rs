//! Clipboard utilities for ostt.
//!
//! Handles copying transcribed text to system clipboard using pbcopy (macOS), wl-copy (Wayland), or xclip (X11).

use anyhow::Context;
use std::io::Write;
use std::process::{Command, Stdio};

/// Copies text to system clipboard using pbcopy (macOS), wl-copy (Wayland/Hyprland), or xclip (X11).
///
/// # Errors
/// - If no clipboard tool is available or the selected backend fails.
pub fn copy_to_clipboard(text: &str) -> anyhow::Result<()> {
    set_clipboard(text)
}

/// Reads plain text from the clipboard for later restoration.
///
/// Returns `Ok(None)` if the clipboard is empty or holds non-text data (such as
/// an image/screenshot) so callers do not corrupt binary clipboards on restore.
pub(crate) fn read_clipboard_text() -> anyhow::Result<Option<String>> {
    #[cfg(target_os = "macos")]
    {
        read_command("pbpaste", &[]).map(Some)
    }

    #[cfg(not(target_os = "macos"))]
    {
        if std::env::var("WAYLAND_DISPLAY").is_ok() {
            match read_wayland_clipboard_text() {
                Ok(text) => return Ok(text),
                Err(wl_err) => {
                    if std::env::var("DISPLAY").is_err() {
                        return Err(wl_err);
                    }
                }
            }
        }

        read_x11_clipboard_text()
    }
}

pub(crate) fn set_clipboard(text: &str) -> anyhow::Result<()> {
    write_clipboard(text, true)
}

pub(crate) fn restore_clipboard(text: &str) -> anyhow::Result<()> {
    write_clipboard(text, false)
}

fn write_clipboard(text: &str, trim_newline: bool) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let _ = trim_newline;
        write_command("pbcopy", &[], text)
    }

    #[cfg(not(target_os = "macos"))]
    {
        if std::env::var("WAYLAND_DISPLAY").is_ok() {
            // Specify UTF-8 plain text explicitly: wl-copy advertises UTF-8
            // targets (`text/plain;charset=utf-8`, `UTF8_STRING`, etc.) for
            // XWayland/GTK/Chromium while bypassing xdg-mime content sniffing
            // (which would misclassify XML/SVG/HTML/empty strings).
            let args: &[&str] = if trim_newline {
                &["--type", "text/plain;charset=utf-8", "--trim-newline"]
            } else {
                &["--type", "text/plain;charset=utf-8"]
            };
            match write_command("wl-copy", args, text) {
                Ok(()) => return Ok(()),
                Err(wl_err) => {
                    if std::env::var("DISPLAY").is_err() {
                        return Err(wl_err);
                    }
                    return write_command("xclip", &["-selection", "clipboard", "-in"], text)
                        .with_context(|| format!("wl-copy also failed: {wl_err}"));
                }
            }
        }

        write_command("xclip", &["-selection", "clipboard", "-in"], text)
    }
}

#[cfg(not(target_os = "macos"))]
fn read_wayland_clipboard_text() -> anyhow::Result<Option<String>> {
    let types = read_command("wl-paste", &["--list-types"])?;
    if !wayland_types_have_text(&types) {
        return Ok(None);
    }
    read_command("wl-paste", &["--no-newline"]).map(Some)
}

#[cfg(not(target_os = "macos"))]
fn read_x11_clipboard_text() -> anyhow::Result<Option<String>> {
    if let Ok(targets) = read_command("xclip", &["-selection", "clipboard", "-o", "-t", "TARGETS"])
    {
        if !x11_targets_have_text(&targets) {
            return Ok(None);
        }
    }
    read_command("xclip", &["-selection", "clipboard", "-out"]).map(Some)
}

#[cfg(any(not(target_os = "macos"), test))]
fn wayland_types_have_text(types_output: &str) -> bool {
    types_output.lines().map(str::trim).any(|mime| {
        mime.starts_with("text/plain")
            || mime.eq_ignore_ascii_case("UTF8_STRING")
            || mime.eq_ignore_ascii_case("STRING")
            || mime.eq_ignore_ascii_case("TEXT")
    })
}

#[cfg(any(not(target_os = "macos"), test))]
fn x11_targets_have_text(targets_output: &str) -> bool {
    targets_output.lines().map(str::trim).any(|target| {
        target.starts_with("text/plain")
            || target == "UTF8_STRING"
            || target == "STRING"
            || target == "TEXT"
    })
}

fn read_command(program: &str, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("Failed to run {program}"))?;
    if !output.status.success() {
        anyhow::bail!("{program} failed with status {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn write_command(program: &str, args: &[&str], text: &str) -> anyhow::Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to run {program}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("Failed to open {program} stdin"))?;
    stdin
        .write_all(text.as_bytes())
        .with_context(|| format!("Failed to write to {program}"))?;
    drop(stdin);

    let status = child
        .wait()
        .with_context(|| format!("Failed to wait for {program}"))?;
    if !status.success() {
        anyhow::bail!("{program} failed with status {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_helpers_skip_binary_image_clipboards() {
        assert!(!wayland_types_have_text("image/png\nimage/jpeg\n"));
        assert!(wayland_types_have_text(
            "text/plain;charset=utf-8\nUTF8_STRING\n"
        ));
        assert!(!x11_targets_have_text("TARGETS\nimage/png\n"));
        assert!(x11_targets_have_text("TARGETS\nUTF8_STRING\n"));
    }
}
