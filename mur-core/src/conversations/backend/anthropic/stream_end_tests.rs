//! A stream that fails or stops part-way must end in an error, so a partial
//! answer cannot pass for a complete one (#3217).

use super::*;
use futures::StreamExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "sk-test-0123456789";
const TEXT: &str =
    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half"}}"#;
const OVERLOADED: &str =
    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
const END: &str = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":7,"output_tokens":2}}"#;
const STOP: &str = r#"{"type":"message_stop"}"#;

/// `events` as complete SSE blocks.
fn sse(events: &[&str]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

/// The text, the usage and the error that `body` streams to a caller.
async fn run(body: String) -> (String, Option<Usage>, Option<anyhow::Error>) {
    let (text, usage, _, error) = run_all(body).await;
    (text, usage, error)
}

/// As [`run`], with whether the answer was marked as truncated.
async fn run_all(body: String) -> (String, Option<Usage>, bool, Option<anyhow::Error>) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;
    let request = ChatRequest {
        model: "claude-haiku-4-5",
        system: None,
        user: "hi",
        max_tokens: 16,
        temperature: None,
        stop: vec![],
        cache_system: false,
        cache_user_prefix: None,
    };
    let backend = AnthropicBackend::new(&server.uri(), KEY, Duration::from_secs(5));
    let mut stream = backend.generate_stream(request).await.unwrap();
    let (mut text, mut usage, mut truncated, mut error) = (String::new(), None, false, None);
    while let Some(chunk) = stream.next().await {
        assert!(error.is_none(), "nothing may follow an error");
        match chunk {
            Ok(c) => {
                text.push_str(&c.delta);
                usage = c.usage.or(usage);
                truncated |= c.truncated;
            }
            Err(e) => error = Some(e),
        }
    }
    (text, usage, truncated, error)
}

fn assert_failed(error: Option<anyhow::Error>, reason: &str) {
    let e = error.expect("the stream must end in an error");
    assert!(
        matches!(
            e.downcast_ref::<BackendError>(),
            Some(BackendError::StreamFailed { .. })
        ),
        "{e:?}"
    );
    assert!(e.to_string().contains(reason), "{e}");
}

#[tokio::test]
async fn an_error_event_after_text_ends_the_stream_in_an_error() {
    let (text, usage, error) = run(sse(&[TEXT, OVERLOADED])).await;
    assert_eq!(text, "half");
    assert!(usage.is_none());
    assert_failed(error, "overloaded_error: Overloaded");
}

#[tokio::test]
async fn an_error_event_before_any_text_is_an_error() {
    let (text, _, error) = run(sse(&[OVERLOADED])).await;
    assert_eq!(text, "");
    assert_failed(error, "overloaded_error: Overloaded");
}

/// The connection may close before the blank line that ends the event.
#[tokio::test]
async fn an_unterminated_error_event_still_gives_its_reason() {
    let (_, _, error) = run(format!("{}data: {OVERLOADED}", sse(&[TEXT]))).await;
    assert_failed(error, "overloaded_error: Overloaded");
}

/// An error is final even when the usage arrived first. The usage is dropped:
/// telemetry records a call that reports usage as a success.
#[tokio::test]
async fn an_error_event_after_the_usage_is_an_error() {
    let (_, usage, error) = run(sse(&[TEXT, END, OVERLOADED])).await;
    assert!(usage.is_none());
    assert_failed(error, "overloaded_error: Overloaded");
}

/// `event: error` is enough to know that the answer failed.
#[tokio::test]
async fn an_error_event_cut_off_part_way_is_an_error() {
    for data in ["", "data: ", &format!("data: {}", &OVERLOADED[..50])] {
        let body = format!("{}event: error\n{data}", sse(&[TEXT, END]));
        let (_, _, error) = run(body).await;
        assert_failed(error, "unknown error");
    }
}

#[tokio::test]
async fn an_error_event_without_details_is_an_error() {
    let (_, _, error) = run(sse(&[TEXT, r#"{"type":"error"}"#])).await;
    assert_failed(error, "unknown error");
}

#[tokio::test]
async fn a_secret_in_an_error_event_is_masked() {
    let event = format!(r#"{{"type":"error","error":{{"type":"bad","message":"key {KEY}"}}}}"#);
    let (_, _, error) = run(sse(&[TEXT, &event])).await;
    let shown = format!("{error:?} {:#}", error.as_ref().expect("an error"));
    assert!(!shown.contains(KEY), "{shown}");
    assert_failed(error, "bad: key");
}

/// Cut off between events, inside one, and before the first.
#[tokio::test]
async fn a_stream_cut_off_before_the_answer_ended_is_an_error() {
    let inside = format!("{}data: {}", sse(&[TEXT]), &TEXT[..40]);
    for body in [sse(&[TEXT]), inside, String::new()] {
        let (_, usage, error) = run(body).await;
        assert!(usage.is_none());
        assert_failed(error, "closed before the answer was complete");
    }
}

/// `message_delta` follows the last of the text, so nothing is missing when
/// only what comes after it is lost.
#[tokio::test]
async fn a_stream_cut_off_after_the_answer_ended_is_complete() {
    let partial_stop = format!("{}data: {}", sse(&[TEXT, END]), &STOP[..10]);
    let unterminated_stop = format!("{}data: {STOP}", sse(&[TEXT, END]));
    for body in [sse(&[TEXT, END]), partial_stop, unterminated_stop] {
        let (text, usage, error) = run(body).await;
        assert_eq!(text, "half");
        assert_eq!(usage.map(|u| u.output_tokens), Some(2));
        assert!(error.is_none(), "{error:?}");
    }
    let (_, _, error) = run(format!("{}data: {STOP}", sse(&[TEXT]))).await;
    assert!(error.is_none(), "{error:?}");
}

#[tokio::test]
async fn text_in_an_unterminated_last_event_is_kept() {
    let (text, _, error) = run(format!("{}data: {TEXT}", sse(&[TEXT]))).await;
    assert_eq!(text, "halfhalf");
    assert_failed(error, "closed before the answer was complete");
}

#[tokio::test]
async fn an_empty_usage_does_not_end_the_answer() {
    let (_, usage, error) = run(sse(&[TEXT, r#"{"type":"message_delta","usage":null}"#])).await;
    assert!(usage.is_none());
    assert_failed(error, "closed before the answer was complete");
}

/// The event name wins over data that says otherwise.
#[tokio::test]
async fn an_error_event_with_the_data_of_another_event_is_an_error() {
    for data in [TEXT, END, STOP] {
        for end in ["\n\n", ""] {
            let body = format!("{}event: error\ndata: {data}{end}", sse(&[TEXT]));
            let (text, usage, error) = run(body).await;
            assert_eq!(text, "half");
            assert!(usage.is_none());
            assert_failed(error, "unknown error");
        }
    }
}

/// Also when the connection closes before `message_stop`, or the usage is
/// missing.
#[tokio::test]
async fn only_the_max_tokens_reason_marks_the_answer_as_truncated() {
    let limit = END.replace("end_turn", "max_tokens");
    let no_usage = r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#;
    for (events, want) in [
        (&[TEXT, &limit, STOP][..], true),
        (&[TEXT, &limit], true),
        (&[TEXT, no_usage, STOP], true),
        (&[TEXT, END, STOP], false),
        (&[TEXT, STOP], false),
    ] {
        let (text, _, truncated, error) = run_all(sse(events)).await;
        assert!(error.is_none(), "{events:?}: {error:?}");
        assert_eq!((text.as_str(), truncated), ("half", want), "{events:?}");
    }
}
