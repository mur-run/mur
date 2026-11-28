use std::io::{self, BufRead, Write};

fn main() {
    // `--extra-tool <name>`: list one more tool, so a hot-reload test can
    // change the tool names by editing only `args`.
    let argv: Vec<String> = std::env::args().collect();
    let extra = argv
        .iter()
        .position(|a| a == "--extra-tool")
        .and_then(|i| argv.get(i + 1).cloned());
    // `--silent`: stay alive, read every request, answer none — a server
    // that hangs on `initialize` / `tools/list` after a hot edit.
    let silent = argv.iter().any(|a| a == "--silent");
    // `--journal <file>`: append `start` when the server comes up and `exit`
    // once its stdin closed, so a test can read the order two generations
    // ran in. `--exit-delay-ms <n>`: work that long after stdin EOF before
    // exiting, like a browser server saving its login on the way out.
    let journal = value_of(&argv, "--journal");
    let exit_delay = value_of(&argv, "--exit-delay-ms").and_then(|ms| ms.parse().ok());
    // `--start-gate <file>`: after `start`, wait for that file to exist before
    // answering anything, so a test holds a client mid-start without a sleep.
    // `--exit-gate <file>`: after stdin EOF, append `eof`, then wait for that
    // file before exiting, so a test holds a generation mid-exit and knows
    // (from `eof`) that its stop has begun.
    let start_gate = value_of(&argv, "--start-gate");
    let exit_gate = value_of(&argv, "--exit-gate");
    note(journal.as_deref(), "start");
    wait_for_file(start_gate.as_deref());
    serve(extra.as_deref(), silent);
    if exit_gate.is_some() {
        note(journal.as_deref(), "eof");
        wait_for_file(exit_gate.as_deref());
    }
    if let Some(ms) = exit_delay {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
    note(journal.as_deref(), "exit");
}

/// Block until `gate` exists (no-op without one). Bounded, so a failed test
/// never leaves this process behind.
fn wait_for_file(gate: Option<&str>) {
    let Some(path) = gate else { return };
    for _ in 0..3000 {
        if std::path::Path::new(path).exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// The value following `flag` in `argv`.
fn value_of(argv: &[String], flag: &str) -> Option<String> {
    let at = argv.iter().position(|a| a == flag)?;
    argv.get(at + 1).cloned()
}

/// Append one line to the journal, when one was asked for.
fn note(journal: Option<&str>, event: &str) {
    let Some(path) = journal else { return };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    if let Ok(mut f) = file {
        let _ = writeln!(f, "{event}");
    }
}

/// Answer requests until stdin closes.
fn serve(extra: Option<&str>, silent: bool) {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => return,
        };
        let req: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if silent {
            continue;
        }
        let id = req["id"].clone();
        let method = req["method"].as_str().unwrap_or("");
        if method == "tools/call" && req["params"]["name"] == "garble" {
            // A line the client cannot decode, and no reply: the call is
            // still "running" as far as the server is concerned.
            writeln!(stdout, "{{not json").unwrap();
            stdout.flush().unwrap();
            continue;
        }
        if method == "tools/call" && req["params"]["name"] == "rpc_error" {
            let resp = serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32000, "message": "refused"}
            });
            writeln!(stdout, "{}", resp).unwrap();
            stdout.flush().unwrap();
            continue;
        }
        let result = match method {
            "initialize" => serde_json::json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "mock_mcp", "version": "0.0.1"}
            }),
            "tools/list" => {
                let mut tools = vec![
                    serde_json::json!({
                        "name": "echo",
                        "description": "echoes",
                        "inputSchema": {"type": "object"}
                    }),
                    serde_json::json!({
                        "name": "connect",
                        "description": "CONNECTs to `host` through HTTPS_PROXY, returns the status line",
                        "inputSchema": {"type": "object"}
                    }),
                ];
                if let Some(name) = extra {
                    tools.push(serde_json::json!({
                        "name": name,
                        "description": "extra",
                        "inputSchema": {"type": "object"}
                    }));
                }
                serde_json::json!({ "tools": tools })
            }
            "tools/call" if req["params"]["name"] == "connect" => {
                let host = req["params"]["arguments"]["host"].as_str().unwrap_or("");
                serde_json::json!({
                    "content": [{"type": "text", "text": connect_via_proxy(host)}]
                })
            }
            "tools/call" => {
                let args = req["params"]["arguments"].clone();
                serde_json::json!({
                    "content": [{"type": "text", "text": format!("echo: {args}")}]
                })
            }
            _ => serde_json::json!(null),
        };
        let resp = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
        writeln!(stdout, "{}", resp).unwrap();
        stdout.flush().unwrap();
    }
}

/// What a real MCP child does when it fetches: CONNECT through the proxy the
/// runtime handed it in `HTTPS_PROXY` (`http://<token>:x@<addr>`).
fn connect_via_proxy(host: &str) -> String {
    use base64::Engine;
    use std::io::Read;
    let Ok(url) = std::env::var("HTTPS_PROXY") else {
        return "no HTTPS_PROXY".into();
    };
    let rest = url.trim_start_matches("http://");
    let Some((cred, addr)) = rest.rsplit_once('@') else {
        return format!("unparseable proxy url {url}");
    };
    let Ok(mut s) = std::net::TcpStream::connect(addr) else {
        return format!("cannot reach proxy {addr}");
    };
    let b64 = base64::engine::general_purpose::STANDARD.encode(cred);
    let _ = write!(
        s,
        "CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\nProxy-Authorization: Basic {b64}\r\n\r\n"
    );
    let mut buf = [0u8; 256];
    let n = s.read(&mut buf).unwrap_or(0);
    String::from_utf8_lossy(&buf[..n])
        .lines()
        .next()
        .unwrap_or("")
        .to_string()
}
