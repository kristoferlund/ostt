use std::any::Any;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    exit_quietly_when_stdout_is_closed();
    match ostt::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            // As Rust prints an error returned from main, with its causes.
            eprintln!("Error: {err:?}");
            if err.is::<ostt::process::ProcessingFailed>() {
                ExitCode::from(ostt::process::PROCESSING_FAILED_EXIT)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// Makes `ostt … | head` end quietly.
///
/// When the reader closes the pipe early, `println!` panics with "failed
/// printing to stdout: Broken pipe". The reader has all it wanted, so ostt
/// exits 0 without a panic message instead. Rust ignores SIGPIPE, and ostt
/// keeps it that way: the default action would also kill ostt when a daemon
/// client or an action's child process closes its end.
fn exit_quietly_when_stdout_is_closed() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if is_closed_stdout_panic(info.payload()) {
            std::process::exit(0);
        }
        default_hook(info);
    }));
}

/// Whether a panic is `print!`/`println!` failing on a closed stdout.
fn is_closed_stdout_panic(payload: &(dyn Any + Send)) -> bool {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied());
    // Built the way std formats the error, so it matches in any locale.
    let broken_pipe = std::io::Error::from_raw_os_error(libc::EPIPE).to_string();
    message.is_some_and(|message| {
        message.starts_with("failed printing to stdout") && message.ends_with(&broken_pipe)
    })
}

#[cfg(test)]
mod tests {
    use super::is_closed_stdout_panic;

    fn print_error(label: &str, errno: i32) -> String {
        let err = std::io::Error::from_raw_os_error(errno);
        format!("failed printing to {label}: {err}")
    }

    #[test]
    fn recognizes_only_a_broken_pipe_on_stdout() {
        assert!(is_closed_stdout_panic(&print_error("stdout", libc::EPIPE)));
        assert!(!is_closed_stdout_panic(&print_error("stderr", libc::EPIPE)));
        assert!(!is_closed_stdout_panic(&print_error(
            "stdout",
            libc::ENOSPC
        )));
        assert!(!is_closed_stdout_panic(&"index out of bounds"));
        assert!(!is_closed_stdout_panic(&42_u8));
    }
}
