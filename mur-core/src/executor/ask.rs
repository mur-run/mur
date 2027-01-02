//! Asking a person to approve a step on the terminal. Shared by the DAG and
//! the pipeline executor, so one lock covers every question of a run.

use std::io::{BufRead, IsTerminal, Write};
use tokio::sync::Mutex;

/// Steps and pipeline branches run at the same time. Held from the question to
/// its answer, so a `y` cannot approve a different step than the one on screen.
static ASKING: Mutex<()> = Mutex::const_new(());

/// Ask `prompt` on the terminal, one question at a time. What was typed before
/// the question appeared does not answer it.
///
/// Dropping the future while it waits its turn means the question is never
/// shown. Once shown, the question keeps the terminal until it is answered,
/// and that answer goes nowhere.
pub(super) async fn ask_on_terminal(prompt: String) -> bool {
    let one_at_a_time = ASKING.lock().await;
    off_the_runtime(move || {
        let _one_at_a_time = one_at_a_time;
        let mut out = std::io::stderr();
        if !out.is_terminal() {
            eprintln!("  Cannot show the approval question: stderr is not a terminal");
            return false;
        }
        ask(&prompt, &mut out, || fresh_input(&std::io::stdin()))
    })
    .await
}

/// Run a blocking question on its own thread: waiting for a person must not
/// hold up the other steps or their timeouts. Not `spawn_blocking`, because
/// the runtime would wait at shutdown for an answer nobody needs any more.
/// A panic is not a yes.
async fn off_the_runtime(question: impl FnOnce() -> bool + Send + 'static) -> bool {
    let (answer, answered) = tokio::sync::oneshot::channel();
    let asking = std::thread::Builder::new()
        .name("approval".into())
        .spawn(move || answer_if_wanted(answer, question));
    asking.is_ok() && answered.await.unwrap_or(false)
}

/// The step may be cancelled before its question thread gets to run. Then
/// there is nothing left to ask.
fn answer_if_wanted(answer: tokio::sync::oneshot::Sender<bool>, question: impl FnOnce() -> bool) {
    if !answer.is_closed() {
        let _ = answer.send(question());
    }
}

/// Terminal input from now on. Drops what the terminal holds but nobody has
/// read, such as the second line of a pasted `y\ny\n`. Does not read through
/// `std::io::stdin()`, whose buffer may hold earlier input too.
#[cfg(unix)]
fn fresh_input(
    terminal: &impl std::os::fd::AsFd,
) -> std::io::Result<std::io::BufReader<std::fs::File>> {
    let own = std::fs::File::from(terminal.as_fd().try_clone_to_owned()?);
    rustix::termios::tcflush(&own, rustix::termios::QueueSelector::IFlush)?;
    Ok(std::io::BufReader::new(own))
}

/// As on Unix, but through `std::io::stdin()`, which reads a console one line
/// at a time. The caller checked that stdin is a terminal, so one without a
/// console mode is an MSYS or Cygwin pipe. That has no input buffer to clear,
/// so there typed-ahead input still counts.
#[cfg(windows)]
fn fresh_input(terminal: &std::io::Stdin) -> std::io::Result<std::io::StdinLock<'static>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{FlushConsoleInputBuffer, GetConsoleMode};
    let handle = terminal.as_raw_handle();
    let mut mode = 0;
    // SAFETY: `handle` is the live stdin handle, and `mode` outlives the call.
    let is_console = unsafe { GetConsoleMode(handle, &mut mode) } != 0;
    // SAFETY: as above; the call only reads the handle.
    if is_console && unsafe { FlushConsoleInputBuffer(handle) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(terminal.lock())
}

/// Only a typed yes approves. Enter, end of input and a failed read do not,
/// and neither does a prompt that could not be shown. `input` is opened after
/// the prompt is out, so that it can drop what came before.
fn ask<R: BufRead>(
    prompt: &str,
    out: &mut impl Write,
    input: impl FnOnce() -> std::io::Result<R>,
) -> bool {
    if write!(out, "{prompt}").and_then(|()| out.flush()).is_err() {
        return false;
    }
    let mut line = String::new();
    match input().and_then(|mut input| input.read_line(&mut line)) {
        // Without its newline the line is not finished: end of input, or a
        // terminal whose reads time out.
        Ok(_) => {
            line.ends_with('\n') && matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        }
        Err(e) => {
            eprintln!("  Cannot read an answer from the terminal: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn approval_needs_a_typed_yes() {
        let answer = |typed: &[u8]| ask("Run it? ", &mut Vec::new(), || Ok(typed));
        for yes in ["y\n", "Y\n", " yes \n"] {
            assert!(answer(yes.as_bytes()), "{yes:?}");
        }
        for no in ["\n", "", "n\n", "sure\n", "y", "yes"] {
            assert!(!answer(no.as_bytes()), "{no:?}");
        }
        // Input that cannot be read as text is not a yes either.
        assert!(!answer(b"\xff\n"));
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

    #[test]
    fn approval_left_open_does_not_hold_up_shutdown() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_unanswered, rx) = std::sync::mpsc::channel::<bool>();
        let (shown, is_shown) = std::sync::mpsc::channel();
        runtime.spawn(off_the_runtime(move || {
            shown.send(()).unwrap();
            rx.recv_timeout(Duration::from_secs(20)).unwrap_or(false)
        }));
        is_shown.recv_timeout(Duration::from_secs(10)).unwrap();
        let start = Instant::now();
        drop(runtime);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn approval_cancelled_before_it_shows_is_not_asked() {
        let (answer, step) = tokio::sync::oneshot::channel();
        drop(step);
        answer_if_wanted(answer, || panic!("asked for a cancelled step"));
    }

    #[tokio::test]
    async fn approval_panic_is_not_a_yes() {
        assert!(!off_the_runtime(|| panic!("terminal went away")).await);
    }

    /// A screen on which the person types `y` just before the question shows.
    #[cfg(unix)]
    struct TypedTooEarly<'a> {
        keyboard: &'a std::fs::File,
        terminal: &'a std::fs::File,
        shown: std::sync::mpsc::Sender<()>,
    }

    #[cfg(unix)]
    impl Write for TypedTooEarly<'_> {
        fn write(&mut self, shown: &[u8]) -> std::io::Result<usize> {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            self.keyboard.write_all(b"y\n")?;
            // Linux delivers pty input asynchronously: wait until it arrived.
            let limit = Timespec {
                tv_sec: 10,
                tv_nsec: 0,
            };
            let mut fds = [PollFd::new(self.terminal, PollFlags::IN)];
            assert_eq!(poll(&mut fds, Some(&limit))?, 1, "no input arrived");
            Ok(shown.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let _ = self.shown.send(());
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn approval_ignores_what_was_typed_before_the_question() {
        use std::fs::File;
        use std::sync::mpsc::{RecvTimeoutError, channel};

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
        let (keyboard, terminal) = (File::from(pty.master), File::from(pty.slave));
        for (typed, approves) in [("n\n", false), ("y\n", true)] {
            let (done, is_done) = channel::<()>();
            let (shown, is_shown) = channel();
            let answered = std::thread::scope(|s| {
                let mut hand = &keyboard;
                // Type the answer until it is taken: one that lands before the
                // question is open is dropped, like the early `y`.
                s.spawn(move || {
                    let _ = is_shown.recv();
                    while is_done.recv_timeout(Duration::from_millis(200))
                        == Err(RecvTimeoutError::Timeout)
                    {
                        hand.write_all(typed.as_bytes()).unwrap();
                    }
                });
                let mut screen = TypedTooEarly {
                    keyboard: &keyboard,
                    terminal: &terminal,
                    shown,
                };
                let answered = ask("Run it? ", &mut screen, || fresh_input(&terminal));
                drop(done);
                answered
            });
            assert_eq!(answered, approves, "typed {typed:?}");
        }
    }
}
