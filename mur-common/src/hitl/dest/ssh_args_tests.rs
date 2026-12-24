use super::*;

fn scope(cmd: &str) -> Option<String> {
    classify_bash(cmd).map(|s| s.key())
}

fn assert_asks(cmds: &[&str]) {
    let granted: Vec<_> = cmds.iter().filter(|c| scope(c).is_some()).collect();
    assert!(
        granted.is_empty(),
        "must ask, but was granted: {granted:#?}"
    );
}

fn assert_reads_on_h(cmds: &[&str]) {
    for cmd in cmds {
        assert_eq!(scope(cmd).as_deref(), Some("ssh:h:ro"), "cmd: {cmd}");
    }
}

/// These run a program, write a file or open a tunnel on THIS machine, which
/// a read grant for the far host says nothing about.
#[test]
fn options_that_act_locally_ask() {
    assert_asks(&[
        "ssh -o ProxyCommand='touch /tmp/x' h ls",
        "ssh -oProxyCommand='touch /tmp/x' h ls",
        "ssh -o proxycommand=evil h ls",
        "ssh -o 'ProxyCommand evil' h ls",
        "ssh -o PermitLocalCommand=yes -o LocalCommand=evil h ls",
        "ssh -o KnownHostsCommand=evil h ls",
        "ssh -F ./evil.conf h ls",
        "ssh -F./evil.conf h ls",
        "ssh -vF ./evil.conf h ls",
        "ssh -E /tmp/log h ls",
        "ssh -S /tmp/sock h ls",
        "ssh -L 8080:localhost:80 h ls",
        "ssh -fNL 8080:localhost:80 h ls",
        "ssh -R 8080:localhost:80 h ls",
        "ssh -D 1080 h ls",
        "ssh -A h ls",
        "ssh -I ./evil.so h ls",
    ]);
}

/// The key names one host and login; these reach a different one, or stop
/// checking that the host is the one named.
#[test]
fn options_that_change_the_destination_ask() {
    assert_asks(&[
        "ssh -o HostName=other h ls",
        "ssh -o User=root h ls",
        "ssh -o StrictHostKeyChecking=no h ls",
        "ssh -o UserKnownHostsFile=/dev/null h ls",
        "ssh -J other h ls",
        "ssh -l root h ls",
        "ssh -tl root h ls",
    ]);
}

/// `ssh` keeps reading options after the host.
#[test]
fn options_after_the_host_ask() {
    assert_asks(&[
        "ssh h -o ProxyCommand=evil ls",
        "ssh h -o ProxyCommand=evil sh -s <<'E'\nls\nE\n",
    ]);
}

/// The heredoc is only the script when a stdin shell reads it. Otherwise the
/// command words are what runs.
#[test]
fn a_heredoc_does_not_hide_the_command_it_feeds() {
    assert_asks(&[
        "ssh h rm -rf /srv/x <<'E'\nls\nE\n",
        "ssh h 'rm -rf /srv/x; sh -s' <<'E'\nls\nE\n",
        "ssh h python3 <<'E'\nls\nE\n",
        "ssh h sh -c evil <<'E'\nls\nE\n",
        // Bash feeds the LAST heredoc, not the first.
        "ssh h sh -s <<'A' <<'B'\nls\nA\nrm -rf /srv/x\nB\n",
    ]);
}

/// A name the parser cannot read must not become a key that later matches a
/// different host.
#[test]
fn an_unreadable_host_asks() {
    assert_asks(&[
        "ssh $H ls",
        "ssh \"$H\" ls",
        "ssh -p $P h ls",
        "ssh $OPTS h ls",
    ]);
}

#[test]
fn harmless_options_keep_the_grant() {
    assert_reads_on_h(&[
        "ssh h ls",
        "ssh -ti ~/.ssh/id_ed25519 h ls",
        "ssh -tt h ls",
        "ssh -Tnq h ls",
        "ssh -4 -C -v h ls",
        "ssh -i ~/.ssh/id_ed25519 h ls",
        "ssh -o BatchMode=yes -o ConnectTimeout=5 h ls",
        "ssh -oBatchMode=yes h ls",
        "ssh -o batchmode=yes h ls",
        "ssh -o StrictHostKeyChecking=yes h ls",
        "ssh h 'ls *.log'",
        "ssh h 'ls ~/logs'",
        "ssh h sh -s <<'E'\nls\nE\n",
        "ssh h 'bash -s' <<'E'\nls\nE\n",
        "ssh h bash <<'E'\nls\nE\n",
        "ssh h <<'E'\nls\nE\n",
    ]);
}

/// Without a space, bash still ends the word at `<<`, so the text before the
/// placeholder is a command word and not part of the redirection.
#[test]
fn a_heredoc_glued_to_a_word_does_not_hide_it() {
    assert_asks(&[
        "ssh h touch<<E\nls\nE\n",
        "ssh h 'touch /tmp/x'<<'E'\nls\nE\n",
        "ssh h rm -rf /srv/x<<'E'\nls\nE\n",
        "ssh h sh -s <<'E'x\nls\nE\n",
        "ssh h \"\"<<'E'\nls\nE\n",
        "ssh h<<'E'\nls\nE\n",
    ]);
}

/// With a forced terminal the body arrives as keystrokes, so control
/// characters edit the line that was checked.
#[test]
fn a_heredoc_typed_into_a_terminal_asks() {
    assert_asks(&[
        "ssh -tt h <<'E'\nls\nE\n",
        "ssh -t -t h sh <<'E'\nls\nE\n",
        "ssh -o RequestTTY=yes -vt h sh <<'E'\nls\nE\n",
        "ssh -t h -t sh <<'E'\nls\nE\n",
        "ssh -o RequestTTY=force h sh <<'E'\nls\nE\n",
        "ssh h -o requesttty=force sh <<'E'\nls\nE\n",
    ]);
}

/// The local shell rewrites these before `ssh` sees them, so the far end does
/// not run the text that was checked.
#[test]
fn a_locally_expanded_command_asks() {
    assert_asks(&[
        "ssh h ls *",
        "ssh h ls /tmp/?",
        "ssh h ls {a,b}",
        "ssh h ls ~",
        "ssh h cat ~/x",
        "ssh h cat $FOO",
        "ssh h cat \"$FOO\"",
        "ssh h \"cat $FOO\"",
        "ssh h \"cat '$FOO'\"",
        "ssh h \"echo $HOME\"",
    ]);
}

/// Another port can be another machine, and the key does not name the port.
/// Port 22 too: `~/.ssh/config` may give the host a different default.
#[test]
fn a_named_port_asks() {
    assert_asks(&[
        "ssh -p 22 h ls",
        "ssh -p 2222 h ls",
        "ssh -p2222 h ls",
        "ssh -tp 2222 h ls",
        "ssh h -p 2222 ls",
        "ssh -o Port=2222 h ls",
        "ssh -o 'port 2222' h ls",
    ]);
}

/// `accept-new` writes the key to the local `known_hosts`.
#[test]
fn accepting_a_new_host_key_asks() {
    assert_asks(&["ssh -o StrictHostKeyChecking=accept-new h ls"]);
}

/// Host names ignore case; login names do not.
#[test]
fn the_key_keeps_the_case_of_the_login() {
    assert_eq!(scope("ssh Bob@H ls").as_deref(), Some("ssh:Bob@h:ro"));
    assert_eq!(scope("ssh bob@h ls").as_deref(), Some("ssh:bob@h:ro"));
}
