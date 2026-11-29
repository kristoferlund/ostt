use anyhow::{anyhow, Context};
use signal_hook::consts::SIGUSR1;
use signal_hook::low_level::unregister;
use signal_hook::SigId;
use std::sync::{atomic::AtomicBool, Arc};

/// Guards active-recording state.
///
/// Field declaration order matters: `pid_guard` is declared first so it drops
/// *before* `_signal_guard`, ensuring `recording.pid` is removed before the
/// `SIGUSR1` handler is unregistered. Call [`Self::remove_pid_file`] once
/// recording ends to keep `SIGUSR1` non-fatal while encoding and transcribing.
pub(crate) struct ActiveRecordingGuard {
    pid_guard: Option<RecordingPidGuard>,
    _signal_guard: SignalGuard,
}

struct RecordingPidGuard {
    path: std::path::PathBuf,
    pid: u32,
}

struct SignalGuard {
    id: SigId,
}

impl ActiveRecordingGuard {
    pub(crate) fn start(term: Arc<AtomicBool>) -> anyhow::Result<Self> {
        let signal_guard = register_transcription_signal(term)
            .context("failed to register recording signal handler")?;
        let pid_guard = write_recording_pid_file().context("failed to write recording PID file")?;
        Ok(Self {
            pid_guard: Some(pid_guard),
            _signal_guard: signal_guard,
        })
    }

    /// Removes `recording.pid` so new launcher invocations do not target this
    /// process, while keeping `SIGUSR1` handled (non-fatal) until the guard is
    /// dropped at the end of `handle_record`.
    pub(crate) fn remove_pid_file(&mut self) {
        self.pid_guard = None;
    }
}

impl Drop for RecordingPidGuard {
    fn drop(&mut self) {
        // Only remove the PID file if it still points to this process, so a
        // racing replacement recorder's PID file is never deleted.
        let owns_file = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .is_some_and(|stored| stored == self.pid);
        if owns_file {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        unregister(self.id);
    }
}

pub(crate) fn find_running_recorder() -> Option<u32> {
    let pid_path = crate::app_dirs::recording_pid_path();
    // Only a PID file this user wrote: one planted by another user would
    // have ostt signal, and so stop, a process of the planter's choosing.
    crate::app_dirs::private_dir(pid_path.parent()?).ok()?;
    let pid = std::fs::read_to_string(&pid_path)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok())?;

    if is_recording_process(pid) {
        Some(pid)
    } else {
        tracing::debug!("Removing stale recording PID file: {}", pid_path.display());
        let _ = std::fs::remove_file(pid_path);
        None
    }
}

pub(crate) fn signal_running_recorder(pid: u32) -> anyhow::Result<()> {
    tracing::debug!("Sending SIGUSR1 to ostt PID {}", pid);
    send_signal(pid, SIGUSR1).with_context(|| format!("failed to send SIGUSR1 to PID {pid}"))
}

fn write_recording_pid_file() -> anyhow::Result<RecordingPidGuard> {
    let path = crate::app_dirs::recording_pid_path();
    if let Some(parent) = path.parent() {
        crate::app_dirs::private_dir(parent).with_context(|| {
            format!(
                "failed to create recording PID directory: {}",
                parent.display()
            )
        })?;
    }
    let pid = std::process::id();
    crate::app_dirs::write_private(&path, pid.to_string().as_bytes())
        .with_context(|| format!("failed to write PID to {}", path.display()))?;
    Ok(RecordingPidGuard { path, pid })
}

fn register_transcription_signal(term: Arc<AtomicBool>) -> anyhow::Result<SignalGuard> {
    let id = signal_hook::flag::register(SIGUSR1, term)?;
    Ok(SignalGuard { id })
}

fn is_recording_process(pid: u32) -> bool {
    pid != std::process::id() && process_exists(pid) && process_looks_like_ostt(pid)
}

#[cfg(unix)]
fn send_signal(pid: u32, sig: libc::c_int) -> anyhow::Result<()> {
    let pid = libc::pid_t::try_from(pid).map_err(|_| anyhow!("invalid PID {pid}"))?;
    // SAFETY: kill only delivers a signal to the specified PID.
    let rc = unsafe { libc::kill(pid, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().into())
    }
}

#[cfg(not(unix))]
fn send_signal(pid: u32, _sig: i32) -> anyhow::Result<()> {
    Err(anyhow!(
        "signaling PID {pid} is not supported on this platform"
    ))
}

#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 checks process existence without sending a signal.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(not(unix))]
fn process_exists(_pid: u32) -> bool {
    false
}

/// On Linux, verify that a PID still belongs to an `ostt` process so a reused
/// PID from a crashed recorder never causes `SIGUSR1` to kill an unrelated app.
#[cfg(target_os = "linux")]
fn process_looks_like_ostt(pid: u32) -> bool {
    let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let Some(argv0) = cmdline.split(|&b| b == 0).next() else {
        return false;
    };
    let argv0 = String::from_utf8_lossy(argv0);
    let exe_name = std::path::Path::new(argv0.as_ref())
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase);
    exe_name.is_some_and(|name| name.contains("ostt"))
}

#[cfg(not(target_os = "linux"))]
fn process_looks_like_ostt(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_guard_does_not_delete_another_recorders_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording.pid");
        std::fs::write(&path, "999999").unwrap();
        {
            let _guard = RecordingPidGuard {
                path: path.clone(),
                pid: 12345,
            };
        }
        assert!(path.exists(), "PID file belonging to another PID must stay");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "999999");
    }

    #[test]
    fn pid_guard_deletes_its_own_pid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording.pid");
        std::fs::write(&path, "12345").unwrap();
        {
            let _guard = RecordingPidGuard {
                path: path.clone(),
                pid: 12345,
            };
        }
        assert!(
            !path.exists(),
            "PID file belonging to this PID must be removed"
        );
    }
}
