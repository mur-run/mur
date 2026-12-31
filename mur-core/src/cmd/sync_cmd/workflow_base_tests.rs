//! Two devices and a server that applies the rule of `POST /api/v1/workflows`:
//! an upload is refused if other content than its base is stored.

use super::super::{DeviceSyncDirection, device_sync, push_unsynced_workflows};
use super::*;
use crate::cmd::sync_cmd::workflow_lock::{WorkflowLock, lock_path};
use crate::cmd::sync_cmd::workflow_pull::{HeldBack, pull_workflows};
use mur_common::test_env::EnvGuard;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const LIST: &str = "/api/v1/workflows";

fn wf(description: &str) -> String {
    format!("name: demo\ndescription: {description}\ncontent: body\nsteps: []\n")
}

#[derive(Default)]
struct State {
    stored: BTreeMap<String, String>,
    /// Stored right after the next list is read, as if by another device.
    after_list: Option<(String, String)>,
    /// Store the next upload, but answer with an error.
    lose_reply: bool,
    /// Answer the next upload with an error and do not store it yet.
    delay_upload: bool,
    /// Answer the next list this much later, with what is stored now.
    slow_list: Option<std::time::Duration>,
    /// Must be locked during every request.
    lock: Option<PathBuf>,
    requests_without_lock: usize,
    /// The `base_sha256` of every upload.
    bases: Vec<String>,
}

#[derive(Clone, Default)]
struct Rule(Arc<Mutex<State>>);

impl Respond for Rule {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.0.lock().unwrap();
        if let Some(path) = &state.lock {
            let file = std::fs::File::options().write(true).open(path);
            // No file yet means that nobody has taken the lock.
            let held = file.is_ok_and(|f| fs2::FileExt::try_lock_exclusive(&f).is_err());
            state.requests_without_lock += usize::from(!held);
        }
        if request.method.as_str() == "GET" {
            let data: Vec<_> = state
                .stored
                .iter()
                .map(|(name, yaml)| {
                    serde_json::json!({"id": name, "name": name, "user_id": "me",
                        "yaml_content": yaml})
                })
                .collect();
            if let Some((name, yaml)) = state.after_list.take() {
                state.stored.insert(name, yaml);
            }
            let meta = serde_json::json!({"total": data.len()});
            return ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"data": data, "meta": meta}))
                .set_delay(state.slow_list.take().unwrap_or_default());
        }
        let body: serde_json::Value = request.body_json().unwrap();
        let field = |key: &str| body[key].as_str().expect(key).to_string();
        let (name, yaml, base) = (field("name"), field("yaml_content"), field("base_sha256"));
        assert!(base.is_empty() || is_sha256(&base), "{base:?}");
        state.bases.push(base.clone());
        if let Some(stored) = state.stored.get(&name)
            && *stored != yaml
            && sha256_hex(stored.as_bytes()) != base
        {
            return ResponseTemplate::new(409);
        }
        if std::mem::take(&mut state.delay_upload) {
            return ResponseTemplate::new(500);
        }
        state.stored.insert(name, yaml);
        ResponseTemplate::new(if std::mem::take(&mut state.lose_reply) {
            500
        } else {
            200
        })
    }
}

struct Server {
    http: MockServer,
    rule: Rule,
}

impl Server {
    async fn start() -> Self {
        let (http, rule) = (MockServer::start().await, Rule::default());
        for verb in ["GET", "POST"] {
            Mock::given(method(verb))
                .and(path(LIST))
                .respond_with(rule.clone())
                .mount(&http)
                .await;
        }
        Self { http, rule }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.rule.0.lock().unwrap()
    }

    fn demo(&self) -> String {
        self.state().stored["demo"].clone()
    }

    fn uploads(&self) -> usize {
        self.state().bases.len()
    }
}

struct Device<'a> {
    home: tempfile::TempDir,
    server: &'a Server,
}

impl<'a> Device<'a> {
    fn new(server: &'a Server) -> Self {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("workflows")).unwrap();
        let d = Self { home, server };
        let _env = d.env();
        let mut config = mur_common::config::Config::default();
        config.sync.method = "cloud".into();
        config.server.url = server.http.uri();
        crate::store::config::save_config(&config).unwrap();
        crate::auth::save_tokens(&crate::auth::AuthTokens {
            access_token: "t".into(),
            refresh_token: "r".into(),
            token_type: "Bearer".into(),
            expires_in: 3600,
            user_id: Some("me".into()),
        })
        .unwrap();
        d
    }

    fn env(&self) -> EnvGuard {
        let mut env = EnvGuard::set([("MUR_HOME", self.home.path())]);
        env.unset_var("MUR_TEAM_ID");
        env
    }

    fn dir(&self) -> PathBuf {
        self.home.path().join("workflows")
    }

    fn edit(&self, content: &str) {
        std::fs::write(self.dir().join("demo.yaml"), content).unwrap();
    }

    fn local(&self) -> String {
        std::fs::read_to_string(self.dir().join("demo.yaml")).unwrap()
    }

    async fn sync(&self) {
        let _env = self.env();
        device_sync(true, DeviceSyncDirection::Both, None)
            .await
            .unwrap();
    }

    /// What `mur session stop` and `mur out` do. Returns the refused names.
    async fn push(&self) -> Vec<String> {
        let _env = self.env();
        push_unsynced_workflows(&self.server.http.uri(), "t", true, &HeldBack::Nothing)
            .await
            .unwrap()
            .refused
    }

    /// Local versions saved by conflicts.
    fn saved(&self) -> Vec<String> {
        let Ok(dir) = std::fs::read_dir(self.home.path().join("workflow-conflicts")) else {
            return Vec::new();
        };
        dir.map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect()
    }
}

/// Two devices that both have v1.
async fn two_devices(server: &Server) -> (Device<'_>, Device<'_>) {
    let (a, b) = (Device::new(server), Device::new(server));
    a.edit(&wf("v1"));
    a.sync().await;
    b.sync().await;
    assert_eq!(b.local(), wf("v1"));
    (a, b)
}

#[tokio::test]
async fn an_upload_without_a_pull_does_not_replace_a_newer_version() {
    let server = Server::start().await;
    let (a, b) = two_devices(&server).await;
    a.edit(&wf("a"));
    assert!(a.push().await.is_empty());
    b.edit(&wf("b"));
    assert_eq!(b.push().await, ["demo"]);
    assert_eq!((server.demo(), b.local()), (wf("a"), wf("b")));
    // Refused again until a pull settles it.
    assert_eq!(b.push().await, ["demo"]);

    b.sync().await;
    assert_eq!((server.demo(), b.local()), (wf("a"), wf("a")));
    assert_eq!(b.saved(), [wf("b")]);

    // The documented way back: restore the saved version and sync.
    b.edit(&wf("b"));
    b.sync().await;
    assert_eq!(server.demo(), wf("b"));
}

#[tokio::test]
async fn a_version_stored_between_the_pull_and_the_push_survives() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    b.edit(&wf("b"));
    server.state().after_list = Some(("demo".into(), wf("a")));
    let before = server.uploads();
    b.sync().await;
    assert_eq!(server.uploads(), before + 1, "the race was not reached");
    assert_eq!((server.demo(), b.local()), (wf("a"), wf("b")));
    b.sync().await;
    assert_eq!(b.local(), wf("a"));
    assert_eq!(b.saved(), [wf("b")]);
}

#[tokio::test]
async fn the_lock_is_held_while_the_server_is_asked() {
    let server = Server::start().await;
    let d = Device::new(&server);
    d.edit(&wf("v1"));
    server.state().lock = Some(lock_path(&d.dir()));
    d.sync().await;
    assert_eq!(server.demo(), wf("v1"));
    assert_eq!(server.state().requests_without_lock, 0);
    // Free again afterwards.
    let file = std::fs::File::options()
        .write(true)
        .open(lock_path(&d.dir()));
    fs2::FileExt::try_lock_exclusive(&file.unwrap()).unwrap();
}

/// The first sync gets a list that is out of date by the time it arrives.
#[tokio::test]
async fn a_slow_pull_does_not_undo_a_pull_by_another_process() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    server.state().slow_list = Some(std::time::Duration::from_millis(500));
    let _env = b.env();
    let sync = || device_sync(true, DeviceSyncDirection::Both, None);
    let other = async {
        // Until the server has answered the first one.
        while server.state().slow_list.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        server.state().stored.insert("demo".into(), wf("a"));
        sync().await
    };
    let (first, second) = tokio::join!(sync(), other);
    first.unwrap();
    second.unwrap();
    assert_eq!((server.demo(), b.local()), (wf("a"), wf("a")));
    assert!(b.saved().is_empty());
}

/// Takes as long as the wait for the lock.
#[tokio::test]
async fn nothing_is_synced_while_another_process_holds_the_lock() {
    let home = tempfile::tempdir().unwrap();
    let _env = EnvGuard::set([("MUR_HOME", home.path())]);
    let dir = home.path().join("workflows");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("demo.yaml"), wf("b")).unwrap();
    let _held = WorkflowLock::acquire(&dir).await.unwrap();

    // Any request would fail with another error.
    let url = "http://127.0.0.1:1";
    let client = reqwest::Client::new();
    let (pull, push) = tokio::join!(
        pull_workflows(home.path(), &client, url, "t", None),
        push_unsynced_workflows(url, "t", true, &HeldBack::Nothing),
    );
    for error in [pull.unwrap_err(), push.unwrap_err()] {
        assert!(
            error.to_string().contains("another `mur` process"),
            "{error:#}"
        );
    }
    assert!(!dir.join("demo.synced-sent").exists());
}

/// The state after a pull that wrote the file and was stopped before it wrote
/// the markers.
#[tokio::test]
async fn an_interrupted_pull_does_not_replace_a_newer_version() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    b.edit(&wf("a"));
    server.state().stored.insert("demo".into(), wf("a2"));
    assert_eq!(b.push().await, ["demo"]);
    b.sync().await;
    assert_eq!((server.demo(), b.local()), (wf("a2"), wf("a2")));
}

/// The uploads on record must not count for a file that a pull wrote.
#[tokio::test]
async fn a_pull_keeps_the_file_if_the_record_cannot_be_removed() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    std::fs::create_dir(b.dir().join("demo.synced-sent")).unwrap();
    server.state().stored.insert("demo".into(), wf("a"));
    b.sync().await;
    assert_eq!((server.demo(), b.local()), (wf("a"), wf("v1")));
    assert_eq!(
        base_sha256(&b.dir(), "demo"),
        sha256_hex(wf("v1").as_bytes())
    );
}

/// An older MUR, which takes no lock, pulls a newer version while a push is
/// reading the file. The FIFO holds the push at that point: it hands over
/// the old content only after the markers of the new version are written.
#[cfg(unix)]
#[tokio::test]
async fn a_pull_by_an_older_mur_during_a_push_does_not_lose_its_version() {
    let server = Server::start().await;
    let (a, b) = two_devices(&server).await;
    a.edit(&wf("a"));
    assert!(a.push().await.is_empty());

    let (dir, file) = (b.dir(), b.dir().join("demo.yaml"));
    std::fs::remove_file(&file).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&file).status();
    assert!(made.unwrap().success());
    let puller = std::thread::spawn(move || {
        // Returns once the push has opened the file.
        let mut pipe = std::fs::OpenOptions::new().write(true).open(file).unwrap();
        mark_synced(&dir, "demo", &wf("a")).unwrap();
        std::io::Write::write_all(&mut pipe, wf("b").as_bytes()).unwrap();
    });
    assert_eq!(b.push().await, ["demo"]);
    puller.join().unwrap();
    assert_eq!(server.demo(), wf("a"));
}

#[tokio::test]
async fn consecutive_uploads_are_each_based_on_the_last_one() {
    let server = Server::start().await;
    let d = Device::new(&server);
    for version in ["v1", "v2", "v3 – ü 中文"] {
        d.edit(&wf(version));
        assert!(d.push().await.is_empty());
        assert_eq!(server.demo(), wf(version));
    }
    let base = |v: &str| sha256_hex(wf(v).as_bytes());
    assert_eq!(
        server.state().bases,
        [String::new(), base("v1"), base("v2")]
    );
}

/// An older MUR left only `.synced`.
#[tokio::test]
async fn after_an_upgrade_a_pull_adds_the_base() {
    for edited in [false, true] {
        let server = Server::start().await;
        let (_a, b) = two_devices(&server).await;
        std::fs::remove_file(base_path(&b.dir(), "demo")).unwrap();
        if edited {
            b.edit(&wf("b"));
            // Without a pull the server cannot tell, so it refuses.
            assert_eq!(b.push().await, ["demo"]);
        } else {
            b.sync().await;
            b.edit(&wf("b"));
        }
        b.sync().await;
        assert_eq!(server.demo(), wf("b"), "edited: {edited}");
        assert!(b.saved().is_empty(), "edited: {edited}");
    }
}

#[tokio::test]
async fn a_base_from_before_an_older_mur_synced_does_not_count() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    assert_eq!(
        base_sha256(&b.dir(), "demo"),
        sha256_hex(wf("v1").as_bytes())
    );
    // An older MUR pulls v2.
    b.edit(&wf("v2"));
    std::fs::write(synced_path(&b.dir(), "demo"), content_hash(&wf("v2"))).unwrap();
    assert_eq!(base_sha256(&b.dir(), "demo"), "");
}

#[test]
fn a_damaged_base_is_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    mark_synced(dir.path(), "demo", "x").unwrap();
    let (marker, sha) = (content_hash("x"), sha256_hex(b"x"));
    assert_eq!(base_sha256(dir.path(), "demo"), sha);
    for damaged in [
        String::new(),
        marker.clone(),
        format!("{marker} {}", &sha[1..]),
        format!("{marker} {}", "Z".repeat(SHA256_HEX_LEN)),
        format!("{marker} {sha} extra"),
    ] {
        std::fs::write(base_path(dir.path(), "demo"), &damaged).unwrap();
        assert_eq!(base_sha256(dir.path(), "demo"), "", "{damaged:?}");
    }
}

#[tokio::test]
async fn an_upload_whose_reply_was_lost_is_not_a_conflict() {
    for pull_first in [false, true] {
        let server = Server::start().await;
        let (_a, b) = two_devices(&server).await;
        b.edit(&wf("b"));
        server.state().lose_reply = true;
        assert!(b.push().await.is_empty());
        if pull_first {
            b.sync().await;
        } else {
            assert!(b.push().await.is_empty());
        }
        b.edit(&wf("b2"));
        assert!(b.push().await.is_empty());
        assert_eq!(server.demo(), wf("b2"));
        assert!(b.saved().is_empty());
    }
}

/// Like above, but the workflow is edited again before anything is retried.
#[tokio::test]
async fn an_edit_after_a_lost_reply_is_not_a_conflict() {
    for synced_before in [false, true] {
        for pull_first in [false, true] {
            let server = Server::start().await;
            let b = Device::new(&server);
            if synced_before {
                b.edit(&wf("v1"));
                b.sync().await;
            }
            // Two in a row: the second is refused, then stored on the retry.
            for version in ["b", "b2"] {
                b.edit(&wf(version));
                server.state().lose_reply = true;
                assert!(b.push().await.is_empty());
                assert_eq!(server.demo(), wf(version));
            }
            b.edit(&wf("b3"));
            if pull_first {
                b.sync().await;
            } else {
                assert!(b.push().await.is_empty());
            }
            assert_eq!((server.demo(), b.local()), (wf("b3"), wf("b3")));
            assert!(b.saved().is_empty());
        }
    }
}

#[tokio::test]
async fn a_lost_reply_does_not_hide_a_newer_version_from_elsewhere() {
    let server = Server::start().await;
    let (a, b) = two_devices(&server).await;
    b.edit(&wf("b"));
    server.state().lose_reply = true;
    b.push().await;
    a.sync().await;
    a.edit(&wf("a"));
    assert!(a.push().await.is_empty());
    b.edit(&wf("b2"));
    assert_eq!(b.push().await, ["demo"]);
    assert_eq!(server.demo(), wf("a"));
    b.sync().await;
    assert_eq!(b.local(), wf("a"));
    assert_eq!(b.saved(), [wf("b2")]);
}

/// The edit undoes the upload, so the file matches the last synced version.
#[tokio::test]
async fn undoing_an_upload_whose_reply_was_lost_is_kept() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    b.edit(&wf("b"));
    server.state().lose_reply = true;
    b.push().await;
    b.edit(&wf("v1"));
    b.sync().await;
    assert_eq!((server.demo(), b.local()), (wf("v1"), wf("v1")));
    assert!(b.saved().is_empty());
}

#[tokio::test]
async fn a_fix_follows_a_broken_upload_whose_reply_was_lost() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    b.edit("steps: [");
    server.state().lose_reply = true;
    b.push().await;
    b.edit(&wf("fixed"));
    b.sync().await;
    assert_eq!(server.demo(), wf("fixed"));
}

/// An upload that was certainly not stored leaves the record as it was.
#[tokio::test]
async fn an_upload_that_was_not_stored_is_not_recorded() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    let record = || std::fs::read_to_string(b.dir().join("demo.synced-sent")).unwrap();
    b.edit(&wf("b"));
    server.state().lose_reply = true;
    b.push().await;
    let before = record();
    assert!(before.contains(&sha256_hex(wf("b").as_bytes())));

    b.edit(&wf("b2"));
    {
        let _env = b.env();
        // Port 1 refuses the connection.
        push_unsynced_workflows("http://127.0.0.1:1", "t", true, &HeldBack::Nothing)
            .await
            .unwrap();
    }
    assert_eq!(record(), before);

    server.state().stored.insert("demo".into(), wf("a"));
    assert_eq!(b.push().await, ["demo"]);
    assert_eq!(record(), before);
}

/// The upload is still under way when its edit is undone and synced.
#[tokio::test]
async fn an_upload_that_arrives_after_its_edit_was_undone_is_not_a_conflict() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    b.edit(&wf("b"));
    server.state().delay_upload = true;
    b.push().await;
    assert_eq!(server.demo(), wf("v1"));
    b.edit(&wf("v1"));
    b.sync().await;
    server.state().stored.insert("demo".into(), wf("b"));
    b.edit(&wf("v2"));
    b.sync().await;
    assert_eq!((server.demo(), b.local()), (wf("v2"), wf("v2")));
    assert!(b.saved().is_empty());
}

/// A file that a pull wrote is not an edit of an earlier upload.
#[tokio::test]
async fn a_pulled_file_does_not_replace_an_earlier_upload() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    b.edit(&wf("b"));
    server.state().delay_upload = true;
    b.push().await;
    std::fs::remove_file(b.dir().join("demo.yaml")).unwrap();
    b.sync().await;
    assert_eq!(b.local(), wf("v1"));
    server.state().stored.insert("demo".into(), wf("b"));
    b.sync().await;
    assert_eq!((server.demo(), b.local()), (wf("b"), wf("b")));
}

#[tokio::test]
async fn a_refused_workflow_does_not_stop_the_others() {
    let server = Server::start().await;
    let (a, b) = two_devices(&server).await;
    a.edit(&wf("a"));
    a.push().await;
    b.edit(&wf("b"));
    for name in ["aaa", "zzz"] {
        std::fs::write(b.dir().join(format!("{name}.yaml")), wf(name)).unwrap();
    }
    assert_eq!(b.push().await, ["demo"]);
    let stored: Vec<_> = server.state().stored.keys().cloned().collect();
    assert_eq!(stored, ["aaa", "demo", "zzz"]);
}

#[tokio::test]
async fn a_workflow_deleted_elsewhere_but_edited_here_is_uploaded_again() {
    let server = Server::start().await;
    let (_a, b) = two_devices(&server).await;
    server.state().stored.clear();
    b.edit(&wf("b"));
    b.sync().await;
    assert_eq!(server.demo(), wf("b"));
}

#[test]
fn the_notice_names_what_was_refused() {
    assert_eq!(NotPushed::default().refused_notice(), None);
    let notice = NotPushed {
        refused: vec!["a".into(), "b".into()],
        ..Default::default()
    }
    .refused_notice()
    .unwrap();
    for part in ["Did not upload 2 workflow(s)", ": a, b.", "Run `mur sync`"] {
        assert!(notice.contains(part), "missing {part:?}: {notice}");
    }
    assert!(!notice.contains("rename"), "{notice}");
}

#[test]
fn the_notice_does_not_send_a_name_that_no_pull_updates_to_sync() {
    let notice = |names: &[&str]| {
        NotPushed {
            refused: names.iter().map(|n| n.to_string()).collect(),
            ..Default::default()
        }
        .refused_notice()
        .unwrap()
    };
    for name in ["a..b", "a~b", "a\\b", "-a"] {
        let said = notice(&[name]);
        assert!(!said.contains("Run `mur sync`"), "{said}");
        assert!(said.contains(&format!("with `-`: {name}. To")), "{said}");
    }
    let both = notice(&["a", "a~b"]);
    for part in ["Run `mur sync`", ": a, a~b.", "with `-`: a~b. To"] {
        assert!(both.contains(part), "missing {part:?}: {both}");
    }
}

/// The advice has to work: the renamed workflow is uploaded.
#[tokio::test]
async fn a_refused_name_that_no_pull_updates_uploads_once_renamed() {
    let server = Server::start().await;
    let d = Device::new(&server);
    server.state().stored.insert("a~b".into(), wf("other"));
    let old = d.dir().join("a~b.yaml");
    std::fs::write(&old, wf("mine")).unwrap();
    d.sync().await;
    assert_eq!(d.push().await, ["a~b"], "a sync does not settle it");
    std::fs::rename(old, d.dir().join("a-b.yaml")).unwrap();
    assert!(d.push().await.is_empty());
    let state = server.state();
    assert_eq!(state.stored["a-b"], wf("mine"));
    assert_eq!(state.stored["a~b"], wf("other"));
}
