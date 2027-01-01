//! What a person reads before answering for a terminal.
//!
//! [`Card`] is for a client that already holds the tool input. [`detail`] is
//! for approvals answered elsewhere: it leaves the runtime, so it is masked,
//! and it says when masking hid something that may run.

use super::command::Send;
use super::keys;
use super::terminals::{Terminals, show_enters, show_typed, typed_text, visible};
use crate::hitl::RiskTier;
use crate::hitl::intent::command;
use crate::hitl::pty_grant::{only_send, only_start};
use crate::hitl::tool_tier::pty;
use crate::redact::{hides_key_body, redact_credentials, redact_secrets};
use serde_json::Value;

/// Starts the line that says where the input goes.
const OPENED_WITH: &str = "opened with: ";
const UNKNOWN_START: &str = "unknown (started before this window)";
const MULTIPLEXERS: &[&str] = &[
    "tmux", "tmate", "screen", "zellij", "byobu", "dtach", "abduco",
];
/// A real detail has at most one of each: what it was opened with, and
/// [`RESUMED`]. More would push the call off the screen.
const MAX_CLAIMS: usize = 2;
const RESUMED: &str = "may have resumed an earlier shell, possibly as another user";
/// In a detail whose masked part may be code. An approval that sees it refuses.
pub const HIDDEN_CODE: &str = "part of this command is hidden and may run something";
const MASKED: &str = "secrets are masked";
/// What can start a command inside a value that was masked as a credential.
/// `⏎` is how a card writes a newline.
const RUNS_SOMETHING: &[&str] = &["$(", "`", ";", "|", "&", "\n", "\r", "⏎"];

/// How a vault value shows, and the same while credentials are looked for.
const VAULT_TAG: &str = "[SECRET:";
const HELD_TAG: &str = "[SECRET\u{e000}";
/// What [`redact_credentials`] puts in place of a value.
const VALUE_GONE: &str = "[REDACTED]";

/// A variable set on the same line can point the host-key check elsewhere, and
/// nothing in the agent's own process could tell.
const START_NOT_PLAIN: &str = "this does more than open a terminal, and may change how the host \
     is checked (MUR_HOME, GIT_SSH_COMMAND): read the whole command";

/// What to add to a command that opens a terminal but is not just that.
pub fn start_warning(cmd: &str) -> Option<&'static str> {
    (pty::starts(cmd) && only_start(cmd).is_none() && only_send(cmd).is_none())
        .then_some(START_NOT_PLAIN)
}

/// The lines a client shows above the raw input of a call that types into or
/// opens a terminal. `None` for any other call.
pub fn terminal_lines(
    tool_name: &str,
    input: &Value,
    terminals: &Terminals,
) -> Option<Vec<String>> {
    if let Some(card) = Card::of(tool_name, input, terminals) {
        return Some(card.lines());
    }
    let cmd = command(tool_name, Some(input))?;
    pty::asks_every_time(tool_name, Some(input)).then(|| {
        std::iter::once(visible(cmd))
            .chain(start_warning(cmd).map(str::to_owned))
            .collect()
    })
}

/// One `mur pty send`, as a person should read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    /// `prod-9f31c2ab ▸ rm -rf /srv/x ⏎`
    pub typed: String,
    /// `opened with: ssh deploy@prod`
    pub opened_with: String,
    pub warning: Option<&'static str>,
}

impl Card {
    /// `None` for anything but exactly one `send`: that is shown as written.
    pub fn of(tool_name: &str, input: &Value, terminals: &Terminals) -> Option<Self> {
        let send = only_send(command(tool_name, Some(input))?)?;
        Some(Self::of_send(&send, terminals, &mut show_typed))
    }

    /// `show` turns the agent's text into what is displayed.
    fn of_send(send: &Send, terminals: &Terminals, show: &mut dyn FnMut(&str) -> String) -> Self {
        let opened = terminals.opened_with_by(&send.name, show);
        let resumed = terminals.started_with(&send.name).is_some_and(|c| {
            c.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|w| MULTIPLEXERS.contains(&w))
        });
        Self {
            typed: summary(send, show),
            opened_with: format!(
                "{OPENED_WITH}{}",
                opened.unwrap_or_else(|| UNKNOWN_START.to_owned())
            ),
            warning: resumed.then_some(RESUMED),
        }
    }

    pub fn lines(&self) -> Vec<String> {
        [self.typed.clone(), self.opened_with.clone()]
            .into_iter()
            .chain(self.warning.map(str::to_owned))
            .collect()
    }
}

/// `prod-9f31c2ab ▸ ls ⏎`, for a transcript row.
pub fn typed_summary(send: &Send) -> String {
    summary(send, &mut show_typed)
}

fn summary(send: &Send, show: &mut dyn FnMut(&str) -> String) -> String {
    let name = show(&send.name);
    format!("{name} ▸ {}", show(&typed_text(send)))
}

/// The agent's text, masked and safe to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Masked {
    pub text: String,
    /// Masking took out something that may run: see [`HIDDEN_CODE`].
    pub hides_code: bool,
}

/// What `send` types. `mask` replaces the vault's values.
pub fn masked_line(send: &Send, mask: impl Fn(&str) -> String) -> Masked {
    let mut m = Masker::new(mask);
    let text = m.typed(&typed_text(send));
    m.done(text)
}

/// Any other command, or a part of one. `mask` replaces the vault's values.
pub fn masked_command(cmd: &str, mask: impl Fn(&str) -> String) -> Masked {
    let mut m = Masker::new(mask);
    let text = m.command(cmd);
    m.done(text)
}

/// Masks text for a [`detail`], and remembers what that hid.
struct Masker<F> {
    mask: F,
    masked: bool,
    hides_code: bool,
    /// Every vault tag in the text was put there by `mask`.
    own_tags: bool,
}

impl<F: Fn(&str) -> String> Masker<F> {
    fn new(mask: F) -> Self {
        Self {
            mask,
            masked: false,
            hides_code: false,
            own_tags: false,
        }
    }

    /// Secrets known by their value or shape. They can span lines, so this
    /// needs the text as written. The vault goes first: its values show as
    /// their names, and a person who sees a name knows what it stands for.
    fn secrets(&mut self, text: &str) -> String {
        self.own_tags = ![VAULT_TAG, HELD_TAG].iter().any(|t| text.contains(t));
        let named = (self.mask)(text);
        let clean = redact_secrets(&named).into_owned();
        self.masked |= clean != text;
        self.hides_code |= lost_code(&named, &clean) || hides_key_body(&named);
        clean
    }

    /// Values known by the name before them.
    fn credentials(&mut self, text: &str) -> String {
        // The name in a vault tag is there to be read. Its `SECRET:` looks like
        // a credential field, which would also hide what is typed after it. A
        // tag the agent wrote itself gets no such treatment.
        let clean = if self.own_tags {
            redact_credentials(&text.replace(VAULT_TAG, HELD_TAG)).replace(HELD_TAG, VAULT_TAG)
        } else {
            redact_credentials(text).into_owned()
        };
        self.masked |= clean != text;
        self.hides_code |= lost_code(text, &clean)
            || keys::mentioned(&clean) < keys::mentioned(text)
            || (clean != text && masks_next_word(&clean));
        clean
    }

    /// Credentials are looked for once a newline is `⏎`. Before that it is
    /// just space between a name and its value, so for `--password`, Enter,
    /// `rm` the `rm` would be hidden without a warning.
    fn typed(&mut self, text: &str) -> String {
        let lines = show_enters(&self.secrets(text));
        show_typed(&self.credentials(&lines))
    }

    fn command(&mut self, cmd: &str) -> String {
        let named = self.secrets(cmd);
        visible(&self.credentials(&named))
    }

    fn done(self, text: String) -> Masked {
        Masked {
            text,
            hides_code: self.hides_code,
        }
    }
}

/// [`typed_summary`] when `cmd` is exactly one `send`.
pub fn summary_of(cmd: &str) -> Option<String> {
    only_send(cmd).as_ref().map(typed_summary)
}

/// Everything to show for a call that types into or opens a terminal, when it
/// is answered away from the client that has the tool input. `mask` replaces
/// the vault's values. Never shortened: a cut would hide the part that matters.
pub fn detail(
    tool_name: &str,
    input: &Value,
    terminals: &Terminals,
    tier: Option<RiskTier>,
    mask: impl Fn(&str) -> String,
) -> Option<String> {
    let cmd = command(tool_name, Some(input))?;
    if !pty::asks_every_time(tool_name, Some(input)) {
        return None;
    }
    let mut m = Masker::new(mask);
    let mut out = match only_send(cmd) {
        Some(send) => Card::of_send(&send, terminals, &mut |t| m.typed(t)).lines(),
        None => vec![m.command(cmd)],
    };
    out.extend(start_warning(cmd).map(str::to_owned));
    if let Some(tier) = tier {
        out.push(format!("risk: {tier:?}"));
    }
    if m.hides_code {
        out.push(HIDDEN_CODE.to_owned());
    } else if m.masked {
        out.push(MASKED.to_owned());
    }
    Some(out.join("\n"))
}

/// What a [`detail`] says about where the input goes, worded as the agent's
/// claim: the agent supplies the detail, so this must not read like a line MUR
/// worked out itself. The first line is the input, so it is never taken for
/// one of these.
pub fn origin_claims(detail: &str) -> Vec<String> {
    let mut claims: Vec<String> = detail
        .lines()
        .skip(1)
        .filter_map(|l| match l.strip_prefix(OPENED_WITH) {
            Some(what) => Some(format!("the agent says it was opened with: {what}")),
            None => (l == RESUMED).then(|| format!("the agent says it {RESUMED}")),
        })
        .collect();
    let more = claims.len().saturating_sub(MAX_CLAIMS);
    if more > 0 {
        claims.truncate(MAX_CLAIMS);
        claims.push(format!("… and {more} more such lines from the agent"));
    }
    claims
}

/// Did masking remove something that can start a command? Counted, so that
/// what is still readable next to a masked value does not count as hidden.
fn lost_code(before: &str, after: &str) -> bool {
    RUNS_SOMETHING
        .iter()
        .any(|s| after.matches(s).count() < before.matches(s).count())
}

/// Is a masked value one that a shell would not give to the name before it? A
/// guess from the masked text, not a parse of the command. In
/// `token= reboot`, and with `reboot` on the next line, it is a command. After
/// a `\` the next line is still the same one.
fn masks_next_word(clean: &str) -> bool {
    let joined = clean.replace("\\\n", " ");
    let mut parts: Vec<&str> = joined.split(VALUE_GONE).collect();
    parts.pop();
    parts.iter().any(|before| {
        let name = before.trim_end();
        let gap = &before[name.len()..];
        gap.contains(['\r', '\n']) || (!gap.is_empty() && name.ends_with('='))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn terminals() -> Terminals {
        let mut t = Terminals::default();
        t.note(
            "mur pty start prod -- ssh deploy@prod",
            "started prod-9f31c2ab\n",
        );
        t.note(
            "mur pty start tm -- ssh h 'tmux new -A'",
            "started tm-x9f31c2ab\n",
        );
        t
    }

    fn detail_of(cmd: &str) -> Option<String> {
        let input = json!({ "command": cmd });
        detail(
            "bash",
            &input,
            &terminals(),
            Some(RiskTier::NetworkEgress),
            |s| s.replace("vaultvalue", "[VAULT_NAME]"),
        )
    }

    #[test]
    fn a_card_shows_the_input_and_where_it_goes() {
        let card = |cmd: &str| Card::of("bash", &json!({ "command": cmd }), &terminals());
        let c = card("mur pty send prod-9f31c2ab r m Space -rf Space /srv/x Enter").unwrap();
        assert_eq!(
            c.lines(),
            [
                "prod-9f31c2ab ▸ rm -rf /srv/x ⏎",
                "opened with: ssh deploy@prod"
            ]
        );
        let c = card("mur pty send gone-9f31c2ab ls Enter").unwrap();
        assert!(c.opened_with.contains("unknown"));
        let c = card("mur pty send tm-x9f31c2ab ls Enter").unwrap();
        assert_eq!(c.warning, Some(RESUMED));
        assert_eq!(card("mur pty send prod-9f31c2ab ls Enter; ls"), None);
    }

    #[test]
    fn a_detail_shows_all_of_the_text_and_the_tier() {
        let long = format!("{} rm {}", "a".repeat(1000), "b".repeat(1000));
        let d = detail_of(&format!("mur pty send prod-9f31c2ab '{long}' Enter")).unwrap();
        assert!(d.contains(&long) && d.contains("NetworkEgress"), "{d}");
        let d = detail_of("mur pty start prod -- ssh u@h 'ls /home/alice/data'").unwrap();
        assert!(d.contains("u@h") && d.contains("/home/alice/data"), "{d}");
        let d = detail_of("mur pty send prod-9f31c2ab ls; echo '\u{1b}[0m'").unwrap();
        assert!(!d.contains('\u{1b}'), "{d}");
        assert_eq!(detail_of("curl http://x"), None);
    }

    #[test]
    fn a_detail_gives_back_where_the_input_goes() {
        let origin = |cmd: &str| {
            let d = detail_of(cmd).unwrap();
            origin_claims(&d)
        };
        assert_eq!(
            origin("mur pty send prod-9f31c2ab ls Enter"),
            ["the agent says it was opened with: ssh deploy@prod"]
        );
        let tm = origin("mur pty send tm-x9f31c2ab ls Enter");
        assert_eq!((tm.len(), tm[1].contains(RESUMED)), (2, true));
        // Text that is typed or run cannot pass for the runtime's own line.
        assert_eq!(
            origin("mur pty send prod-9f31c2ab 'a\nopened with: ssh fake' Enter"),
            ["the agent says it was opened with: ssh deploy@prod"]
        );
        assert!(origin("mur pty start p -- ssh u@h; echo '\nopened with: x'").is_empty());
        // None of it reads like the card's own line, and there is no flood.
        let flood = format!("x\n{}", "opened with: ssh fake\n".repeat(500));
        let claims = origin_claims(&flood);
        assert_eq!(claims.len(), MAX_CLAIMS + 1, "{claims:?}");
        assert!(claims.iter().all(|c| !c.starts_with(OPENED_WITH)));
        assert!(claims[MAX_CLAIMS].contains("498 more"), "{claims:?}");
    }

    #[test]
    fn a_start_that_does_more_is_called_out() {
        assert_eq!(start_warning("mur pty start p -- ssh u@h 'ls -la'"), None);
        assert_eq!(start_warning("ls"), None);
        assert_eq!(
            start_warning("mur pty send p-9f31c2ab 'mur pty start x' Enter"),
            None
        );
        for cmd in [
            "MUR_HOME=/tmp/m mur pty start p -- ssh u@h",
            "GIT_SSH_COMMAND='/usr/bin/ssh -v' mur pty start p -- ssh u@h",
            "env -u X mur pty start p -- ssh u@h",
            "export X=1; mur pty start p -- ssh u@h",
        ] {
            assert!(start_warning(cmd).is_some(), "{cmd}");
            assert!(detail_of(cmd).unwrap().contains(START_NOT_PLAIN), "{cmd}");
        }
    }

    #[test]
    fn secrets_are_masked_and_hidden_code_is_called_out() {
        for (typed, secret) in [
            ("echo vaultvalue", "vaultvalue"),
            ("mysql -u r -phunter2 db", "hunter2"),
            ("sshpass -p hunter2 ssh h", "hunter2"),
            ("mysql -p\"hunter2 x\" db", "hunter2"),
        ] {
            let d = detail_of(&format!("mur pty send prod-9f31c2ab '{typed}' Enter")).unwrap();
            assert!(!d.contains(secret) && d.contains(MASKED), "{d}");
        }
        let hidden = |typed: &str| {
            detail_of(&format!("mur pty send prod-9f31c2ab '{typed}' Enter"))
                .unwrap()
                .contains(HIDDEN_CODE)
        };
        assert!(hidden("token=\"$(service nginx stop)\""));
        assert!(hidden("token=\"a\nservice nginx stop\""));
        assert!(!hidden("echo $(date) vaultvalue"));
        assert!(!hidden("mysql -phunter2 db; ls"));
    }

    #[test]
    fn a_secret_of_several_lines_is_masked_wherever_it_shows() {
        const VAULT: &str = "vault-one\r\n\tvault-two";
        const PEM: &str =
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEbody\n-----END RSA PRIVATE KEY-----";
        for (secret, part, runs) in [(VAULT, "vault-two", false), (PEM, "MIIEbody", true)] {
            let cmd = format!("mur pty send prod-9f31c2ab 'x {secret}' Enter");
            let mut t = terminals();
            let show = |t: &Terminals, cmd: &str| {
                detail("bash", &json!({ "command": cmd }), t, None, |s| {
                    s.replace(VAULT, "[V]")
                })
                .unwrap()
            };
            let typed = show(&t, &cmd);
            // It also shows as what the terminal was opened with.
            t.note(&cmd, "prod-9f31c2ab is now prod-x4be07d15 (why)\n");
            let opened = show(&t, "mur pty send prod-x4be07d15 ls Enter");
            assert!(opened.contains("ssh deploy@prod, then x "), "{opened}");
            for d in [typed, opened] {
                assert!(!d.contains(part), "{d}");
                // Each line of an unknown key is run by the shell.
                assert_eq!(d.contains(HIDDEN_CODE), runs, "{d}");
                assert_eq!(d.contains(MASKED), !runs, "{d}");
            }
        }
    }

    /// The text between the markers is the agent's, so it can be the part of
    /// the command that matters.
    #[test]
    fn text_between_private_key_markers_is_not_hidden_silently() {
        const B: &str = "-----BEGIN PRIVATE KEY-----";
        const E: &str = "-----END PRIVATE KEY-----";
        for rm in [
            format!("rm -rf -- \"{B}\" /srv/data \"{E}\""),
            format!("rm -rf -- {B} /srv/data"),
        ] {
            for cmd in [
                format!("mur pty send prod-9f31c2ab '{rm}' Enter"),
                format!("mur pty send prod-9f31c2ab ls Enter; {rm}"),
            ] {
                let d = detail_of(&cmd).unwrap();
                assert!(d.contains("/srv/data") || d.contains(HIDDEN_CODE), "{d}");
            }
        }
        let d = detail_of(&format!(
            "mur pty send prod-9f31c2ab 'grep \"{B}\" f' Enter"
        ))
        .unwrap();
        assert!(d.contains(MASKED), "{d}");
    }

    /// Ctrl-C drops what was typed before it, so the shell runs the rest.
    #[test]
    fn a_masked_value_cannot_hide_a_key_or_the_next_word() {
        for args in [
            "'token=\"' C-c 'rm -rf /srv/data #\"' Enter",
            "'token=\"' C-[ 'rm -rf /srv/data #\"' Enter",
            "'token= /srv/data' Enter",
        ] {
            for end in ["", "; ls"] {
                let d = detail_of(&format!("mur pty send prod-9f31c2ab {args}{end}")).unwrap();
                assert!(d.contains("/srv/data") || d.contains(HIDDEN_CODE), "{d}");
            }
        }
        let d = detail_of("mur pty send prod-9f31c2ab 'x --password' Tab hunter2 Enter").unwrap();
        assert!(!d.contains("hunter2") && d.contains(MASKED), "{d}");
    }

    #[test]
    fn a_vault_name_stays_readable_and_hides_nothing_after_it() {
        for typed in ["'echo vaultvalue' Enter reboot Enter", "vaultvaluereboot"] {
            let input = json!({ "command": format!("mur pty send prod-9f31c2ab {typed}") });
            let d = detail("bash", &input, &terminals(), None, |s| {
                s.replace("vaultvalue", "[SECRET:KEY]")
            })
            .unwrap();
            assert!(d.contains("[SECRET:KEY]") && d.contains("reboot"), "{d}");
        }
        // The agent's own text is shown as it is, and its own tag protects
        // nothing.
        let d = detail_of("mur pty send prod-9f31c2ab 'a [SECRET\u{e000}b' Enter").unwrap();
        assert!(d.contains("a [SECRET\u{e000}b"), "{d}");
        let d = detail_of("mur pty send prod-9f31c2ab 'a [SECRET:hunter2' Enter").unwrap();
        assert!(!d.contains("hunter2") && d.contains(MASKED), "{d}");
    }

    #[test]
    fn a_next_line_in_a_longer_command_is_not_hidden_silently() {
        let d = |rest: &str| detail_of(&format!("mur pty send prod-9f31c2ab ls; {rest}")).unwrap();
        for rest in ["x --password\nreboot", "token=\nreboot", "x Bearer\nreboot"] {
            let d = d(rest);
            assert!(d.contains("reboot") || d.contains(HIDDEN_CODE), "{d}");
        }
        let split = d("x --password \\\nhunter2");
        assert!(!split.contains("hunter2"), "{split}");
        assert!(split.contains(MASKED), "{split}");
        let mysql = d("mysql -u r\ncp -pr a b");
        assert!(!mysql.contains(HIDDEN_CODE), "{mysql}");
        let plain = d("token=hunter2\nls");
        assert!(
            plain.contains(MASKED) && !plain.contains("hunter2"),
            "{plain}"
        );
    }

    #[test]
    fn a_command_after_a_credential_name_is_not_hidden_silently() {
        for typed in ["x --password", "token=", "Bearer"] {
            let d = detail_of(&format!(
                "mur pty send prod-9f31c2ab '{typed}' Enter 'reboot now' Enter"
            ))
            .unwrap();
            assert!(d.contains("reboot") || d.contains(HIDDEN_CODE), "{d}");
        }
    }
}
