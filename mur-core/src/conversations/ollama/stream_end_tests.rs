//! How a stream ends: complete, cut off at the token limit (#3229), or broken
//! off, which must be an error (#3237).

use super::*;
use crate::conversations::backend::ollama::OllamaBackend;
use crate::conversations::backend::{ChatBackend, ChatRequest};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

const TEXT: &str = r#"{"model":"m","response":"half","done":false}"#;
const DONE: &str = r#"{"model":"m","response":"","done":true}"#;

#[derive(Debug, Default, PartialEq)]
struct Outcome {
    text: String,
    output_tokens: Option<u64>,
    truncated: bool,
    error: Option<String>,
}

#[allow(clippy::await_holding_lock)]
async fn run(body: String) -> Outcome {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_OLLAMA_MOCK");
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    let mut stream = OllamaBackend::new(&server.uri(), Duration::from_secs(5))
        .generate_stream(ChatRequest {
            model: "m",
            system: None,
            user: "hi",
            max_tokens: 16,
            temperature: None,
            stop: vec![],
            cache_system: false,
            cache_user_prefix: None,
        })
        .await
        .unwrap();
    let mut got = Outcome::default();
    while let Some(chunk) = stream.next().await {
        assert!(got.error.is_none(), "nothing may follow an error");
        match chunk {
            Ok(c) => {
                got.text.push_str(&c.delta);
                got.output_tokens = c.usage.map(|u| u.output_tokens).or(got.output_tokens);
                got.truncated |= c.truncated;
            }
            Err(e) => got.error = Some(format!("{e:#}")),
        }
    }
    got
}

#[tokio::test]
async fn a_stream_that_ends_without_done_is_an_error() {
    // With and without the last line end, and before any text.
    for (body, text) in [
        (format!("{TEXT}\n"), "half"),
        (TEXT.to_string(), "half"),
        (String::new(), ""),
    ] {
        let got = run(body.clone()).await;
        assert_eq!(got.text, text, "{body:?}");
        let error = got.error.expect("the stream must end in an error");
        assert!(error.contains(CUT_OFF), "{body:?}: {error}");
    }
}

#[tokio::test]
async fn done_without_usage_or_a_line_end_is_complete() {
    for end in ["\n", ""] {
        let got = run(format!("{TEXT}\n{DONE}{end}")).await;
        let want = Outcome {
            text: "half".into(),
            ..Default::default()
        };
        assert_eq!(got, want, "line end {end:?}");
    }
}

#[tokio::test]
async fn nothing_after_done_is_read() {
    let got = run(format!("{TEXT}\n{DONE}\n{TEXT}\n")).await;
    assert_eq!((got.text.as_str(), got.error), ("half", None));
}

#[tokio::test]
async fn only_the_length_reason_marks_the_answer_as_truncated() {
    for (reason, truncated) in [("length", true), ("stop", false)] {
        for counts in ["", r#","prompt_eval_count":7,"eval_count":2"#] {
            let last = format!(
                r#"{{"model":"m","response":"","done":true,"done_reason":"{reason}"{counts}}}"#
            );
            let got = run(format!("{TEXT}\n{last}\n")).await;
            let want = Outcome {
                text: "half".into(),
                output_tokens: (!counts.is_empty()).then_some(2),
                truncated,
                error: None,
            };
            assert_eq!(got, want, "{last}");
        }
    }
}
