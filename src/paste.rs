use crate::clipboard::{read_clipboard_text, restore_clipboard, set_clipboard};
use crate::config::PasteConfig;
use anyhow::Context;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[cfg(any(target_os = "macos", test))]
const MACOS_ACCESSIBILITY_REMEDIATION: &str = "Grant accessibility permissions to your terminal app or OSTT launcher in System Settings > Privacy & Security > Accessibility.";
const POPUP_TITLE: &str = "ostt";
#[cfg(not(target_os = "macos"))]
const POPUP_CLASS: &str = "ostt-popup";

#[cfg(target_os = "macos")]
const MACOS_POPUP_APPS: &[&str] = &["Ghostty", "kitty", "Alacritty"];

pub(crate) fn wait_for_focus_after_popup(config: &PasteConfig) {
    #[cfg(target_os = "macos")]
    {
        if wait_for_macos_focus_after_popup(config) {
            return;
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        use std::time::Instant;

        if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok() {
            let deadline = Instant::now() + Duration::from_millis(config.post_popup_delay_ms);
            while Instant::now() < deadline {
                match active_hyprland_window() {
                    Some(window) if window.is_popup() => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Some(window) => {
                        tracing::debug!(
                            "Paste mode: focus returned to Hyprland window class '{}'",
                            window.class
                        );
                        return;
                    }
                    // Transient unfocused state while the popup is closing:
                    // keep polling until the target window gains focus or the
                    // deadline expires rather than pasting into the void.
                    None => {
                        thread::sleep(Duration::from_millis(25));
                    }
                }
            }

            tracing::debug!(
                "Paste mode: focus settle timeout reached after {}ms",
                config.post_popup_delay_ms
            );
            return;
        }
    }

    thread::sleep(Duration::from_millis(config.post_popup_delay_ms));
}

#[cfg(target_os = "macos")]
fn wait_for_macos_focus_after_popup(config: &PasteConfig) -> bool {
    use std::time::Instant;

    let deadline = Instant::now() + Duration::from_millis(config.post_popup_delay_ms);
    while Instant::now() < deadline {
        let Some((app_name, window_title)) = active_macos_app_window() else {
            return false;
        };

        // If Accessibility permission is missing, `front window` throws and
        // `window_title` is empty while the popup terminal is still frontmost.
        if window_title.is_empty() && is_macos_popup_app(&app_name) {
            return false;
        }

        if !is_macos_popup_window(&app_name, &window_title) {
            tracing::debug!(
                "Paste mode: focus returned to macOS app '{app_name}' window '{window_title}'"
            );
            return true;
        }

        thread::sleep(Duration::from_millis(25));
    }

    tracing::debug!(
        "Paste mode: macOS focus settle timeout reached after {}ms",
        config.post_popup_delay_ms
    );
    true
}

#[cfg(target_os = "macos")]
fn active_macos_app_window() -> Option<(String, String)> {
    let script = r#"
tell application "System Events"
    set frontApp to first application process whose frontmost is true
    set appName to name of frontApp
    set windowTitle to ""
    try
        set windowTitle to name of front window of frontApp
    end try
    return appName & tab & windowTitle
end tell
"#;
    let output = Command::new("osascript")
        .args(["-e", script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let (app_name, window_title) = text.trim_end().split_once('\t')?;
    Some((app_name.to_string(), window_title.to_string()))
}

#[cfg(target_os = "macos")]
fn is_macos_popup_app(app_name: &str) -> bool {
    MACOS_POPUP_APPS
        .iter()
        .any(|popup_app| app_name.eq_ignore_ascii_case(popup_app))
}

#[cfg(target_os = "macos")]
fn is_macos_popup_window(app_name: &str, window_title: &str) -> bool {
    is_macos_popup_app(app_name) && window_title == POPUP_TITLE
}

/// Handles `ostt paste`: reads text from stdin and pastes it using `[output.paste]`.
pub(crate) fn handle_paste_command(config: &PasteConfig) -> anyhow::Result<()> {
    let text = read_helper_input()?;
    paste_text(&text, config)
}

pub(crate) fn paste_text(text: &str, config: &PasteConfig) -> anyhow::Result<()> {
    tracing::debug!(
        "Paste mode: paste_key='{}', restore_clipboard={}, restore_delay_ms={}",
        config.paste_key,
        config.restore_clipboard,
        config.restore_delay_ms
    );

    paste_text_with_handlers(
        text,
        config,
        read_clipboard_text,
        set_clipboard,
        send_paste_key,
        |previous| restore_clipboard_later(previous, config.restore_delay_ms),
    )
}

/// Pastes `text`, then hands the previous clipboard to `restore_later`, so
/// the caller does not wait out the restore delay.
fn paste_text_with_handlers<R, S, K, D>(
    text: &str,
    config: &PasteConfig,
    mut read_clipboard: R,
    mut set_clipboard: S,
    mut send_paste_key: K,
    restore_later: D,
) -> anyhow::Result<()>
where
    R: FnMut() -> anyhow::Result<Option<String>>,
    S: FnMut(&str) -> anyhow::Result<()>,
    K: FnMut(&str) -> anyhow::Result<()>,
    D: FnOnce(String),
{
    let previous_clipboard = if config.restore_clipboard {
        match read_clipboard() {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!("Failed to read clipboard before paste: {err}");
                None
            }
        }
    } else {
        None
    };

    set_clipboard(text).context("failed to copy text to clipboard for paste")?;
    tracing::debug!("Paste mode: copied {} bytes to clipboard", text.len());

    #[cfg(not(target_os = "macos"))]
    log_active_window("before paste key");
    if let Err(err) = send_paste_key(&config.paste_key) {
        tracing::warn!("Failed to send paste key '{}': {err}", config.paste_key);
        return Err(err.context(paste_key_failure_message(&config.paste_key)));
    }

    if let Some(previous_clipboard) = previous_clipboard {
        restore_later(previous_clipboard);
    }

    Ok(())
}

/// Restores the clipboard once the app has had `delay_ms` to read the pasted
/// text. A detached helper waits, so OSTT can exit as soon as the text is
/// pasted; if it cannot start, the restore happens here instead.
fn restore_clipboard_later(previous: String, delay_ms: u64) {
    if let Err(err) = spawn_detached_helper(RESTORE_CLIPBOARD_HELPER, &previous) {
        tracing::warn!("Restoring the clipboard in process: {err:#}");
        restore_clipboard_after(&previous, delay_ms);
    }
}

fn restore_clipboard_after(previous: &str, delay_ms: u64) {
    thread::sleep(Duration::from_millis(delay_ms));
    if let Err(err) = restore_clipboard(previous) {
        tracing::warn!("Failed to restore clipboard after paste: {err}");
    }
}

fn paste_key_failure_message(paste_key: &str) -> String {
    paste_key_failure_message_for_context(paste_key, paste_key_failure_context())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PasteKeyFailureContext {
    #[cfg(any(target_os = "macos", test))]
    Macos,
    #[cfg(any(not(target_os = "macos"), test))]
    GnomeWayland,
    #[cfg(any(not(target_os = "macos"), test))]
    Other,
}

fn paste_key_failure_message_for_context(
    paste_key: &str,
    context: PasteKeyFailureContext,
) -> String {
    let mut message = format!(
        "Failed to send paste key '{paste_key}'. Text was copied to the clipboard and will stay there so you can paste manually."
    );
    match context {
        #[cfg(any(target_os = "macos", test))]
        PasteKeyFailureContext::Macos => {
            message.push_str("\nNext step: ");
            message.push_str(MACOS_ACCESSIBILITY_REMEDIATION);
        }
        #[cfg(any(not(target_os = "macos"), test))]
        PasteKeyFailureContext::GnomeWayland => {
            message.push_str("\nGNOME Wayland does not support wtype or xdotool for native Wayland apps. Install ydotool and start ydotoold to enable auto-paste.");
        }
        #[cfg(any(not(target_os = "macos"), test))]
        PasteKeyFailureContext::Other => {}
    }
    message
}

fn paste_key_failure_context() -> PasteKeyFailureContext {
    #[cfg(target_os = "macos")]
    {
        PasteKeyFailureContext::Macos
    }

    #[cfg(not(target_os = "macos"))]
    {
        if is_gnome_wayland_session() {
            PasteKeyFailureContext::GnomeWayland
        } else {
            PasteKeyFailureContext::Other
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn is_gnome_wayland_session() -> bool {
    if std::env::var("WAYLAND_DISPLAY").is_err() {
        return false;
    }

    [
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "DESKTOP_SESSION",
    ]
    .iter()
    .filter_map(|name| std::env::var(name).ok())
    .any(|value| value.to_ascii_lowercase().contains("gnome"))
        || std::env::var("GNOME_DESKTOP_SESSION_ID").is_ok()
}

/// Hidden first arguments that run OSTT as one of its detached helpers.
pub(crate) const PASTE_HELPER: &str = "paste-helper";
pub(crate) const RESTORE_CLIPBOARD_HELPER: &str = "restore-clipboard-helper";

pub(crate) fn spawn_detached_paste_helper(text: &str) -> anyhow::Result<()> {
    spawn_detached_helper(PASTE_HELPER, text)
}

/// Starts `ostt <helper>` outside this process group, with `input` on its
/// stdin, and does not wait for it.
fn spawn_detached_helper(helper: &str, input: &str) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("failed to resolve ostt executable path")?;
    let mut command = Command::new(exe);
    command
        .arg(helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach_from_terminal_process_group(&mut command);

    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn {helper}"))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("failed to open {helper} stdin"))?;
    stdin
        .write_all(input.as_bytes())
        .with_context(|| format!("failed to write to {helper}"))?;
    drop(stdin);
    drop(child);

    Ok(())
}

#[cfg(unix)]
fn detach_from_terminal_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    command.process_group(0);
}

#[cfg(not(unix))]
fn detach_from_terminal_process_group(_command: &mut Command) {}

pub(crate) fn handle_paste_helper(config: &crate::config::OsttConfig) -> anyhow::Result<()> {
    let text = read_helper_input()?;
    wait_for_focus_after_popup(&config.output.paste);
    paste_text(&text, &config.output.paste).inspect_err(|err| {
        crate::notifier::notify_error_if_popup_context("Paste Failed", &err.to_string());
    })
}

pub(crate) fn handle_restore_clipboard_helper(
    config: &crate::config::OsttConfig,
) -> anyhow::Result<()> {
    let previous = read_helper_input()?;
    restore_clipboard_after(&previous, config.output.paste.restore_delay_ms);
    Ok(())
}

fn read_helper_input() -> anyhow::Result<String> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .context("failed to read helper input")?;
    Ok(input)
}

#[cfg(not(target_os = "macos"))]
struct HyprlandWindow {
    title: String,
    class: String,
    initial_class: String,
    address: String,
}

#[cfg(not(target_os = "macos"))]
impl HyprlandWindow {
    fn is_popup(&self) -> bool {
        self.title == POPUP_TITLE || self.class == POPUP_CLASS || self.initial_class == POPUP_CLASS
    }
}

#[cfg(not(target_os = "macos"))]
fn log_active_window(label: &str) {
    if std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_err() {
        return;
    }
    if let Some(window) = active_hyprland_window() {
        tracing::debug!(
            "Paste mode: active window {label}: class='{}', address='{}'",
            window.class,
            window.address
        );
    }
}

#[cfg(not(target_os = "macos"))]
fn active_hyprland_window() -> Option<HyprlandWindow> {
    let output = Command::new("hyprctl")
        .args(["activewindow", "-j"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let address = value
        .get("address")
        .and_then(serde_json::Value::as_str)
        .filter(|addr| !addr.is_empty())?
        .to_string();
    let title = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let class = value
        .get("class")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let initial_class = value
        .get("initialClass")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    Some(HyprlandWindow {
        title,
        class,
        initial_class,
        address,
    })
}

fn send_paste_key(paste_key: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    {
        send_macos_key(paste_key)
    }

    #[cfg(not(target_os = "macos"))]
    {
        send_linux_key(paste_key)
    }
}

#[cfg(target_os = "macos")]
fn send_macos_key(paste_key: &str) -> anyhow::Result<()> {
    let (modifiers, key) = parse_paste_key(paste_key)?;
    let mut using_parts = Vec::new();
    for modifier in modifiers {
        using_parts.push(match modifier.as_str() {
            "cmd" => "command down",
            "ctrl" => "control down",
            "shift" => "shift down",
            "alt" => "option down",
            "super" => "command down",
            _ => anyhow::bail!("Unsupported macOS paste modifier '{modifier}'"),
        });
    }

    let escaped_key = key.replace('\\', "\\\\").replace('"', "\\\"");
    let script = if using_parts.is_empty() {
        format!("tell application \"System Events\" to keystroke \"{escaped_key}\"")
    } else {
        format!(
            "tell application \"System Events\" to keystroke \"{escaped_key}\" using {{{}}}",
            using_parts.join(", ")
        )
    };

    run_status(Command::new("osascript").args(["-e", &script]), "osascript")
}

#[cfg(not(target_os = "macos"))]
fn send_linux_key(paste_key: &str) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    if std::env::var("WAYLAND_DISPLAY").is_ok() {
        match send_wtype_key(paste_key) {
            Ok(()) => return Ok(()),
            Err(err) => {
                tracing::debug!("Paste mode: wtype failed: {err}");
                errors.push(format!("wtype: {err}"));
            }
        }
        match send_ydotool_key(paste_key) {
            Ok(()) => return Ok(()),
            Err(err) => {
                tracing::debug!("Paste mode: ydotool failed: {err}");
                errors.push(format!("ydotool: {err}"));
            }
        }
        if std::env::var("DISPLAY").is_err() {
            anyhow::bail!("{}", errors.join("; "));
        }
    }

    send_xdotool_key(paste_key).map_err(|err| {
        if errors.is_empty() {
            err
        } else {
            errors.push(format!("xdotool: {err}"));
            anyhow::anyhow!("{}", errors.join("; "))
        }
    })
}

#[cfg(not(target_os = "macos"))]
fn send_wtype_key(paste_key: &str) -> anyhow::Result<()> {
    let (modifiers, key) = parse_paste_key(paste_key)?;
    let key = linux_key_name(&key);
    let mut args = Vec::new();
    for modifier in &modifiers {
        args.push("-M".to_string());
        args.push(wtype_modifier(modifier)?.to_string());
    }
    args.push("-P".to_string());
    args.push(key.clone());
    args.push("-p".to_string());
    args.push(key);
    for modifier in modifiers.iter().rev() {
        args.push("-m".to_string());
        args.push(wtype_modifier(modifier)?.to_string());
    }

    tracing::debug!("Paste mode: running wtype {:?}", args);
    run_status(Command::new("wtype").args(args), "wtype")
}

#[cfg(not(target_os = "macos"))]
fn send_ydotool_key(paste_key: &str) -> anyhow::Result<()> {
    let args = ydotool_key_args(paste_key)?;
    tracing::debug!("Paste mode: running ydotool {:?}", args);
    run_status(Command::new("ydotool").args(args), "ydotool")
}

/// Builds Linux `ydotool >= 1.0` arguments using numeric evdev keycode pairs
/// (`<keycode>:1` press, `<keycode>:0` release). Symbolic names like `ctrl+v`
/// are silently dropped or rejected on Wayland/Mutter.
#[cfg(any(not(target_os = "macos"), test))]
fn ydotool_key_args(paste_key: &str) -> anyhow::Result<Vec<String>> {
    let (modifiers, key) = parse_paste_key(paste_key)?;
    let mod_codes: Vec<u16> = modifiers
        .iter()
        .map(|modifier| evdev_modifier_keycode(modifier))
        .collect::<anyhow::Result<_>>()?;
    let key_code = evdev_key_keycode(&key)?;

    let mut args = vec!["key".to_string()];
    for code in &mod_codes {
        args.push(format!("{code}:1"));
    }
    args.push(format!("{key_code}:1"));
    args.push(format!("{key_code}:0"));
    for code in mod_codes.iter().rev() {
        args.push(format!("{code}:0"));
    }
    Ok(args)
}

#[cfg(any(not(target_os = "macos"), test))]
fn evdev_modifier_keycode(modifier: &str) -> anyhow::Result<u16> {
    match modifier {
        "ctrl" => Ok(29),           // KEY_LEFTCTRL
        "shift" => Ok(42),          // KEY_LEFTSHIFT
        "alt" => Ok(56),            // KEY_LEFTALT
        "super" | "cmd" => Ok(125), // KEY_LEFTMETA
        _ => anyhow::bail!("Unsupported paste_key modifier '{modifier}'"),
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn evdev_key_keycode(key: &str) -> anyhow::Result<u16> {
    // Standard Linux input-event-codes.h keycodes.
    match key {
        "1" => Ok(2),
        "2" => Ok(3),
        "3" => Ok(4),
        "4" => Ok(5),
        "5" => Ok(6),
        "6" => Ok(7),
        "7" => Ok(8),
        "8" => Ok(9),
        "9" => Ok(10),
        "0" => Ok(11),
        "tab" => Ok(15),
        "q" => Ok(16),
        "w" => Ok(17),
        "e" => Ok(18),
        "r" => Ok(19),
        "t" => Ok(20),
        "y" => Ok(21),
        "u" => Ok(22),
        "i" => Ok(23),
        "o" => Ok(24),
        "p" => Ok(25),
        "return" | "enter" => Ok(28),
        "a" => Ok(30),
        "s" => Ok(31),
        "d" => Ok(32),
        "f" => Ok(33),
        "g" => Ok(34),
        "h" => Ok(35),
        "j" => Ok(36),
        "k" => Ok(37),
        "l" => Ok(38),
        "z" => Ok(44),
        "x" => Ok(45),
        "c" => Ok(46),
        "v" => Ok(47),
        "b" => Ok(48),
        "n" => Ok(49),
        "m" => Ok(50),
        "space" => Ok(57),
        "insert" => Ok(110),
        _ => anyhow::bail!("Unsupported ydotool paste_key '{key}'"),
    }
}

#[cfg(not(target_os = "macos"))]
fn send_xdotool_key(paste_key: &str) -> anyhow::Result<()> {
    let (modifiers, key) = parse_paste_key(paste_key)?;
    let mut parts: Vec<String> = modifiers
        .iter()
        .map(|modifier| xdotool_modifier(modifier).map(str::to_string))
        .collect::<anyhow::Result<_>>()?;
    parts.push(linux_key_name(&key));
    tracing::debug!("Paste mode: running xdotool key {}", parts.join("+"));
    run_status(
        Command::new("xdotool").args(["key", &parts.join("+")]),
        "xdotool",
    )
}

fn parse_paste_key(paste_key: &str) -> anyhow::Result<(Vec<String>, String)> {
    let parts: Vec<_> = paste_key
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect();
    if parts.len() < 2 {
        anyhow::bail!("paste_key must be a key combination like 'ctrl+v'");
    }
    let key = parts[parts.len() - 1].clone();
    if !key
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        anyhow::bail!("Unsupported paste_key key '{key}'");
    }
    Ok((parts[..parts.len() - 1].to_vec(), key))
}

#[cfg(not(target_os = "macos"))]
fn linux_key_name(key: &str) -> String {
    if key == "insert" {
        "Insert".to_string()
    } else {
        key.to_string()
    }
}

#[cfg(not(target_os = "macos"))]
fn wtype_modifier(modifier: &str) -> anyhow::Result<&'static str> {
    match modifier {
        "ctrl" => Ok("ctrl"),
        "shift" => Ok("shift"),
        "alt" => Ok("alt"),
        "super" => Ok("logo"),
        "cmd" => Ok("logo"),
        _ => anyhow::bail!("Unsupported paste_key modifier '{modifier}'"),
    }
}

#[cfg(not(target_os = "macos"))]
fn xdotool_modifier(modifier: &str) -> anyhow::Result<&'static str> {
    match modifier {
        "ctrl" => Ok("ctrl"),
        "shift" => Ok("shift"),
        "alt" => Ok("alt"),
        "super" => Ok("Super_L"),
        "cmd" => Ok("Super_L"),
        _ => anyhow::bail!("Unsupported paste_key modifier '{modifier}'"),
    }
}

fn run_status(command: &mut Command, name: &str) -> anyhow::Result<()> {
    let status = command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("Failed to run {name}"))?;
    if !status.success() {
        anyhow::bail!("{name} failed with status {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn paste_key_failure_returns_error_and_leaves_text_in_clipboard() {
        let config = PasteConfig {
            restore_clipboard: true,
            restore_delay_ms: 0,
            ..PasteConfig::default()
        };
        let clipboard_writes = RefCell::new(Vec::new());

        let err = paste_text_with_handlers(
            "new text",
            &config,
            || Ok(Some("old text".to_string())),
            |value| {
                clipboard_writes.borrow_mut().push(value.to_string());
                Ok(())
            },
            |_| Err(anyhow::anyhow!("xdotool failed")),
            |_| {},
        )
        .unwrap_err();

        assert!(err.to_string().contains("Text was copied to the clipboard"));
        assert!(err.to_string().contains("will stay there"));
        assert_eq!(clipboard_writes.into_inner(), vec!["new text"]);
    }

    // The restore runs after the delay in a detached helper; doing it here
    // would keep OSTT (and the popup waiting on it) open for the delay.
    #[test]
    fn successful_paste_defers_the_clipboard_restore() {
        let config = PasteConfig {
            restore_clipboard: true,
            ..PasteConfig::default()
        };
        let clipboard_writes = RefCell::new(Vec::new());
        let restored = RefCell::new(None);

        paste_text_with_handlers(
            "new text",
            &config,
            || Ok(Some("old text".to_string())),
            |value| {
                clipboard_writes.borrow_mut().push(value.to_string());
                Ok(())
            },
            |_| Ok(()),
            |previous| *restored.borrow_mut() = Some(previous),
        )
        .unwrap();

        assert_eq!(clipboard_writes.into_inner(), vec!["new text"]);
        assert_eq!(restored.into_inner().as_deref(), Some("old text"));
    }

    #[test]
    fn paste_skips_restore_when_previous_clipboard_was_not_text() {
        let config = PasteConfig {
            restore_clipboard: true,
            ..PasteConfig::default()
        };

        paste_text_with_handlers(
            "new text",
            &config,
            || Ok(None),
            |_| Ok(()),
            |_| Ok(()),
            |_| panic!("non-text clipboard must not be overwritten with lossy text"),
        )
        .unwrap();
    }

    #[test]
    fn ydotool_key_args_emit_evdev_press_and_release_pairs() {
        assert_eq!(
            ydotool_key_args("ctrl+v").unwrap(),
            vec!["key", "29:1", "47:1", "47:0", "29:0"]
        );
        assert_eq!(
            ydotool_key_args("shift+insert").unwrap(),
            vec!["key", "42:1", "110:1", "110:0", "42:0"]
        );
        assert_eq!(
            ydotool_key_args("ctrl+shift+v").unwrap(),
            vec!["key", "29:1", "42:1", "47:1", "47:0", "42:0", "29:0"]
        );
    }

    #[test]
    fn parse_paste_key_rejects_injection_characters() {
        assert!(parse_paste_key("cmd+\"; do shell script").is_err());
        assert!(parse_paste_key("ctrl+v").is_ok());
    }

    #[test]
    fn paste_without_restore_leaves_the_text_in_the_clipboard() {
        let config = PasteConfig {
            restore_clipboard: false,
            ..PasteConfig::default()
        };

        paste_text_with_handlers(
            "new text",
            &config,
            || panic!("the clipboard is not read when it is not restored"),
            |_| Ok(()),
            |_| Ok(()),
            |_| panic!("nothing to restore"),
        )
        .unwrap();
    }

    #[test]
    fn macos_paste_failure_message_mentions_accessibility() {
        let message = paste_key_failure_message_for_context("cmd+v", PasteKeyFailureContext::Macos);

        assert!(message.contains("Privacy & Security > Accessibility"));
        assert!(message.contains("OSTT launcher"));
    }

    #[test]
    fn non_macos_paste_failure_message_omits_accessibility() {
        let message =
            paste_key_failure_message_for_context("ctrl+v", PasteKeyFailureContext::Other);

        assert!(!message.contains("Privacy & Security > Accessibility"));
    }

    #[test]
    fn gnome_wayland_paste_failure_message_explains_native_wayland_limit() {
        let message =
            paste_key_failure_message_for_context("ctrl+v", PasteKeyFailureContext::GnomeWayland);

        assert!(message.contains("GNOME Wayland"));
        assert!(message.contains("native Wayland apps"));
        assert!(message.contains("paste manually"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_focus_detection_matches_only_popup_terminal_window() {
        assert!(is_macos_popup_window("Ghostty", "ostt"));
        assert!(is_macos_popup_window("kitty", "ostt"));
        assert!(!is_macos_popup_window("Ghostty", "notes"));
        assert!(!is_macos_popup_window("Safari", "ostt"));
    }
}
