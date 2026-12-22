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
/// this it could keep the broker checking non-stop.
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

/// `/dev/pts/N` existing proves a pair is live, but its absence does not prove
/// it closed: devpts removes the node when the *master* closes, while the
/// number stays allocated until the slave closes too. So a pair whose node is
/// gone is forgotten only once the kernel hands its number out again (see
/// `pty::released_numbers`).
///
/// Known limits, all of which over-count and so never exceed the limit:
/// - A number reused by another session stays counted until that session ends.
/// - A number with [`MAX_CHECK_OPENS`] or more free ones below it stays
///   counted until the host uses enough of those, which may be never.
/// - On a host short of PTYs a check stops earlier still.
///
/// Create it before sandboxing the process: it opens the kernel's PTY
/// counters, which the broker's sandbox denies.
#[derive(Debug)]
pub struct DevPtmx {
    host: Option<HostPtys>,
    /// When the last check that could open many masters ended, whatever it
    /// found.
    last_full: Option<Instant>,
    fruitless: Option<Fruitless>,
}

/// A check that released nothing.
#[derive(Debug, Clone, PartialEq)]
struct Fruitless {
    pairs: Vec<u32>,
    max_opens: usize,
}

impl Default for DevPtmx {
    fn default() -> Self {
        Self {
            host: HostPtys::open().ok(),
            last_full: None,
            fruitless: None,
        }
    }
}

impl DevPtmx {
    /// PTYs the host can still allocate, or `None` if it does not say.
    pub fn spare_ptys(&self) -> Option<usize> {
        self.host.as_ref()?.spare().ok()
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
            released = probe(&doubtful, max_opens);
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
        let spare = self.spare_ptys();
        let released = self.check(doubtful, |pairs, max_opens| {
            pty::released_numbers(pairs, within_spare(max_opens, spare))
        });
        handed_out.retain(|pts| pts_number(pts).is_none_or(|n| !released.contains(&n)));
    }
}

/// `max_opens`, but at most half of what the host has left, so programs that
/// open a terminal during the check still can. A host that does not say what
/// it has left gets no more than a first check.
fn within_spare(max_opens: usize, spare: Option<usize>) -> usize {
    max_opens.min(spare.map_or(FIRST_CHECK_OPENS, |n| n.div_ceil(2)))
}

/// The kernel's PTY counters. Kept open because the broker's sandbox denies
/// opening them later, while files already open stay readable.
///
/// Does not see a `max=` option on the devpts mount.
#[derive(Debug)]
struct HostPtys {
    max: File,
    reserve: File,
    in_use: File,
}

impl HostPtys {
    fn open() -> io::Result<Self> {
        let open = |name| File::open(Path::new("/proc/sys/kernel/pty").join(name));
        Ok(Self {
            max: open("max")?,
            reserve: open("reserve")?,
            in_use: open("nr")?,
        })
    }

    /// Leaves out the kernel's reserve, which only the initial devpts mount
    /// may use: a process cannot tell which kind of mount it is on.
    fn spare(&self) -> io::Result<usize> {
        let max = read_count(&self.max)?;
        Ok(max
            .saturating_sub(read_count(&self.reserve)?)
            .saturating_sub(read_count(&self.in_use)?))
    }
}

fn read_count(file: &File) -> io::Result<usize> {
    let mut buf = [0u8; 32];
    let len = file.read_at(&mut buf, 0)?;
    std::str::from_utf8(&buf[..len])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "not a count"))
}

fn pts_number(pts: &str) -> Option<u32> {
    pts.rsplit('/').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(last_full: Instant, pairs: &[u32], max_opens: usize) -> DevPtmx {
        DevPtmx {
            host: None,
            last_full: Some(last_full),
            fruitless: Some(Fruitless {
                pairs: pairs.to_vec(),
                max_opens,
            }),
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
            let mut alloc = DevPtmx::default();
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

    #[test]
    fn a_check_leaves_the_host_half_of_its_spare_ptys() {
        assert_eq!(within_spare(512, Some(3000)), 512);
        assert_eq!(within_spare(512, Some(100)), 50);
        assert_eq!(within_spare(8, Some(1)), 1);
        assert_eq!(within_spare(8, Some(0)), 0);
        assert_eq!(within_spare(512, None), FIRST_CHECK_OPENS);
        assert_eq!(within_spare(8, None), 8);
    }

    #[test]
    fn the_spare_pty_count_can_be_read_repeatedly() {
        let alloc = DevPtmx::default();
        assert!(alloc.spare_ptys().is_some());
        assert!(alloc.spare_ptys().is_some());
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
