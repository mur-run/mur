//! `mur agent cli --plain` with piped stdin, through the real binary (#2563):
//! slash commands never reach the agent, and `/quit` ends the session even
//! with more input still waiting in the pipe. Also the per-turn fallback
//! notice and usage footer, end to end (#2625 review), and the exit code when
//! a message got no reply (#3089).

#![cfg(unix)]

use mur_common::skill::lifecycle::{InjectionPolicy, NoteKind, set_injection_policy};
use mur_common::skill::note::{NoteSpec, note_manifest};
use mur_common::skill::store::{agent_skill_dir, write_to_dir};
use mur_common::{LockFile, agent::LockTransports};
use mur_compress::memory_budget::REQUIRED_BUDGET_TOKENS;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const AGENT: &str = "agent_x";
/// Far above a cold binary start on a loaded CI runner (~30s seen locally);
/// a real hang never ends, so a generous bound costs nothing.
const EXIT_DEADLINE: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(50);

/// Variables the child may inherit from the developer's shell: enough to
/// find tools and scratch space, nothing that steers MUR (`MUR_*`, `RUST_LOG`,
/// `NO_COLOR`, `TERM`…), so a run behaves the same on every machine.
const INHERITED_ENV: &[&str] = &["PATH", "TMPDIR"];

/// The real `mur` binary with a cleared environment, pointed at the test's
/// own home, MUR home and agent bin dir.
fn mur(mur_home: &Path, home: &Path, bin_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mur"));
    cmd.env_clear();
    for key in INHERITED_ENV {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    cmd.env("MUR_HOME", mur_home)
        .env("HOME", home)
        .env("MUR_AGENT_BIN_DIR", bin_dir)
        .current_dir(home);
    cmd
}

fn mur_create(mur_home: &Path, home: &Path, bin_dir: &Path) {
    let out = mur(mur_home, home, bin_dir)
        .env("MUR_AGENT_RUNTIME_BIN", "/nonexistent/runtime-stub")
        .args(["agent", "create", AGENT, "--no-interactive"])
        .output()
        .expect("spawn mur create");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Mark the agent live on `sock`, so `murmur` dials it instead of starting it.
fn write_running_lock(mur_home: &Path, sock: &Path) {
    let lock = LockFile {
        schema: 1,
        uuid: "0192f5a1-28ab-7111-8000-0000000000cc".into(),
        name: AGENT.into(),
        pid: std::process::id(),
        ppid: 1,
        started_at: chrono::Utc::now().to_rfc3339(),
        binary_version: "mock".into(),
        transports: LockTransports {
            stdio: false,
            unix_socket: Some(sock.to_string_lossy().into()),
            tcp: None,
            webhook: None,
        },
        card_digest: "sha256:mock".into(),
        capabilities: vec!["a2a.message.send".into()],
        build_sha: String::new(),
        proto_version: 0,
        sandbox: None,
        startup_override: None,
        override_rejected: None,
    };
    let path = mur_home.join("agents").join(AGENT).join("running.lock");
    std::fs::write(path, serde_json::to_vec_pretty(&lock).unwrap()).unwrap();
}

/// Run `murmur --plain` with `input` piped in, closing stdin after it (the EOF
/// that ends the session), and wait for it to exit.
fn run_plain(mur_home: &Path, home: &Path, bin_dir: &Path, input: &[u8]) -> Output {
    let mut child = mur(mur_home, home, bin_dir)
        .args(["agent", "cli", AGENT, "--plain"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn murmur --plain");
    child.stdin.take().unwrap().write_all(input).unwrap();

    let deadline = Instant::now() + EXIT_DEADLINE;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("murmur --plain did not exit");
        }
        std::thread::sleep(POLL);
    }
    child.wait_with_output().unwrap()
}

/// An agent socket that records every method it is asked for and answers
/// nothing useful: the test passes only if nothing is asked at all.
fn spawn_recorder(sock: PathBuf) -> Arc<Mutex<Vec<String>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let listener = UnixListener::bind(&sock).expect("bind");
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let reader = BufReader::new(stream.try_clone().unwrap());
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let req: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                log.lock()
                    .unwrap()
                    .push(req["method"].as_str().unwrap_or("?").to_string());
                let resp = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "error": { "code": -32601, "message": "recorder" },
                });
                if writeln!(stream, "{resp}").is_err() {
                    break;
                }
            }
        }
    });
    seen
}

#[test]
fn piped_slash_commands_and_quit_never_reach_the_agent() {
    let tmp = TempDir::new().unwrap();
    let mur_home = tmp.path().join(".mur");
    let bin_dir = TempDir::new().unwrap();
    mur_create(&mur_home, tmp.path(), bin_dir.path());
    let sock = tmp.path().join("agent.sock");
    write_running_lock(&mur_home, &sock);
    let seen = spawn_recorder(sock);

    // The line after `/quit` must never be read, let alone sent.
    let out = run_plain(
        &mur_home,
        tmp.path(),
        bin_dir.path(),
        b"/channels\n/quit\nhello after quit\n",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(out.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("slash commands need the TUI"),
        "the held-back /channels must say why, on stderr: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "stdout is the reply stream; nothing was replied: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter().all(|m| !m.starts_with("message/")),
        "no message may reach the agent, got {seen:?}"
    );
}

const REGISTRY: &str = r#"
schema_version: 1
models:
  metered:
    provider: anthropic
    model: metered-model
    input_cost_per_1k: 0.003
    output_cost_per_1k: 0.015
  sub:
    provider: openai
    model: sub-model
    billing: subscription
  alt:
    provider: openai
    model: alt-model
    input_cost_per_1k: 0.001
    output_cost_per_1k: 0.002
"#;

/// Tokens each turn reports on the input side and again on the output side.
/// The footers below derive from it: a turn is `2 * TOKENS_PER_SIDE` tokens,
/// so `metered` costs `1000/1000 * 0.003 + 1000/1000 * 0.015 = $0.018` and
/// `alt` costs `1000/1000 * 0.001 + 1000/1000 * 0.002 = $0.003`. The expected
/// footer strings are literals on purpose (they pin the user-visible format),
/// so changing this means re-deriving them from the figures above.
const TOKENS_PER_SIDE: u64 = 1000;

/// A turn's `usage` as a runtime that predates `by_model` reports it: all
/// `2 * TOKENS_PER_SIDE` tokens attributed to the one answering model.
fn usage_of(model: &str) -> serde_json::Value {
    serde_json::json!({
        "input_tokens": TOKENS_PER_SIDE,
        "output_tokens": TOKENS_PER_SIDE,
        "model_ref": model,
    })
}

/// One scripted turn: the `usage` the finished task carries, and the
/// `message/delta` chunks streamed before it (none = a non-streaming runtime,
/// whose reply only arrives in the final task). `error` makes the task come
/// back failed with that cause.
struct Turn {
    deltas: &'static [&'static str],
    usage: serde_json::Value,
    error: Option<&'static str>,
}

impl Turn {
    fn plain(usage: serde_json::Value) -> Self {
        Turn {
            deltas: &[],
            usage,
            error: None,
        }
    }
}

/// An agent socket that answers each `message/send` with a finished task
/// carrying the next entry of `turns`, as a runtime that fell back would,
/// streaming that turn's deltas first. Anything else gets an error, as in
/// [`spawn_recorder`]. Returns the turn each message said it continues.
fn spawn_scripted(sock: PathBuf, turns: Vec<Turn>) -> Arc<Mutex<Vec<Option<String>>>> {
    let continued = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&continued);
    let listener = UnixListener::bind(&sock).expect("bind");
    std::thread::spawn(move || {
        let mut turn = 0usize;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let reader = BufReader::new(stream.try_clone().unwrap());
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let req: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                let resp = if req["method"] == "message/send" && turn < turns.len() {
                    turn += 1;
                    let parent = req["params"]["context"]["task_id"].as_str();
                    log.lock().unwrap().push(parent.map(str::to_owned));
                    for text in turns[turn - 1].deltas {
                        let delta = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "message/delta",
                            "params": { "task_id": format!("task-{turn}"), "text": text },
                        });
                        if writeln!(stream, "{delta}").is_err() {
                            break;
                        }
                    }
                    let result = match turns[turn - 1].error {
                        Some(cause) => serde_json::json!({
                            "id": format!("task-{turn}"),
                            "state": "failed",
                            "error": { "message": cause },
                            "usage": turns[turn - 1].usage,
                        }),
                        None => serde_json::json!({
                            "id": format!("task-{turn}"),
                            "state": "completed",
                            "messages": [{ "role": "agent", "parts": [{ "text": format!("reply {turn}") }] }],
                            "usage": turns[turn - 1].usage,
                        }),
                    };
                    serde_json::json!({ "jsonrpc": "2.0", "id": req["id"], "result": result })
                } else {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "error": { "code": -32601, "message": "scripted" },
                    })
                };
                if writeln!(stream, "{resp}").is_err() {
                    break;
                }
            }
        }
    });
    continued
}

/// Through the real binary: `models.yaml` + the profile's `model_ref` feed
/// the pricing book, and each piped turn prints its reply, a fallback notice
/// only when the answering model changes away from the configured one, and
/// a footer priced for the model that actually answered.
#[test]
fn plain_announces_each_fallback_once_and_prices_the_answering_model() {
    let tmp = TempDir::new().unwrap();
    let mur_home = tmp.path().join(".mur");
    let bin_dir = TempDir::new().unwrap();
    mur_create(&mur_home, tmp.path(), bin_dir.path());
    std::fs::write(mur_home.join("models.yaml"), REGISTRY).unwrap();
    let profile = mur_home.join("agents").join(AGENT).join("profile.yaml");
    let mut yaml: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&profile).unwrap()).unwrap();
    yaml.as_mapping_mut()
        .expect("profile.yaml is a mapping")
        .insert("model_ref".into(), "metered".into());
    std::fs::write(&profile, serde_yaml::to_string(&yaml).unwrap()).unwrap();
    let sock = tmp.path().join("agent.sock");
    write_running_lock(&mur_home, &sock);
    // configured → fallback (streamed) → same fallback → unknown → fallback
    // again → a mixed turn a current runtime splits by answering model → a
    // metered fallback, whose notice says the cost is now priced for it.
    let share = |key: &str, model: &str| {
        serde_json::json!({
            "registry_key": key, "model": model,
            "input_tokens": TOKENS_PER_SIDE, "output_tokens": TOKENS_PER_SIDE,
        })
    };
    spawn_scripted(
        sock,
        vec![
            Turn::plain(usage_of("metered-model")),
            // Streamed: its reply is printed once, by the deltas, and the
            // notice and footer come after the text and its newline.
            Turn {
                deltas: &["rep", "ly 2"],
                usage: usage_of("sub-model"),
                error: None,
            },
            Turn::plain(usage_of("sub-model")),
            Turn::plain(usage_of("mystery-model")),
            Turn::plain(usage_of("sub-model")),
            Turn::plain(serde_json::json!({
                "input_tokens": 2 * TOKENS_PER_SIDE,
                "output_tokens": 2 * TOKENS_PER_SIDE,
                "model_ref": "sub-model",
                "by_model": [
                    share("metered", "metered-model"),
                    share("sub", "sub-model"),
                ],
            })),
            Turn::plain(usage_of("alt-model")),
        ],
    );

    let out = run_plain(
        &mur_home,
        tmp.path(),
        bin_dir.path(),
        b"one\ntwo\nthree\nfour\nfive\nsix\nseven\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");

    // Each turn's block — its reply up to the next turn's — must carry exactly
    // its own notice and footer, so a footer that matches on one turn cannot
    // cover for a wrong one on another (#2632 review).
    let notice = "⇄ answered by 'sub' (sub-model), not 'metered' — the runtime fell back. \
                  'sub' is subscription: it adds nothing per token.";
    let expected: [(&str, &[&str]); 7] = [
        // Configured metered model: priced at its own rates.
        ("reply 1", &["  2000 tok · $0.018"]),
        // Fallback to the subscription model: announced, labelled, not priced.
        ("reply 2", &[notice, "  2000 tok · subscription"]),
        // Same fallback again: no second notice.
        ("reply 3", &["  2000 tok · subscription"]),
        // Unknown model: fail-closed upper estimate at the configured rates (#2620).
        (
            "reply 4",
            &["  2000 tok · <=$0.018 upper estimate, no rate for mystery-model"],
        ),
        // Back to the fallback after the unknown model: announced again.
        ("reply 5", &[notice, "  2000 tok · subscription"]),
        // Mixed turn reported under the subscription model: its metered share
        // is still billed, priced at its own rates (C1, `cost_by_share`).
        ("reply 6", &["  4000 tok · $0.018"]),
        // A metered fallback: announced, and the notice says the cost below
        // is now priced for it (the reverse of the subscription wording).
        (
            "reply 7",
            &[
                "⇄ answered by 'alt' (alt-model), not 'metered' — the runtime fell back. \
                 Cost below is now priced for 'alt'.",
                "  2000 tok · $0.003",
            ],
        ),
    ];
    let starts: Vec<usize> = expected
        .iter()
        .map(|(reply, _)| {
            stdout
                .find(reply)
                .unwrap_or_else(|| panic!("{reply} missing: {stdout}"))
        })
        .collect();
    for (i, (reply, lines)) in expected.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(stdout.len());
        assert!(starts[i] < end, "turns out of order: {stdout}");
        let block: Vec<&str> = stdout[starts[i]..end]
            .lines()
            .skip(1)
            .filter(|l| !l.trim().is_empty())
            .collect();
        assert_eq!(&block, lines, "{reply} block: {stdout}");
    }
    assert!(!stdout[..starts[0]].contains('⇄'), "{stdout}");
    // The streamed turn's reply came from its deltas alone, not again from
    // the final task.
    assert_eq!(stdout.matches("reply 2").count(), 1, "{stdout}");
}

/// #3089: a dial that fails must fail the command, with the error on stderr
/// so a script capturing stdout never mistakes it for the reply.
#[test]
fn piped_message_that_cannot_be_delivered_exits_nonzero() {
    let tmp = TempDir::new().unwrap();
    let mur_home = tmp.path().join(".mur");
    let bin_dir = TempDir::new().unwrap();
    mur_create(&mur_home, tmp.path(), bin_dir.path());
    // Live pid, but nothing listens on the socket.
    write_running_lock(&mur_home, &tmp.path().join("nobody.sock"));

    let out = run_plain(&mur_home, tmp.path(), bin_dir.path(), b"one\ntwo\n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(out.stdout.is_empty(), "stdout: {stdout}");
    assert!(stderr.contains("nobody.sock"), "stderr: {stderr}");
    assert!(stderr.contains("2 of 2 messages"), "stderr: {stderr}");
}

/// #3089: a task that comes back failed counts too, and one failure does not
/// stop the lines after it from being sent.
#[test]
fn piped_failed_task_exits_nonzero_after_sending_the_rest() {
    let tmp = TempDir::new().unwrap();
    let mur_home = tmp.path().join(".mur");
    let bin_dir = TempDir::new().unwrap();
    mur_create(&mur_home, tmp.path(), bin_dir.path());
    let sock = tmp.path().join("agent.sock");
    write_running_lock(&mur_home, &sock);
    spawn_scripted(
        sock,
        vec![
            Turn {
                deltas: &["partial"],
                usage: serde_json::Value::Null,
                error: Some("model exploded"),
            },
            Turn::plain(usage_of("some-model")),
        ],
    );

    let out = run_plain(&mur_home, tmp.path(), bin_dir.path(), b"one\ntwo\n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stderr.contains("model exploded"), "stderr: {stderr}");
    assert!(stderr.contains("1 of 2 messages"), "stderr: {stderr}");
    assert!(!stdout.contains("model exploded"), "stdout: {stdout}");
    // The cut-off reply keeps its own line; the next one starts clean.
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(&lines[..2], ["partial", "reply 2"], "stdout: {stdout}");
}

/// A refused call fails its turn, and the runtime carries the refusal along
/// the thread: a message that skipped that turn would leave it behind.
#[test]
fn a_message_continues_the_failed_turn_the_runtime_kept() {
    let tmp = TempDir::new().unwrap();
    let mur_home = tmp.path().join(".mur");
    let bin_dir = TempDir::new().unwrap();
    mur_create(&mur_home, tmp.path(), bin_dir.path());
    let sock = tmp.path().join("agent.sock");
    write_running_lock(&mur_home, &sock);
    let failed = |usage| Turn {
        deltas: &[],
        usage,
        error: Some("the call was denied"),
    };
    let continued = spawn_scripted(
        sock,
        vec![
            Turn::plain(usage_of("some-model")),
            failed(serde_json::json!({ "remembered": true })),
            // An older runtime drops a failed turn and says nothing.
            failed(serde_json::Value::Null),
            Turn::plain(usage_of("some-model")),
        ],
    );

    run_plain(&mur_home, tmp.path(), bin_dir.path(), b"a\nb\nc\nd\n");
    let continued = continued.lock().unwrap();
    let continued: Vec<_> = continued.iter().map(Option::as_deref).collect();
    assert_eq!(
        continued[1..],
        [Some("task-1"), Some("task-2"), Some("task-2")]
    );
}

/// Until a turn is kept, each message names the chat itself, so the runtime
/// still finds what was refused in a first turn that got lost.
#[test]
fn messages_name_their_chat_until_a_turn_is_kept() {
    let chat = || {
        let tmp = TempDir::new().unwrap();
        let mur_home = tmp.path().join(".mur");
        let bin_dir = TempDir::new().unwrap();
        mur_create(&mur_home, tmp.path(), bin_dir.path());
        let sock = tmp.path().join("agent.sock");
        write_running_lock(&mur_home, &sock);
        let lost = Turn {
            deltas: &[],
            usage: serde_json::Value::Null,
            error: Some("the connection was lost"),
        };
        let continued = spawn_scripted(sock, vec![lost, Turn::plain(usage_of("some-model"))]);
        run_plain(&mur_home, tmp.path(), bin_dir.path(), b"a\nb\n");
        let continued = continued.lock().unwrap().clone();
        assert_eq!(continued.len(), 2);
        assert_eq!(continued[0], continued[1]);
        continued[0].clone().expect("the chat's own id")
    };
    assert_ne!(chat(), chat(), "two chats are two conversations");
}

/// #3089: a message held back because the permanent instructions are over
/// budget was never delivered either.
#[test]
fn piped_message_blocked_by_the_instruction_budget_exits_nonzero() {
    let tmp = TempDir::new().unwrap();
    let mur_home = tmp.path().join(".mur");
    let bin_dir = TempDir::new().unwrap();
    mur_create(&mur_home, tmp.path(), bin_dir.path());
    let sock = tmp.path().join("agent.sock");
    write_running_lock(&mur_home, &sock);
    let seen = spawn_recorder(sock);
    // One distinct word per budgeted token is over it under any tokenizer.
    let body: String = (0..REQUIRED_BUDGET_TOKENS)
        .map(|i| format!("word{i} "))
        .collect();
    let mut note = note_manifest(&NoteSpec {
        name: "too-long",
        description: "over budget",
        body: &body,
        kind: NoteKind::Rule,
        publisher: "human:local",
    });
    set_injection_policy(&mut note, InjectionPolicy::Required);
    write_to_dir(&agent_skill_dir(&mur_home, AGENT).join("too-long"), &note).unwrap();

    let out = run_plain(&mur_home, tmp.path(), bin_dir.path(), b"one\n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert_eq!(
        out.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(out.stdout.is_empty(), "stdout: {stdout}");
    assert!(stderr.contains("1 of 1 messages"), "stderr: {stderr}");
    let seen = seen.lock().unwrap();
    assert!(
        seen.iter().all(|m| !m.starts_with("message/")),
        "got {seen:?}"
    );
}
