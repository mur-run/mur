//! The production allocator: `/dev/ptmx` plus `TIOCGPTPEER`. Linux only.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::broker::Allocator;
use crate::pty::{self, PtyPair};

/// The kernel may release a number shortly after the last close returns, so a
/// client that closes a pair and reopens at once gets a moment.
const RELEASE_ATTEMPTS: u32 = 5;
const RELEASE_RETRY: Duration = Duration::from_millis(10);

/// Least time between two checks that may open many masters, and between two
/// checks of the same pairs. The client decides how often it asks, so without
/// this it could keep the broker checking non-stop. This spaces out checks
/// only; each request is still answered.
const RECHECK_INTERVAL: Duration = Duration::from_millis(100);

/// Most masters a check of *changed* pairs may hold when it comes sooner than
/// [`RECHECK_INTERVAL`]. New PTYs get the lowest free number, so this is
/// enough for a client that closes a terminal and opens another at once,
/// while one that does so in a loop cannot make each round expensive.
const QUICK_CHECK_OPENS: usize = 8;

/// Most masters the first check of a set of pairs may hold at once. PTYs are
/// shared with the whole host, so a check must not come close to using them up.
const FIRST_CHECK_OPENS: usize = 64;

/// Each recheck of the same pairs may hold twice as many, up to this. Without
/// growing, a pair opened while the host was busy could stay out of reach for
/// good once the numbers below it came free. An eighth of the kernel's default
/// `pty.max` (4096).
const MAX_CHECK_OPENS: usize = 512;

/// A check may hold at most one in this many of the PTYs the host has left, so
/// that on a busy host, or one with a small `pty.max`, other programs can still
/// open terminals meanwhile.
const FREE_SHARE: usize = 4;

/// `/dev/pts/N` existing proves a pair is live, but its absence does not prove
/// it closed: devpts removes the node when the *master* closes, while the
/// number stays allocated until the slave closes too. So a pair whose node is
/// gone is forgotten only once the kernel hands its number out again (see
/// `pty::released_numbers`).
///
/// Known limits, both of which over-count and so never exceed the limit:
/// - A number reused by another session stays counted until that session ends.
/// - A number with more free ones below it than a check may open (at most
///   [`MAX_CHECK_OPENS`], fewer when the host is short of PTYs) stays counted
///   until the host uses enough of those, which may be never.
///
/// Create it before confining the process: it opens the kernel's PTY counters,
/// which a sealed broker can read only through files it already holds.
#[derive(Debug)]
pub struct DevPtmx {
    /// When the last check that could open many masters ended, whatever it
    /// found.
    last_full: Option<Instant>,
    fruitless: Option<Fruitless>,
    counters: Option<HostCounters>,
}

impl Default for DevPtmx {
    fn default() -> Self {
        Self {
            last_full: None,
            fruitless: None,
            counters: HostCounters::open().ok(),
        }
    }
}

/// `/proc/sys/kernel/pty/*`, kept open and re-read for current values.
#[derive(Debug)]
struct HostCounters {
    max: File,
    reserve: File,
    nr: File,
}

impl HostCounters {
    fn open() -> io::Result<Self> {
        let open = |name| File::open(Path::new("/proc/sys/kernel/pty").join(name));
        Ok(Self {
            max: open("max")?,
            reserve: open("reserve")?,
            nr: open("nr")?,
        })
    }

    /// PTYs any program can still open. Leaves out `reserve`, which the kernel
    /// keeps for the host's own devpts mount and denies to containers.
    fn free(&self) -> Option<usize> {
        let taken = read_counter(&self.nr)?.saturating_add(read_counter(&self.reserve)?);
        Some(read_counter(&self.max)?.saturating_sub(taken))
    }
}

fn read_counter(file: &File) -> Option<usize> {
    let mut buf = [0u8; 32];
    let n = file.read_at(&mut buf, 0).ok()?;
    std::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

/// How many of the `planned` opens a check may make with `free` PTYs left on
/// the host. With `free` unknown it never grows past the first check.
fn within_host(planned: usize, free: Option<usize>) -> usize {
    planned.min(free.map_or(FIRST_CHECK_OPENS, |free| free / FREE_SHARE))
}

/// A check that released nothing.
#[derive(Debug, Clone, PartialEq)]
struct Fruitless {
    pairs: Vec<u32>,
    max_opens: usize,
}

impl DevPtmx {
    /// PTYs the host has left, or `None` if its counters cannot be read.
    pub fn host_free(&self) -> Option<usize> {
        self.counters.as_ref()?.free()
    }

    /// How to check `doubtful` now: how many times, and holding how many
    /// masters. `None` means not yet. A slave closing is invisible here, so
    /// unchanged pairs must still be rechecked, only less often.
    fn plan(&self, doubtful: &[u32], now: Instant) -> Option<(u32, usize)> {
        let full_is_due = self
            .last_full
            .is_none_or(|at| now.saturating_duration_since(at) >= RECHECK_INTERVAL);
        match &self.fruitless {
            Some(last) if last.pairs == doubtful => full_is_due.then(|| {
                let further = (last.max_opens * 2).clamp(FIRST_CHECK_OPENS, MAX_CHECK_OPENS);
                (1, further)
            }),
            _ if full_is_due => Some((RELEASE_ATTEMPTS, FIRST_CHECK_OPENS)),
            _ => Some((RELEASE_ATTEMPTS, QUICK_CHECK_OPENS)),
        }
    }

    /// The released ones among `doubtful`, if it is time to look. `probe`
    /// takes the pairs and how many masters it may hold.
    fn check(
        &mut self,
        doubtful: Vec<u32>,
        mut probe: impl FnMut(&[u32], usize) -> Vec<u32>,
    ) -> Vec<u32> {
        let Some((attempts, max_opens)) = self.plan(&doubtful, Instant::now()) else {
            return Vec::new();
        };
        let mut released = Vec::new();
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(RELEASE_RETRY);
            }
            // Asked every time: other programs open PTYs in between.
            let opens = within_host(max_opens, self.host_free());
            released = probe(&doubtful, opens);
            if !released.is_empty() {
                break;
            }
        }
        if max_opens > QUICK_CHECK_OPENS {
            self.last_full = Some(Instant::now());
        }
        self.fruitless = released.is_empty().then_some(Fruitless {
            pairs: doubtful,
            max_opens,
        });
        released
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
        let released = self.check(doubtful, pty::released_numbers);
        handed_out.retain(|pts| pts_number(pts).is_none_or(|n| !released.contains(&n)));
    }
}

fn pts_number(pts: &str) -> Option<u32> {
    pts.rsplit('/').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_leaves_most_free_ptys_to_the_host() {
        let plenty = MAX_CHECK_OPENS * FREE_SHARE;
        assert_eq!(within_host(MAX_CHECK_OPENS, Some(plenty)), MAX_CHECK_OPENS);
        assert_eq!(within_host(MAX_CHECK_OPENS, Some(40)), 40 / FREE_SHARE);
        assert_eq!(within_host(FIRST_CHECK_OPENS, Some(0)), 0);
        assert_eq!(within_host(MAX_CHECK_OPENS, None), FIRST_CHECK_OPENS);
    }

    #[test]
    fn host_counters_are_read_afresh() {
        let counters = HostCounters::open().unwrap();
        // Retried: other programs open and close PTYs too.
        let seen = (0..100).any(|_| {
            let before = read_counter(&counters.nr).unwrap();
            let _pair = pty::open_ptmx(24, 80).unwrap();
            read_counter(&counters.nr).unwrap() == before + 1
        });
        assert!(seen, "opening a PTY never showed in the count");
        assert!(counters.free().is_some());
    }

    fn after(last_full: Instant, pairs: &[u32], max_opens: usize) -> DevPtmx {
        DevPtmx {
            last_full: Some(last_full),
            fruitless: Some(Fruitless {
                pairs: pairs.to_vec(),
                max_opens,
            }),
            counters: None,
        }
    }

    #[test]
    fn unchanged_pairs_are_rechecked_later_and_further() {
        let at = Instant::now();
        let due = at + RECHECK_INTERVAL;
        let alloc = after(at, &[3, 4], FIRST_CHECK_OPENS);
        assert_eq!(alloc.plan(&[3, 4], at), None);
        assert_eq!(alloc.plan(&[3, 4], at + RECHECK_INTERVAL / 2), None);
        assert_eq!(alloc.plan(&[3, 4], due), Some((1, FIRST_CHECK_OPENS * 2)));
        assert_eq!(
            after(at, &[3, 4], MAX_CHECK_OPENS).plan(&[3, 4], due),
            Some((1, MAX_CHECK_OPENS))
        );
        assert_eq!(
            after(at, &[3, 4], QUICK_CHECK_OPENS).plan(&[3, 4], due),
            Some((1, FIRST_CHECK_OPENS))
        );
    }

    #[test]
    fn changed_pairs_are_checked_at_once_but_not_far() {
        let at = Instant::now();
        let alloc = after(at, &[3, 4], MAX_CHECK_OPENS);
        let full = Some((RELEASE_ATTEMPTS, FIRST_CHECK_OPENS));
        let quick = Some((RELEASE_ATTEMPTS, QUICK_CHECK_OPENS));
        assert_eq!(alloc.plan(&[3, 4, 5], at), quick);
        assert_eq!(alloc.plan(&[3, 4, 5], at + RECHECK_INTERVAL), full);
        assert_eq!(DevPtmx::default().plan(&[3], at), full);
    }

    /// A client at the limit that keeps closing and replacing one pair, with
    /// or without a refused request in between, must not get a check that
    /// opens many masters each time.
    #[test]
    fn releasing_a_pair_does_not_allow_another_full_check() {
        for refused_in_between in [false, true] {
            // Without counters a full check always asks for more than a quick
            // one, however few PTYs this host has left.
            let mut alloc = DevPtmx {
                last_full: None,
                fruitless: None,
                counters: None,
            };
            let mut full_checks = 0;
            let started = Instant::now();
            for _ in 0..20 {
                let mut probe = |pairs: &[u32], max_opens: usize| -> Vec<u32> {
                    full_checks += u32::from(max_opens > QUICK_CHECK_OPENS);
                    pairs.iter().copied().filter(|n| *n == 1).collect()
                };
                if refused_in_between {
                    assert!(alloc.check(vec![70, 71], &mut probe).is_empty());
                }
                assert_eq!(alloc.check(vec![70, 71, 1], &mut probe), [1]);
            }
            let intervals = started.elapsed().as_millis() / RECHECK_INTERVAL.as_millis();
            // A due check may repeat itself; the next is an interval away.
            let allowed = u128::from(RELEASE_ATTEMPTS) * (1 + intervals);
            assert!(
                u128::from(full_checks) <= allowed,
                "{full_checks} full checks in {intervals} intervals"
            );
        }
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
        let first = alloc.last_full.expect("no check was made");
        while first.elapsed() < RECHECK_INTERVAL / 2 {
            alloc.forget_closed(&mut handed_out);
            // A stalled machine may legitimately pass the interval.
            assert!(alloc.last_full == Some(first) || first.elapsed() >= RECHECK_INTERVAL);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(handed_out.len(), 1, "forgot a pair whose slave is held");
        drop(slave);
    }

    #[test]
    fn a_check_opens_no_more_than_its_cap() {
        for cap in [0u32, 3] {
            let mut opened = 0;
            let released = pty::released_numbers_from(&[0, 90], cap as usize, || {
                opened += 1;
                Some(((), opened - 1))
            });
            assert_eq!(opened, cap);
            assert_eq!(released.len(), usize::from(cap > 0));
        }
    }

    #[test]
    fn a_failed_open_keeps_what_was_found_and_reports_nothing_else() {
        let mut free = [((), 1), ((), 2)].into_iter();
        let released = pty::released_numbers_from(&[1, 90], FIRST_CHECK_OPENS, || free.next());
        assert_eq!(released, [1]);
    }

    /// The host was busy when the pair was opened and has calmed down since:
    /// more free numbers lie below it than the first check may open.
    #[test]
    fn a_closed_pair_far_above_the_free_numbers_is_still_forgotten() {
        // Masters only: enough to hold the numbers, with half the fds.
        let busy: Vec<_> = (0..FIRST_CHECK_OPENS + 32)
            .map(|_| pty::open_ptmx(24, 80).unwrap())
            .map(|p| (p.master, p.pts))
            .collect();
        let highest = busy.iter().max_by_key(|(_, pts)| pts_number(pts)).unwrap();
        let mut handed_out = vec![highest.1.clone()];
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
