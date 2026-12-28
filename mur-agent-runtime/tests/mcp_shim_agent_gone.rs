//! A CLI-spawn turn's CLI leads its own process group, so a signal to the
//! runtime's group no longer reaches it. When the runtime dies without cleaning
//! up, the shim is what tells the CLI: it must fail the call in flight and exit,
//! not leave the CLI waiting for an answer nobody will send.
#![cfg(unix)]

use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// Far above what any step here takes; only a hang reaches it.
const HANG: Duration = Duration::from_secs(20);

#[tokio::test]
async fn the_shim_fails_its_call_and_exits_when_the_agent_dies() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("a.sock");
    let agent = tokio::net::UnixListener::bind(&socket).unwrap();
    let mut shim = tokio::process::Command::new(env!("CARGO_BIN_EXE_mur-agent-runtime"))
        .args(["mcp-shim", "--task-id", "t-1", "--socket"])
        .arg(&socket)
        .env_remove("MUR_SHIM_TICKET")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Held open to the end: the CLI is alive and still waiting.
    let mut stdin = shim.stdin.take().unwrap();
    let mut stdout = shim.stdout.take().unwrap();
    let (conn, _) = tokio::time::timeout(HANG, agent.accept())
        .await
        .expect("the shim never connected")
        .unwrap();
    stdin
        .write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"tools/call\",\"params\":{\"name\":\"x\"}}\n",
        )
        .await
        .unwrap();
    let mut conn = BufReader::new(conn);
    let mut forwarded = String::new();
    tokio::time::timeout(HANG, conn.read_line(&mut forwarded))
        .await
        .expect("the call never reached the agent")
        .unwrap();
    assert!(forwarded.contains("tools/call"), "{forwarded}");

    drop(conn);
    drop(agent);
    let mut out = String::new();
    tokio::time::timeout(HANG, stdout.read_to_string(&mut out))
        .await
        .expect("the shim outlived its agent")
        .unwrap();
    let status = tokio::time::timeout(HANG, shim.wait())
        .await
        .expect("the shim did not exit")
        .unwrap();
    assert!(status.success(), "{status}");
    let answer: serde_json::Value = serde_json::from_str(out.trim()).expect(&out);
    assert_eq!(answer["id"], 7);
    assert_eq!(answer["result"]["isError"], true, "{answer}");
    drop(stdin);
}
