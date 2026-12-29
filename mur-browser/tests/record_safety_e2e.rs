//! Browser-backed lock for what recording tells the agent and what it writes:
//! an action that worked is never answered with an error (the agent would do
//! it twice), a recorded step replays onto the same element, and a typed
//! password never reaches `actions.yaml`.
//!
//! Opt-in: set `MUR_BROWSER_E2E=1` (needs what `replay_ambiguous_e2e` needs).

use mur_browser::proxy::{playwright_command, run_io};
use mur_browser::recorder::{self, Mode, RecordHook, Run};
use mur_browser::replay::{ReplayOptions, replay_live};
use mur_browser::{caps, chromium, live_proxy};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines};
use tokio::net::TcpListener;

const GATE: &str = "MUR_BROWSER_E2E";
const PIPE: usize = 256 * 1024;

/// Two buttons share role and name, so only their surroundings tell them apart.
const PAGE: &str = "<!doctype html><meta charset=utf-8><title>shop</title>\
    <label id=lab>Password <input id=pw type=password></label><input id=bare type=password>\
    <input id=plain aria-label=Plain><input id=agree type=checkbox checked>\
    <span id=closed></span>\
    <iframe srcdoc='<input type=password aria-label=Framed>'></iframe>\
    <div><span>Apple</span> <button onclick=\"buy('apple')\">Buy</button></div>\
    <div><span>Pear</span> <button onclick=\"buy('pear')\">Buy</button></div>\
    <button id=go onclick=\"document.getElementById('out').textContent+='went '\">Checkout</button>\
    <form onsubmit=\"event.preventDefault();buy('search')\"><input id=q aria-label=Search></form>\
    <input id=blurs aria-label=Blurs oninput='this.blur()' \
    onkeydown=\"if(event.key=='Enter')buy('blurred')\">\
    <input id=gone aria-label=Gone oninput='this.remove()'>\
    <button id=slow onclick=\"hang('click')\">Slow</button><button id=off disabled>Off</button>\
    <select id=pick onchange=\"hang('pick')\"><option>a<option>b</select>\
    <input id=stuck oninput=\"hang('typed')\"><input id=shut disabled>\
    <input class=twin oninput=\"buy('twin');this.after(this.cloneNode())\">\
    <p id=out>idle </p>\
    <script>setTimeout(()=>{const b=document.createElement('button');b.id='late';\
    b.textContent='Late';b.onclick=()=>buy('late');document.body.append(b)},1500);\
    function buy(x){fetch('/order/'+x,{method:'POST'})}\
    function hang(x){navigator.sendBeacon('/order/'+x);\
    const t=Date.now();while(Date.now()-t<7000);}\
    document.getElementById('closed').attachShadow({mode:'closed'})\
    .innerHTML='<input type=password>'</script>";

fn gated() -> bool {
    if std::env::var_os(GATE).is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    eprintln!("skipped: set {GATE}=1 to run the record safety e2e");
    false
}

type Orders = Arc<Mutex<Vec<String>>>;

/// Takes an order and sends the browser on to a host that does not exist.
const MOVED: &str = "HTTP/1.1 302 Found\r\nLocation: https://receipt.invalid/\r\n\
    Content-Length: 0\r\nConnection: close\r\n\r\n";

/// Serve `PAGE` and remember every order the page really posted.
async fn serve() -> (String, Orders) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let orders = Orders::default();
    let seen = orders.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                if let Some(rest) = head.strip_prefix("POST /order/") {
                    let item = rest.split(' ').next().unwrap_or_default();
                    seen.lock().unwrap().push(item.to_owned());
                }
                if head.starts_with("GET /confirm ") {
                    seen.lock().unwrap().push("confirm".to_owned());
                    let _ = sock.write_all(MOVED.as_bytes()).await;
                    return;
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{PAGE}",
                    PAGE.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}/"), orders)
}

async fn orders_after(orders: &Orders, at_least: usize) -> Vec<String> {
    for _ in 0..60 {
        if orders.lock().unwrap().len() >= at_least {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    orders.lock().unwrap().clone()
}

/// A recording session, driven over MCP the way an agent drives it.
struct Session {
    agent: DuplexStream,
    replies: Lines<BufReader<DuplexStream>>,
    next_id: u64,
    /// Working directory of the server, so files it parks are visible too.
    dir: tempfile::TempDir,
    _server: tokio::process::Child,
}

impl Session {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut args = vec![
            "--headless".to_owned(),
            "--isolated".to_owned(),
            "--browser=chromium".to_owned(),
            caps::testing_arg(),
        ];
        args.extend(live_proxy::record_snapshot_args(&args));
        args.extend(chromium::headless_exe_args(
            chromium::system_browsers_dir().as_deref(),
        ));
        args.extend(chromium::system_extra_args());
        let mut server = playwright_command(&args)
            .unwrap()
            .current_dir(dir.path())
            .spawn()
            .unwrap();
        let (to, from) = (server.stdin.take().unwrap(), server.stdout.take().unwrap());
        let run = Run {
            name: "record-safety-e2e".into(),
            mode: Mode::Test,
            profile: None,
            recorded_at: chrono::Utc::now(),
            description: None,
            tags: vec![],
            replayed_at: None,
            replay_count: 0,
            steps: vec![],
            missing: Vec::new(),
        };
        let hook = RecordHook::with_actions_path(run, dir.path().join("actions.yaml"));
        let (agent, agent_in) = tokio::io::duplex(PIPE);
        let (agent_out, replies) = tokio::io::duplex(PIPE);
        tokio::spawn(run_io(agent_in, agent_out, to, from, hook));
        let mut session = Self {
            agent,
            replies: BufReader::new(replies).lines(),
            next_id: 0,
            dir,
            _server: server,
        };
        let hello = json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "record-safety-e2e", "version": "1"}});
        session.request("initialize", hello).await;
        session
            .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        session
    }

    async fn send(&mut self, message: Value) {
        let line = format!("{message}\n");
        self.agent.write_all(line.as_bytes()).await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let line = tokio::time::timeout(Duration::from_secs(60), self.replies.next_line())
                .await
                .expect("the server answered in time")
                .unwrap()
                .expect("the session is still open");
            match serde_json::from_str::<Value>(&line) {
                Ok(m) if m["id"] == id && m.get("method").is_none() => return m,
                _ => continue,
            }
        }
    }

    /// Call a tool that works, and require that the agent is told it worked.
    async fn ok(&mut self, name: &str, arguments: Value) -> String {
        let params = json!({"name": name, "arguments": arguments});
        let reply = self.request("tools/call", params).await;
        assert!(
            reply.get("error").is_none() && reply["result"]["isError"] != true,
            "{name} worked, but the agent was told otherwise: {reply}"
        );
        let parts = reply["result"]["content"].as_array().unwrap();
        let texts: Vec<_> = parts.iter().filter_map(|c| c["text"].as_str()).collect();
        texts.join("\n")
    }

    fn recorded(&self) -> Run {
        let yaml = std::fs::read_to_string(self.dir.path().join("actions.yaml")).unwrap();
        recorder::from_yaml(&yaml).unwrap()
    }
}

/// Refs of the snapshot lines that contain `node`.
fn refs(snapshot: &str, node: &str) -> Vec<String> {
    let reference = |l: &str| Some(l.split_once("[ref=")?.1.split_once(']')?.0.to_owned());
    let lines = snapshot.lines().filter(|l| l.contains(node));
    lines.filter_map(reference).collect()
}

fn files_under(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => out.extend(files_under(&path)),
            false => out.push(path),
        }
    }
    out
}

#[tokio::test]
async fn an_action_that_worked_is_reported_as_worked_and_replays() {
    if !gated() {
        return;
    }
    let (url, orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    let page = s.ok("browser_snapshot", json!({})).await;
    let buy = refs(&page, "button \"Buy\"");
    let pear = json!({"element": "Buy button for Pear", "target": buy[1]});
    s.ok("browser_click", pear).await;
    assert_eq!(orders_after(&orders, 1).await, ["pear"]);
    let go = json!({"element": "the main checkout action", "target": "#go"});
    s.ok("browser_click", go).await;
    s.ok("browser_press_key", json!({"key": "Enter"})).await;
    let twice = json!({"text": "went went"});
    s.ok("browser_verify_text_visible", twice).await;

    let run = s.recorded();
    assert_eq!(run.steps.len(), 5, "{run:#?}");
    let report = replay_live(&run, &[], ReplayOptions::default(), None, None)
        .await
        .expect("replay ran");
    assert_eq!((report.passed, report.failed), (5, 0), "{report:#?}");
    assert_eq!(orders_after(&orders, 2).await, ["pear", "pear"]);
}

#[tokio::test]
async fn a_typed_password_never_reaches_disk() {
    if !gated() {
        return;
    }
    let (short, long) = ("hunter2", "Fake-Pass-12345x");
    let (url, _orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    let page = s.ok("browser_snapshot", json!({})).await;
    let named = refs(&page, "textbox \"Password\"").remove(0);
    let typed = json!({"element": "Password field", "target": named, "text": short});
    s.ok("browser_type", typed).await;
    let typed = json!({"element": "PIN field", "target": "#bare", "text": long});
    s.ok("browser_type", typed).await;
    // An unnamed field shows what was typed as its text in the snapshot.
    let page = s.ok("browser_snapshot", json!({})).await;
    let bare = refs(&page, long).remove(0);
    let click = json!({"element": "PIN field", "target": bare});
    s.ok("browser_click", click).await;
    let check =
        json!({"type": "textbox", "element": "Password field", "target": named, "value": short});
    s.ok("browser_verify_value", check).await;

    let leaks: Vec<_> = files_under(s.dir.path())
        .into_iter()
        .filter(|f| {
            let body = String::from_utf8_lossy(&std::fs::read(f).unwrap()).into_owned();
            body.contains(short) || body.contains(long)
        })
        .collect();
    assert!(leaks.is_empty(), "a typed password is on disk in {leaks:?}");
    let run = s.recorded();
    assert_eq!(run.steps.len(), 5, "{run:#?}");
}

/// Every value the recording holds, in step order.
fn values(run: &Run) -> Vec<&str> {
    run.steps
        .iter()
        .filter_map(|s| s.value.as_deref())
        .collect()
}

/// Playwright types into the control of a label, so the label's own type says
/// nothing about where the text goes.
#[tokio::test]
async fn a_password_typed_through_its_label_is_masked() {
    if !gated() {
        return;
    }
    let (url, _orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    let typed = json!({"element": "Password label", "target": "#lab", "text": "hunter2"});
    s.ok("browser_type", typed).await;
    // Typed key by key, the text goes to whatever has the focus instead.
    s.ok(
        "browser_click",
        json!({"element": "PIN", "target": "#bare"}),
    )
    .await;
    let slowly = json!({"element": "Password label", "target": "#lab", "text": "swordfish",
        "slowly": true});
    s.ok("browser_type", slowly).await;
    let plain = json!({"element": "Plain field", "target": "#plain", "text": "hello"});
    s.ok("browser_type", plain).await;

    let run = s.recorded();
    let masked = "{{secret:record-safety-e2e/PASSWORD}}";
    assert_eq!(values(&run)[1..], [masked, "hello"], "{run:#?}");
    // `slowly` is not kept as a step, and the gap must not hold the text.
    assert_eq!(run.missing.len(), 1, "{run:#?}");
    let yaml = std::fs::read_to_string(s.dir.path().join("actions.yaml")).unwrap();
    for typed in ["hunter2", "swordfish"] {
        assert!(!yaml.contains(typed), "{yaml}");
    }
}

#[tokio::test]
async fn keys_pressed_in_a_password_field_are_not_recorded() {
    if !gated() {
        return;
    }
    let (url, _orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    let page = s.ok("browser_snapshot", json!({})).await;
    let framed = refs(&page, "textbox \"Framed\"").remove(0);
    for target in ["#bare", framed.as_str(), "#closed"] {
        let click = json!({"element": "password field", "target": target});
        s.ok("browser_click", click).await;
        for key in ["h", "Shift+U", "Digit7"] {
            let reply = s.ok("browser_press_key", json!({"key": key})).await;
            assert!(reply.contains("did not record"), "{key}: {reply}");
        }
        s.ok("browser_press_key", json!({"key": "Tab"})).await;
    }
    let click = json!({"element": "Plain field", "target": "#plain"});
    s.ok("browser_click", click).await;
    s.ok("browser_press_key", json!({"key": "x"})).await;

    let run = s.recorded();
    assert_eq!(values(&run)[1..], ["Tab", "Tab", "Tab", "x"], "{run:#?}");
}

/// A verified value is echoed as an assertion, not as an action. Neither
/// description is on the page, so neither can find the element again.
#[tokio::test]
async fn a_verified_value_replays_on_the_same_element() {
    if !gated() {
        return;
    }
    let (url, _orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    let typed = json!({"element": "the words to find", "target": "#plain", "text": "pears"});
    s.ok("browser_type", typed).await;
    for (kind, element, target, value) in [
        ("textbox", "the words to find", "#plain", "pears"),
        ("checkbox", "the consent box", "#agree", "true"),
    ] {
        let check = json!({"type": kind, "element": element, "target": target, "value": value});
        s.ok("browser_verify_value", check).await;
    }

    let run = s.recorded();
    let report = replay_live(&run, &[], ReplayOptions::default(), None, None)
        .await
        .expect("replay ran");
    assert_eq!(
        (report.passed, report.failed),
        (4, 0),
        "{run:#?}{report:#?}"
    );
}

/// `submit` presses Enter after the text; without that step replay would only
/// fill the field in.
#[tokio::test]
async fn text_typed_with_submit_is_submitted_again_on_replay() {
    if !gated() {
        return;
    }
    let (url, orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    let typed = json!({"element": "Search", "target": "#q", "text": "pears", "submit": true});
    s.ok("browser_type", typed).await;
    assert_eq!(orders_after(&orders, 1).await, ["search"]);

    let run = s.recorded();
    let report = replay_live(&run, &[], ReplayOptions::default(), None, None)
        .await
        .expect("replay ran");
    assert_eq!((report.passed, report.failed), (2, 0), "{report:#?}");
    assert_eq!(orders_after(&orders, 2).await, ["search", "search"]);
}

#[tokio::test]
async fn what_replay_cannot_do_is_refused_or_marked() {
    if !gated() {
        return;
    }
    let (url, _orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    let fields = json!([{"element": "Plain", "target": "#plain", "name": "Plain",
        "type": "textbox", "value": "filled"}]);
    let form = json!({"name": "browser_fill_form", "arguments": {"fields": fields}});
    let reply = s.request("tools/call", form).await;
    assert!(reply.get("error").is_some(), "{reply}");
    let read = json!({"function": "() => document.getElementById('plain').value"});
    let value = s.ok("browser_evaluate", read).await;
    assert!(
        !value.contains("filled"),
        "the form was not touched: {value}"
    );
    assert!(s.recorded().ensure_complete().is_ok());

    let drag = json!({"startElement": "Plain", "startTarget": "#plain",
        "endElement": "Checkout", "endTarget": "#go"});
    let reply = s.ok("browser_drag", drag).await;
    assert!(reply.contains("cannot be replayed"), "{reply}");
    let err = s.recorded().ensure_complete().unwrap_err().to_string();
    assert!(err.contains("browser_drag after step 1"), "{err}");
}

/// The field gives up its focus as soon as it holds text, so a bare Enter key
/// would go to the page instead.
#[tokio::test]
async fn submit_reaches_a_field_that_lost_its_focus() {
    if !gated() {
        return;
    }
    let (url, orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    let typed = json!({"element": "Blurs", "target": "#blurs", "text": "x", "submit": true});
    s.ok("browser_type", typed).await;
    assert_eq!(orders_after(&orders, 1).await, ["blurred"]);
    let report = replay_live(&s.recorded(), &[], ReplayOptions::default(), None, None)
        .await
        .expect("replay ran");
    assert_eq!(report.failed, 0, "{report:#?}");
    assert_eq!(orders_after(&orders, 2).await, ["blurred", "blurred"]);
}

/// The wait is not a step, so replay has to wait for the button itself.
#[tokio::test]
async fn a_button_drawn_late_is_clicked_once_on_replay() {
    if !gated() {
        return;
    }
    let (url, orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    s.ok("browser_wait_for", json!({"text": "Late"})).await;
    let click = json!({"element": "Late", "target": "#late"});
    s.ok("browser_click", click).await;
    assert_eq!(orders_after(&orders, 1).await, ["late"]);
    let report = replay_live(&s.recorded(), &[], ReplayOptions::default(), None, None)
        .await
        .expect("replay ran");
    assert_eq!(report.failed, 0, "{report:#?}");
    assert_eq!(orders_after(&orders, 2).await, ["late", "late"]);
}

/// The text goes in, then the field is gone and Enter times out.
#[tokio::test]
async fn typing_that_failed_after_the_text_went_in_is_marked() {
    if !gated() {
        return;
    }
    let (url, _orders) = serve().await;
    let mut s = Session::start().await;
    s.ok("browser_navigate", json!({"url": url})).await;
    for (target, whole) in [("#missing", true), ("#go", true), ("#gone", false)] {
        let typed = json!({"element": "x", "target": target, "text": "x", "submit": true});
        let call = json!({"name": "browser_type", "arguments": typed});
        let reply = s.request("tools/call", call).await;
        assert_eq!(reply["result"]["isError"], true, "{target}: {reply}");
        let complete = s.recorded().ensure_complete().is_ok();
        assert_eq!(complete, whole, "{target}: {reply}");
    }
}

/// The order went out and then the page hung until Playwright gave up.
#[tokio::test]
async fn an_action_that_timed_out_after_it_worked_is_marked() {
    if !gated() {
        return;
    }
    let (url, orders) = serve().await;
    for (tool, args, order) in [
        (
            "browser_navigate",
            json!({"url": format!("{url}confirm")}),
            Some("confirm"),
        ),
        (
            "browser_click",
            json!({"target": "#slow", "doubleClick": true}),
            Some("click"),
        ),
        (
            "browser_type",
            json!({"target": ".twin", "text": "x", "submit": true}),
            Some("twin"),
        ),
        (
            "browser_type",
            json!({"target": "#shut", "text": "x", "submit": true}),
            None,
        ),
        ("browser_click", json!({"target": "#off"}), None),
        ("browser_click", json!({"target": "#slow"}), Some("click")),
        (
            "browser_select_option",
            json!({"target": "#pick", "values": ["none"]}),
            None,
        ),
        (
            "browser_select_option",
            json!({"target": "#pick", "values": ["b"]}),
            Some("pick"),
        ),
        (
            "browser_type",
            json!({"target": "#stuck", "text": "x"}),
            Some("typed"),
        ),
    ] {
        orders.lock().unwrap().clear();
        let mut s = Session::start().await;
        s.ok("browser_navigate", json!({"url": url})).await;
        let call = json!({"name": tool, "arguments": args});
        let reply = s.request("tools/call", call).await;
        assert_eq!(reply["result"]["isError"], true, "{args}: {reply}");
        let seen = orders_after(&orders, order.iter().count()).await;
        assert_eq!(seen, Vec::from_iter(order), "{args}");
        let complete = s.recorded().ensure_complete().is_ok();
        assert_eq!(complete, order.is_none(), "{args}: {reply}");
    }
}
