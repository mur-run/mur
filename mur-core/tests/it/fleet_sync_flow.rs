//! `mur sync fleet` against a server that answers like mur-server does.

use mur_common::model::{ModelEntry, ModelRegistry};
use mur_common::sync_types::{FleetEntity, FleetEntityType, FleetPushRequest, SkillFleetPayload};
use mur_core::cmd::fleet_sync::{Prefer, fleet_pull, fleet_push};
use std::path::Path;
use std::sync::{Arc, Mutex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers};

mod conflicts;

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

/// Records what a device has synced of its agents.
const MANIFEST: &str = ".fleet_manifest_agent_profile.json";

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
    /// An agent `name` with this id. `edit` gives it one made of its name.
    fn make(&self, name: &str, id: &str, note: &str) {
        self.edit(name, "");
        let path = self.home().join("agents").join(name).join("profile.yaml");
        std::fs::write(path, format!("id: {id}\nname: {name}\nnote: {note}\n")).unwrap();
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
    /// As `mur agent rename` does it: the id and the key stay.
    fn rename(&self, from: &str, to: &str) {
        let agents = self.home().join("agents");
        mur_common::identity::rename_private_key(&agents.join(from), &agents.join(to)).unwrap();
        let path = agents.join(from).join("profile.yaml");
        let body = std::fs::read_to_string(&path).unwrap();
        let body = body.replace(&format!("name: {from}\n"), &format!("name: {to}\n"));
        std::fs::write(path, body).unwrap();
        std::fs::rename(agents.join(from), agents.join(to)).unwrap();
    }
    /// Leave only `left` of what this device recorded, or not even the file.
    fn lose_manifest(&self, left: Option<&str>) {
        let path = self.home().join(MANIFEST);
        match left {
            Some(text) => std::fs::write(path, text).unwrap(),
            None => std::fs::remove_file(path).unwrap(),
        }
    }
    /// The ids of the agents that are in conflict.
    fn held(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.home().join(MANIFEST)).unwrap();
        let manifest: mur_core::cmd::fleet_sync::FleetManifest =
            serde_json::from_str(&text).unwrap();
        let held = manifest.into_iter().filter(|(_, m)| m.held);
        held.map(|(id, _)| id).collect()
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

/// It used to count as one without models, and the push as done.
#[tokio::test]
async fn an_unreadable_registry_is_an_error_for_a_push() {
    let (server, _store) = serve().await;
    let b = Device::new(&server, FleetEntityType::ModelBinding);
    std::fs::write(
        b.home().join("models.yaml"),
        "models: [this is: not a map\n",
    )
    .unwrap();
    let error = b.try_push(false).await.unwrap_err();
    assert!(error.to_string().contains("models.yaml"), "{error}");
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

    let recorded = std::fs::read_to_string(b.home().join(MANIFEST)).unwrap();
    assert_eq!(recorded, "{}");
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
