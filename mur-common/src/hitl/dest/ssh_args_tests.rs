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
        "ssh -p 2222 h ls",
        "ssh -p2222 h ls",
        "ssh -tp 2222 h ls",
        "ssh -Tnq h ls",
        "ssh -4 -C -v h ls",
        "ssh -i ~/.ssh/id_ed25519 h ls",
        "ssh -o BatchMode=yes -o ConnectTimeout=5 h ls",
        "ssh -oBatchMode=yes h ls",
        "ssh -o batchmode=yes h ls",
        "ssh -o StrictHostKeyChecking=accept-new h ls",
        "ssh h sh -s <<'E'\nls\nE\n",
        "ssh h 'bash -s' <<'E'\nls\nE\n",
        "ssh h bash <<'E'\nls\nE\n",
        "ssh h <<'E'\nls\nE\n",
    ]);
}
