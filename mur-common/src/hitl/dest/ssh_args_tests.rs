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

/// Bash gives an assignment's heredoc to nobody, so the name stays empty. The
/// placeholder must not travel through the name and pose as a script, and a
/// body bash expands must not go unchecked.
#[test]
fn a_heredoc_on_an_assignment_asks() {
    assert_asks(&[
        "x=<<'E'\nls\nE\necho 'rm -rf /srv/x' | ssh h sh -s \"$x\"",
        "x=<<'E'\nls\nE\nssh h sh -s \"$x\"",
        "x=<<'E'\nls\nE\nssh h \"$x\"",
        "x=<<E\n$(touch /tmp/x)\nE\necho hi",
        "x=1 <<E\n$(touch /tmp/x)\nE\necho hi",
        "for x in <<E\n$(touch /tmp/x)\nE\ndo echo hi; done",
        "for x in a<<E; do echo hi; done\n$(touch /tmp/x)\nE\n",
        "if true <<E; then echo hi; fi\n$(touch /tmp/x)\nE\n",
        "for x in a; do echo hi; done <<E\n$(touch /tmp/x)\nE\n",
    ]);
}

/// The placeholder is this parser's own; one typed into the command is not a
/// heredoc.
#[test]
fn a_typed_placeholder_asks() {
    assert_asks(&[
        "ssh h sh -s \u{1}HEREDOC0\u{1} <<'E'\nls\nE\n",
        "x='\u{1}HEREDOC0\u{1}'; ssh h sh -s \"$x\"; ssh h sh <<'E'\nls\nE\n",
        "echo \u{1}",
    ]);
}

#[test]
fn a_loop_value_is_sent_only_when_quoted() {
    assert_reads_on_h(&["for f in a b; do ssh h cat \"$f\"; done"]);
    assert_asks(&["for f in a b; do ssh h cat $f; done"]);
}

#[test]
fn reviewed_edge_shapes() {
    // `-it` is `-i t`: a key named `t`, not a terminal.
    assert_reads_on_h(&["ssh -it h sh <<'E'\nls\nE\n"]);
    assert_asks(&[
        "ssh -i t -t h sh <<'E'\nls\nE\n",
        "ssh -o RequestTTY=no h sh <<'E'\nls\nE\n",
        "ssh -o StrictHostKeyChecking=off h ls",
        "ssh ssh://h:2222 ls",
        "ssh h ls [ab]",
    ]);
    assert_eq!(scope("ssh a@B@H ls").as_deref(), Some("ssh:a@B@h:ro"));
}

/// Bash expands the body on this machine whichever command it feeds.
#[test]
fn a_body_bash_expands_asks_wherever_it_is_attached() {
    assert_asks(&[
        "ssh h sh <<E\nls $HOME\nE\n",
        "ssh h sh <<E\nls `id`\nE\n",
        "true <<E\n$(touch /tmp/x)\nE\nls",
        "ls; x=<<E\n`touch /tmp/x`\nE\n",
    ]);
    // Quoted, the body reaches the far end as written.
    assert_reads_on_h(&["ssh h sh <<'E'\nfor f in a b; do cat \"$f\"; done\nE\n"]);
}

/// Bash removes quotes from the tag and ends it at an operator, so its body
/// can end sooner than the written text suggests; the lines after that run on
/// this machine.
#[test]
fn a_tag_bash_reads_differently_asks() {
    assert_asks(&[
        "ssh h sh <<l's'\nls\ncat f\nl's'\n",
        "ssh h sh <<l\"s\"\nls\ncat f\nl\"s\"\n",
        "ssh h sh <<\\ls\nls\ncat f\n\\ls\n",
        "ssh h sh <<ls>/dev/null\nls\ncat f\nls>/dev/null\n",
        "ssh h sh <<ls<f\nls\ncat f\nls<f\n",
        "ssh h sh <<\"l\\s\"\nls\ncat f\nl\\s\n",
        "ssh h sh <<'l''s'\nls\ncat f\nl\n",
    ]);
    assert_reads_on_h(&[
        "ssh h sh <<END_OF-1.x\nls\nEND_OF-1.x\n",
        "ssh h sh <<\"E\"\nls\nE\n",
        "ssh h sh <<-'E'\n\tls\n\tE\n",
    ]);
}

/// Only a line that is exactly the tag ends a body. Bash sends any other line
/// to the far end, where a tag such as `reboot` is a command.
#[test]
fn a_line_that_only_resembles_the_tag_does_not_end_the_body() {
    assert_asks(&[
        "ssh h sh <<'reboot'\nuptime\nreboot \n",
        "ssh h sh <<'reboot'\nuptime\n reboot\n",
        "ssh h sh <<'reboot'\nuptime\n\treboot\n",
        "ssh h sh <<-'reboot'\nuptime\n  reboot\n",
        "ssh h sh <<-'reboot'\nuptime\n\t reboot\n",
        "ssh h sh <<'reboot'\nuptime\nreboot\r\n",
        "ssh h sh <<'reboot'\nuptime\nreboot \nreboot\n",
        "ssh h sh <<''\nls\n \n\n",
    ]);
    assert_reads_on_h(&["ssh h sh <<'E'\nls\nE", "ssh h sh <<-'E'\n\tls\n\t\tE\n"]);
}

/// Bash starts the body after the whole command line, so a quote or `$(` left
/// open on that line moves the body further down.
#[test]
fn a_line_left_open_after_the_tag_asks() {
    assert_asks(&[
        "ssh h sh <<'ls'; echo '\nuptime\nls\n'\ncat f\nls\n",
        "ssh h sh <<'ls'; echo \"\nuptime\nls\n\"\ncat f\nls\n",
        "ssh h sh <<'ls'; x=$(\nuptime\nls\nls)\ncat f\nls\n",
        "ssh h sh <<'ls'; echo ${x:-\nuptime\nls\necho }\ncat f\nls\n",
        "ssh h sh <<'ls'; echo $[\nuptime\nls\necho ]\ncat f\nls\n",
    ]);
    assert_reads_on_h(&["ssh h sh <<'E' | grep 'a b'\nls\nE\n"]);
}

#[test]
fn an_unfinished_expansion_moves_the_body() {
    use crate::hitl::dest::heredoc::strip_heredocs;
    for cmd in [
        "sh <<'E'; echo ${x:-\nls\nE\n}\n",
        "echo ${x:-<<'E'}\nls\nE\n",
        "sh <<'E'; echo $[\nls\nE\n1]\n",
        "sh <<'E'; echo '\nls\nE\n'\n",
        "sh <<'E'; echo \"\nls\nE\n\"\n",
        "sh <<'E'; x=$(\nls\nE\n)\n",
    ] {
        assert!(strip_heredocs(cmd).is_none(), "cmd: {cmd:?}");
    }
    assert!(strip_heredocs("sh <<'E' | grep ${x}\nls\nE\n").is_some());
}

/// Bash separates words at a space, a tab or a newline only. Any other
/// whitespace after a tag belongs to the tag, so the body ends further down,
/// and an unquoted one expands `$(…)` on this machine, single quotes or not.
#[test]
fn whitespace_bash_keeps_in_a_word_asks() {
    for ws in ['\r', '\u{b}', '\u{c}', '\u{85}', '\u{a0}', '\u{3000}'] {
        assert_asks(&[
            &format!("ssh h sh <<ls{ws}\nuptime\nls\necho '$(touch /tmp/x)'\nls{ws}\n"),
            &format!("ssh h sh <<'ls'{ws}\nuptime\nls\necho hi\nls{ws}\n"),
            &format!("ssh h ls{ws}f"),
            &format!("cat{ws}f"),
        ]);
        // Inside quotes it is text to bash and to the parser alike.
        assert_eq!(
            scope(&format!("grep 'a{ws}b' f")).as_deref(),
            Some("local:ro")
        );
    }
    assert_reads_on_h(&["ssh\th  sh <<ls\t\nuptime\nls\n"]);
}
