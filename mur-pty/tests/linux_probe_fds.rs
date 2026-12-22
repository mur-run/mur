//! Checking for released PTY numbers opens masters; none may outlive the check.
//! Alone in its file because it counts this process's fds, which a parallel
//! test in the same binary would disturb.
#![cfg(target_os = "linux")]

use mur_pty::{Allocator, DevPtmx};

fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

#[test]
fn checking_for_released_pairs_leaks_no_fds() {
    let mut alloc = DevPtmx::default();
    let free_below = alloc.open(24, 80).unwrap();
    let kept = alloc.open(24, 80).unwrap();
    // Free a number below the one in doubt, so the check has to hold a master
    // while it goes on, and keep the slave so every retry runs.
    drop(free_below);
    drop(kept.master);
    let mut handed_out = vec![kept.pts.clone()];

    let before = open_fds();
    for _ in 0..5 {
        // A fresh allocator each time, so none of the checks is skipped.
        DevPtmx::default().forget_closed(&mut handed_out);
    }
    assert_eq!(open_fds(), before, "the check left masters open");
    assert_eq!(handed_out, [kept.pts], "forgot a pair whose slave is held");
    drop(kept.slave);
}
