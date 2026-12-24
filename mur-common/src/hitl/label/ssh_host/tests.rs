use super::*;

#[track_caller]
fn hosts(cmd: &str, want: &[&str]) {
    assert_eq!(ssh_hosts(cmd), want, "{cmd:?}");
}

#[test]
fn finds_the_destination_past_options() {
    hosts("ssh h1 ls", &["h1"]);
    hosts(
        "ssh -o BatchMode=yes -p 22 bob@Web.example.com ls",
        &["web.example.com"],
    );
    hosts("ssh ssh://bob@h:22 ls", &["h"]);
    hosts("ssh -tt \\\n  -e none h ls", &["h"]);
    hosts("ssh -- h ls", &["h"]);
    hosts("ssh -tl root evil.com", &["evil.com"]);
    hosts("ssh -vp 22 evil.com", &["evil.com"]);
    hosts("ssh -vp22 evil.com", &["evil.com"]);
    hosts("ssh -lroot evil.com", &["evil.com"]);
    hosts("ssh -i \"$KEY\" h ls", &["h"]);
}

#[test]
fn finds_ssh_wherever_a_command_starts() {
    hosts("cd x && ssh a ls; /usr/bin/ssh b ls", &["a", "b"]);
    hosts("for i in 1 2; do ssh a ls; done; ssh a pwd", &["a"]);
    hosts("echo \"$(ssh a hostname)\"", &["a"]);
    hosts("cat <<E\n$(ssh a hostname)\nE", &["a"]);
    hosts("{ ssh h; }", &["h"]);
    hosts("f() { ssh h; }; case x in x) ssh i;; esac", &["h", "i"]);
    hosts("</dev/null ssh h", &["h"]);
    hosts("sudo id;\u{3000}ssh h", &["h"]);
}

#[test]
fn finds_ssh_behind_a_program_that_runs_it() {
    hosts("X=1 timeout 60 ssh a ls | cat", &["a"]);
    hosts("X='a b' ssh h", &["h"]);
    hosts("sshpass -p s3cret ssh a", &["a"]);
    hosts("setsid ssh h", &["h"]);
    hosts("sudo -u bob env A=1 nice -n 5 ssh h", &["h"]);
    hosts("cat f | xargs -n1 ssh h ls", &["h"]);
    hosts("watch 'ssh h'", &["h"]);
}

#[test]
fn finds_a_quoted_or_escaped_ssh() {
    hosts("\"ssh\" h ls", &["h"]);
    hosts("sudo '/usr/bin/ssh' h ls", &["h"]);
    hosts("\\ssh h ls", &["h"]);
    hosts("s\"s\"h h ls", &["h"]);
}

#[test]
fn finds_ssh_inside_a_script() {
    hosts("bash -c 'ssh h'; echo done", &["h"]);
    hosts("sudo /bin/sh -lc \"sudo ssh h\" x", &["h"]);
    hosts("bash --rcfile f -eo pipefail -c 'ssh h'", &["h"]);
    hosts("su - bob -c 'ssh h'", &["h"]);
    hosts("bash -c \"ssh \\\"h\\\" ls\"", &["h"]);
    hosts("bash -c $'cd x\\nssh h'", &["h"]);
    hosts("eval 'ssh h' && ls", &["h"]);
    hosts("bash -s x <<'E'\nssh h\nE", &["h"]);
}

/// The far host may be told to go further.
#[test]
fn follows_what_runs_on_the_far_host() {
    hosts("ssh a ssh b ls", &["a", "b"]);
    hosts("ssh a 'cd x && ssh b ls'", &["a", "b"]);
    hosts("ssh a bash -s <<'E'\nssh b\nE", &["a", "b"]);
    hosts("ssh a 'cd x; bash' <<'E'\nssh b\nE", &["a", "b"]);
    hosts("ssh a <<'E'\nssh b\nE", &["a", "b"]);
}

#[test]
fn names_the_hosts_it_goes_through() {
    hosts("ssh -J j1,u@j2:22 h ls", &["h", "j1", "j2"]);
    hosts("ssh -oProxyJump=j h ls", &["h", "j"]);
    hosts("ssh -W t:22 j", &["j", "t"]);
    hosts(
        "ssh -o 'ProxyCommand ssh -W %h:%p j' h; ssh -o ProxyCommand='ssh -W %h:%p j' h",
        &["h", "j"],
    );
    hosts("ssh -o \"ProxyCommand nc a b\" h ls", &["h", UNKNOWN_HOST]);
    hosts("ssh -J none -o ProxyCommand=none h ls", &["h"]);
}

#[test]
fn a_host_it_cannot_read_is_unknown() {
    for cmd in [
        "ssh \"$H\" ls",
        "ssh $OPTS a ls",
        "ssh a.{b,c} ls",
        "ssh $'good.com\\x2eevil.com'",
        "bash -c $'ssh good.com\\x2eevil.com'",
        "ssh h:22",
        "cat f | xargs -I{} ssh {} ls",
        "cat f | xargs -Igood ssh good.com ls",
        // Another host than the one written.
        "ssh -o HostName=b a ls",
        "ssh -oHostName=b a ls",
        "ssh -to HostName=b a",
        "ssh a -oHostName=b ls",
        "ssh -F f a ls",
        // An `ssh` among the arguments of some other program.
        "find . -exec ssh a {} \\;",
        "find . -exec sh -c 'ssh a' \\;",
        "bash -c '\"$@\"' _ ssh h ls",
        // An `ssh` kept in a variable.
        "S=\"ssh -o BatchMode=yes\"; $S h ls",
        "export S=/usr/bin/ssh; $S h ls",
        "GIT_SSH_COMMAND='ssh -i k' git push",
    ] {
        hosts(cmd, &[UNKNOWN_HOST]);
    }
}

/// The name is right as far as it can be read, but another word could change
/// it.
#[test]
fn a_word_that_may_be_an_option_adds_unknown() {
    for cmd in [
        "ssh $OPT_AFTER_FLAGS -v h ls",
        "ssh -p $PORT h ls",
        "ssh -o \"$OPT\" h ls",
        "ssh h $ARGS",
        "cat f | xargs ssh h",
        "sudo --new-flag x ssh h ls",
    ] {
        assert!(
            ssh_hosts(cmd).contains(&UNKNOWN_HOST.to_string()),
            "{cmd:?} -> {:?}",
            ssh_hosts(cmd)
        );
    }
}

#[test]
fn reads_ipv6_addresses() {
    hosts("ssh 2001:DB8::1 ls", &["2001:db8::1"]);
    hosts("ssh 'ssh://u@[2001:db8::1]:22' ls", &["2001:db8::1"]);
}

#[test]
fn ignores_ssh_that_is_not_run() {
    for cmd in [
        "grep ssh Hunter2x",
        "grep -c 'ssh Hunter2x' f",
        "git commit -m \"ssh Hunter2x\"",
        "ls ~/.ssh /etc/ssh x",
        "ssh-keygen -t ed25519",
        "ssh -V",
        "command -v ssh h",
        "# ssh h",
        "cat > f <<'E'\nssh h\nE",
        "echo '你好\u{3000}ssh h'",
        "for h in ssh h; do echo $h; done",
    ] {
        hosts(cmd, &[]);
    }
}

#[test]
fn a_stray_apostrophe_earlier_does_not_hide_a_host() {
    hosts("cat <<E\ndon't\nE\nssh -o 'User x' h ls", &["h"]);
    hosts("echo \"$(cat <<'E'\ndon't\nE\n)\"; ssh h ls", &["h"]);
}

#[test]
fn what_is_past_a_bound_still_shows() {
    let many: String = (0..=MAX_HOSTS).map(|i| format!("ssh h{i};")).collect();
    let found = ssh_hosts(&many);
    assert_eq!(found.len(), MAX_HOSTS + 1);
    assert_eq!(found[MAX_HOSTS], UNKNOWN_HOST);
    let deep = format!("{} h", "ssh a ".repeat(MAX_DEPTH + 2));
    hosts(&deep, &["a", UNKNOWN_HOST]);
}
