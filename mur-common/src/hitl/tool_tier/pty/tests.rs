use super::*;
use crate::hitl::tool_tier::{classify, classify_with_trigger};
use serde_json::json;

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&json!({ "command": cmd })))
}

fn one_shot(cmd: &str) -> bool {
    asks_every_time("bash", Some(&json!({ "command": cmd })))
}

#[test]
fn every_spelling_of_a_send_asks_and_is_one_shot() {
    for cmd in [
        "mur pty send dbg 'service nginx status' Enter",
        "mur pty send dbg 'DROP TABLE users;' Enter",
        "mur pty send dbg y Enter",
        "mur pty send",
        "ls && mur pty send dbg ls Enter && mur pty capture dbg",
        "bash -c 'mur pty send dbg ls Enter'",
        "mur pty \\\n send dbg ls",
        "mur pty\\\n send dbg ls",
        "mur pty se\\\nnd dbg ls",
        r"mur pty s\end dbg ls",
        "mur pty s''end dbg ls",
        r"mur p\ty send dbg ls",
        "mur pty $X dbg ls",
        "mur pty $(echo send) dbg ls",
        "mur pty hold dbg",
        "git commit -m 'pty send fix'",
    ] {
        assert_eq!(tier(cmd), RiskTier::NetworkEgress, "{cmd}");
        assert!(one_shot(cmd), "{cmd}");
    }
    // An unknown program is stricter still, as anywhere else.
    assert_eq!(tier("$m pty send dbg ls Enter"), RiskTier::Destructive);
    assert!(one_shot("$m pty send dbg ls Enter"));
    let input = json!({ "command": "mur pty send dbg ls Enter" });
    let (_, trigger) = classify_with_trigger("bash", Some(&input));
    assert_eq!(trigger.as_deref(), Some(SEND_TRIGGER));
}

#[test]
fn a_send_spelled_with_braces_or_marked_by_hand_asks() {
    for cmd in [
        "mur {pty,send} dbg ls Enter",
        "{mur,pty,send,dbg,ls,Enter}",
        "MUR_PTY_SEND_SEEN=1 mur pt[y] send dbg ls Enter",
        "export MUR_PTY_SEND_SEEN=1; ./deploy.sh",
        "env 'MUR_PTY_SEND_'SEEN=1 ./deploy.sh",
    ] {
        assert!(tier(cmd) >= RiskTier::NetworkEgress, "{cmd}");
        assert!(one_shot(cmd), "{cmd}");
    }
    for cmd in [
        "mur {pty,send} dbg sudo Space reboot Enter",
        "mur {pty,send} dbg sud o Space reboot Enter",
        "mur pty send dbg ls Enter; mur {pty,send} dbg sud o Space reboot Enter",
    ] {
        assert_eq!(tier(cmd), RiskTier::Privileged, "{cmd}");
    }
    for cmd in ["mur {pty,capture} dbg", "echo {a,b}", "ls src/{pty,run}"] {
        assert!(!one_shot(cmd), "{cmd}");
    }
}

#[test]
fn commands_that_type_nothing_keep_their_tier() {
    assert_eq!(tier("grep -rn 'mur pty send' docs"), RiskTier::Read);
    for cmd in [
        "grep -rn 'mur pty send' docs",
        "git add src/cmd/pty",
        "mur pty --help",
        "mur pty capture dbg",
        "mur pty wait dbg --for x",
        "mur pty list",
        "mur pty stop dbg",
        "mur 'pty'",
    ] {
        assert!(tier(cmd) <= RiskTier::Write, "{cmd}");
        assert!(!one_shot(cmd), "{cmd}");
    }
}

#[test]
fn a_start_is_one_shot_and_tiers_as_its_program() {
    for (cmd, want) in [
        ("mur pty start d -- bash", RiskTier::Write),
        ("mur pty start d -- ssh u@h", RiskTier::NetworkEgress),
        ("mur pty start d -- slogin h", RiskTier::NetworkEgress),
        ("mur pty start d -- mosh h", RiskTier::NetworkEgress),
        (
            "mur pty start d -- ssh u@h 'rm -rf /'",
            RiskTier::Destructive,
        ),
        ("mur pty start d -- ssh u@h 'sudo id'", RiskTier::Privileged),
    ] {
        assert_eq!(tier(cmd), want, "{cmd}");
        assert!(one_shot(cmd), "{cmd}");
    }
}

#[test]
fn typed_text_tiers_as_the_command_it_becomes() {
    use RiskTier::{Destructive, Privileged};
    for (args, want) in [
        ("r m Space -rf Space /srv/x Enter", Destructive),
        ("'rm -rf /srv/x' Enter", Destructive),
        ("'systemctl restart nginx' Enter", Privileged),
        ("'{sudo,-i}' Enter", Privileged),
        ("'{rm,-rf,/srv/x}' Enter", Destructive),
        ("'=sudo -i' Enter", Privileged),
        ("'a=sudo; $a -i' Enter", Privileged),
        ("'echo r' 'm -rf /srv/x | at now' Enter", Destructive),
        ("C-u 'rm x' Enter", Destructive),
        ("ls M-Enter 'rm x' Enter", Destructive),
        ("ls C-o 'rm x' Enter", Destructive),
        (r"'su\' Enter 'do -i' Enter", Privileged),
        (r#""s''udo ls" Enter"#, Privileged),
        (r"'r\m x' Enter", Destructive),
        ("--literal 'su' 'do ls'", Privileged),
    ] {
        assert_eq!(tier(&format!("mur pty send d {args}")), want, "{args}");
        let nested = format!("bash -c \"mur pty send d {}\"", args.replace('"', "\\\""));
        if !args.contains(['\\', '$']) {
            assert_eq!(tier(&nested), want, "{nested}");
        }
    }
    // Worked out by the shell's line editor, not by us; the key itself asks.
    assert_eq!(
        tier("mur pty send d r x BSpace m Space x Enter"),
        RiskTier::NetworkEgress
    );
}

#[test]
fn a_continued_line_does_not_hide_a_command() {
    assert_eq!(tier("git \\\n push"), RiskTier::NetworkEgress);
    assert_eq!(tier("git \\\n status"), RiskTier::Write);
}

/// Typed text goes through the same git reading as a command that is run.
#[test]
fn typed_git_options_do_not_hide_the_subcommand() {
    for text in ["git push", "git -C /srv/app push", "git -c a.b=c push"] {
        let (tier, why) = typed_tier(text);
        assert!(tier >= RiskTier::NetworkEgress, "{text}: {tier:?}");
        assert_eq!(why.as_deref(), Some("git push"), "{text}");
    }
}

#[test]
fn service_is_privileged_only_when_it_acts() {
    for text in [
        "service nginx stop",
        "sh -c 'service nginx restart'",
        "rc-service -i nginx stop",
        "service --verbose nginx stop",
        "rc-service nginx --quiet stop",
        "service -j demo example stop",
        "service nginx onestop",
        "service nginx onereload",
        "service nginx forcereload",
        "service nginx faststop",
        "service nginx quietrestart",
        "service nginx force-reload",
        "service -R",
        "env service -R",
        "service -j jail -R",
        "service -Rj jail",
        "service -Rjjail",
        "service -qRj jail",
        "service -RE name=1",
        "service -REname=1",
        "/usr/sbin/service -vR",
        "sh -c 'service -R'",
        "env A=service service nginx stop",
    ] {
        assert_eq!(typed_tier(text).0, RiskTier::Privileged, "{text}");
    }
    for text in [
        "service --status-all",
        "service nginx status",
        "rc-service -i nginx status",
        "service nginx onestatus",
        "service nginx quietstatus",
        "service -j demo example status",
        "service -jrelay nginx status",
        "service -vjrelay nginx status",
        "echo service that did not start",
        "ls service",
        "grep service -R src",
        "cd service && ls stop",
    ] {
        assert_eq!(typed_tier(text).0, RiskTier::Write, "{text}");
    }
    let kubectl = "kubectl get service -nprod";
    assert_eq!(typed_tier(kubectl).0, RiskTier::NetworkEgress);
}
