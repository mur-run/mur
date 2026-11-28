//! `McpPool` follows the hot-reloaded entry: an unchanged entry reuses the warm
//! client, an edited one starts a new client generation on the next call.

use mur_agent_runtime::mcp::pool::McpPool;
use mur_agent_runtime::sandbox::SandboxPolicy;
use mur_common::agent::McpServerEntry;
use std::sync::{Arc, Mutex};

fn mock(args: &[&str]) -> McpServerEntry {
    McpServerEntry {
        name: "mock".into(),
        command: env!("CARGO_BIN_EXE_mock_mcp").into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    }
}

#[tokio::test]
async fn an_edited_entry_starts_a_new_client_generation() {
    let pool = McpPool::new(vec![mock(&[])], SandboxPolicy::default(), None, None);
    let served = Arc::new(Mutex::new(mock(&[])));
    let source = served.clone();
    pool.attach_live(Box::new(move |name| {
        let e = source.lock().unwrap().clone();
        (e.name == name).then_some(e)
    }));

    let first = pool.client("mock").await.expect("first client");
    let again = pool.client("mock").await.expect("same entry");
    assert!(
        Arc::ptr_eq(&first, &again),
        "unchanged entry reuses the client"
    );

    *served.lock().unwrap() = mock(&["--edited"]);
    let next = pool.client("mock").await.expect("new generation");
    assert!(
        !Arc::ptr_eq(&first, &next),
        "edited entry gets a new client"
    );

    pool.shutdown().await;
}

#[tokio::test]
async fn a_server_the_live_profile_does_not_know_falls_back_to_boot() {
    let pool = McpPool::new(vec![mock(&[])], SandboxPolicy::default(), None, None);
    pool.attach_live(Box::new(|_| None));
    pool.client("mock").await.expect("boot entry still serves");
    pool.shutdown().await;
}

/// What the mock generations wrote to `journal`, in order.
fn journal_of(journal: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(journal)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// #2543: a server may save state on its way out (the browser writes its
/// login back to the profile), and the next generation reads that state as
/// it starts. With nothing still using the old generation, it must have
/// exited before the new one is started, or the new one starts from a copy
/// the old one is about to replace.
#[tokio::test]
async fn an_idle_old_generation_exits_before_the_new_one_starts() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let j = journal.to_str().unwrap();
    // Long enough that an unordered swap always starts the new server first.
    let boot = mock(&["--journal", j, "--exit-delay-ms", "400"]);
    let pool = McpPool::new(vec![boot.clone()], SandboxPolicy::default(), None, None);
    let served = Arc::new(Mutex::new(boot));
    let source = served.clone();
    pool.attach_live(Box::new(move |name| {
        let e = source.lock().unwrap().clone();
        (e.name == name).then_some(e)
    }));

    // No call holds the first generation once this returns.
    drop(pool.client("mock").await.expect("first generation"));
    assert_eq!(journal_of(&journal), ["start"]);

    *served.lock().unwrap() = mock(&["--journal", j]);
    drop(pool.client("mock").await.expect("second generation"));
    assert_eq!(
        journal_of(&journal),
        ["start", "exit", "start"],
        "the old generation must finish exiting before the new one starts"
    );

    pool.shutdown().await;
}

/// A caller that stops waiting (a timeout, a cancelled turn) must not cut
/// the old generation's exit short, and the next caller still waits for it.
#[tokio::test]
async fn giving_up_on_the_swap_does_not_let_the_new_generation_overtake() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let j = journal.to_str().unwrap();
    let boot = mock(&["--journal", j, "--exit-delay-ms", "400"]);
    let pool = McpPool::new(vec![boot.clone()], SandboxPolicy::default(), None, None);
    let served = Arc::new(Mutex::new(boot));
    let source = served.clone();
    pool.attach_live(Box::new(move |name| {
        let e = source.lock().unwrap().clone();
        (e.name == name).then_some(e)
    }));
    drop(pool.client("mock").await.expect("first generation"));

    *served.lock().unwrap() = mock(&["--journal", j]);
    let impatient = std::time::Duration::from_millis(50);
    assert!(
        tokio::time::timeout(impatient, pool.client("mock"))
            .await
            .is_err(),
        "the old generation is still exiting"
    );
    drop(pool.client("mock").await.expect("second generation"));
    assert_eq!(journal_of(&journal), ["start", "exit", "start"]);

    pool.shutdown().await;
}

/// Wait until the mock generation journal holds `event` (bounded). The mock
/// writes it when it reaches that point, so this is a synchronization point
/// on the child's own progress, not a guess at how long that takes.
async fn journal_has(journal: &std::path::Path, event: &str) {
    for _ in 0..1000 {
        if journal_of(journal).iter().any(|e| e == event) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!(
        "`{event}` never reached the journal: {:?}",
        journal_of(journal)
    );
}

/// #2561: one server's slow restart must not stall the others. The old
/// generation of `slow` is held mid-exit on a gate file, and its `eof`
/// journal line says its stop (and so the restart's wait for it) has begun;
/// a call for the unrelated, already-warm `fast` must not wait for it.
#[tokio::test]
async fn a_slow_restart_of_one_server_does_not_block_another() {
    fn named(name: &str, args: &[&str]) -> McpServerEntry {
        McpServerEntry {
            name: name.into(),
            ..mock(args)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let gate = dir.path().join("gate");
    let (j, g) = (journal.to_str().unwrap(), gate.to_str().unwrap());
    let slow_boot = named("slow", &["--journal", j, "--exit-gate", g]);
    let pool = McpPool::new(
        vec![slow_boot.clone(), named("fast", &[])],
        SandboxPolicy::default(),
        None,
        None,
    );
    let slow_now = Arc::new(Mutex::new(slow_boot));
    let source = slow_now.clone();
    pool.attach_live(Box::new(move |name| match name {
        "slow" => Some(source.lock().unwrap().clone()),
        "fast" => Some(named("fast", &[])),
        _ => None,
    }));

    drop(pool.client("slow").await.expect("slow, first generation"));
    let fast = pool.client("fast").await.expect("fast, warm");

    *slow_now.lock().unwrap() = named("slow", &["--journal", j]);
    let restarting = tokio::spawn({
        let pool = pool.clone();
        async move { pool.client("slow").await.map(drop) }
    });
    // The old generation saw stdin close: the restart is now waiting for it.
    journal_has(&journal, "eof").await;
    assert!(!restarting.is_finished(), "restart must wait for the exit");

    let patience = std::time::Duration::from_secs(5);
    let again = tokio::time::timeout(patience, pool.client("fast"))
        .await
        .expect("a warm client of another server must not wait for the restart")
        .expect("fast client");
    assert!(Arc::ptr_eq(&fast, &again));
    assert!(
        !restarting.is_finished(),
        "the restart is still held by the old generation's exit"
    );

    std::fs::write(&gate, "").unwrap();
    restarting.await.unwrap().expect("slow, second generation");
    assert_eq!(journal_of(&journal), ["start", "eof", "exit", "start"]);
    drop((fast, again));
    pool.shutdown().await;
}

/// A client still starting when the stop deadline hits is not in the pool
/// yet, so the stop cannot reach it. When it finishes starting it must be
/// refused and stopped, not left running behind a stopped agent.
#[tokio::test]
async fn a_client_that_finishes_starting_after_the_stop_deadline_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let gate = dir.path().join("gate");
    let (j, g) = (journal.to_str().unwrap(), gate.to_str().unwrap());
    let pool = McpPool::new(
        vec![mock(&["--journal", j, "--start-gate", g])],
        SandboxPolicy::default(),
        None,
        None,
    );
    let starting = tokio::spawn({
        let pool = pool.clone();
        async move { pool.client("mock").await.map(drop) }
    });
    // Spawned, and held before it answers `initialize`: the slot is busy.
    journal_has(&journal, "start").await;

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(300);
    pool.shutdown_by(deadline).await;
    assert!(!starting.is_finished(), "still starting at the deadline");

    std::fs::write(&gate, "").unwrap();
    assert!(
        starting.await.unwrap().is_err(),
        "a client finishing after the stop must be refused"
    );
    journal_has(&journal, "exit").await;
}

fn restricted(mut e: McpServerEntry, host: &str) -> McpServerEntry {
    e.network = Some(mur_common::agent::McpServerNetwork {
        mode: mur_common::agent::McpNetMode::Restricted,
        allow_hosts: vec![host.into()],
        deny_hosts: vec![],
        authorization: None,
    });
    e
}

/// A retired generation's proxy token stays valid while a call still holds
/// that client, and is revoked once it is released and stopped, so a hot host
/// edit cannot leave the old allowlist usable forever.
#[tokio::test]
async fn a_retired_generation_keeps_its_token_until_its_last_reference_drops() {
    use mur_agent_runtime::sandbox::egress_proxy::start_egress_proxy;
    let proxy = start_egress_proxy("mock").await.unwrap();
    let boot = restricted(mock(&[]), "a.example");
    let pool = McpPool::new(
        vec![boot.clone()],
        SandboxPolicy::default(),
        Some(proxy.clone()),
        None,
    );
    let served = Arc::new(Mutex::new(boot));
    let source = served.clone();
    pool.attach_live(Box::new(move |name| {
        let e = source.lock().unwrap().clone();
        (e.name == name).then_some(e)
    }));

    let old = pool.client("mock").await.expect("first generation");
    assert_eq!(proxy.tokens_for("mock"), 1);

    *served.lock().unwrap() = restricted(mock(&[]), "b.example");
    let new = pool.client("mock").await.expect("second generation");
    assert!(!Arc::ptr_eq(&old, &new));
    assert_eq!(
        proxy.tokens_for("mock"),
        2,
        "in-flight old generation keeps its token"
    );

    drop(old);
    // The retired generation is stopped gracefully in the background once
    // its last holder lets go (#2360), and its token goes with it.
    let revoked = async {
        while proxy.tokens_for("mock") != 1 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(mur_agent_runtime::mcp::pool::MCP_STOP_SLICE, revoked)
        .await
        .expect("old token revoked once its last holder let go");

    drop(new);
    pool.shutdown().await;
    assert_eq!(proxy.tokens_for("mock"), 0);
}
