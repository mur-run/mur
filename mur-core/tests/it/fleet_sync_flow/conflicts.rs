//! What a sync does when this device and the server each have their own version.

use super::*;
use std::process::Stdio;
use std::time::Duration;

/// What else `mur sync fleet` asks a server that only has agents.
async fn serve_the_command(server: &MockServer) {
    let nothing = serde_json::json!({"entities": null, "version": 0});
    let plan = serde_json::json!({"effective_plan": "pro"});
    for (path, body) in [
        ("auth/me", plan),
        ("fleet/model_binding", nothing.clone()),
        ("fleet/skill", nothing),
    ] {
        Mock::given(matchers::path(format!("/api/v1/core/{path}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .with_priority(1)
            .mount(server)
            .await;
    }
}

/// A device in step with the server, before another one uploaded a new address.
async fn device_before_a_new_address(etype: FleetEntityType) -> (MockServer, Device) {
    let (server, _store) = serve().await;
    let [a, b] = [(); 2].map(|_| Device::new(&server, etype));
    a.set_address("https://old.example/t");
    a.push().await;
    b.pull().await;
    a.set_address("https://new.example/t");
    a.push().await;
    (server, b)
}

#[tokio::test]
async fn a_conflict_is_settled_with_the_servers_version_only_on_request() {
    let (_server, _store, a, b) = two_devices().await;
    a.edit("x", "from a");
    a.push().await;
    b.edit("x", "from b");
    for prefer in [Prefer::Neither, Prefer::Local] {
        assert_eq!(b.push().await, None);
        b.pull_with(prefer).await;
        assert_eq!(b.read("x"), profile("x", "from b"));
    }

    b.pull_with(Prefer::Server).await;
    assert_eq!(b.read("x"), profile("x", "from a"));
    assert_eq!(b.push().await, None);
    let copies = b.copies();
    assert_eq!(copies.len(), 1);
    assert!(copies[0].contains("note: from b"), "{}", copies[0]);
}

/// Another command has the lock when the download is done, and saves an edit.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_saved_during_a_pull_is_not_lost() {
    for etype in [FleetEntityType::AgentProfile, FleetEntityType::ModelBinding] {
        for prefer in [Prefer::Neither, Prefer::Server] {
            let (server, b) = device_before_a_new_address(etype).await;
            let asked = server.received_requests().await.unwrap().len();
            let agent = mur_common::entitlements_pin::lock_profile(b.home(), "x", || {}).unwrap();
            let models = ModelRegistry::lock(&b.home().join("models.yaml")).unwrap();
            let (url, home) = (b.1.clone(), b.home().to_path_buf());
            let pull = tokio::spawn(async move {
                let report = fleet_pull(&url, "tok", &home, etype, prefer).await;
                report.map(|r| r.skipped.len())
            });
            while server.received_requests().await.unwrap().len() == asked {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // From here to the lock it only has to read the answer.
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(!pull.is_finished(), "{etype:?} did not wait for the lock");
            b.set_address("https://mine.example/t");
            drop((agent, models));
            let skipped = pull.await.unwrap().unwrap();

            let kept = b.address_file().contains("mine.example");
            let copied = b.copies().concat().contains("mine.example");
            let expected = match prefer {
                Prefer::Server => (false, true, 0),
                _ => (true, false, 1),
            };
            assert_eq!((kept, copied, skipped), expected, "{etype:?} {prefer:?}");
        }
    }
}

/// It is never uploaded, so this device may have the only copy.
#[tokio::test]
async fn a_new_address_removes_a_login_only_on_request() {
    for etype in [FleetEntityType::AgentProfile, FleetEntityType::ModelBinding] {
        let (_server, b) = device_before_a_new_address(etype).await;
        let own = "https://me:s3cret@old.example/t";
        b.set_address(own);
        for _ in 0..2 {
            b.pull().await;
            assert!(b.address_file().contains(own), "{}", b.address_file());
            assert_eq!(b.push().await, None, "the new address stays as well");
        }

        b.pull_with(Prefer::Server).await;

        let file = b.address_file();
        assert!(file.contains("https://new.example/t"), "{file}");
        assert!(!file.contains("s3cret"), "not for the new address: {file}");
        assert!(b.copies().concat().contains(own));
    }
}

/// The other way out. The other devices then get the old address back.
#[tokio::test]
async fn a_forced_push_keeps_a_login_and_its_address() {
    for etype in [FleetEntityType::AgentProfile, FleetEntityType::ModelBinding] {
        let (server, b) = device_before_a_new_address(etype).await;
        let own = "https://me:s3cret@old.example/t";
        b.set_address(own);
        b.pull().await;

        assert_eq!(b.try_push(true).await.unwrap(), Some(3), "{etype:?}");

        b.pull().await;
        assert!(b.address_file().contains(own), "{}", b.address_file());
        assert_eq!(b.push().await, None, "{etype:?} is settled");
        let other = Device::new(&server, etype);
        other.pull().await;
        let file = other.address_file();
        assert!(file.contains("https://old.example/t"), "{file}");
    }
}

/// The login stays where it belongs, so there is nothing to ask.
#[tokio::test]
async fn another_change_is_no_conflict_with_a_login() {
    let (server, _store) = serve().await;
    let [a, b] = [(); 2].map(|_| Device::new(&server, FleetEntityType::AgentProfile));
    let [shared, own] = ["", "me:s3cret@"].map(|login| format!("https://{login}old.example/t"));
    a.set_address(&shared);
    a.push().await;
    b.pull().await;
    b.set_address(&own);
    a.set_address(&format!("{shared}', enabled: 'no"));
    a.push().await;

    b.pull().await;

    let file = b.address_file();
    assert!(file.contains("enabled") && file.contains(&own), "{file}");
}

/// The manifest knows what is in conflict. Without it, a push must not take
/// this device's version for the newer one.
#[tokio::test]
async fn a_damaged_manifest_hides_no_conflict() {
    for pull_first in [false, true] {
        let (_server, store, a, b) = two_devices().await;
        a.edit("x", "from a");
        a.push().await;
        b.edit("x", "from b");
        b.pull().await;
        std::fs::write(b.home().join(MANIFEST), "{ damaged").unwrap();
        b.edit("z", "new");

        if pull_first {
            b.pull().await;
        }
        assert_eq!(b.push().await, Some(3), "the rest is still uploaded");

        assert_eq!(b.read("x"), profile("x", "from b"));
        assert_eq!(store.payload("id-x"), profile("x", "from a"));
        assert_eq!(store.payload("id-z"), profile("z", "new"));
    }
}

/// Nothing shows then which versions are old. This one was never edited here.
#[tokio::test]
async fn a_damaged_manifest_allows_no_force_before_a_plain_sync() {
    let (_server, store, a, b) = two_devices().await;
    a.edit("x", "newer");
    a.push().await;
    std::fs::write(b.home().join(MANIFEST), "{ damaged").unwrap();

    for _ in 0..2 {
        let pull = fleet_pull(&b.1, "tok", b.home(), b.2, Prefer::Local).await;
        let push = b.try_push(true).await;
        for error in [pull.unwrap_err(), push.unwrap_err()] {
            assert!(
                error.to_string().contains("`mur sync fleet` first"),
                "{error}"
            );
        }
    }
    assert_eq!(store.payload("id-x"), profile("x", "newer"));

    b.pull().await;
    assert_eq!(b.held(), ["id-x"]);
    assert_eq!(b.try_push(true).await.unwrap(), Some(3));
    assert_eq!(b.held(), [""; 0]);
}

/// The hold is under the id that the agent has here, and the server has another.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_agent_can_be_removed_renamed_or_made_again() {
    for args in [&[][..], &["push"], &["push", "--force-local"]] {
        for way in ["removed", "renamed", "made again"] {
            let (server, store, a, _b) = two_devices().await;
            serve_the_command(&server).await;
            let c = Device::new(&server, FleetEntityType::AgentProfile);
            let agents = c.home().join("agents");
            let write = |name: &str, id: &str| {
                std::fs::create_dir_all(agents.join(name)).unwrap();
                let own = format!("id: {id}\nname: {name}\nnote: from c\n");
                std::fs::write(agents.join(name).join("profile.yaml"), &own).unwrap();
            };
            write("x", "id-of-c");
            c.pull().await;
            assert_eq!(c.held(), ["id-of-c"]);

            std::fs::remove_dir_all(agents.join("x")).unwrap();
            match way {
                "renamed" => write("mine", "id-of-c"),
                "made again" => write("x", "another-id"),
                _ => {}
            }
            let (ok, said) = c.run(args).await;

            let case = format!("{way}, {args:?}: {said}");
            let clash = way == "made again";
            let forced = args.contains(&"--force-local");
            assert_eq!(ok, !clash || forced, "{case}");
            assert_eq!(c.held().is_empty(), !clash || forced, "{case}");
            let here = std::fs::read_to_string(agents.join("x/profile.yaml")).unwrap();
            assert_eq!(here.contains("from c"), clash, "{case}");
            if way == "renamed" {
                assert!(store.payload("id-of-c").contains("name: mine"), "{case}");
            }
            a.pull().await;
            let expected = if clash && forced { "from c" } else { "old" };
            assert_eq!(a.read("x"), profile("x", expected), "{case}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_fails_until_every_conflict_is_settled() {
    let (server, _store, a, b) = two_devices().await;
    serve_the_command(&server).await;
    a.edit("x", "from a");
    a.push().await;
    b.edit("x", "from b");
    let nothing = "AgentProfile: nothing to push";

    for args in [&[][..], &["pull"], &["push"]] {
        let (ok, said) = b.run(args).await;
        assert!(!ok && said.contains("1 not synced"), "{args:?}: {said}");
        assert!(said.contains("⚠ agent x"), "{args:?}: {said}");
        assert!(!said.contains(nothing), "{args:?}: {said}");
    }

    let (ok, said) = b.run(&["--force-remote"]).await;
    assert!(ok && said.contains("yours is saved at"), "{said}");
    let (ok, said) = b.run(&[]).await;
    assert!(ok && said.contains(nothing), "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direction_that_cannot_settle_a_conflict_is_refused() {
    let (server, _store) = serve().await;
    let b = Device::new(&server, FleetEntityType::AgentProfile);
    for args in [["pull", "--force-local"], ["push", "--force-remote"]] {
        let (ok, said) = b.run(&args).await;
        assert!(!ok && said.contains("does not work with"), "{said}");
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_sync_waits_for_the_first() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let (server, _store, _a, b) = two_devices().await;
    serve_the_command(&server).await;
    let first = mur_core::store::user_files::lock(&b.home().join("fleet-sync.lock"), || {});
    let mut second = b.command(&[]).stderr(Stdio::piped()).spawn().unwrap();
    let mut said = BufReader::new(second.stderr.take().unwrap()).lines();
    loop {
        let line = said.next_line().await.unwrap();
        if line
            .expect("it did not wait")
            .contains("waiting for another")
        {
            break;
        }
    }
    drop(first);
    assert!(second.wait().await.unwrap().success());
}

#[tokio::test]
async fn a_pull_keeps_an_edit_that_was_not_uploaded() {
    let (_server, store, a, b) = two_devices().await;
    a.edit("x", "from a");
    a.push().await;
    b.edit("x", "from b");
    b.edit("y", "from b");

    b.pull().await;

    assert_eq!(b.read("x"), profile("x", "from b"));
    assert_eq!(b.read("y"), profile("y", "from b"));
    // The other device's edit stays as well: only `y` is uploaded.
    assert_eq!(b.push().await, Some(3));
    assert_eq!(store.payload("id-x"), profile("x", "from a"));
    assert_eq!(store.payload("id-y"), profile("y", "from b"));
}

/// Both devices made an agent `x` on their own, so its ids differ too.
#[tokio::test]
async fn a_device_that_never_synced_keeps_its_own_agent() {
    let (server, store, _a, _b) = two_devices().await;
    for push_first in [false, true] {
        let c = Device::new(&server, FleetEntityType::AgentProfile);
        c.edit("x", "");
        let path = c.home().join("agents/x/profile.yaml");
        let own = "id: id-of-c\nname: x\nnote: from c\n";
        std::fs::write(&path, own).unwrap();

        if push_first {
            assert_eq!(c.push().await, None);
        }
        c.pull().await;

        assert_eq!(std::fs::read_to_string(&path).unwrap(), own);
        assert_eq!(c.read("y"), profile("y", "old"), "the rest still arrives");
        assert_eq!(c.push().await, None);
        assert_eq!(store.payload("id-x"), profile("x", "old"));
    }
}

#[tokio::test]
async fn a_pull_keeps_a_skill_that_was_not_uploaded() {
    let (server, _store) = serve().await;
    let [a, b] = [(); 2].map(|_| Device::new(&server, FleetEntityType::Skill));
    a.write_skill("name: s\nversion: 1.0.0\n", "");
    a.push().await;
    let own = "name: s\nversion: 2.0.0\n";
    b.write_skill(own, "");

    b.pull().await;

    let skill = b.home().join("skills/s/skill.yaml");
    assert_eq!(std::fs::read_to_string(skill).unwrap(), own);
}

#[tokio::test]
async fn a_pull_keeps_a_model_that_was_not_uploaded() {
    // The second URL cannot be uploaded, so no push ever mentions that entry.
    for own in ["https://b/v1", "bob:s3cret@b/v1"] {
        let (server, _store) = serve().await;
        let [a, b] = [(); 2].map(|_| Device::new(&server, FleetEntityType::ModelBinding));
        a.write_model("https://a/v1");
        a.push().await;
        b.write_model(own);

        b.pull().await;

        assert_eq!(b.model_url().as_deref(), Some(own));
    }
}

/// The other way out, here for agents that only have their name in common.
#[tokio::test]
async fn a_forced_push_settles_a_conflict_on_both_devices() {
    let (server, _store, a, _b) = two_devices().await;
    let c = Device::new(&server, FleetEntityType::AgentProfile);
    c.edit("x", "");
    let path = c.home().join("agents/x/profile.yaml");
    let own = "id: id-of-c\nname: x\nnote: from c\n";
    std::fs::write(&path, own).unwrap();
    c.pull().await;

    assert_eq!(c.try_push(true).await.unwrap(), Some(2));
    a.pull().await;
    c.pull().await;

    assert_eq!(a.read("x"), profile("x", "from c"), "with its own id");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), own);
    assert_eq!((a.push().await, c.push().await), (None, None));
}
