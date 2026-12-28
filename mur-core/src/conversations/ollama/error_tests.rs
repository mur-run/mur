//! What a failed call may say: the server, never the key its URL holds.

use super::*;

const KEY: &str = "k-must-not-leak";

/// Both ways of calling the endpoint, as every text a caller may log.
#[allow(clippy::await_holding_lock)]
async fn failures(addr: std::net::SocketAddr) -> Vec<String> {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_OLLAMA_MOCK");
    let client = OllamaClient::new(
        &format!("http://user:{KEY}@{addr}/{KEY}"),
        Duration::from_secs(2),
    );
    let req = || GenerateRequest {
        model: "m",
        prompt: "p",
        system: None,
        stream: false,
        options: GenerateOptions::default(),
    };
    [
        client.generate(req()).await.unwrap_err(),
        client.generate_stream(req()).await.err().unwrap(),
    ]
    .iter()
    .map(|e| format!("{e:#}\n{e:?}"))
    .collect()
}

#[tokio::test]
async fn a_dead_endpoint_is_named_without_its_key() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    for text in failures(addr).await {
        assert!(!text.contains(KEY), "{text}");
        assert!(text.contains(&addr.to_string()), "{text}");
    }
}

#[tokio::test]
async fn an_error_page_that_repeats_the_url_does_not_show_the_key() {
    use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(|r: &Request| {
            ResponseTemplate::new(502).set_body_string(format!("bad gateway: {}", r.url))
        })
        .mount(&server)
        .await;
    for text in failures(*server.address()).await {
        assert!(!text.contains(KEY), "{text}");
        assert!(text.contains("bad gateway"), "lost the reason: {text}");
    }
}
