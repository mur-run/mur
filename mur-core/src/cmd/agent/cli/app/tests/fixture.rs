//! `App::test_fixture` and its unpersisted variant, kept out of `app/mod.rs`
//! for CLAUDE.md §4's 800-line rule.

use super::super::*;

impl App {
    /// Minimal fixture for unit tests. Backed by a temporary directory that
    /// lives as long as the app and holds the agent's writer key, so session
    /// appends succeed even under `MUR_CHANNEL_REQUIRE_SIG` (#2145). That
    /// matters since at-mention C1: a user turn whose append fails is not
    /// sent at all, so a fixture that cannot persist cannot start a turn.
    pub fn test_fixture() -> Self {
        let home = tempfile::tempdir().unwrap();
        crate::channel_writer::plant_identity_for(home.path(), "a");
        crate::channel_writer::plant_human_identity(home.path());
        let session = Session::create(home.path(), "a").unwrap();
        let mut app = App::new(
            home.path().to_path_buf(),
            "a".into(),
            session,
            &crate::cmd::agent::cli::theme::ANSI,
        );
        app._test_home = Some(home);
        app
    }

    /// [`Self::test_fixture`] whose turns are never written to a channel.
    /// For render sweeps that start and finish hundreds of turns and never
    /// read history back: each persisted turn is a signed, fsynced append,
    /// and that I/O, not the drawing, was what made those sweeps slow on
    /// Windows (#2767). Anything that checks what reached the channel must
    /// keep using `test_fixture`.
    pub fn test_fixture_unpersisted() -> Self {
        let home = tempfile::tempdir().unwrap();
        let session = Session::create(home.path(), "a").unwrap();
        let mut app = App::new(
            home.path().to_path_buf(),
            "a".into(),
            session,
            &crate::cmd::agent::cli::theme::ANSI,
        );
        app._test_home = Some(home);
        app.persist_off = true;
        app
    }
}
