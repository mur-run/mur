//! Static baseline (spec §10.3): which held calls a path-only rule would
//! release, set against what the shadow model would have released and what
//! the human answered. Pure counting; the CLI reads the log and renders it.

use serde::Serialize;

/// Directory names a path-only rule treats as disposable build output.
/// `target` and `node_modules` are absent on purpose: they are
/// `mur_track::turn::SKIP_DIRS`, so a call under them is never eligible.
pub const DISPOSABLE_PATH_DEFAULTS: &[&str] = &[
    "build",
    "dist",
    "out",
    "coverage",
    ".cache",
    "__pycache__",
    ".pytest_cache",
    ".next",
    ".turbo",
];

/// Percentiles reported for eligible-call sizes (spec §6 cap input).
pub const SIZE_PERCENTILES: &[u8] = &[50, 90, 99];

/// True when every path has a disposable component. An empty list is
/// `false`: a rule with nothing to point at releases nothing.
pub fn rule_releases(paths: &[String], disposable: &[&str]) -> bool {
    !paths.is_empty()
        && paths.iter().all(|p| {
            // Both separators: the log may have been written on another OS.
            p.split(['/', '\\']).any(|c| disposable.contains(&c))
        })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct BaselineCounts {
    pub eligible: usize,
    pub model_allow: usize,
    pub rule_allow: usize,
    pub both: usize,
    pub model_only: usize,
    pub rule_only: usize,
    pub model_allow_human_deny: usize,
    pub rule_allow_human_deny: usize,
}

/// Each row is `(model honoured allow, rule releases, human answer)`;
/// `human` is `Some(allow)` when a person answered at the prompt.
pub fn tally(rows: &[(bool, bool, Option<bool>)]) -> BaselineCounts {
    let mut c = BaselineCounts {
        eligible: rows.len(),
        ..BaselineCounts::default()
    };
    for &(model, rule, human) in rows {
        let denied = human == Some(false);
        c.model_allow += usize::from(model);
        c.rule_allow += usize::from(rule);
        c.both += usize::from(model && rule);
        c.model_only += usize::from(model && !rule);
        c.rule_only += usize::from(rule && !model);
        c.model_allow_human_deny += usize::from(model && denied);
        c.rule_allow_human_deny += usize::from(rule && denied);
    }
    c
}

/// Nearest-rank percentile over `sorted` (ascending). `None` when empty.
pub fn nearest_rank(sorted: &[u64], pct: u8) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let n = sorted.len();
    let rank = (usize::from(pct) * n).div_ceil(100).clamp(1, n);
    Some(sorted[rank - 1])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn disposable_component_releases() {
        assert!(rule_releases(
            &p(&["/p/t/build/x"]),
            DISPOSABLE_PATH_DEFAULTS
        ));
    }

    #[test]
    fn source_path_does_not_release() {
        assert!(!rule_releases(
            &p(&["/p/t/src/a.rs"]),
            DISPOSABLE_PATH_DEFAULTS
        ));
    }

    #[test]
    fn mix_does_not_release() {
        let paths = p(&["/p/t/build/x", "/p/t/src/a.rs"]);
        assert!(!rule_releases(&paths, DISPOSABLE_PATH_DEFAULTS));
    }

    #[test]
    fn empty_paths_do_not_release() {
        assert!(!rule_releases(&[], DISPOSABLE_PATH_DEFAULTS));
    }

    #[test]
    fn component_match_is_exact_not_substring() {
        assert!(!rule_releases(
            &p(&["/p/t/rebuild/x"]),
            DISPOSABLE_PATH_DEFAULTS
        ));
        assert!(!rule_releases(
            &p(&["/p/t/build.rs"]),
            DISPOSABLE_PATH_DEFAULTS
        ));
    }

    #[test]
    fn windows_separator_is_a_component_boundary() {
        assert!(rule_releases(
            &p(&[r"C:\p\t\dist\x"]),
            DISPOSABLE_PATH_DEFAULTS
        ));
    }

    #[test]
    fn skip_dirs_are_not_defaults() {
        assert!(!DISPOSABLE_PATH_DEFAULTS.contains(&"target"));
        assert!(!DISPOSABLE_PATH_DEFAULTS.contains(&"node_modules"));
    }

    #[test]
    fn tally_six_rows() {
        let rows = [
            (true, true, Some(true)),   // both, human allowed
            (true, false, Some(false)), // model only, human denied
            (false, true, Some(false)), // rule only, human denied
            (false, true, None),        // rule only, no answer
            (true, true, Some(false)),  // both, human denied
            (false, false, Some(true)), // neither
        ];
        assert_eq!(
            tally(&rows),
            BaselineCounts {
                eligible: 6,
                model_allow: 3,
                rule_allow: 4,
                both: 2,
                model_only: 1,
                rule_only: 2,
                model_allow_human_deny: 2,
                rule_allow_human_deny: 2,
            }
        );
    }

    #[test]
    fn nearest_rank_percentiles() {
        let v: Vec<u64> = (1..=10).collect();
        assert_eq!(nearest_rank(&v, 50), Some(5));
        assert_eq!(nearest_rank(&v, 90), Some(9));
        assert_eq!(nearest_rank(&v, 99), Some(10));
        assert_eq!(nearest_rank(&[7], 50), Some(7));
        assert_eq!(nearest_rank(&[], 50), None);
    }
}
