//! The supervisor's worker threads must carry a debug build's turn future.

use super::build_runtime;
use std::process::Command;

const CHILD_ENV: &str = "MUR_TEST_WORKER_STACK_CHILD";
const TEST_NAME: &str = "supervisor::boot::tests::workers_outgrow_the_default_thread_stack";
/// More than the 2 MiB default, less than what `build_runtime` asks for.
const STACK_TO_USE: usize = 4 * 1024 * 1024;

/// Recurses until the stack has really grown by `STACK_TO_USE` and returns how
/// far it got. Measured by address: a debug build copies locals, so a frame is
/// several times larger than what it declares.
#[inline(never)]
fn use_stack(base: usize) -> usize {
    let frame = [1u8; 1024];
    let used = base.abs_diff(std::hint::black_box(&frame).as_ptr() as usize);
    let reached = if used < STACK_TO_USE {
        use_stack(base)
    } else {
        used
    };
    // Read after the call, so the frame stays live and this is no tail call.
    std::hint::black_box(&frame);
    reached
}

/// Runs in a child process: an overflow aborts the whole process, and
/// `RUST_MIN_STACK` (which `.cargo/config.toml` sets for everything cargo
/// starts, and std reads only once) has to be absent, as it is for an agent
/// that is started directly.
#[test]
fn workers_outgrow_the_default_thread_stack() {
    if std::env::var_os(CHILD_ENV).is_some() {
        let rt = build_runtime().unwrap();
        let used = rt.block_on(async {
            tokio::spawn(async {
                let base = 0u8;
                use_stack(std::ptr::from_ref(&base) as usize)
            })
            .await
        });
        assert!(used.unwrap() >= STACK_TO_USE);
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST_NAME, "--nocapture"])
        .env(CHILD_ENV, "1")
        .env_remove("RUST_MIN_STACK")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "worker stack too small: {}\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}
