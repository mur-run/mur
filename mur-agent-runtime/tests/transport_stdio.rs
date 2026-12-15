use mur_agent_runtime::protocol::a2a_server::Dispatcher;
use mur_agent_runtime::transport::stdio::serve_stdio;
use serde_json::json;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex};
use tokio::sync::mpsc;

#[tokio::test]
async fn serves_dispatch_on_stdio_pipe() {
    let (mut client, server) = duplex(65536);
    let (server_read, server_write) = tokio::io::split(server);
    let (notif_tx, notif_rx) = mpsc::channel(16);
    let dispatcher = {
        use async_trait::async_trait;
        use mur_agent_runtime::protocol::a2a_server::{
            HandlerError, MethodHandler, RequestContext,
        };
        struct Ping;
        #[async_trait]
        impl MethodHandler for Ping {
            async fn handle(
                &self,
                _: Option<serde_json::Value>,
                _ctx: &RequestContext,
            ) -> Result<serde_json::Value, HandlerError> {
                Ok(json!({"pong": true}))
            }
        }
        let mut d = Dispatcher::new();
        d.register("ping", Box::new(Ping));
        d
    };
    tokio::spawn(serve_stdio(
        Arc::new(dispatcher),
        server_read,
        server_write,
        notif_rx,
    ));
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string() + "\n";
    client.write_all(req.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let resp: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(resp["result"]["pong"], true);
    drop(notif_tx);
}

/// A request-scoped frame (a v1 stream event, a delta) reaches this peer's
/// stdout ahead of the response that ends the request, and stdio hands the
/// handler a per-peer sink instead of the baked fan-out notifier.
#[tokio::test]
async fn request_frames_precede_the_response_on_stdio() {
    use async_trait::async_trait;
    use mur_agent_runtime::protocol::a2a_server::{HandlerError, MethodHandler, RequestContext};
    struct Streams;
    #[async_trait]
    impl MethodHandler for Streams {
        async fn handle(
            &self,
            _: Option<serde_json::Value>,
            ctx: &RequestContext,
        ) -> Result<serde_json::Value, HandlerError> {
            let n = ctx
                .notifier
                .clone()
                .ok_or_else(|| HandlerError::InvalidRequest("no per-peer sink".into()))?;
            for i in 0..3 {
                n.send(json!({"jsonrpc": "2.0", "id": ctx.request_id, "result": {"frame": i}}))
                    .await
                    .unwrap();
            }
            Ok(json!({"done": true}))
        }
    }
    let mut d = Dispatcher::new();
    d.register("stream", Box::new(Streams));

    let (mut client, server) = duplex(65536);
    let (server_read, server_write) = tokio::io::split(server);
    let (notif_tx, notif_rx) = mpsc::channel(16);
    tokio::spawn(serve_stdio(
        Arc::new(d),
        server_read,
        server_write,
        notif_rx,
    ));

    let req = json!({"jsonrpc": "2.0", "id": 9, "method": "stream"}).to_string() + "\n";
    client.write_all(req.as_bytes()).await.unwrap();
    let mut reader = BufReader::new(client);
    let mut got = Vec::new();
    for _ in 0..4 {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        got.push(serde_json::from_str::<serde_json::Value>(&line).unwrap());
    }
    for (i, v) in got[..3].iter().enumerate() {
        assert_eq!(v["id"], 9);
        assert_eq!(v["result"]["frame"], i);
    }
    assert_eq!(got[3]["id"], 9);
    assert_eq!(
        got[3]["result"]["done"], true,
        "response comes last: {got:?}"
    );
    drop(notif_tx);
}
