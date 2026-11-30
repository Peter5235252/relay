//! Quiet exit when a command-line program's stdout or stderr is closed.
//!
//! Rust ignores `SIGPIPE`, so `println!` panics with "failed printing to
//! stdout: Broken pipe" when the reader of a pipe goes away (`prog | head`).
//! Resetting the signal needs `unsafe`, which the workspace forbids, so
//! binaries call [`install_quiet_exit`] first thing in `main` instead. It
//! installs a panic hook that recognises that one std panic and exits with
//! the status a `SIGPIPE`-killed process would have; every other panic goes
//! to the previously installed hook unchanged.
//!
//! A panic hook runs before the panic strategy applies, so this works for
//! both unwinding and `panic = "abort"` builds: the process is gone before
//! an abort would happen.
//!
//! Hook ordering matters. Hooks installed later wrap this one, so code that
//! must run first (restoring a raw-mode terminal) installs its hook after
//! this call and then delegates to the previous hook, which exits.

use std::panic::PanicHookInfo;

/// Exit status after a closed output pipe: `128 + SIGPIPE` on Unix, the
/// status a shell reports for a process killed by `SIGPIPE`.
#[cfg(unix)]
pub const BROKEN_PIPE_EXIT_CODE: i32 = 141;

/// Windows has no `SIGPIPE`; output did not complete, so report failure.
#[cfg(not(unix))]
pub const BROKEN_PIPE_EXIT_CODE: i32 = 1;

/// Process exit status for an I/O error that means the output pipe is closed,
/// for code that gets the error back as a `Result` (clap's `Error::print`)
/// instead of panicking.
pub fn broken_pipe_status(error: &std::io::Error) -> Option<u8> {
    (error.kind() == std::io::ErrorKind::BrokenPipe).then_some(BROKEN_PIPE_EXIT_CODE as u8)
}

/// Is `message` the panic std raises when printing to a closed stdout or
/// stderr? Matches the Unix text and the Windows error codes (the Windows
/// text is localized): `EPIPE` 32, `ERROR_BROKEN_PIPE` 109 and
/// `ERROR_NO_DATA` 232 ("The pipe is being closed").
pub fn is_broken_pipe_panic(message: &str) -> bool {
    let Some(rest) = message
        .strip_prefix("failed printing to stdout: ")
        .or_else(|| message.strip_prefix("failed printing to stderr: "))
    else {
        return false;
    };
    rest.contains("Broken pipe")
        || ["(os error 32)", "(os error 109)", "(os error 232)"]
            .iter()
            .any(|code| rest.contains(code))
}

fn payload_message<'a>(info: &'a PanicHookInfo<'_>) -> Option<&'a str> {
    let payload = info.payload();
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
}

/// Make a closed stdout/stderr end the process quietly. Call once, first in
/// `main`, before any other panic hook is installed.
pub fn install_quiet_exit() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if payload_message(info).is_some_and(is_broken_pipe_panic) {
            std::process::exit(BROKEN_PIPE_EXIT_CODE);
        }
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_std_broken_pipe_panics() {
        assert!(is_broken_pipe_panic(
            "failed printing to stdout: Broken pipe (os error 32)"
        ));
        assert!(is_broken_pipe_panic(
            "failed printing to stderr: Broken pipe (os error 32)"
        ));
        assert!(is_broken_pipe_panic(
            "failed printing to stdout: Die Pipe wird gerade geschlossen. (os error 232)"
        ));
    }

    #[test]
    fn ignores_other_panics() {
        assert!(!is_broken_pipe_panic(
            "called `Option::unwrap()` on a `None` value"
        ));
        assert!(!is_broken_pipe_panic(
            "failed printing to stdout: No space left on device (os error 28)"
        ));
        assert!(!is_broken_pipe_panic("Broken pipe (os error 32)"));
        assert!(!is_broken_pipe_panic(""));
    }
}
