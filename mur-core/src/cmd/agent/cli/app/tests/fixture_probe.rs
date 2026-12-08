//! DO NOT MERGE — timing probe for #2767 follow-up. Splits the cost of
//! `App::test_fixture_unpersisted` into its steps and fails on purpose so
//! nextest's `failure-output` prints the numbers in the CI log.

use super::super::*;
use std::time::{Duration, Instant};

const ROUNDS: u32 = 20;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0 / f64::from(ROUNDS)
}

#[test]
fn fixture_cost_probe() {
    let mut t = [Duration::ZERO; 8];
    for _ in 0..ROUNDS {
        let s = Instant::now();
        let home = tempfile::tempdir().unwrap();
        t[0] += s.elapsed();

        let s = Instant::now();
        std::fs::create_dir_all(home.path().join("index").join("channels")).unwrap();
        t[1] += s.elapsed();

        let s = Instant::now();
        let idx = mur_channel::index::ChannelIndex::open(home.path()).unwrap();
        t[2] += s.elapsed();
        drop(idx);

        let s = Instant::now();
        let svc = mur_channel::ChannelService::open(home.path()).unwrap();
        t[3] += s.elapsed();
        drop(svc);

        let s = Instant::now();
        let _ = super::super::session::agent_label(home.path(), "a");
        let _ = std::env::current_dir();
        t[4] += s.elapsed();

        let s = Instant::now();
        let session = Session::create(home.path(), "a").unwrap();
        let app = App::new(
            home.path().to_path_buf(),
            "a".into(),
            session,
            &crate::cmd::agent::cli::theme::ANSI,
        );
        t[5] += s.elapsed();

        let s = Instant::now();
        drop(app);
        drop(home);
        t[6] += s.elapsed();

        let s = Instant::now();
        drop(App::test_fixture_unpersisted());
        t[7] += s.elapsed();
    }
    panic!(
        "FIXTURE_PROBE per-call ms over {ROUNDS} rounds: \
         tempdir={:.1} create_dir_all={:.1} ChannelIndex::open(reopen)={:.1} \
         ChannelService::open(reopen)={:.1} agent_label+cwd={:.1} \
         Session::create+App::new(reopen)={:.1} drop_app+rm_tempdir={:.1} \
         full_fixture_unpersisted+drop={:.1}",
        ms(t[0]),
        ms(t[1]),
        ms(t[2]),
        ms(t[3]),
        ms(t[4]),
        ms(t[5]),
        ms(t[6]),
        ms(t[7]),
    );
}
