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

/// Most masters the first check of a set of pairs may hold at once. PTYs are
/// shared with the whole host, so a check must not come close to using them up.
const FIRST_CHECK_OPENS: usize = 64;

/// Each recheck of the same pairs may hold twice as many, up to this. Without
/// growing, a pair opened while the host was busy could stay out of reach for
/// good once the numbers below it came free. An eighth of the kernel's default
/// `pty.max` (4096).
const MAX_CHECK_OPENS: usize = 512;

/// `/dev/pts/N` existing proves a pair is live, but its absence does not prove
/// it closed: devpts removes the node when the *master* closes, while the
/// number stays allocated until the slave closes too. So a pair whose node is
/// gone is forgotten only once the kernel hands its number out again (see
/// `pty::released_numbers`).
///
/// Known limits, both of which over-count and so never exceed the limit:
/// - A number reused by another session stays counted until that session ends.
/// - A number with [`MAX_CHECK_OPENS`] or more free ones below it stays
///   counted until the host uses enough of those, which may be never.
#[derive(Debug, Default)]
pub struct DevPtmx {
    fruitless: Option<Fruitless>,
}

/// A check that released nothing.
#[derive(Debug, Clone, PartialEq)]
struct Fruitless {
    pairs: Vec<u32>,
    finished: Instant,
    max_opens: usize,
}

impl DevPtmx {
    /// How to check `doubtful` now: how many times, and holding how many
    /// masters. `None` means not yet. A slave closing is invisible here, so
    /// unchanged pairs must still be rechecked, only less often.
    fn plan(&self, doubtful: &[u32], now: Instant) -> Option<(u32, usize)> {
        match &self.fruitless {
            Some(last) if last.pairs == doubtful => (now.saturating_duration_since(last.finished)
                >= RECHECK_INTERVAL)
                .then(|| (1, (last.max_opens * 2).min(MAX_CHECK_OPENS))),
            _ => Some((RELEASE_ATTEMPTS, FIRST_CHECK_OPENS)),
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
        let Some((attempts, max_opens)) = self.plan(&doubtful, Instant::now()) else {
            return;
        };
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(RELEASE_RETRY);
            }
            let released = pty::released_numbers(&doubtful, max_opens);
            if !released.is_empty() {
                handed_out.retain(|pts| pts_number(pts).is_none_or(|n| !released.contains(&n)));
                self.fruitless = None;
                return;
            }
        }
        self.fruitless = Some(Fruitless {
            pairs: doubtful,
            finished: Instant::now(),
            max_opens,
        });
    }
}

fn pts_number(pts: &str) -> Option<u32> {
    pts.rsplit('/').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_pairs_are_rechecked_later_and_further() {
        let at = Instant::now();
        let after = |max_opens| DevPtmx {
            fruitless: Some(Fruitless {
                pairs: vec![3, 4],
                finished: at,
                max_opens,
            }),
        };
        let first = Some((RELEASE_ATTEMPTS, FIRST_CHECK_OPENS));
        let alloc = after(FIRST_CHECK_OPENS);
        assert_eq!(alloc.plan(&[3, 4], at), None);
        assert_eq!(alloc.plan(&[3, 4], at + RECHECK_INTERVAL / 2), None);
        let due = at + RECHECK_INTERVAL;
        assert_eq!(alloc.plan(&[3, 4], due), Some((1, FIRST_CHECK_OPENS * 2)));
        assert_eq!(
            after(MAX_CHECK_OPENS).plan(&[3, 4], due),
            Some((1, MAX_CHECK_OPENS))
        );
        assert_eq!(alloc.plan(&[3, 4, 5], at), first);
        assert_eq!(DevPtmx::default().plan(&[3], at), first);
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
        let first = alloc.fruitless.clone().expect("a held slave was released");
        while first.finished.elapsed() < RECHECK_INTERVAL / 2 {
            alloc.forget_closed(&mut handed_out);
            // A stalled machine may legitimately pass the interval.
            assert!(
                alloc.fruitless.as_ref() == Some(&first)
                    || first.finished.elapsed() >= RECHECK_INTERVAL
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(handed_out.len(), 1, "forgot a pair whose slave is held");
        drop(slave);
    }

    #[test]
    fn a_check_opens_no_more_than_its_cap() {
        // Every number a small host hands out is asked about, so each open
        // reports one: the count is the number of opens.
        let all: Vec<u32> = (0..4096).collect();
        assert_eq!(pty::released_numbers(&all, 0).len(), 0);
        assert_eq!(pty::released_numbers(&all, 3).len(), 3);
    }

    /// The host was busy when the pair was opened and has calmed down since:
    /// more free numbers lie below it than the first check may open.
    #[test]
    fn a_closed_pair_far_above_the_free_numbers_is_still_forgotten() {
        let busy: Vec<_> = (0..FIRST_CHECK_OPENS + 32)
            .map(|_| pty::open_ptmx(24, 80).unwrap())
            .collect();
        let highest = busy.iter().max_by_key(|p| pts_number(&p.pts)).unwrap();
        let mut handed_out = vec![highest.pts.clone()];
        drop(busy);
        let mut alloc = DevPtmx::default();
        // Retried: rechecks are spaced out, and a parallel test may briefly
        // own the freed number.
        let gone = (0..300).any(|_| {
            std::thread::sleep(RELEASE_RETRY);
            alloc.forget_closed(&mut handed_out);
            handed_out.is_empty()
        });
        assert!(gone, "{handed_out:?} still counted after both ends closed");
    }
}
