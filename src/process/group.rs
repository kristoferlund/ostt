//! Child processes run in a process group of their own, and how ostt stops
//! that group on a timeout, a cancellation, or a signal that ends ostt.
//!
//! A child started with `process_group(0)` does not receive the SIGINT,
//! SIGTERM or SIGHUP sent to ostt's group (Ctrl-C, closing the terminal),
//! so every run that uses one must also watch [`EndSignals`] and stop the
//! group itself before ostt ends.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// A child's process group. Tools often do their work in a child process,
/// which killing the tool alone would leave running, so the whole group is
/// killed unless the tool has exited.
pub(crate) struct ChildGroup(Option<libc::pid_t>);

impl ChildGroup {
    pub(crate) fn of(child: &tokio::process::Child) -> Self {
        // A child started with `process_group(0)` leads a group of its own pid.
        Self(child.id().and_then(|id| libc::pid_t::try_from(id).ok()))
    }

    /// Kills the group. Its id is not reused while any process in it lives,
    /// and the child has not exited normally yet.
    pub(crate) fn kill(&mut self) {
        if let Some(pgid) = self.0.take() {
            // SAFETY: killpg only sends a signal.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
        }
    }

    /// The child exited; what it left running is no longer ours to kill.
    pub(crate) fn exited(&mut self) {
        self.0 = None;
    }
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Signals that end ostt, which the child's own process group does not
/// receive when they are sent to ostt's.
const END_SIGNALS: [i32; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// True between runs. Once signal-hook handles a signal, its handler stays
/// installed for good, so between runs the handler carries out the signal's
/// usual action (ending ostt) itself.
fn between_runs() -> &'static Arc<AtomicBool> {
    static BETWEEN_RUNS: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    BETWEEN_RUNS.get_or_init(|| {
        let between_runs = Arc::new(AtomicBool::new(true));
        for signal in END_SIGNALS {
            signal_hook::flag::register_conditional_default(signal, Arc::clone(&between_runs))
                .expect("SIGINT, SIGTERM and SIGHUP can be handled");
        }
        between_runs
    })
}

static ACTIVE_GUARDS: AtomicUsize = AtomicUsize::new(0);

/// The end signals, caught while a child runs so that ostt can stop the
/// child's group and clean up before ending.
pub(crate) struct EndSignals {
    ids: Vec<signal_hook::SigId>,
    pipes: Vec<(i32, tokio::net::UnixStream)>,
}

impl EndSignals {
    pub(crate) fn register() -> std::io::Result<Self> {
        let between_runs = between_runs();
        // From here on, Drop restores the usual handling when the last guard leaves.
        if ACTIVE_GUARDS.fetch_add(1, Ordering::SeqCst) == 0 {
            between_runs.store(false, Ordering::SeqCst);
        }
        let mut signals = Self {
            ids: Vec::new(),
            pipes: Vec::new(),
        };
        for signal in END_SIGNALS {
            let (read, write) = std::os::unix::net::UnixStream::pair()?;
            read.set_nonblocking(true)?;
            signals
                .ids
                .push(signal_hook::low_level::pipe::register(signal, write)?);
            signals
                .pipes
                .push((signal, tokio::net::UnixStream::from_std(read)?));
        }
        Ok(signals)
    }

    /// Waits for one of the signals and returns it. Each signal is returned
    /// once, so a second call waits for the next one.
    pub(crate) async fn recv(&self) -> i32 {
        let waits = self.pipes.iter().map(|(signal, pipe)| {
            Box::pin(async move {
                loop {
                    // The handler writes a byte for each signal.
                    if pipe.readable().await.is_err() {
                        return *signal;
                    }
                    match pipe.try_read(&mut [0]) {
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                        _ => return *signal,
                    }
                }
            })
        });
        futures_util::future::select_all(waits).await.0
    }
}

impl Drop for EndSignals {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
        if ACTIVE_GUARDS.fetch_sub(1, Ordering::SeqCst) == 1 {
            between_runs().store(true, Ordering::SeqCst);
        }
        // A signal that came after the last wait still ends ostt.
        for (signal, pipe) in &self.pipes {
            if pipe.try_read(&mut [0]).is_ok_and(|read| read > 0) {
                crate::commands::transcribe::cleanup_active_temp_audio();
                let _ = signal_hook::low_level::emulate_default_handler(*signal);
            }
        }
    }
}

/// Ends ostt as `signal` would have, after running `cleanup`.
pub(crate) fn terminate_by_signal(signal: i32, cleanup: impl FnOnce()) -> ! {
    cleanup();
    let _ = signal_hook::low_level::emulate_default_handler(signal);
    // Only if the signal's usual action did not end ostt.
    std::process::exit(128 + signal);
}

/// Ends ostt as `signal` would have, after killing `group` and running
/// `cleanup`.
pub(crate) fn end_by(signal: i32, group: &mut ChildGroup, cleanup: impl FnOnce()) -> ! {
    tracing::warn!("Signal {signal} while a child process ran; stopping it");
    group.kill();
    terminate_by_signal(signal, cleanup)
}
