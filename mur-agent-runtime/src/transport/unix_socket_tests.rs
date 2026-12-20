//! #2488 through the real listener: a peer that passes `accepts_from` may
//! talk to the agent, but `tools/*` is served only to the agent's own
//! lineage. This test process is the "agent" (`self_pid`), so a connection
//! it opens is `SelfAgent`; pointing `self_pid` elsewhere makes the same
//! connection a stranger.

use super::*;
use crate::protocol::a2a_server::MethodHandler;
use async_trait::async_trait;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};

struct Ping;

#[async_trait]
impl MethodHandler for Ping {
    async fn handle(&self, _p: Option<Value>, _c: &RequestContext) -> Result<Value, HandlerError> {
        Ok(json!("pong"))
    }
}

/// Stands in for the real `tools/*` handlers: same gate call, no runner.
struct Tools(&'static str);

#[async_trait]
impl MethodHandler for Tools {
    async fn handle(&self, _p: Option<Value>, c: &RequestContext) -> Result<Value, HandlerError> {
        c.require_tool_access(self.0)?;
        Ok(json!("ran"))
    }
}

const TOKEN: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

async fn serve(self_pid: u32) -> (tempfile::TempDir, PathBuf) {
    serve_with(self_pid, &["*"]).await
}

async fn serve_with(self_pid: u32, accepts_from: &[&str]) -> (tempfile::TempDir, PathBuf) {
    let mut d = Dispatcher::new().with_owner_gate(
        "alice",
        crate::hitl::authority::ApprovalAuthority::new(Some(TOKEN.into()), true),
    );
    d.register("secret/set", Box::new(Ping));
    d.register("ping", Box::new(Ping));
    d.register("message/send", Box::new(Ping));
    d.register("tasks/cancel", Box::new(Ping));
    d.register("tools/list", Box::new(Tools("tools/list")));
    d.register("tools/call", Box::new(Tools("tools/call")));
    // Short path: sun_path is ~104 bytes on macOS.
    let dir = tempfile::Builder::new()
        .prefix("t2488")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = dir.path().join("a.sock");
    // Built the way `serve` builds it, with the temp dir as the member's home.
    let policy = Arc::new(AcceptPolicy::for_member(
        dir.path(),
        accepts_from.iter().map(|s| s.to_string()).collect(),
        self_pid,
    ));
    let (_tx, rx) = mpsc::channel(1);
    tokio::spawn(serve_unix_gated(
        Arc::new(d),
        sock.clone(),
        rx,
        Some(policy),
    ));
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    (dir, sock)
}

async fn call(sock: &PathBuf, method: &str) -> Value {
    call_with(sock, method, json!({})).await
}

async fn call_with(sock: &PathBuf, method: &str, params: Value) -> Value {
    let s = tokio::net::UnixStream::connect(sock).await.unwrap();
    let (r, mut w) = s.into_split();
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
    let mut lines = BufReader::new(r).lines();
    loop {
        let line = lines.next_line().await.unwrap().expect("socket closed");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v.get("id") == Some(&json!(1)) {
            return v;
        }
    }
}

#[tokio::test]
async fn a_peer_admitted_by_an_open_list_cannot_run_tools() {
    // pid 1 is never this process or its ancestor-chain match.
    let (_dir, sock) = serve(1).await;
    assert_eq!(call(&sock, "ping").await["result"], json!("pong"));
    for m in ["tools/list", "tools/call"] {
        let v = call(&sock, m).await;
        assert_eq!(v["error"]["code"], json!(-32011), "{m}: {v}");
        assert!(v.get("result").is_none(), "{m}: {v}");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn the_agents_own_process_still_runs_tools() {
    let (_dir, sock) = serve(std::process::id()).await;
    for m in ["tools/list", "tools/call"] {
        assert_eq!(call(&sock, m).await["result"], json!("ran"), "{m}");
    }
}

/// #2488: an owner method over the real listener. Neither a peer nor the
/// agent's own lineage may call it bare; the owner's proof is admitted.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn owner_methods_need_the_owner_proof_from_any_socket_peer() {
    for self_pid in [1, std::process::id()] {
        let (_dir, sock) = serve(self_pid).await;
        let v = call(&sock, "secret/set").await;
        assert_eq!(
            v["error"]["code"],
            json!(-32011),
            "self_pid {self_pid}: {v}"
        );
        let mut p = json!({});
        p[mur_common::owner_call::PARAM] = json!(mur_common::owner_call::mint(
            TOKEN,
            "alice",
            "secret/set",
            &json!({})
        ));
        assert_eq!(
            call_with(&sock, "secret/set", p).await["result"],
            json!("pong")
        );
    }
}

/// #2488 / #2491: a peer agent that submitted a task over the real listener
/// may stop it without the owner's proof — the case of a fleet launched from a
/// sealed agent's sandbox, which cannot read the token. It may not stop a task
/// it did not submit.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn a_peer_agent_may_stop_the_task_it_submitted() {
    // Not this process, so the test connection is a peer, not the agent.
    let (dir, sock) = serve(1).await;
    // Make this process a running sibling named "bob".
    let bob = dir.path().join("agents").join("bob");
    std::fs::create_dir_all(&bob).unwrap();
    let lock = json!({
        "schema": 1, "uuid": "u", "name": "bob", "pid": std::process::id(), "ppid": 0,
        "started_at": "t", "binary_version": "v",
        "transports": {"stdio": false, "unix_socket": null, "tcp": null, "webhook": null},
        "card_digest": "d", "capabilities": []
    });
    std::fs::write(bob.join("running.lock"), lock.to_string()).unwrap();

    let v = call_with(&sock, "tasks/cancel", json!({"id": "ct-1"})).await;
    assert_eq!(v["error"]["code"], json!(-32011), "not submitted yet: {v}");

    let v = call_with(&sock, "message/send", json!({"task_id": "ct-1"})).await;
    assert_eq!(v["result"], json!("pong"), "{v}");

    let v = call_with(&sock, "tasks/cancel", json!({"id": "ct-1"})).await;
    assert_eq!(v["result"], json!("pong"), "submitter cancels: {v}");
    let v = call_with(&sock, "tasks/cancel", json!({"id": "ct-2"})).await;
    assert_eq!(
        v["error"]["code"],
        json!(-32011),
        "someone else's task: {v}"
    );
}

/// Write a running.lock under `agents_dir/<name>` naming this process.
fn register_self_as(agents_dir: &std::path::Path, name: &str) {
    let d = agents_dir.join(name);
    std::fs::create_dir_all(&d).unwrap();
    let lock = json!({
        "schema": 1, "uuid": "u", "name": name, "pid": std::process::id(), "ppid": 0,
        "started_at": "t", "binary_version": "v",
        "transports": {"stdio": false, "unix_socket": null, "tcp": null, "webhook": null},
        "card_digest": "d", "capabilities": []
    });
    std::fs::write(d.join("running.lock"), lock.to_string()).unwrap();
}

/// #2555: `AcceptPolicy::for_member` joins `agents` onto the home it is
/// given. It does not check which home `serve` passes in; that wiring is
/// pinned by `tests/member_names_caller_from_own_home.rs`, which boots the
/// real runtime.
#[test]
fn a_members_accept_policy_reads_its_own_agents_dir() {
    let member = tempfile::tempdir().unwrap();
    let p = AcceptPolicy::for_member(member.path(), vec!["friend".into()], 7);
    assert_eq!(p.agents_dir, member.path().join("agents"));
    assert_eq!(p.accepts_from, ["friend"]);
    assert_eq!(p.self_pid, 7);
}

/// #2555: a second `MUR_HOME`'s agent records and token gain a caller
/// nothing at a member's socket. This drives the member's listener directly;
/// it does not run `mur fleet run` or `mur agent send`.
///
/// - The member names its caller from its own `<home>/agents`. A running
///   lock for this process under a second, unrelated home is never read:
///   the member still sees `bob`, whom its `accepts_from` refuses.
/// - An owner proof minted with a token the member does not hold (standing
///   in for the one a throwaway home would carry) is refused, the same as a
///   call with no proof.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn a_second_homes_lock_and_token_gain_nothing_at_a_member_socket() {
    let other_home = tempfile::tempdir().unwrap();
    let foreign_token = "ff".repeat(32);
    assert_ne!(foreign_token, TOKEN);

    let (dir, sock) = serve_with(1, &["friend"]).await;
    register_self_as(&dir.path().join("agents"), "bob");
    register_self_as(&other_home.path().join("agents"), "friend");

    let v = call(&sock, "ping").await;
    assert_eq!(v["error"]["code"], json!(-32011), "bob is refused: {v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("'bob'"),
        "named from the member's agents dir, not the caller's: {v}"
    );

    // Same caller, open list: it may talk, but a proof minted with a token
    // the member does not hold is no proof here.
    let (dir, sock) = serve(1).await;
    register_self_as(&dir.path().join("agents"), "bob");
    let mut p = json!({});
    p[mur_common::owner_call::PARAM] = json!(mur_common::owner_call::mint(
        &foreign_token,
        "alice",
        "secret/set",
        &json!({})
    ));
    let v = call_with(&sock, "secret/set", p).await;
    assert_eq!(v["error"]["code"], json!(-32011), "foreign proof: {v}");
    assert!(v.get("result").is_none(), "{v}");
}

/// Sends many frames, then returns. Over a socket the response must come
/// after every one of them: a v1 stream's last event is the response.
struct Burst;

#[async_trait]
impl MethodHandler for Burst {
    async fn handle(&self, _p: Option<Value>, c: &RequestContext) -> Result<Value, HandlerError> {
        let tx = c.notifier.clone().expect("socket gives a sink");
        for i in 0..200 {
            tx.send(json!({"jsonrpc": "2.0", "id": c.request_id, "result": {"n": i}}))
                .await
                .unwrap();
        }
        Ok(json!({"n": "last"}))
    }
}

#[tokio::test]
async fn a_response_is_never_written_ahead_of_its_handlers_frames() {
    let mut d = Dispatcher::new();
    d.register("burst", Box::new(Burst));
    let dir = tempfile::Builder::new()
        .prefix("tord")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = dir.path().join("a.sock");
    let (_tx, rx) = mpsc::channel(1);
    tokio::spawn(serve_unix(Arc::new(d), sock.clone(), rx));
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let s = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let (r, mut w) = s.into_split();
    let req = json!({"jsonrpc": "2.0", "id": 9, "method": "burst"});
    w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
    let mut lines = BufReader::new(r).lines();
    let mut seen = vec![];
    loop {
        let line = lines.next_line().await.unwrap().expect("socket closed");
        let v: Value = serde_json::from_str(&line).unwrap();
        let n = v["result"]["n"].clone();
        seen.push(n.clone());
        if n == json!("last") {
            break;
        }
    }
    let want: Vec<Value> = (0..200).map(|i| json!(i)).chain([json!("last")]).collect();
    assert_eq!(seen, want);
}

/// Waits, silently, for its connection's frame queue to close: the way a v1
/// turn parked on an approval waits (no heartbeat, no writes). Reports
/// whether the close was seen within the window. `entered` fires once the
/// handler is running, so a test can hang up provably mid-request.
struct Silent {
    entered: mpsc::Sender<()>,
    seen: mpsc::Sender<bool>,
}

#[async_trait]
impl MethodHandler for Silent {
    async fn handle(&self, _p: Option<Value>, c: &RequestContext) -> Result<Value, HandlerError> {
        let n = c.notifier.clone().expect("socket requests carry a sink");
        let _ = self.entered.send(()).await;
        let seen = tokio::time::timeout(HANGUP_WINDOW, n.closed())
            .await
            .is_ok();
        let _ = self.seen.send(seen).await;
        Ok(json!({ "closed": seen }))
    }
}

/// Long enough for a real hangup to be noticed on a loaded CI box; also how
/// long the half-close test waits to see that none is reported.
const HANGUP_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

struct SilentServer {
    _dir: tempfile::TempDir,
    sock: PathBuf,
    entered: mpsc::Receiver<()>,
    seen: mpsc::Receiver<bool>,
}

async fn serve_silent() -> SilentServer {
    let (tx, seen) = mpsc::channel(1);
    let (etx, entered) = mpsc::channel(1);
    let mut d = Dispatcher::new();
    d.register(
        "wait",
        Box::new(Silent {
            entered: etx,
            seen: tx,
        }),
    );
    let dir = tempfile::Builder::new()
        .prefix("thup")
        .tempdir_in("/tmp")
        .unwrap();
    let sock = dir.path().join("a.sock");
    let (_tx, nrx) = mpsc::channel(1);
    tokio::spawn(serve_unix(Arc::new(d), sock.clone(), nrx));
    for _ in 0..100 {
        if sock.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    SilentServer {
        _dir: dir,
        sock,
        entered,
        seen,
    }
}

#[tokio::test]
async fn a_peer_that_hangs_up_mid_request_closes_its_frame_queue() {
    let mut srv = serve_silent().await;
    let mut s = tokio::net::UnixStream::connect(&srv.sock).await.unwrap();
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "wait"});
    s.write_all(format!("{req}\n").as_bytes()).await.unwrap();
    // Leave only once the handler is running: the hangup is mid-request.
    srv.entered.recv().await.expect("handler never ran");
    drop(s);
    assert_eq!(
        srv.seen.recv().await,
        Some(true),
        "a silent request never learned its client was gone"
    );
}

#[tokio::test]
async fn a_half_closed_peer_still_gets_its_reply() {
    let mut srv = serve_silent().await;
    let s = tokio::net::UnixStream::connect(&srv.sock).await.unwrap();
    let (r, mut w) = s.into_split();
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "wait"});
    w.write_all(format!("{req}\n").as_bytes()).await.unwrap();
    // `nc -N`: done sending, still listening.
    w.shutdown().await.unwrap();
    srv.entered.recv().await.expect("handler never ran");
    assert_eq!(
        srv.seen.recv().await,
        Some(false),
        "a half-close read as a hangup"
    );
    let mut lines = BufReader::new(r).lines();
    let line = lines.next_line().await.unwrap().expect("reply was lost");
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["result"]["closed"], json!(false));
}
