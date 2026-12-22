//! The production allocator: `/dev/ptmx` plus `TIOCGPTPEER`. Linux only.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::broker::Allocator;
use crate::pty::{self, PtyPair};

/// The kernel may release a number shortly after the last close returns, so a
/// client that closes a pair and reopens at once gets a moment.
const RELEASE_ATTEMPTS: u32 = 5;
const RELEASE_RETRY: Duration = Duration::from_millis(10);

/// After a check that released nothing, wait this long before checking the
/// same pairs again. The client decides how often it asks, so without this it
/// could keep the broker checking non-stop.
const RECHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Most masters one check may hold at once. PTYs are shared with the whole
/// host, so a check must never come close to using them up.
const MAX_CHECK_OPENS: usize = 64;

/// `/dev/pts/N` existing proves a pair is live, but its absence does not prove
/// it closed: devpts removes the node when the *master* closes, while the
/// number stays allocated until the slave closes too. So a pair whose node is
/// gone is forgotten only once the kernel hands its number out again (see
/// `pty::released_numbers`).
///
/// Known limits, both of which over-count and so never exceed the limit:
/// - A number reused by another session stays counted until that session ends.
/// - A number with [`MAX_CHECK_OPENS`] or more free ones below it stays
///   counted until a later check can reach it.
#[derive(Debug, Default)]
pub struct DevPtmx {
    /// The pairs the last check could not release, and when it finished.
    fruitless: Option<(Vec<u32>, Instant)>,
}

impl DevPtmx {
    /// How many times to check `doubtful` now. A slave closing is invisible
    /// here, so unchanged pairs must still be rechecked, only less often.
    fn attempts(&self, doubtful: &[u32], now: Instant) -> u32 {
        match &self.fruitless {
            Some((pairs, at)) if pairs == doubtful => {
                u32::from(now.saturating_duration_since(*at) >= RECHECK_INTERVAL)
            }
            _ => RELEASE_ATTEMPTS,
        }
    }
}

impl Allocator for DevPtmx {
    fn open(&mut self, rows: u16, cols: u16) -> io::Result<PtyPair> {
        pty::open_ptmx(rows, cols)
    }

    fn forget_closed(&mut self, handed_out: &mut Vec<String>) {
        let doubtful: Vec<u32> = handed_out
            .iter()
            .filter(|pts| !Path::new(pts).exists())
            .filter_map(|pts| pts_number(pts))
            .collect();
        if doubtful.is_empty() {
            return;
        }
        let attempts = self.attempts(&doubtful, Instant::now());
        if attempts == 0 {
            return;
        }
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(RELEASE_RETRY);
            }
            let released = pty::released_numbers(&doubtful, MAX_CHECK_OPENS);
            if !released.is_empty() {
                handed_out.retain(|pts| pts_number(pts).is_none_or(|n| !released.contains(&n)));
                self.fruitless = None;
                return;
            }
        }
        self.fruitless = Some((doubtful, Instant::now()));
    }
}

fn pts_number(pts: &str) -> Option<u32> {
    pts.rsplit('/').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_pairs_are_rechecked_only_after_the_interval() {
        let at = Instant::now();
        let alloc = DevPtmx {
            fruitless: Some((vec![3, 4], at)),
        };
        assert_eq!(alloc.attempts(&[3, 4], at), 0);
        assert_eq!(alloc.attempts(&[3, 4], at + RECHECK_INTERVAL / 2), 0);
        assert_eq!(alloc.attempts(&[3, 4], at + RECHECK_INTERVAL), 1);
        assert_eq!(alloc.attempts(&[3, 4, 5], at), RELEASE_ATTEMPTS);
        assert_eq!(DevPtmx::default().attempts(&[3], at), RELEASE_ATTEMPTS);
    }

    /// A client holding slaves with their masters closed is refused every
    /// time; the refusals must not each cost a full round of checks.
    #[test]
    fn repeated_refusals_do_not_repeat_the_check() {
        let mut alloc = DevPtmx::default();
        let PtyPair { master, slave, pts } = alloc.open(24, 80).unwrap();
        drop(master);
        let mut handed_out = vec![pts];
        alloc.forget_closed(&mut handed_out);
        let first = alloc.fruitless.clone().expect("nothing was released").1;
        while first.elapsed() < RECHECK_INTERVAL / 2 {
            alloc.forget_closed(&mut handed_out);
            let last = alloc.fruitless.clone().unwrap().1;
            // A stalled machine may legitimately pass the interval.
            assert!(last == first || first.elapsed() >= RECHECK_INTERVAL);
        }
        assert_eq!(handed_out.len(), 1, "forgot a pair whose slave is held");
        drop(slave);
    }

    #[test]
    fn a_check_opens_no_more_than_its_cap() {
        let pairs: Vec<_> = (0..8).map(|_| pty::open_ptmx(24, 80).unwrap()).collect();
        let highest = pairs.iter().filter_map(|p| pts_number(&p.pts)).max();
        let highest = highest.unwrap();
        drop(pairs);
        // Seven lower numbers are free, so one open cannot reach the highest.
        assert!(pty::released_numbers(&[highest], 1).is_empty());
        assert!(pty::released_numbers(&[highest], 0).is_empty());
        // Retried: a parallel test may briefly own the freed number.
        let reached = (0..100).any(|_| {
            std::thread::sleep(RELEASE_RETRY);
            pty::released_numbers(&[highest], MAX_CHECK_OPENS) == [highest]
        });
        assert!(reached, "{highest} not reported after both ends closed");
    }
}
