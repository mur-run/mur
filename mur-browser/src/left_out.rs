//! Tell the agent which bound profiles a live session started without (#3208).
//!
//! Two profiles holding a session for one host cannot share a browser, so
//! [`crate::merge::merge_states`] leaves both out. Their sites then open
//! logged out, which looks exactly like an expired login; without a word the
//! agent would send the user to log in again, and that fixes nothing.
//!
//! The note goes on the first tool result of the session, and again on every
//! navigation that targets or lands on a left-out profile's site: one server
//! outlives many conversations, so a note shown once is soon out of sight.

use crate::merge::{Conflict, LeftOut, within};
use crate::nav_confirm::PAGE_URL_PREFIX;
use crate::proxy::{Decision, Downstream, Hook, Request};
use serde_json::{Value, json};

/// One line per conflict: who was left out, why, and what to do about it.
pub fn notice(conflicts: &[Conflict]) -> String {
    let lines: Vec<String> = conflicts
        .iter()
        .map(|c| {
            let [a, b] = &c.sites;
            format!(
                "Browser profiles {a:?} and {b:?} were left out of this session: both hold a \
                 login for {}, and one session cannot hold two logins for the same host. Their \
                 sites open logged out here. The saved logins are unchanged, so logging in again \
                 does not help; the user must keep only one of them bound, with `/browser live \
                 <hosts> --profile <site>` naming only the profiles to keep.",
                c.host
            )
        })
        .collect();
    lines.join("\n")
}

/// Wraps another hook; adds [`notice`] to the results described above. With
/// no conflict it only forwards.
pub struct LeftOutHook<H> {
    inner: H,
    notice: Option<String>,
    /// Hosts of the left-out logins. No loaded profile has a login there.
    hosts: Vec<String>,
    /// Hosts the left-out profiles are declared for, login or not.
    declared: Vec<String>,
    /// Hosts the loaded profiles are for.
    loaded: Vec<String>,
    shown: bool,
}

impl<H> LeftOutHook<H> {
    pub fn new(inner: H, conflicts: &[Conflict], left_out: &[LeftOut]) -> Self {
        Self {
            inner,
            notice: (!conflicts.is_empty()).then(|| notice(conflicts)),
            hosts: left_out.iter().flat_map(|l| l.hosts.clone()).collect(),
            declared: Vec::new(),
            loaded: Vec::new(),
            shown: false,
        }
    }

    /// Also explain the hosts the left-out profiles are `declared` for: a
    /// login saved only at an identity provider still leaves its own site
    /// logged out. A declared domain can be broad enough to cover a profile
    /// that did load, so a host in `loaded` at least as specific wins.
    pub fn with_sites(mut self, declared: Vec<String>, loaded: Vec<String>) -> Self {
        self.declared = declared;
        self.loaded = loaded;
        self
    }

    fn is_left_out(&self, host: &str) -> bool {
        let closest = |hosts: &[String]| {
            hosts
                .iter()
                .filter(|h| within(host, h))
                .map(String::len)
                .max()
        };
        closest(&self.hosts).is_some() || closest(&self.declared) > closest(&self.loaded)
    }

    fn annotate(&mut self, req: &Request, mut resp: Value) -> Value {
        let (Some(notice), Some(tool)) = (&self.notice, req.tool_name()) else {
            return resp;
        };
        if self.shown && !(tool == "browser_navigate" && self.reaches_left_out(req, &resp)) {
            return resp;
        }
        if let Some(content) = resp
            .pointer_mut("/result/content")
            .and_then(Value::as_array_mut)
        {
            content.insert(0, json!({"type": "text", "text": notice}));
            self.shown = true;
        }
        resp
    }

    /// The navigation asked for, or ended on, a left-out profile's site.
    fn reaches_left_out(&self, req: &Request, resp: &Value) -> bool {
        let target = req
            .tool_args()
            .and_then(|a| a.get("url"))
            .and_then(Value::as_str);
        let landed = resp
            .pointer("/result/content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .flat_map(str::lines)
            .filter_map(|l| l.strip_prefix(PAGE_URL_PREFIX));
        target.into_iter().chain(landed).any(|url| {
            let Ok(url) = url::Url::parse(url.trim()) else {
                return false;
            };
            self.is_left_out(url.host_str().unwrap_or_default())
        })
    }
}

impl<H: Hook> Hook for LeftOutHook<H> {
    async fn on_request(&mut self, req: Request, down: &Downstream) -> Decision {
        self.inner.on_request(req, down).await
    }

    async fn on_response(&mut self, req: &Request, resp: Value, down: &Downstream) -> Value {
        let resp = self.inner.on_response(req, resp, down).await;
        self.annotate(req, resp)
    }

    fn extra_tools(&self) -> Vec<Value> {
        self.inner.extra_tools()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::ForwardHook;

    fn hook() -> LeftOutHook<ForwardHook> {
        let conflict = Conflict {
            sites: ["a".into(), "b".into()],
            host: "idp.example".into(),
        };
        let left = |site: &str| LeftOut {
            site: site.into(),
            hosts: vec![format!("{site}.example"), "idp.example".into()],
        };
        LeftOutHook::new(ForwardHook, &[conflict], &[left("a"), left("b")])
    }

    fn call(tool: &str, args: Value) -> Request {
        serde_json::from_value(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": args}}))
        .unwrap()
    }

    fn ok(text: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": 1, "result": {"content": [{"type": "text", "text": text}]}})
    }

    fn noted(resp: &Value) -> bool {
        let first = resp["result"]["content"][0]["text"].as_str().unwrap();
        first.contains("left out of this session")
    }

    #[test]
    fn the_first_result_names_both_profiles_and_the_host_then_stays_quiet() {
        let mut h = hook();
        let snap = call("browser_snapshot", json!({}));
        let first = h.annotate(&snap, ok("page"));
        let text = first["result"]["content"][0]["text"].as_str().unwrap();
        for part in ["\"a\"", "\"b\"", "idp.example", "--profile <site>"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(first["result"]["content"][1]["text"], "page");
        assert_eq!(h.annotate(&snap, ok("page")), ok("page"));
    }

    #[test]
    fn every_navigation_to_a_left_out_site_is_explained() {
        let mut h = hook();
        h.annotate(&call("browser_snapshot", json!({})), ok("page"));
        let nav = |url: &str| call("browser_navigate", json!({ "url": url }));
        for _ in 0..2 {
            assert!(noted(&h.annotate(&nav("https://app.a.example/x"), ok(""))));
        }
        let redirected = ok("### Page\n- Page URL: https://idp.example/login\n");
        assert!(noted(&h.annotate(&nav("https://go.example/"), redirected)));
        assert!(!noted(&h.annotate(&nav("https://c.example/"), ok("fine"))));
    }

    #[test]
    fn a_reply_without_content_does_not_use_up_the_note() {
        let mut h = hook();
        let snap = call("browser_snapshot", json!({}));
        let error = json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -1, "message": "x"}});
        assert_eq!(h.annotate(&snap, error.clone()), error);
        assert!(noted(&h.annotate(&snap, ok("page"))));
    }

    #[test]
    fn no_conflict_changes_nothing() {
        let mut h = LeftOutHook::new(ForwardHook, &[], &[]);
        let snap = call("browser_snapshot", json!({}));
        assert_eq!(h.annotate(&snap, ok("page")), ok("page"));
    }
}
