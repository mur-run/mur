//! Errors must not show a key held in the configured endpoint.

use super::*;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

const KEY: &str = "k-must-not-leak";

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn a_reply_with_the_key_in_the_wrong_place_does_not_show_it() {
    let mut envg = mur_common::test_env::EnvGuard::hold();
    envg.unset_var("MUR_OLLAMA_MOCK");
    // With a line end the stream parses a line, without one the remainder.
    for end in ["\n", ""] {
        let server = MockServer::start().await;
        let body = format!(r#"{{"response":"","model":"m","done":"{KEY}"}}{end}"#);
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let endpoint = format!("http://{}/{KEY}", server.address());
        let client = OllamaClient::new(&endpoint, Duration::from_secs(5));
        let req = || GenerateRequest {
            model: "m",
            prompt: "p",
            system: None,
            stream: false,
            options: GenerateOptions::default(),
        };
        let whole = client.generate(req()).await.unwrap_err();
        let mut stream = client.generate_stream(req()).await.unwrap();
        let streamed = stream.next().await.unwrap().unwrap_err();
        for e in [whole, streamed] {
            let text = format!("{e:#}\n{e:?}");
            assert!(!text.contains(KEY), "{text}");
            assert!(text.contains("expected a boolean"), "{text}");
        }
    }
}
