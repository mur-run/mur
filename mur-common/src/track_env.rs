//! Whether turn tracks are on. Here, not in the runtime, because the
//! reviewer's `on` check runs in the CLI too and both must agree.

/// Opt-out for operators that cannot afford the per-turn clone (or are
/// debugging it). Any non-empty value other than `0` / `off` disables tracks.
pub const TURN_TRACK_ENV: &str = "MUR_TURN_TRACK";

pub fn turn_tracks_enabled() -> bool {
    enabled_for(std::env::var(TURN_TRACK_ENV).ok().as_deref())
}

fn enabled_for(v: Option<&str>) -> bool {
    v.is_none_or(|v| v.is_empty() || v == "0" || v.eq_ignore_ascii_case("off"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_real_value_disables() {
        for (v, on) in [
            (None, true),
            (Some(""), true),
            (Some("0"), true),
            (Some("off"), true),
            (Some("OFF"), true),
            (Some("1"), false),
        ] {
            assert_eq!(super::enabled_for(v), on, "{v:?}");
        }
    }
}
