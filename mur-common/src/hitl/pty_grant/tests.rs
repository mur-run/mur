use super::*;
use crate::hitl::tool_tier::classify;
use serde_json::json;

/// Started with `ssh`; on this machine; the same two after a change of user.
const REMOTE: &str = "prod-9f31c2ab";
const LOCAL: &str = "dbg-l9f31c2ab";
const REMOTE_MOVED: &str = "prod-x9f31c2ab";
const LOCAL_MOVED: &str = "dbg-lx9f31c2ab";

/// As a client asks: with the tier the classifier gives the command.
fn of(cmd: &str) -> Result<PtyScope, Refusal> {
    scope(cmd, classify("bash", Some(&json!({ "command": cmd }))))
}

fn send(name: &str, args: &str) -> Result<PtyScope, Refusal> {
    of(&format!("mur pty send {name} {args}"))
}

#[test]
fn plain_input_to_one_terminal_is_covered() {
    for args in [
        "ls Enter",
        "'ls -la /srv' Enter",
        "ls Space -la C-m",
        "C-c",
        r#"'echo "don'"'"'t"' Enter"#,
        "'echo $HOME' Enter",
        "--literal 'ls\n'",
        "exit Enter",
    ] {
        let s = send(REMOTE, args).unwrap_or_else(|e| panic!("{args}: {e:?}"));
        assert_eq!(s.key(), "pty-session:prod-9f31c2ab", "{args}");
    }
    let chain = format!(
        "mur pty send {REMOTE} ls Enter && mur pty wait {REMOTE} --for done --timeout 5s && mur pty capture {REMOTE}"
    );
    assert!(of(&chain).is_ok());
}

#[test]
fn input_that_is_not_plain_says_why() {
    for args in [
        "Up Enter",
        "C-r",
        "Tab",
        "Escape",
        "BSpace Enter",
        "'!!' Enter",
        "'^a^b' Enter",
        "'a != b' Enter",
        "r Enter",
        "FC Enter",
        "'echo 你好' Enter",
        "'，' Enter",
        "'a\tb' Enter",
        "ls",
        "q",
        "y",
        "'echo \"a' Enter",
        "'echo `a' Enter",
        "'ssh-KEYSCAN h' Enter",
        "'cat ~/.ssh/config' Enter",
        "'x stricthostkeychecking=no' Enter",
    ] {
        assert!(
            matches!(send(REMOTE, args), Err(Refusal::Input(_) | Refusal::Tier)),
            "{args}: {:?}",
            send(REMOTE, args)
        );
    }
    assert!(send(REMOTE, "Up Enter").unwrap_err().why().contains("`Up`"));
}

#[test]
fn recognised_risky_input_is_never_covered() {
    for args in [
        "'rm -rf x' Enter",
        "'systemctl stop x' Enter",
        "'service nginx stop' Enter",
        "'/usr/sbin/service nginx restart' Enter",
        "'rc-service nginx stop' Enter",
        "poweroff Enter",
        "'terraform apply' Enter",
    ] {
        assert_eq!(send(REMOTE, args), Err(Refusal::Tier), "{args}");
    }
}

#[test]
fn anything_but_a_plain_command_line_covers_one_call() {
    for (cmd, want) in [
        (
            format!("mur pty send {REMOTE} ls Enter; mur pty send {LOCAL} ls Enter"),
            Refusal::TwoTerminals,
        ),
        (format!("mur pty send {REMOTE} * Enter"), Refusal::Expands),
        (format!("mur pty send {REMOTE} ~ Enter"), Refusal::Expands),
        (
            format!("mur pty send {REMOTE} {{a,b}} Enter"),
            Refusal::Expands,
        ),
        (
            format!("mur pty send --literal {REMOTE} {{a,b}}"),
            Refusal::Expands,
        ),
        (
            // A variable as the command itself is stricter still.
            format!("mur pty send {REMOTE} \"$x\" Enter"),
            Refusal::Tier,
        ),
        (
            format!("mur pty send {REMOTE} \"echo $x\" Enter"),
            Refusal::Expands,
        ),
        (
            format!("mur pty send {REMOTE} ls Enter > f"),
            Refusal::Shape,
        ),
        (
            format!("mur pty send {REMOTE} ls Enter; make"),
            Refusal::Shape,
        ),
        (
            format!("mur pty send --new {REMOTE} ls Enter"),
            Refusal::Shape,
        ),
        (
            format!("mur pty send {REMOTE} ls Enter; mur pty capture --new {REMOTE}"),
            Refusal::Shape,
        ),
        (
            format!("/path/to/mur pty send {REMOTE} ls Enter"),
            Refusal::Shape,
        ),
        (
            format!("PATH=x mur pty send {REMOTE} ls Enter"),
            Refusal::Shape,
        ),
        (format!("mur 'pty' send {REMOTE} ls Enter"), Refusal::Shape),
        ("mur pty send prod ls Enter".into(), Refusal::Shape),
        (format!("mur pty capture {REMOTE}"), Refusal::Tier),
    ] {
        assert_eq!(of(&cmd), Err(want), "{cmd}");
    }
}

#[test]
fn network_commands_are_covered_only_over_ssh() {
    for name in [LOCAL, LOCAL_MOVED] {
        for args in [
            "'curl http://x' Enter",
            "'npm install' Enter",
            "'docker ps' Enter",
        ] {
            assert_eq!(send(name, args), Err(Refusal::Network), "{name} {args}");
        }
        assert!(send(name, "ls Enter").is_ok());
    }
    assert!(send(REMOTE, "'curl http://x' Enter").is_ok());
}

#[test]
fn leaving_a_shell_asks_only_where_it_may_lead_elsewhere() {
    for args in ["exit Enter", "'~.' Enter"] {
        assert!(send(REMOTE, args).is_ok(), "{args}");
        assert!(matches!(
            send(REMOTE_MOVED, args),
            Err(Refusal::Input(Reason::Returns(_)))
        ));
    }
}

#[test]
fn a_command_made_only_of_sends_is_read_as_them() {
    let cmd = format!("mur pty send {REMOTE} rm Space x Enter && mur pty wait {REMOTE} --for x");
    let sends = sends_only(&cmd).unwrap();
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].keys, ["rm", "Space", "x", "Enter"]);
    assert!(only_send(&cmd).is_none());
    for cmd in [
        "mur pty list",
        "ls; mur pty send d x",
        "mur pty send d x; mur pty run -- ls",
        "mur pty send d x; mur pty capture d \"$(rm -rf /srv/x)\"",
        "mur pty send d x; mur pty capture $x",
        "mur pty send d x; mur pty stop d --new-flag",
    ] {
        assert!(sends_only(cmd).is_none(), "{cmd}");
    }
}

#[test]
fn a_start_is_read_for_its_name_and_program() {
    let (name, program) = only_start("mur pty start prod --rows 40 -- ssh u@h 'ls -la'").unwrap();
    assert_eq!(
        (name.as_str(), program.join("|").as_str()),
        ("prod", "ssh|u@h|ls -la")
    );
    for cmd in [
        "mur pty start prod",
        "mur pty start --x prod -- ssh h",
        "mur pty start $x -- ssh h",
        "mur pty start a -- ssh h; ls",
    ] {
        assert!(only_start(cmd).is_none(), "{cmd}");
    }
}

/// The gate must judge a second `send` hidden in a quoted script, because that
/// `send` inherits the mark which says the gate has seen this call.
#[test]
fn a_send_inside_a_script_is_judged_and_never_covered() {
    use crate::hitl::tool_tier::classify;
    let cmd = format!(
        "mur pty send {REMOTE} ls Enter; bash -c 'mur pty send {REMOTE} \"rm -rf /srv/x\" Enter'"
    );
    let input = serde_json::json!({ "command": cmd });
    assert!(classify("bash", Some(&input)) >= RiskTier::Destructive);
    assert_eq!(scope(&cmd, RiskTier::NetworkEgress), Err(Refusal::Shape));
}
