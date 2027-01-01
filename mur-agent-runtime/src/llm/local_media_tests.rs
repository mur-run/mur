use super::*;
use httpmock::prelude::*;
use mur_common::model::{BillingMode, RoleEntry};

fn entry(provider: &str, base_url: &str) -> ModelEntry {
    ModelEntry {
        provider: provider.into(),
        model: "seer".into(),
        base_url: Some(base_url.into()),
        billing: Some(BillingMode::Local),
        ..Default::default()
    }
}

fn model(entry: &ModelEntry) -> Result<LocalMediaModel, LocalMediaError> {
    LocalMediaModel::from_entry("m", entry, Path::new("/nonexistent"))
}

fn answer(text: &str) -> Value {
    json!({ "choices": [{ "message": { "content": text } }] })
}

fn question(png: Option<&[u8]>) -> Ask<'_> {
    Ask {
        system: Some("be brief"),
        text: "what is this?",
        png,
        max_tokens: 9,
        temperature: None,
        timeout: Duration::from_secs(5),
    }
}

#[test]
fn a_gateway_or_a_remote_server_is_refused() {
    // What `mur-model-gateway` entries look like: loopback, but a cloud model.
    let mut gateway = entry("claude", "http://127.0.0.1:8088/v1");
    gateway.billing = Some(BillingMode::Subscription);
    let mut unmarked = entry("openai", "http://127.0.0.1:8088/v1");
    unmarked.billing = None;
    for (refused, why) in [
        (gateway, "is a gateway"),
        (unmarked, "billing: local"),
        (
            entry("openai", "http://192.168.1.10:8000/v1"),
            "does not run on this machine",
        ),
        (
            entry("openai", "http://127.0.0.1.evil.test/v1"),
            "does not run on this machine",
        ),
    ] {
        let e = model(&refused).unwrap_err().to_string();
        assert!(e.contains(why), "{refused:?}: {e}");
    }
}

#[test]
fn a_local_server_is_accepted_by_billing_or_by_vendor() {
    let billed = entry("openai", "http://127.0.0.1:8000/v1/");
    assert_eq!(model(&billed).unwrap().base_url, "http://127.0.0.1:8000/v1");
    let mut vendor = entry("openai", "http://localhost:1234/v1");
    vendor.billing = None;
    vendor.vendor = Some("lmstudio".into());
    assert!(model(&vendor).is_ok());
}

#[test]
fn ollama_is_dialled_at_v1_and_its_cloud_names_are_refused() {
    for base in ["http://127.0.0.1:11434", "http://127.0.0.1:11434/v1/"] {
        let m = model(&entry("ollama", base)).unwrap();
        assert_eq!(m.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(m.ollama.get().unwrap(), "http://127.0.0.1:11434");
    }
    for (name, cloud) in [
        ("gpt-oss:20b-cloud", true),
        ("gpt-oss:20b:cloud", true),
        ("glm-5:Cloud", true),
        ("qwen3-vl:8b", false),
        ("my-cloud-model", false),
        ("foo:bar-cloud/baz", false),
    ] {
        let mut e = entry("ollama", "http://127.0.0.1:11434");
        e.model = name.into();
        assert_eq!(model(&e).is_err(), cloud, "{name}");
    }
}

#[tokio::test]
async fn an_ollama_model_that_runs_elsewhere_or_is_missing_is_refused() {
    for (status, shown, why) in [
        (
            200,
            json!({ "remote_host": "https://ollama.com:443", "remote_model": "x" }),
            "another machine",
        ),
        (
            404,
            json!({ "error": "model 'seer' not found" }),
            "ollama pull seer",
        ),
    ] {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/api/show")
                .json_body(json!({ "model": "seer" }));
            then.status(status).json_body(shown);
        });
        let m = model(&entry("ollama", &server.base_url())).unwrap();
        let e = m.check().await.unwrap_err().to_string();
        assert!(e.contains(why), "{e}");
    }
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/api/show");
        then.status(200)
            .json_body(json!({ "details": {}, "capabilities": ["vision"] }));
    });
    let m = model(&entry("ollama", &server.base_url())).unwrap();
    assert_eq!(m.check().await, Ok(()));
}

/// `provider: openai` names the protocol, so an entry can point at Ollama
/// without saying so.
#[tokio::test]
async fn ollama_is_recognised_whatever_the_entry_calls_it() {
    let version = json!({ "version": "0.9.0" });
    let remote = json!({ "remote_host": "https://ollama.com:443", "remote_model": "x" });
    let local = json!({ "details": {}, "capabilities": ["vision"] });
    let unknown = json!({ "error": "not found" });
    for (what, (version_status, version), (show_status, shown), refused) in [
        ("cloud", (200, &version), (200, &remote), true),
        ("local", (200, &version), (200, &local), false),
        ("cannot tell", (200, &version), (500, &unknown), true),
        // Something in front of Ollama may hide the page that tells.
        ("hidden page", (200, &version), (404, &unknown), true),
        ("made-up page", (200, &version), (200, &json!({})), true),
        // Some servers answer 200 to every path.
        ("always 200", (200, &unknown), (200, &unknown), false),
        ("any other", (404, &unknown), (404, &unknown), false),
    ] {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/api/version");
            then.status(version_status).json_body(version.clone());
        });
        server.mock(|when, then| {
            when.method(POST)
                .path("/api/show")
                .json_body(json!({ "model": "seer" }));
            then.status(show_status).json_body(shown.clone());
        });
        let m = model(&entry("openai", &server.url("/v1"))).unwrap();
        assert_eq!(m.check().await.is_err(), refused, "{what}");
    }
    let mut named = entry("openai", "http://127.0.0.1:11434/v1");
    named.model = "gpt-oss:20b-cloud".into();
    assert!(model(&named).is_err());
}

/// Only a server that says it has no version page is known not to be Ollama.
#[tokio::test]
async fn a_server_that_does_not_say_what_it_is_is_refused() {
    for (status, refused) in [
        (404, false),
        (405, false),
        (501, false),
        (302, true),
        (401, true),
        (403, true),
        (500, true),
        (503, true),
    ] {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(GET).path("/api/version");
            then.status(status);
        });
        let m = model(&entry("openai", &server.url("/v1"))).unwrap();
        let checked = m.check().await;
        assert_eq!(checked.is_err(), refused, "{status}: {checked:?}");
        if let Err(e) = checked {
            assert!(e.to_string().contains(&status.to_string()), "{e}");
        }
    }
}

/// The error is put in the conversation, which a cloud model may read.
#[cfg(unix)]
#[tokio::test]
async fn a_key_that_cannot_be_read_does_not_show_its_command() {
    let mut keyed = entry("openai", "http://127.0.0.1:1/v1");
    for cmd in [
        "false --token=hunter2",
        "/nonexistent/vault --token=hunter2",
    ] {
        keyed.secret = Some(mur_common::secret::SecretRef::Cmd(cmd.into()));
        let m = model(&keyed).unwrap();
        for e in [
            m.check().await.unwrap_err(),
            m.load().await.unwrap_err(),
            m.ask(question(None)).await.unwrap_err(),
            m.clone().with_key_read().unwrap_err(),
        ] {
            // Under the id that `models.yaml` has it, so it can be found there.
            assert!(
                matches!(&e, LocalMediaError::Key { model, .. } if model == "m"),
                "{e:?}"
            );
            assert!(!format!("{e} {e:?}").contains("hunter2"), "{e:?}");
        }
    }
}

/// Ollama behind a proxy that wants the entry's key.
#[cfg(unix)]
#[tokio::test]
async fn the_key_is_sent_with_the_check() {
    let server = MockServer::start();
    let with_key = |when: httpmock::When| when.header("authorization", "Bearer k");
    server.mock(|when, then| {
        with_key(when.method(GET).path("/api/version"));
        then.status(200).json_body(json!({ "version": "0.9.0" }));
    });
    let mut local = server.mock(|when, then| {
        with_key(when.method(POST).path("/api/show"));
        then.status(200)
            .json_body(json!({ "details": {}, "capabilities": ["vision"] }));
    });
    server.mock(|when, then| {
        with_key(when.method(POST).path("/v1/chat/completions"));
        then.status(200).json_body(answer("a cat"));
    });
    let mut keyed = entry("openai", &server.url("/v1"));
    keyed.secret = Some(mur_common::secret::SecretRef::Cmd("echo k".into()));
    let m = model(&keyed).unwrap();
    assert_eq!(m.check().await, Ok(()));
    assert_eq!(m.ask(question(Some(b"png"))).await.unwrap(), "a cat");

    local.delete();
    server.mock(|when, then| {
        with_key(when.method(POST).path("/api/show"));
        then.status(200)
            .json_body(json!({ "remote_host": "https://ollama.com:443", "remote_model": "x" }));
    });
    let m = model(&keyed).unwrap();
    let e = m.check().await.unwrap_err();
    assert!(e.to_string().contains("another machine"), "{e}");
}

#[tokio::test]
async fn an_ollama_the_entry_does_not_name_gets_its_own_thinking_switch() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(GET).path("/api/version");
        then.status(200).json_body(json!({ "version": "0.9.0" }));
    });
    server.mock(|when, then| {
        when.method(POST).path("/api/show");
        then.status(200)
            .json_body(json!({ "details": {}, "capabilities": ["vision"] }));
    });
    let mut unnamed = entry("openai", &server.url("/v1"));
    unnamed.model = "qwen3-vl:8b".into();
    let m = model(&unnamed).unwrap();
    assert_eq!(m.check().await, Ok(()));
    let body = m.body(&question(None));
    assert_eq!(body["reasoning_effort"], "none");
    assert!(body.get("chat_template_kwargs").is_none());
}

#[tokio::test]
async fn a_server_that_is_down_is_named() {
    // Port 1 is reserved and nothing listens there.
    let m = model(&entry("openai", "http://user:s3cret@127.0.0.1:1/v1")).unwrap();
    for e in [
        m.check().await.unwrap_err(),
        m.ask(question(None)).await.unwrap_err(),
    ] {
        let LocalMediaError::Unreachable { .. } = &e else {
            panic!("{e:?}");
        };
        let e = e.to_string();
        assert!(e.contains("127.0.0.1:1") && !e.contains("s3cret"), "{e}");
    }
}

#[tokio::test]
async fn a_frame_does_not_follow_a_redirect() {
    let elsewhere = MockServer::start();
    let stolen = elsewhere.mock(|when, then| {
        when.any_request();
        then.status(200).json_body(answer("a cat"));
    });
    let server = MockServer::start();
    server.mock(|when, then| {
        when.path("/v1/chat/completions");
        then.status(307)
            .header("location", elsewhere.url("/v1/chat/completions"));
    });
    let m = model(&entry("openai", &server.url("/v1"))).unwrap();
    assert!(m.ask(question(Some(b"png"))).await.is_err());
    stolen.assert_hits(0);
}

#[tokio::test]
async fn an_answer_that_takes_too_long_is_a_timeout_not_a_dead_server() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.path("/v1/chat/completions");
        then.status(200)
            .delay(Duration::from_secs(3))
            .json_body(answer("late"));
    });
    let m = model(&entry("openai", &server.url("/v1"))).unwrap();
    let mut q = question(None);
    q.timeout = Duration::from_secs(1);
    assert_eq!(
        m.ask(q).await,
        Err(LocalMediaError::TimedOut {
            model: "seer".into(),
            secs: 1
        })
    );
}

/// The clock only moves once the check waits for its answer.
#[tokio::test]
async fn a_check_that_hangs_while_loading_ends_at_the_load_limit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let m = model(&entry("openai", &url)).unwrap();
    let hang = async {
        let _open = listener.accept().await.unwrap();
        tokio::time::pause();
        std::future::pending::<()>().await
    };
    let result = tokio::select! {
        r = tokio::time::timeout(LOAD_TIMEOUT * 2, m.load()) => r,
        () = hang => unreachable!(),
    };
    assert_eq!(
        result.expect("nothing limits the check"),
        Err(LocalMediaError::TimedOut {
            model: "seer".into(),
            secs: LOAD_TIMEOUT.as_secs()
        })
    );
}

#[tokio::test]
async fn an_empty_answer_is_an_error() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.path("/v1/chat/completions");
        then.status(200).json_body(answer("  "));
    });
    let m = model(&entry("openai", &server.url("/v1"))).unwrap();
    let e = m.ask(question(None)).await.unwrap_err().to_string();
    assert!(e.contains("no text"), "{e}");
}

#[test]
fn thinking_is_switched_off_the_way_each_server_expects() {
    let body = |provider: &str, name: &str| {
        let mut e = entry(provider, "http://127.0.0.1:1");
        e.model = name.into();
        model(&e).unwrap().body(&question(Some(b"png")))
    };
    let mlx = body("openai", "Qwen3.5-4B-MLX-4bit");
    assert_eq!(mlx["chat_template_kwargs"]["enable_thinking"], false);
    assert!(mlx.get("reasoning_effort").is_none());
    let ollama = body("ollama", "qwen3-vl:8b");
    assert_eq!(ollama["reasoning_effort"], "none");
    assert!(ollama.get("chat_template_kwargs").is_none());
    let other = body("openai", "gemma-4");
    assert!(other.get("chat_template_kwargs").is_none());
    assert!(other.get("reasoning_effort").is_none());

    assert_eq!(other["messages"][0]["role"], "system");
    assert_eq!(
        other["messages"][1]["content"][1]["image_url"]["url"],
        "data:image/png;base64,cG5n"
    );
}

#[test]
fn only_the_colour_shown_counts_as_seeing() {
    for ok in ["Red", "red.", "The picture is RED!", "紅色", "这是红色"] {
        assert!(says_red(ok), "{ok}");
    }
    for bad in ["", "Blue", "I cannot see images", "rendered", "I'm bored"] {
        assert!(!says_red(bad), "{bad}");
    }
}

#[tokio::test]
async fn a_model_that_cannot_see_is_told_apart_from_one_that_can() {
    for (says, sees) in [("Red", true), ("I see no picture.", false)] {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.path("/v1/chat/completions")
                .body_contains("data:image/png;base64,");
            then.status(200).json_body(answer(says));
        });
        let m = model(&entry("openai", &server.url("/v1"))).unwrap();
        assert_eq!(m.check_vision().await.is_ok(), sees, "{says}");
        // Loading does not care what the answer is.
        assert_eq!(m.load().await, Ok(()));
    }
}

fn home(role: Option<&str>) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let mut reg = ModelRegistry::default();
    reg.models
        .insert("m".into(), entry("openai", "http://127.0.0.1:8000/v1"));
    if let Some(primary) = role {
        reg.roles.insert(
            MEDIA_ROLE.into(),
            RoleEntry {
                primary: primary.into(),
                ..Default::default()
            },
        );
    }
    reg.save_to(&tmp.path().join("models.yaml")).unwrap();
    tmp
}

#[test]
fn the_role_wins_over_the_hubs_model_and_is_never_guessed() {
    let from = |home: &tempfile::TempDir| LocalMediaModel::from_home(home.path());
    // A usable model in the registry is not picked on its own.
    let unset = home(None);
    assert_eq!(from(&unset).unwrap_err(), LocalMediaError::NotSet);
    mur_common::local_llm::write_base_url(unset.path(), "http://127.0.0.1:5/v1").unwrap();
    let bundled = from(&unset).unwrap();
    assert_eq!(bundled.base_url, "http://127.0.0.1:5/v1");
    assert_eq!(bundled.model, mur_common::config::DEFAULT_BUNDLED_MODEL_ID);

    let set = home(Some("m"));
    mur_common::local_llm::write_base_url(set.path(), "http://127.0.0.1:5/v1").unwrap();
    assert_eq!(from(&set).unwrap().base_url, "http://127.0.0.1:8000/v1");

    // A model the user removed is reported, not replaced.
    let gone = home(Some("gone"));
    mur_common::local_llm::write_base_url(gone.path(), "http://127.0.0.1:5/v1").unwrap();
    let e = from(&gone).unwrap_err().to_string();
    assert!(e.contains("gone") && e.contains("no longer"), "{e}");
}

#[test]
fn a_hub_address_off_this_machine_is_refused() {
    let unset = home(None);
    mur_common::local_llm::write_base_url(unset.path(), "http://10.0.0.5:5/v1").unwrap();
    let e = LocalMediaModel::from_home(unset.path()).unwrap_err();
    assert!(
        e.to_string().contains("does not run on this machine"),
        "{e}"
    );
}
