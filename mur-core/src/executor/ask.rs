//! Asking a person to approve a step on the terminal. Shared by the DAG and
//! the pipeline executor, so one lock covers every question of a run.

use std::io::{BufRead, Write};
use std::sync::{Mutex, PoisonError};

/// Steps and pipeline branches run at the same time. Held from the question to
/// its answer, so a `y` cannot approve a different step than the one on screen.
static ASKING: Mutex<()> = Mutex::new(());

/// Ask `prompt` on the terminal, one question at a time. What was typed before
/// the question appeared does not answer it.
pub(super) async fn ask_on_terminal(prompt: String) -> bool {
    off_the_runtime(move || {
        let _one_at_a_time = ASKING.lock().unwrap_or_else(PoisonError::into_inner);
        let stdin = std::io::stdin();
        if let Err(e) = discard_typed_ahead(&stdin) {
            eprintln!("  Cannot clear earlier terminal input, so not asking: {e}");
            return false;
        }
        ask(&prompt, &mut stdin.lock(), &mut std::io::stderr())
    })
    .await
}

/// Run a blocking question away from the async workers: waiting for a person
/// must not hold up the other steps or their timeouts. A panic is not a yes.
async fn off_the_runtime(question: impl FnOnce() -> bool + Send + 'static) -> bool {
    tokio::task::spawn_blocking(question).await.unwrap_or(false)
}

/// Drop input the terminal holds but nobody has read, such as the second line
/// of a pasted `y\ny\n`.
#[cfg(unix)]
fn discard_typed_ahead(terminal: &impl std::os::fd::AsFd) -> std::io::Result<()> {
    rustix::termios::tcflush(terminal, rustix::termios::QueueSelector::IFlush)?;
    Ok(())
}

/// As on Unix. A terminal that is not a Windows console (an MSYS or Cygwin
/// pipe) has no input buffer to clear, so there typed-ahead input still counts.
#[cfg(windows)]
fn discard_typed_ahead(terminal: &impl std::os::windows::io::AsRawHandle) -> std::io::Result<()> {
    use windows_sys::Win32::System::Console::{FlushConsoleInputBuffer, GetConsoleMode};
    let handle = terminal.as_raw_handle();
    let mut mode = 0;
    // SAFETY: `handle` is the live stdin handle, and `mode` outlives the call.
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        return Ok(());
    }
    // SAFETY: as above; the call only reads the handle.
    if unsafe { FlushConsoleInputBuffer(handle) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Only a typed yes approves. Enter, end of input and a failed read do not,
/// and neither does a prompt that could not be shown.
fn ask(prompt: &str, input: &mut impl BufRead, out: &mut impl Write) -> bool {
    if write!(out, "{prompt}").and_then(|()| out.flush()).is_err() {
        return false;
    }
    let mut line = String::new();
    input.read_line(&mut line).is_ok()
        && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn approval_needs_a_typed_yes() {
        let answer = |typed: &str| ask("Run it? ", &mut typed.as_bytes(), &mut Vec::new());
        for yes in ["y\n", "Y\n", " yes \n"] {
            assert!(answer(yes), "{yes:?}");
        }
        for no in ["\n", "", "n\n", "sure\n"] {
            assert!(!answer(no), "{no:?}");
        }
        // Input that cannot be read as text is not a yes either.
        assert!(!ask("Run it? ", &mut &b"\xff\n"[..], &mut Vec::new()));
    }

    /// One worker thread: the answer can only arrive if the question left it
    /// free to run the other task.
    #[tokio::test(flavor = "current_thread")]
    async fn approval_wait_does_not_block_other_steps() {
        let (tx, rx) = std::sync::mpsc::channel();
        let question =
            off_the_runtime(move || rx.recv_timeout(Duration::from_secs(10)).unwrap_or(false));
        let other_step = async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = tx.send(true);
        };
        let (answered, ()) = tokio::join!(question, other_step);
        assert!(answered, "the other step never ran while waiting");
    }

    #[tokio::test]
    async fn approval_panic_is_not_a_yes() {
        assert!(!off_the_runtime(|| panic!("terminal went away")).await);
    }

    #[cfg(unix)]
    #[test]
    fn approval_ignores_what_was_typed_before_the_question() {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use std::fs::File;
        use std::io::BufReader;

        let pty = match mur_pty::open_local(24, 80) {
            Ok(pty) => pty,
            // An agent sandbox may refuse a terminal; CI must not.
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && std::env::var_os("CI").is_none() =>
            {
                eprintln!("SKIPPED: no terminal allowed here: {e}");
                return;
            }
            Err(e) => panic!("openpty: {e}"),
        };
        let (mut keyboard, terminal) = (File::from(pty.master), File::from(pty.slave));
        // Linux delivers pty input asynchronously: wait until it has arrived.
        let arrived = |terminal: &File| {
            let limit = Timespec {
                tv_sec: 10,
                tv_nsec: 0,
            };
            let mut fds = [PollFd::new(terminal, PollFlags::IN)];
            assert_eq!(poll(&mut fds, Some(&limit)).unwrap(), 1, "no input arrived");
        };

        keyboard.write_all(b"y\n").unwrap();
        arrived(&terminal);
        discard_typed_ahead(&terminal).unwrap();
        keyboard.write_all(b"n\n").unwrap();
        arrived(&terminal);
        let mut input = BufReader::new(&terminal);
        assert!(!ask("Run it? ", &mut input, &mut Vec::new()));

        // An answer typed after the question still counts.
        keyboard.write_all(b"y\n").unwrap();
        arrived(&terminal);
        assert!(ask("Run it? ", &mut input, &mut Vec::new()));
    }
}
