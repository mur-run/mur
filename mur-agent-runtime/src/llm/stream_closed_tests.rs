//! A stream that CLOSES before the model said it was done.
//!
//! `stream_idle_tests` covers the connection that goes quiet and stays open
//! (`Step::Stall`). This is the other ending: the peer closes the socket
//! cleanly part-way through a reply. A proxy restart, a load balancer's idle
//! cut and an upstream crash all look like this. The body simply ends, with
//! no error from the HTTP client, so only the protocol can tell a finished
//! reply from a cut one: a finished Anthropic stream carries a
//! `message_delta` with a `stop_reason`, a finished OpenAI stream a
//! `finish_reason` or `[DONE]`, a finished Ollama stream `"done":true`.
//!
//! Same harness and the same real clock as `stream_idle_tests`; see its
//! module note. Nothing here waits: every script ends by closing.

use super::stream_idle_tests::{
    Step, anthropic, drain, ollama, openai, req, serve, set_bounds, sink,
};
use super::{LlmClient, LlmError, StopReason};

const TEXT_HALF: &str = "data: {\"type\":\"content_block_delta\",\"delta\":\
                         {\"type\":\"text_delta\",\"text\":\"half an answer\"}}\n\n";

/// The reply was cut: text arrived, then the socket closed with no
/// `stop_reason` and no `message_stop`. It must not come back as a finished
/// answer.
#[tokio::test]
async fn anthropic_a_stream_closed_before_its_stop_reason_is_interrupted() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![
        Step::Send(
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":\
             {\"input_tokens\":900,\"output_tokens\":1}}}\n\n",
        ),
        Step::Send(TEXT_HALF),
    ])
    .await;
    let (tx, mut rx) = sink();
    let resp = anthropic(addr)
        .generate_stream(req(), tx)
        .await
        .expect("the partial text is kept");
    assert_eq!(resp.text, "half an answer");
    assert_eq!(
        resp.stop_reason,
        StopReason::Interrupted,
        "no stop_reason arrived, so the model never said it was done"
    );
    assert_eq!(drain(&mut rx).len(), 1);
}

/// A tool call whose arguments were still arriving when the socket closed
/// never appears, and the text before it is marked cut, not finished.
#[tokio::test]
async fn anthropic_a_stream_closed_mid_tool_arguments_is_interrupted() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![
        Step::Send(TEXT_HALF),
        Step::Send(
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":\
             {\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\",\"input\":{}}}\n\n",
        ),
        Step::Send(
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":\
             {\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"rm \"}}\n\n",
        ),
    ])
    .await;
    let (tx, _rx) = sink();
    let resp = anthropic(addr)
        .generate_stream(req(), tx)
        .await
        .expect("the partial text is kept");
    assert!(resp.tool_calls.is_empty(), "{:?}", resp.tool_calls);
    assert_eq!(resp.stop_reason, StopReason::Interrupted);
}

/// A tool call that was complete when the socket closed is the model's own
/// call and is kept. Marked `Interrupted`, the task runner runs it, as it
/// does after an idle interruption. It used to come back as `EndTurn`, and
/// the loop ends an `EndTurn` turn without running its calls.
#[tokio::test]
async fn anthropic_a_stream_closed_after_a_complete_tool_call_keeps_it() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![
        Step::Send(TEXT_HALF),
        Step::Send(
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":\
             {\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\",\"input\":{}}}\n\n",
        ),
        Step::Send(
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":\
             {\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"ls\\\"}\"}}\n\n",
        ),
        Step::Send("data: {\"type\":\"content_block_stop\",\"index\":1}\n\n"),
    ])
    .await;
    let (tx, _rx) = sink();
    let resp = anthropic(addr)
        .generate_stream(req(), tx)
        .await
        .expect("ok");
    assert_eq!(resp.tool_calls.len(), 1, "{:?}", resp.tool_calls);
    assert_eq!(
        resp.tool_calls[0].input,
        serde_json::json!({"command": "ls"})
    );
    assert_eq!(resp.stop_reason, StopReason::Interrupted);
}

/// The provider reported an error inside the stream after some text, then
/// closed. Same rule: what arrived is kept and marked cut.
#[tokio::test]
async fn anthropic_an_error_event_after_text_is_interrupted() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![
        Step::Send(TEXT_HALF),
        Step::Send(
            "event: error\ndata: {\"type\":\"error\",\"error\":\
             {\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
        ),
    ])
    .await;
    let (tx, _rx) = sink();
    let resp = anthropic(addr)
        .generate_stream(req(), tx)
        .await
        .expect("the partial text is kept");
    assert_eq!(resp.text, "half an answer");
    assert_eq!(resp.stop_reason, StopReason::Interrupted);
}

/// Closed with nothing assembled is NOT changed by this: it stays the
/// `empty streamed response` error. That text carries the evidence (here, no
/// `stop_reason` and no `message_stop`), and the task runner matches on it to
/// retry the call once. Nothing reached the sink, so a retry duplicates
/// nothing.
#[tokio::test]
async fn anthropic_a_stream_closed_before_any_content_is_still_an_empty_stream() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![Step::Send(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":\
         {\"input_tokens\":900,\"output_tokens\":1}}}\n\n",
    )])
    .await;
    let (tx, mut rx) = sink();
    let err = anthropic(addr)
        .generate_stream(req(), tx)
        .await
        .unwrap_err();
    match err {
        LlmError::InvalidResponse(m) => {
            assert!(m.starts_with("empty streamed response"), "{m}");
            assert!(m.contains("stop_reason=none"), "{m}");
            assert!(m.contains("message_stop=false"), "{m}");
        }
        other => panic!("expected the empty-stream error, got {other:?}"),
    }
    assert!(drain(&mut rx).is_empty());
}

/// The control: a reply that did say it was done is untouched, with or
/// without a trailing `message_stop`. `stream_idle_tests` ends its streams on
/// `message_delta` alone, and a gateway may drop the last frame.
#[tokio::test]
async fn anthropic_a_stream_with_a_stop_reason_is_finished() {
    let _bounds = set_bounds(30, 30);
    for tail in ["", "data: {\"type\":\"message_stop\"}\n\n"] {
        let addr = serve(vec![
            Step::Send(TEXT_HALF),
            Step::Send(
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
            ),
            Step::Send(tail),
        ])
        .await;
        let (tx, _rx) = sink();
        let resp = anthropic(addr)
            .generate_stream(req(), tx)
            .await
            .expect("ok");
        assert_eq!(resp.stop_reason, StopReason::EndTurn, "tail={tail:?}");
    }
}

// ── OpenAI-compatible ───────────────────────────────────────────────────────

const OPENAI_HALF: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"half an answer\"}}]}\n\n";

/// Text, then the socket closes with no `finish_reason` and no `[DONE]`.
#[tokio::test]
async fn openai_a_stream_closed_before_its_finish_reason_is_interrupted() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![Step::Send(OPENAI_HALF)]).await;
    let (tx, mut rx) = sink();
    let resp = openai(addr)
        .generate_stream(req(), tx)
        .await
        .expect("the partial text is kept");
    assert_eq!(resp.text, "half an answer");
    assert_eq!(resp.stop_reason, StopReason::Interrupted);
    assert_eq!(drain(&mut rx).len(), 1);
}

/// A call whose arguments were still arriving when the socket closed is
/// dropped, as it is when the stream goes idle. It used to come back with
/// `{}` as its input, on a reply marked `EndTurn`.
#[tokio::test]
async fn openai_a_stream_closed_mid_tool_arguments_drops_the_call() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![
        Step::Send(OPENAI_HALF),
        Step::Send(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\
             \"id\":\"c1\",\"function\":{\"name\":\"bash\",\
             \"arguments\":\"{\\\"command\\\":\\\"rm \"}}]}}]}\n\n",
        ),
    ])
    .await;
    let (tx, _rx) = sink();
    let resp = openai(addr)
        .generate_stream(req(), tx)
        .await
        .expect("the partial text is kept");
    assert!(resp.tool_calls.is_empty(), "{:?}", resp.tool_calls);
    assert_eq!(resp.stop_reason, StopReason::Interrupted);
}

/// Nothing assembled: not changed. It stays the empty-stream error, which the
/// task runner retries once; a server that answered with a body that is not an
/// event stream also lands here and should not be reported as a timeout.
#[tokio::test]
async fn openai_a_stream_closed_before_any_content_is_still_an_empty_stream() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![Step::Send(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
    )])
    .await;
    let (tx, mut rx) = sink();
    let err = openai(addr).generate_stream(req(), tx).await.unwrap_err();
    assert!(
        matches!(&err, LlmError::InvalidResponse(m) if m.starts_with("empty streamed response")),
        "{err:?}"
    );
    assert!(drain(&mut rx).is_empty());
}

/// The controls: either terminator alone finishes the reply. Some servers
/// send `[DONE]` without a `finish_reason`, and some the reverse.
#[tokio::test]
async fn openai_a_stream_with_either_terminator_is_finished() {
    let _bounds = set_bounds(30, 30);
    for tail in [
        "data: [DONE]\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    ] {
        let addr = serve(vec![Step::Send(OPENAI_HALF), Step::Send(tail)]).await;
        let (tx, _rx) = sink();
        let resp = openai(addr).generate_stream(req(), tx).await.expect("ok");
        assert_eq!(resp.stop_reason, StopReason::EndTurn, "tail={tail:?}");
    }
}

/// What `mur-model-gateway` sends on its Codex route when the upstream ends
/// before `response.completed`: an error object, then the `[DONE]` it writes
/// at the end of every stream.
const OPENAI_ERROR_THEN_DONE: &str = "data: {\"error\":{\"message\":\"codex stream ended before the response completed\",\
     \"type\":\"upstream_error\"}}\n\ndata: [DONE]\n\n";

/// An error object inside the stream means the reply was cut, even when a
/// `[DONE]` follows it: the `[DONE]` there only closes the stream.
#[tokio::test]
async fn openai_an_error_object_before_done_is_interrupted() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![
        Step::Send(OPENAI_HALF),
        Step::Send(OPENAI_ERROR_THEN_DONE),
    ])
    .await;
    let (tx, mut rx) = sink();
    let resp = openai(addr)
        .generate_stream(req(), tx)
        .await
        .expect("the partial text is kept");
    assert_eq!(resp.text, "half an answer");
    assert_eq!(
        resp.stop_reason,
        StopReason::Interrupted,
        "the server reported an error, so the model never finished"
    );
    assert_eq!(drain(&mut rx).len(), 1);
}

/// With nothing assembled the reply is still an error, and it says what the
/// server said instead of only that the stream was empty. The prefix stays:
/// the task runner retries on it.
#[tokio::test]
async fn openai_an_error_object_with_no_content_reports_the_servers_message() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![Step::Send(OPENAI_ERROR_THEN_DONE)]).await;
    let (tx, mut rx) = sink();
    let err = openai(addr).generate_stream(req(), tx).await.unwrap_err();
    assert!(
        matches!(&err, LlmError::InvalidResponse(m)
            if m.starts_with("empty streamed response")
                && m.contains("codex stream ended before the response completed")),
        "{err:?}"
    );
    assert!(drain(&mut rx).is_empty());
}

/// A call that was complete before the error still runs, as it does when the
/// stream closes or goes idle. One whose arguments had not finished is
/// dropped.
#[tokio::test]
async fn openai_an_error_object_keeps_a_complete_tool_call_and_drops_a_partial_one() {
    const COMPLETE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\
         \"id\":\"c1\",\"function\":{\"name\":\"bash\",\
         \"arguments\":\"{\\\"command\\\":\\\"ls\\\"}\"}}]}}]}\n\n";
    const PARTIAL: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\
         \"id\":\"c1\",\"function\":{\"name\":\"bash\",\
         \"arguments\":\"{\\\"command\\\":\\\"rm \"}}]}}]}\n\n";
    let _bounds = set_bounds(30, 30);
    for (call, kept) in [(COMPLETE, 1), (PARTIAL, 0)] {
        let addr = serve(vec![
            Step::Send(OPENAI_HALF),
            Step::Send(call),
            Step::Send(OPENAI_ERROR_THEN_DONE),
        ])
        .await;
        let (tx, _rx) = sink();
        let resp = openai(addr)
            .generate_stream(req(), tx)
            .await
            .expect("the partial reply is kept");
        assert_eq!(resp.stop_reason, StopReason::Interrupted, "{call}");
        assert_eq!(resp.tool_calls.len(), kept, "{call}: {:?}", resp.tool_calls);
    }
}

/// The control: a chunk that carries an `error` member with nothing in it is
/// an ordinary chunk, and the reply it belongs to is finished.
#[tokio::test]
async fn openai_an_empty_error_member_does_not_cut_the_reply() {
    let _bounds = set_bounds(30, 30);
    for member in ["null", "{}", "\"\""] {
        let chunk = format!(
            "data: {{\"error\":{member},\"choices\":[{{\"index\":0,\
             \"delta\":{{\"content\":\"a whole answer\"}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: [DONE]\n\n"
        );
        let addr = serve(vec![Step::Send(chunk.leak())]).await;
        let (tx, _rx) = sink();
        let resp = openai(addr).generate_stream(req(), tx).await.expect("ok");
        assert_eq!(resp.text, "a whole answer", "error={member}");
        assert_eq!(resp.stop_reason, StopReason::EndTurn, "error={member}");
    }
}

// ── Ollama ──────────────────────────────────────────────────────────────────

/// Text, then the socket closes with no `"done":true` line.
#[tokio::test]
async fn ollama_a_stream_closed_before_done_is_interrupted() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![Step::Send(
        "{\"message\":{\"content\":\"half an answer\"}}\n",
    )])
    .await;
    let (tx, mut rx) = sink();
    let resp = ollama(addr)
        .generate_stream(req(), tx)
        .await
        .expect("the partial text is kept");
    assert_eq!(resp.text, "half an answer");
    assert_eq!(resp.stop_reason, StopReason::Interrupted);
    assert_eq!(drain(&mut rx).len(), 1);
}

/// Nothing assembled: not changed, as for the other two clients.
#[tokio::test]
async fn ollama_a_stream_closed_before_any_content_is_still_an_empty_stream() {
    let _bounds = set_bounds(30, 30);
    let addr = serve(vec![Step::Send("{\"message\":{\"content\":\"\"}}\n")]).await;
    let (tx, mut rx) = sink();
    let err = ollama(addr).generate_stream(req(), tx).await.unwrap_err();
    assert!(
        matches!(&err, LlmError::InvalidResponse(m) if m.starts_with("empty streamed response")),
        "{err:?}"
    );
    assert!(drain(&mut rx).is_empty());
}

/// The control, including the case the reader already allows for: a server
/// (or a proxy that ignored `stream: true`) sends one whole JSON object with
/// no trailing newline. It says `done`, so it is a finished reply.
#[tokio::test]
async fn ollama_a_stream_that_says_done_is_finished() {
    let _bounds = set_bounds(30, 30);
    for body in [
        "{\"message\":{\"content\":\"whole\"}}\n{\"done\":true}\n",
        "{\"message\":{\"content\":\"whole\"},\"done\":true}",
    ] {
        let addr = serve(vec![Step::Send(body)]).await;
        let (tx, _rx) = sink();
        let resp = ollama(addr).generate_stream(req(), tx).await.expect("ok");
        assert_eq!(resp.text, "whole");
        assert_eq!(resp.stop_reason, StopReason::EndTurn, "body={body:?}");
    }
}
