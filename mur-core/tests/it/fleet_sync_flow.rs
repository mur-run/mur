//! `mur sync fleet` against a server that answers like mur-server does.

use mur_common::model::{ModelEntry, ModelRegistry};
use mur_common::sync_types::{FleetEntity, FleetEntityType, FleetPushRequest, SkillFleetPayload};
use mur_core::cmd::fleet_sync::{Prefer, fleet_pull, fleet_push};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers};

/// The entities of one type. Mirrors `FleetService` and `FleetStore`: `version`
/// is 0 on a conflict, `entities` is null when nothing is newer, and an empty
/// push is answered with a version that is not stored.
#[derive(Clone, Default)]
struct Store(Arc<Mutex<Vec<FleetEntity>>>);

impl Store {
    fn max(&self) -> i64 {
        let ents = self.0.lock().unwrap();
        ents.iter().map(|e| e.version).max().unwrap_or(0)
    }
    fn payload(&self, id: &str) -> String {
        let ents = self.0.lock().unwrap();
        let e = ents.iter().find(|e| e.logical_id == id).unwrap();
        e.payload.clone().unwrap()
    }
}

impl Respond for Store {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let max = self.max();
        let mut ents = self.0.lock().unwrap();
        if req.method.as_str() == "GET" {
            let (_, since) = req.url.query_pairs().find(|(k, _)| k == "since").unwrap();
            let since: i64 = since.parse().unwrap();
            let newer: Vec<_> = ents.iter().filter(|e| e.version > since).collect();
            let newer = (!newer.is_empty()).then_some(newer);
            return ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"entities": newer, "version": max}));
        }
        let push: FleetPushRequest = req.body_json().unwrap();
        if !push.force_local && push.base_version != max {
            return ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "version": 0, "conflict": true}));
        }
        for c in push.changes {
            ents.retain(|e| e.logical_id != c.logical_id);
            ents.push(FleetEntity {
                logical_id: c.logical_id,
                content_hash: c.content_hash,
                version: max + 1,
                deleted: false,
                payload: c.payload,
            });
        }
        ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"ok": true, "version": max + 1, "conflict": false}))
    }
}

struct Device(tempfile::TempDir, String, FleetEntityType);

impl Device {
    fn new(server: &MockServer, etype: FleetEntityType) -> Self {
        Self(tempfile::tempdir().unwrap(), server.uri(), etype)
    }
    fn home(&self) -> &Path {
        self.0.path()
    }
    async fn try_push(&self, force: bool) -> anyhow::Result<Option<i64>> {
        fleet_push(&self.1, "tok", self.home(), self.2, force).await
    }
    async fn push(&self) -> Option<i64> {
        self.try_push(false).await.unwrap()
    }
    async fn pull(&self) {
        self.pull_with(Prefer::Neither).await;
    }
    async fn pull_with(&self, prefer: Prefer) {
        fleet_pull(&self.1, "tok", self.home(), self.2, prefer)
            .await
            .unwrap();
    }
    fn edit(&self, name: &str, text: &str) {
        let dir = self.home().join("agents").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("profile.yaml"), profile(name, text)).unwrap();
    }
    /// The settings devices share. A profile that a pull created also names a
    /// key, which must be the one of this device.
    fn read(&self, name: &str) -> String {
        let dir = self.home().join("agents").join(name);
        let body = std::fs::read_to_string(dir.join("profile.yaml")).unwrap();
        let Some((shared, identity)) = body.split_once("identity:\n") else {
            return body;
        };
        let own = std::fs::read_to_string(dir.join("identity.pub")).unwrap();
        let own = own.trim();
        assert_eq!(
            identity,
            format!("  pubkey: {own}\n  algorithm: ed25519\n  key_version: 0\n")
        );
        shared.to_string()
    }
    fn write_skill(&self, yaml: &str, events: &str) {
        let dir = self.home().join("skills/s");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("skill.yaml"), yaml).unwrap();
        std::fs::write(dir.join("events.jsonl"), events).unwrap();
    }
    fn write_model(&self, base_url: &str) {
        let entry = ModelEntry {
            base_url: Some(base_url.into()),
            ..Default::default()
        };
        let mut reg = ModelRegistry::default();
        reg.models.insert("m".into(), entry);
        reg.save_to(&self.home().join("models.yaml")).unwrap();
    }
    fn model_url(&self) -> Option<String> {
        let reg = ModelRegistry::load_from(&self.home().join("models.yaml")).unwrap();
        reg.models["m"].base_url.clone()
    }
    /// Set the address of a model or, on a device with agents, of an add-on.
    fn set_address(&self, url: &str) {
        match self.2 {
            FleetEntityType::ModelBinding => self.write_model(url),
            _ => self.edit("x", &format!("n\naddons: [{{id: t, fetch_ref: '{url}'}}]")),
        }
    }
    /// The file that holds that address.
    fn address_file(&self) -> String {
        let file = match self.2 {
            FleetEntityType::ModelBinding => "models.yaml",
            _ => "agents/x/profile.yaml",
        };
        std::fs::read_to_string(self.home().join(file)).unwrap()
    }
    /// What `--force-remote` saved.
    fn copies(&self) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir(self.home().join("sync-conflicts")) else {
            return Vec::new();
        };
        dir.map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect()
    }
    /// `mur sync fleet <args>` as a signed-in user.
    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let tokens = serde_json::json!({"access_token": "t", "refresh_token": "r",
            "token_type": "Bearer", "expires_in": 3600, "user_id": "me"});
        std::fs::write(self.home().join("auth.json"), tokens.to_string()).unwrap();
        let mut mur = tokio::process::Command::new(env!("CARGO_BIN_EXE_mur"));
        mur.args(["sync", "fleet"])
            .args(args)
            .current_dir(self.home())
            .env("HOME", self.home())
            .env("MUR_HOME", self.home())
            .env("MUR_SERVER_URL", &self.1)
            // A proxy must not come between `mur` and the mock server.
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1");
        mur
    }
    /// Whether that succeeds, and what it says.
    async fn run(&self, args: &[&str]) -> (bool, String) {
        let out = self.command(args).output().await.unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        (out.status.success(), said)
    }
}

fn profile(name: &str, text: &str) -> String {
    format!("id: id-{name}\nname: {name}\nnote: {text}\n")
}

async fn serve() -> (MockServer, Store) {
    let (server, store) = (MockServer::start().await, Store::default());
    Mock::given(matchers::any())
        .respond_with(store.clone())
        .mount(&server)
        .await;
    (server, store)
}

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

/// Two devices that both hold version 1 of agents `x` and `y`.
async fn two_devices() -> (MockServer, Store, Device, Device) {
    let (server, store) = serve().await;
    let a = Device::new(&server, FleetEntityType::AgentProfile);
    let b = Device::new(&server, FleetEntityType::AgentProfile);
    a.edit("x", "old");
    a.edit("y", "old");
    assert_eq!(a.push().await, Some(1));
    b.pull().await;
    (server, store, a, b)
}

#[tokio::test]
async fn nothing_new_is_neither_an_error_nor_a_push() {
    let (_server, store, a, b) = two_devices().await;
    a.pull().await;
    assert_eq!(a.push().await, None);
    // What a pull wrote is not an edit of this device.
    assert_eq!(b.push().await, None);
    assert_eq!(store.max(), 1);

    // An empty push used to move `b` to version 2 and past this one.
    a.edit("x", "new");
    assert_eq!(a.push().await, Some(2));
    b.pull().await;
    assert_eq!(b.read("x"), profile("x", "new"));
}

#[tokio::test]
async fn a_conflict_pulls_the_other_edit_and_pushes_this_one() {
    let (_server, store, a, b) = two_devices().await;
    a.edit("x", "from a");
    a.push().await;
    b.edit("y", "from b");

    assert_eq!(b.push().await, Some(3));

    assert_eq!(b.read("x"), profile("x", "from a"));
    assert_eq!(b.read("y"), profile("y", "from b"));
    assert_eq!(store.payload("id-x"), profile("x", "from a"));
    assert_eq!(store.payload("id-y"), profile("y", "from b"));
}

#[tokio::test]
async fn a_push_never_overwrites_an_edit_made_on_both_devices() {
    let (_server, store, a, b) = two_devices().await;
    a.edit("x", "from a");
    a.push().await;
    b.edit("x", "from b");
    b.edit("y", "from b");

    assert_eq!(b.push().await, Some(3));
    assert_eq!(b.read("x"), profile("x", "from b"));
    assert_eq!(store.payload("id-x"), profile("x", "from a"));
    assert_eq!(store.payload("id-y"), profile("y", "from b"));

    // Still so when the next push runs into a conflict as well.
    a.pull().await;
    a.edit("z", "from a");
    a.push().await;
    b.edit("y", "again");
    assert_eq!(b.push().await, Some(5));
    assert_eq!(b.read("x"), profile("x", "from b"));
    assert_eq!(store.payload("id-x"), profile("x", "from a"));

    // Both ways out that the message names.
    assert_eq!(b.try_push(true).await.unwrap(), Some(6));
    assert_eq!(store.payload("id-x"), profile("x", "from b"));
    assert_eq!(b.push().await, None);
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
            let (_server, b) = device_before_a_new_address(etype).await;
            let agent = mur_common::entitlements_pin::lock_profile(b.home(), "x", || {}).unwrap();
            let models = ModelRegistry::lock(&b.home().join("models.yaml")).unwrap();
            let (url, home) = (b.1.clone(), b.home().to_path_buf());
            let pull = tokio::spawn(async move {
                let report = fleet_pull(&url, "tok", &home, etype, prefer).await;
                report.map(|r| r.skipped.len())
            });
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
        let manifest = b.home().join(".fleet_manifest_agent_profile.json");
        std::fs::write(manifest, "{ damaged").unwrap();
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

#[tokio::test]
async fn a_forced_push_does_not_hide_versions_not_pulled_yet() {
    let (_server, _store, a, b) = two_devices().await;
    a.edit("x", "from a");
    a.push().await;
    b.edit("y", "from b");

    assert_eq!(b.try_push(true).await.unwrap(), Some(3));
    b.edit("y", "newer");
    b.pull().await;

    assert_eq!(b.read("x"), profile("x", "from a"));
    assert_eq!(b.read("y"), profile("y", "newer"));
}

#[tokio::test]
async fn a_version_an_older_build_counted_too_high_hides_nothing() {
    let (_server, _store, a, b) = two_devices().await;
    a.edit("x", "from a");
    a.push().await;
    std::fs::write(b.home().join(".fleet_version_agent_profile"), "9").unwrap();

    b.pull().await;

    assert_eq!(b.read("x"), profile("x", "from a"));
}

#[tokio::test]
async fn a_second_conflict_is_an_error_and_records_nothing() {
    let server = MockServer::start().await;
    let conflict = serde_json::json!({"ok": false, "version": 0, "conflict": true});
    let empty = serde_json::json!({"entities": null, "version": 7});
    for (method, body) in [("POST", conflict), ("GET", empty)] {
        Mock::given(matchers::method(method))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    let b = Device::new(&server, FleetEntityType::AgentProfile);
    b.edit("x", "from b");

    assert!(b.try_push(false).await.is_err());

    assert!(!b.home().join(".fleet_manifest_agent_profile.json").exists());
    assert_eq!(b.read("x"), profile("x", "from b"));
}

#[tokio::test]
async fn a_skill_edit_survives_a_conflict_over_events() {
    let (server, store) = serve().await;
    let a = Device::new(&server, FleetEntityType::Skill);
    let b = Device::new(&server, FleetEntityType::Skill);
    let event = |device: &str| {
        let ev = mur_common::skill::event_log::SkillEvent::Retrieval {
            ts: chrono::Utc::now(),
            device_id: device.into(),
        };
        serde_json::to_string(&ev).unwrap() + "\n"
    };
    let (old, new) = ("name: s\nversion: 1.0.0\n", "name: s\nversion: 2.0.0\n");
    a.write_skill(old, "");
    a.push().await;
    b.pull().await;
    a.write_skill(old, &event("dev-a"));
    a.push().await;
    b.write_skill(new, &event("dev-b"));

    assert_eq!(b.push().await, Some(3));

    let dir = b.home().join("skills/s");
    assert_eq!(
        std::fs::read_to_string(dir.join("skill.yaml")).unwrap(),
        new
    );
    let sent: SkillFleetPayload = serde_json::from_str(&store.payload("s")).unwrap();
    assert_eq!(sent.manifest_yaml, new);
    for events in [
        std::fs::read_to_string(dir.join("events.jsonl")).unwrap(),
        sent.events_jsonl,
    ] {
        assert!(events.contains("dev-a") && events.contains("dev-b"));
    }
}

/// An older build recorded a refused push as uploaded in version 0.
#[tokio::test]
async fn an_upload_an_older_build_lost_is_sent_again() {
    let (_server, store, _a, b) = two_devices().await;
    b.edit("z", "never sent");
    assert_eq!(b.push().await, Some(2));
    let path = b.home().join(".fleet_manifest_agent_profile.json");
    let mut manifest: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    manifest["id-z"]["version"] = 0.into();
    std::fs::write(&path, manifest.to_string()).unwrap();
    store.0.lock().unwrap().retain(|e| e.logical_id != "id-z");
    std::fs::write(b.home().join(".fleet_version_agent_profile"), "0").unwrap();

    assert_eq!(b.push().await, Some(2));

    assert_eq!(store.payload("id-z"), profile("z", "never sent"));
}

/// The hash builds up to 2.116.4 used: of the whole uploaded profile.
fn old_hash(body: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(body.as_bytes()))
}

/// Make the server and the devices look as an older build left them.
fn as_an_older_build_left_it(store: &Store, devices: [&Device; 2]) {
    let mut ents = store.0.lock().unwrap();
    for e in ents.iter_mut() {
        e.content_hash = old_hash(e.payload.as_deref().unwrap());
    }
    for device in devices {
        let path = device.home().join(".fleet_manifest_agent_profile.json");
        let mut manifest: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for e in ents.iter() {
            manifest[&e.logical_id]["content_hash"] = e.content_hash.clone().into();
            // An older build wrote the pulled profile as it was.
            let name = e.logical_id.trim_start_matches("id-");
            let profile = device.home().join("agents").join(name).join("profile.yaml");
            std::fs::write(profile, e.payload.as_deref().unwrap()).unwrap();
        }
        std::fs::write(&path, manifest.to_string()).unwrap();
    }
}

#[tokio::test]
async fn an_upgrade_uploads_nothing_and_keeps_unpushed_edits() {
    let (_server, store, a, b) = two_devices().await;
    as_an_older_build_left_it(&store, [&a, &b]);
    b.edit("x", "from b");

    a.pull().await;
    assert_eq!(a.push().await, None, "nothing was edited on this device");
    b.pull().await;
    assert_eq!(b.read("x"), profile("x", "from b"));

    assert_eq!(b.push().await, Some(2));
    assert_eq!(store.payload("id-x"), profile("x", "from b"));
    assert_eq!(store.payload("id-y"), profile("y", "old"));
}

#[tokio::test]
async fn a_full_pull_after_an_upgrade_keeps_unpushed_edits() {
    let (_server, store, a, b) = two_devices().await;
    as_an_older_build_left_it(&store, [&a, &b]);
    b.edit("x", "from b");
    // Higher than the server's, which makes the pull start over from 0.
    std::fs::write(b.home().join(".fleet_version_agent_profile"), "9").unwrap();

    b.pull().await;

    assert_eq!(b.read("x"), profile("x", "from b"));
}

#[tokio::test]
async fn an_older_build_sending_the_same_settings_overwrites_no_edit() {
    let (_server, store, _a, b) = two_devices().await;
    b.edit("x", "from b");
    {
        let mut ents = store.0.lock().unwrap();
        let x = ents.iter_mut().find(|e| e.logical_id == "id-x").unwrap();
        // Only a setting of the other device changed.
        let body = profile("x", "old") + "updated_at: later\n";
        x.content_hash = old_hash(&body);
        x.payload = Some(body);
        x.version = 2;
    }

    b.pull().await;

    assert_eq!(b.read("x"), profile("x", "from b"));
}

/// 2.116.5 uploaded every unedited profile again, with the new hash.
#[tokio::test]
async fn an_unedited_profile_sent_again_by_2_116_5_overwrites_no_edit() {
    let (_server, store, a, b) = two_devices().await;
    let new_hash = store.0.lock().unwrap()[0].content_hash.clone();
    let id = store.0.lock().unwrap()[0].logical_id.clone();
    as_an_older_build_left_it(&store, [&a, &b]);
    let name = id.trim_start_matches("id-");
    b.edit(name, "from b");
    {
        let mut ents = store.0.lock().unwrap();
        let e = ents.iter_mut().find(|e| e.logical_id == id).unwrap();
        e.content_hash = new_hash;
        e.version = 2;
    }

    b.pull().await;

    assert_eq!(b.read(name), profile(name, "from b"));
}
