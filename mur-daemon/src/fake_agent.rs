//! A stand-in agent for the phone tests: it listens where the dialer looks and
//! keeps every request that reaches it.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Requests the agent received, in order.
#[derive(Clone, Default)]
pub struct Received(Arc<Mutex<Vec<Value>>>);

impl Received {
    pub fn all(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }

    pub fn methods(&self) -> Vec<String> {
        let name = |r: &Value| r["method"].as_str().unwrap_or_default().to_string();
        self.all().iter().map(name).collect()
    }
}

/// Run agent `name` under `home`, answering every request with `reply`.
/// `before_reply` runs once a request has arrived and before it is answered.
pub fn start(
    home: &Path,
    name: &str,
    reply: &str,
    before_reply: impl Fn() + Send + 'static,
) -> Received {
    mur_common::hitl::approval_token::load_or_create(home).unwrap();
    let dir = home.join("agents").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = home.join("a.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let lock = json!({
        "schema": 1, "uuid": "u", "name": name, "pid": std::process::id(), "ppid": 1,
        "started_at": "t", "binary_version": "test",
        "proto_version": mur_common::build::A2A_PROTO_VERSION,
        "transports": { "stdio": false, "unix_socket": sock.to_str().unwrap() },
        "card_digest": "d", "capabilities": []
    });
    std::fs::write(dir.join("running.lock"), lock.to_string()).unwrap();

    let received = Received::default();
    let (log, reply) = (received.clone(), reply.to_string());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            let id = request["id"].clone();
            log.0.lock().unwrap().push(request);
            before_reply();
            let answer = json!({ "jsonrpc": "2.0", "id": id, "result": { "text": reply } });
            let _ = writeln!(stream, "{answer}");
        }
    });
    received
}
