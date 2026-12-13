use async_trait::async_trait;
use mur_agent_runtime::protocol::a2a_server::{
    Dispatcher, HandlerError, MethodHandler, RequestContext,
};
use mur_common::JsonRpcRequest;
use serde_json::{Value, json};

struct Echo;

#[async_trait]
impl MethodHandler for Echo {
    async fn handle(
        &self,
        params: Option<Value>,
        _ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        Ok(params.unwrap_or(json!(null)))
    }
}

#[tokio::test]
async fn dispatches_known_method() {
    let mut d = Dispatcher::new();
    d.register("echo", Box::new(Echo));
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: "echo".into(),
        params: Some(json!("hi")),
        a2a_version: None,
    };
    let resp = d.dispatch(req, &RequestContext::none()).await.unwrap();
    assert_eq!(resp.result, Some(json!("hi")));
    assert!(resp.error.is_none());
}

#[tokio::test]
async fn returns_method_not_found_with_code_neg32601() {
    let d = Dispatcher::new();
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(2)),
        method: "nope".into(),
        params: None,
        a2a_version: None,
    };
    let resp = d.dispatch(req, &RequestContext::none()).await.unwrap();
    assert_eq!(resp.error.as_ref().unwrap().code, -32601);
}

#[tokio::test]
async fn maps_handler_error_to_custom_code() {
    struct Fails;
    #[async_trait]
    impl MethodHandler for Fails {
        async fn handle(
            &self,
            _p: Option<Value>,
            _ctx: &RequestContext,
        ) -> Result<Value, HandlerError> {
            Err(HandlerError::CommunicationDenied("caller_x".into()))
        }
    }
    let mut d = Dispatcher::new();
    d.register("x", Box::new(Fails));
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(3)),
        method: "x".into(),
        params: None,
        a2a_version: None,
    };
    let resp = d.dispatch(req, &RequestContext::none()).await.unwrap();
    assert_eq!(resp.error.as_ref().unwrap().code, -32011);
}

/// Handler that fails with a fixed error, to read back the wire code.
struct FailsWith(fn() -> HandlerError);

#[async_trait]
impl MethodHandler for FailsWith {
    async fn handle(
        &self,
        _p: Option<Value>,
        _ctx: &RequestContext,
    ) -> Result<Value, HandlerError> {
        Err((self.0)())
    }
}

async fn call_declaring(
    d: &Dispatcher,
    method: &str,
    a2a_version: Option<&str>,
) -> mur_common::JsonRpcResponse {
    let req = JsonRpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(7)),
        method: method.into(),
        params: None,
        a2a_version: a2a_version.map(str::to_string),
    };
    d.dispatch(req, &RequestContext::none()).await.unwrap()
}

#[tokio::test]
async fn a_caller_that_declares_no_version_keeps_the_legacy_codes() {
    let mut d = Dispatcher::new();
    d.register(
        "gone",
        Box::new(FailsWith(|| HandlerError::TaskNotFound("t1".into()))),
    );
    d.register(
        "settled",
        Box::new(FailsWith(|| {
            HandlerError::TaskAlreadyCompleted("t1".into())
        })),
    );
    for declared in [None, Some(""), Some("0.3")] {
        let gone = call_declaring(&d, "gone", declared).await;
        let err = gone.error.unwrap();
        assert_eq!(err.code, -32000, "declared {declared:?}");
        assert!(err.data.is_none(), "legacy data stays as it was");
        let settled = call_declaring(&d, "settled", declared).await;
        assert_eq!(settled.error.unwrap().code, -32001, "declared {declared:?}");
    }
}

#[tokio::test]
async fn a_v1_caller_gets_the_a2a_codes_and_an_error_info_array() {
    let mut d = Dispatcher::new();
    d.register(
        "gone",
        Box::new(FailsWith(|| HandlerError::TaskNotFound("t1".into()))),
    );
    d.register(
        "settled",
        Box::new(FailsWith(|| {
            HandlerError::TaskAlreadyCompleted("t1".into())
        })),
    );
    let err = call_declaring(&d, "gone", Some("1.0")).await.error.unwrap();
    assert_eq!(err.code, -32001, "TaskNotFoundError");
    let data = err.data.expect("v1 carries an ErrorInfo array");
    let info = &data.as_array().expect("data is an array")[0];
    assert_eq!(info["@type"], "type.googleapis.com/google.rpc.ErrorInfo");
    assert_eq!(info["reason"], "TASK_NOT_FOUND");
    assert_eq!(info["domain"], "a2a-protocol.org");

    // -32001 means "not found" to a v1 caller, so "already settled" moves.
    let err = call_declaring(&d, "settled", Some("1.0"))
        .await
        .error
        .unwrap();
    assert_eq!(err.code, -32040);
    assert_eq!(err.data.unwrap()[0]["reason"], "TASK_ALREADY_SETTLED");
}

#[tokio::test]
async fn a_v1_caller_keeps_the_mur_extension_codes() {
    let mut d = Dispatcher::new();
    d.register(
        "denied",
        Box::new(FailsWith(|| HandlerError::CommunicationDenied("c".into()))),
    );
    let err = call_declaring(&d, "denied", Some("1.0"))
        .await
        .error
        .unwrap();
    assert_eq!(err.code, -32011, "extension codes do not move");
    let info = &err.data.unwrap()[0];
    assert_eq!(info["domain"], "mur.run");
}

#[tokio::test]
async fn an_unsupported_declared_version_is_refused_with_32009() {
    let mut d = Dispatcher::new();
    d.register("echo", Box::new(Echo));
    let err = call_declaring(&d, "echo", Some("2.0")).await.error.unwrap();
    assert_eq!(err.code, -32009, "VersionNotSupportedError");
    assert_eq!(err.data.unwrap()[0]["reason"], "VERSION_NOT_SUPPORTED");
}
