//! `mur ask` against a local Ollama server whose answer is incomplete.

use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

const NOTE: &str = "cut off at the token limit";
const ANSWER: &str = "The first half of an answer";
/// The size and value of the vectors `MUR_OLLAMA_MOCK=1` gives the archive.
const DIMENSIONS: usize = 1024;
const MOCK_VALUE: f32 = 0.1;

fn mur(home: &Path, args: &[&str], mock: bool) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mur"));
    cmd.args(args)
        .env("MUR_HOME", home.join(".mur"))
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("MUR_LLM_MOCK")
        .env_remove("MUR_OLLAMA_MOCK");
    if mock {
        cmd.env("MUR_OLLAMA_MOCK", "1");
    }
    cmd.output().unwrap()
}

/// An archive with one hit, and a server that streams [`ANSWER`] and then
/// `last_line`.
async fn setup(last_line: Option<Value>) -> (tempfile::TempDir, MockServer) {
    let server = MockServer::start().await;
    Mock::given(path("/api/embed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({ "embeddings": [vec![MOCK_VALUE; DIMENSIONS]] })),
        )
        .mount(&server)
        .await;
    let first = json!({ "model": "m", "response": ANSWER, "done": false });
    let body: String = [Some(first), last_line]
        .into_iter()
        .flatten()
        .map(|line| format!("{line}\n"))
        .collect();
    Mock::given(path("/api/generate"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let summaries = home.path().join(".mur/conversations/summary");
    std::fs::create_dir_all(&summaries).unwrap();
    let url = server.uri();
    std::fs::write(
        home.path().join(".mur/config.yaml"),
        format!(
            "embedding:\n  provider: ollama\n  ollama_endpoint: {url}\n  dimensions: {DIMENSIONS}\n\
             conversations:\n  ask:\n    summarize_hits_enabled: false\n    \
             backend:\n      provider: ollama\n      model: m\n      endpoint: {url}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        summaries.join("2026-04-21.md"),
        "---\nschema: 1\ndate: 2026-04-21\ngenerated_at: 2026-04-21T03:00:00Z\n\
         generated_by:\n  extractive_model: m\n  abstractive_model: m\n  mur_version: 3.5.0\n\
         duration_ms: 50\nconv_count: 1\nmsg_count: 1\nsources: [cc]\npattern_refs: []\n\
         keywords: [fact]\nlinks:\n  prev: null\n  next: null\nwarnings: []\n\
         input_content_sha: abc123\n---\n\n\
         ## Extractive spans\n\n[1] _{cc/c1 @L1}_:\n> a fact about the project\n\n\
         ## Abstractive narrative\n\nNarrative about facts.\n",
    )
    .unwrap();
    let reindex = mur(
        home.path(),
        &["conversations", "reindex", "--spans-only"],
        true,
    );
    assert!(reindex.status.success(), "{reindex:?}");
    (home, server)
}

fn done(reason: &str) -> Option<Value> {
    Some(json!({ "model": "m", "response": "", "done": true, "done_reason": reason }))
}

fn saved_turn(home: &Path) -> Value {
    let file = home.join(".mur/conversations/ask-session.jsonl");
    serde_json::from_str(std::fs::read_to_string(file).unwrap().trim()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_cut_off_at_the_limit_is_marked_everywhere() {
    for (reason, truncated) in [("length", true), ("stop", false)] {
        let (home, _server) = setup(done(reason)).await;

        let out = mur(home.path(), &["ask", "what was discussed?"], false);
        assert!(out.status.success(), "{out:?}");
        let shown = String::from_utf8(out.stdout).unwrap();
        assert!(shown.contains(ANSWER), "{shown}");
        assert_eq!(shown.contains(NOTE), truncated, "{reason}: {shown}");
        assert_eq!(saved_turn(home.path())["truncated"], truncated, "{reason}");

        let out = mur(
            home.path(),
            &["ask", "--json", "what was discussed?"],
            false,
        );
        assert!(out.status.success(), "{out:?}");
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reply["answer"], ANSWER);
        assert_eq!(reply["truncated"], truncated, "{reason}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_broke_off_fails_the_command() {
    let (home, _server) = setup(None).await;
    for args in [
        &["ask", "what was discussed?"][..],
        &["ask", "--json", "what was discussed?"],
    ] {
        let out = mur(home.path(), args, false);
        assert!(!out.status.success(), "{args:?}: {out:?}");
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(error.contains("before the answer was complete"), "{error}");
    }
}
