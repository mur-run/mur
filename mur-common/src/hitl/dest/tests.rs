use super::*;

fn scope(cmd: &str) -> Option<String> {
    classify_bash(cmd).map(|s| s.key())
}

/// The command that opened the issue: a heredoc'd read script fed to a
/// stdin shell on a remote host. Every one of these asked again, every
/// time, no matter what the operator had already answered.
#[test]
fn heredoc_read_script_over_ssh_is_grantable() {
    let cmd = "ssh -o BatchMode=yes karajan@people.example.edu 'sh -s' <<'REMOTE'\ncd /home/web/app || exit 1\necho --TAIL--\ntail -n 120 storage/logs/app.log\nREMOTE\n";
    assert_eq!(
        scope(cmd).as_deref(),
        Some("ssh:karajan@people.example.edu:ro")
    );
}

/// The other three shapes the same session produced, which must all land
/// on the SAME key — otherwise "don't ask again" still asks.
#[test]
fn every_read_shape_to_one_host_shares_one_key() {
    let want = Some("ssh:karajan@people.example.edu:ro");
    for cmd in [
        "ssh -o BatchMode=yes karajan@people.example.edu 'cd /home/web/app && echo --TAIL--; tail -n 120 log'",
        "ssh karajan@people.example.edu \"cd /home/web/app && ls -la\"",
        "ssh -p 2222 karajan@people.example.edu tail -n 50 /var/log/syslog",
        "ssh karajan@people.example.edu sh -s <<'REMOTE'\nps aux | grep php\nREMOTE\n",
    ] {
        assert_eq!(scope(cmd).as_deref(), want, "cmd: {cmd}");
    }
}

/// `awk` with the operator's real filter — the `&&` lives inside single
/// quotes and must not be read as a shell operator.
#[test]
fn quoted_operators_are_not_shell_operators() {
    let cmd = "ssh karajan@people.example.edu \"awk '/2026-09-21/ && /PayslipSend/ {n++} END{print n}' storage/logs/app.log\"";
    assert_eq!(
        scope(cmd).as_deref(),
        Some("ssh:karajan@people.example.edu:ro")
    );
}

/// Writes ask, at either end — the promise that lets the read grant be
/// this wide. Each of these appeared in the same diagnosis session.
#[test]
fn writes_are_never_grantable() {
    for cmd in [
        "ssh karajan@people.example.edu 'cat >/tmp/status.php'",
        "ssh karajan@people.example.edu 'php artisan tinker --execute=\"...\"'",
        "ssh karajan@people.example.edu 'rm -rf /tmp/x'",
        "ssh karajan@people.example.edu sudo systemctl restart php-fpm",
        "ssh karajan@people.example.edu \"awk '{print > \\\"/tmp/out\\\"}' f\"",
        "tail -n 5 log > /tmp/copy",
    ] {
        assert_eq!(scope(cmd), None, "must still ask: {cmd}");
    }
}

/// Substitution hides a command from this parser, so it ends the proof
/// even when every visible head reads.
#[test]
fn substitution_refuses_the_whole_command() {
    for cmd in [
        "ssh karajan@people.example.edu \"tail -n 5 $(cat /tmp/which)\"",
        "ssh karajan@people.example.edu \"cat `cat /tmp/which`\"",
        "cat /tmp/$(whoami)",
    ] {
        assert_eq!(scope(cmd), None, "must still ask: {cmd}");
    }
}

/// One grant, one host. A command spanning two hosts belongs to neither,
/// and a second hop is a destination the operator never saw.
#[test]
fn a_grant_covers_exactly_one_destination() {
    assert_eq!(
        scope("ssh a@one.example 'ls' && ssh b@two.example 'ls'"),
        None,
        "two hosts in one command must not ride either host's grant"
    );
    assert_eq!(
        scope("ssh a@one.example 'ssh b@two.example ls'"),
        None,
        "a second hop is a destination the human never named"
    );
}

/// An unquoted heredoc tag is expanded by the LOCAL shell first, so a `$`
/// in the body is local execution wearing a remote command's clothes.
#[test]
fn unquoted_heredoc_tag_with_expansion_is_refused() {
    let expanded =
        "ssh karajan@people.example.edu sh -s <<REMOTE\ntail -n 5 $(whoami).log\nREMOTE\n";
    assert_eq!(scope(expanded), None);
    // The same body with nothing to expand stays grantable.
    let literal = "ssh karajan@people.example.edu sh -s <<REMOTE\ntail -n 5 app.log\nREMOTE\n";
    assert_eq!(
        scope(literal).as_deref(),
        Some("ssh:karajan@people.example.edu:ro")
    );
}

/// Local reads get a scope too, so the same mechanism answers the local
/// half of a session instead of a second, differently-shaped grant.
#[test]
fn local_reads_share_one_local_key() {
    for cmd in [
        "ls -la src/",
        "cat Cargo.toml",
        "git log --oneline -5",
        "cd /tmp && ls",
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
    }
}

/// Local setup around one hop keeps the REMOTE key: the thing being
/// trusted is the host, and an `echo` before it does not change that.
#[test]
fn local_preamble_keeps_the_remote_key() {
    assert_eq!(
        scope("echo checking; ssh karajan@people.example.edu 'ls -la'").as_deref(),
        Some("ssh:karajan@people.example.edu:ro")
    );
}

/// An interactive login runs whatever the operator types next, which is
/// not a command this gate ever saw.
#[test]
fn a_bare_login_is_not_a_read() {
    assert_eq!(scope("ssh karajan@people.example.edu"), None);
}

/// An unterminated heredoc means the body was never seen. Fail closed.
#[test]
fn unterminated_heredoc_is_refused() {
    assert_eq!(scope("ssh h 'sh -s' <<'EOF'\nls\n"), None);
}

/// Case cannot buy two grants for one host.
#[test]
fn host_case_is_normalised() {
    assert_eq!(
        scope("ssh Karajan@People.Example.EDU ls").as_deref(),
        Some("ssh:karajan@people.example.edu:ro")
    );
}

/// A quoted argument is DATA, not shell syntax. `tokenize` already strips the
/// quotes, so the metacharacters inside one must not push the segment out of
/// the read lane — otherwise the commonest read shape in a review session
/// (`gh pr view … | jq -r '"m=\(.mergeable)"'`) prompts every single time.
#[test]
fn quoted_metachars_stay_in_the_read_lane() {
    for cmd in [
        r#"gh pr view 1719 --json mergeable | jq -r '"m=\(.mergeable)"'"#,
        r#"gh pr view 1719 --json state | jq -r '.state + "!"'"#,
        r#"git log --oneline -5 | awk '{print $1}'"#,
        r#"grep -rn 'fn foo(' src/"#,
    ] {
        assert_eq!(
            scope(cmd).as_deref(),
            Some("local:ro"),
            "should read: {cmd}"
        );
    }
}

/// The guard the fix must not relax: an UNQUOTED operator still means more
/// than one simple command, and a quoted string that the shell would expand
/// is still refused by `tokenize` itself.
#[test]
fn unquoted_metachars_still_refused() {
    for cmd in ["cat a > b", "ls $(whoami)", r#"echo "$(rm -rf /)""#, "ls &"] {
        assert_eq!(scope(cmd), None, "must not be grantable: {cmd}");
    }
}

/// #1878: agents append `2>/dev/null` / `2>&1` to almost every read. Those
/// only discard or join the command's own streams — they cannot write a
/// file — so a read with one is still a local read, not an unparseable line
/// that falls through to the head deny-list (`gh … 2>/dev/null` was
/// `NetworkEgress`, which auto-approve may never cover).
#[test]
fn stream_discard_and_join_redirects_keep_a_read_local() {
    for cmd in [
        "gh issue list --limit 10 2>/dev/null",
        "gh issue view 1878 2>&1 | head -80",
        "git log --oneline -5 2>/dev/null",
        "ls missing >/dev/null 2>&1",
        "cat a 1>/dev/null",
        "grep -rn x src 2> /dev/null | head",
        "cd /repo && git rev-parse HEAD 2>&1 | head -8",
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd}");
    }
}

/// The exemption is exactly those two shapes. Anything that can land bytes in
/// a real file, read from one, or close a stream is still unmodelled.
#[test]
fn every_other_redirect_is_still_refused() {
    for cmd in [
        "cat a > b",
        "cat a >> b",
        "ls 2>err.log",
        "ls 2>/dev/nullx",
        "ls 2>/dev/null/x",
        "ls '2'>/dev/null",
        "ls >&-",
        "ls 2>&1x",
        "cat < secret",
        "ls &>/dev/null",
        "ls 2>'/dev/null'",
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd}");
    }
}

/// Bash ends a word at an unquoted `#` and drops the rest of the line as a
/// comment, so a quote character after it opens nothing. A tokenizer that
/// reads that quote as an opener swallows the next line into one "quoted
/// argument" — and the next line is a real command. Each of these made
/// `bash -c` delete or create a file while classifying as a local read.
#[test]
fn a_comment_cannot_hide_the_next_line() {
    for cmd in [
        "echo a # '\nrm -rf ./victim #'",
        "echo a # \"\nrm -rf ./victim #\"",
        "cat README.md # '\ntouch ./pwned #'",
        "ls #'\nrm -rf ./victim\n'",
        "ssh h cat f # '\nrm -rf ./victim #'",
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd:?}");
    }
}

/// The same split, opened by an escape instead of a comment: `\'` is a
/// literal quote to bash, and `$'\''` is a whole ANSI-C string. Bash runs
/// the line between them; neither may be read as one quoted word.
#[test]
fn an_escaped_quote_cannot_hide_the_next_line() {
    for cmd in [
        "echo \\'\nrm -rf ./victim\necho \\'",
        "echo $'\\'' \nrm -rf ./victim\necho \\'",
        "echo \"\\\"\" '\nrm -rf ./victim\n'",
    ] {
        assert_eq!(scope(cmd), None, "cmd: {cmd:?}");
    }
}

/// The tier the gate actually acts on: before the fix every one of these
/// was `Read`, below `/auto`'s ceiling and on the read session key.
#[test]
fn a_hidden_write_is_not_a_read_tier() {
    use crate::hitl::{RiskTier, tool_tier};
    for cmd in [
        "echo a # '\nrm -rf ./victim #'",
        "cat README.md # '\ntouch ./pwned #'",
        "echo \\'\nrm -rf ./victim\necho \\'",
    ] {
        let input = serde_json::json!({ "command": cmd });
        assert_ne!(
            tool_tier::classify("bash", Some(&input)),
            RiskTier::Read,
            "cmd: {cmd:?}"
        );
    }
}

/// A `#` that bash does NOT treat as a comment start — inside a word, or
/// inside quotes — is ordinary data and stays grantable.
#[test]
fn a_hash_inside_a_word_or_quotes_is_data() {
    for cmd in [
        "grep -n '#' src/lib.rs",
        "grep -n \"# TODO\" src/lib.rs",
        "git log --format=%h#%s -3",
        "gh issue view 12#x",
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "cmd: {cmd:?}");
    }
}

/// PR 2764 (2026-12-08): a CI poll loop that stopped for a human on every
/// variation, because `$(…)` ended the proof. From telemetry; the last two
/// were cut at the 400-char telemetry limit, so they end at `echo "$out"`.
#[test]
fn ci_poll_loop_with_substitution_is_a_local_read() {
    for cmd in [
        r#"for i in $(seq 1 19); do out=$(gh pr view 2764 --json statusCheckRollup --jq '.statusCheckRollup[]|select(.name|test("^Test"))|"\(.name)\t\(.status)\t\(.conclusion)"'); if ! echo "$out" | grep -qE 'IN_PROGRESS|QUEUED|PENDING'; then break; fi; if echo "$out" | grep -q FAILURE; then break; fi; sleep 30; done; date +%T; echo "$out""#,
        r#"for i in $(seq 1 19); do out=$(gh pr view 2764 --json statusCheckRollup --jq '.statusCheckRollup[]|select(.name|test("^Test"))|"\(.name)\t\(.status)\t\(.conclusion)\t\(.startedAt)"'); if ! echo "$out" | grep -qE 'IN_PROGRESS|QUEUED|PENDING'; then break; fi; if echo "$out" | grep -q FAILURE; then break; fi; sleep 30; done; date +%T; echo "$out""#,
        r#"for i in $(seq 1 19); do out=$(gh pr view 2764 --json statusCheckRollup --jq '.statusCheckRollup[]|select(.name|test("^Test"))|"\(.name)\t\(.status)\t\(.conclusion)"'); if ! echo "$out" | grep -qE 'IN_PROGRESS|QUEUED|PENDING'; then break; fi; sleep 30; done; date +%T; echo "$out""#,
        r#"x=$(cat VERSION); printf '%s\n' "$x"; [ -n "$x" ] && test "$x" = 1"#,
        r#"x=$(cat VERSION); [ "$x" != 1 ] || test -z "$x" || [ a = "$x" ]"#,
        r#"x=$(cat VERSION); test "$x" = 'a -o -v *' || [ "${x}" != "-v" ]"#,
        "for n in a b; do grep -c x $n || continue; done",
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "must prove: {cmd}");
    }
}

/// The other half of "visible command, opaque value": the body must prove,
/// and the output may never reach a flag, a head, or the environment.
#[test]
fn substitution_outside_the_proved_shapes_still_asks() {
    for cmd in [
        "x=$(rm -f a)",
        r#"x=$(cat f); rg "$x" ."#,
        "x=$(cat f); echo $x",
        r#"x=$(cat f); grep -c "$x" f"#,
        r#"x=$(cat f); printf "$x""#,
        r#"x=$(cat f); "$x""#,
        "$(gh pr view 1)",
        "x=`date`",
        "x=$(echo $(id))",
        "x=$(ssh h cat f)",
        "gh pr view $(cat n)",
        r#"x="$(cat f)""#,
        "x=a$(cat f)",
        "export x=$(cat f)",
        "PATH=$(cat f)",
        "for PATH in $(cat f); do ls; done",
        r#"x=$(cat f); x=ok; rg "$x" ."#,
        r#"x=$(cat f); rg "${x}" ."#,
        r#"x=$(cat f); rg "a${x:-b}" ."#,
        "x=$(cat f \\) g)",
        "break 2",
        r#"x=$(cat f); y=$(rg "$x" .)"#,
        "for f in a; do x=$(cat $f); done",
        // The export attribute outlives its line: the output reaches every
        // later child's environment.
        r#"export x=ok; x=$(cat f); echo "$x""#,
        r#"export x=ok; for x in $(cat f); do echo "$x"; done"#,
        r#"if true; then export x=ok; fi; x=$(cat f); echo "$x""#,
        // `${x@P}` re-expands the value as a prompt string, running any
        // `$(…)` inside it; only the bare `"$x"` / `"${x}"` is proved.
        r#"x=$(cat f); echo "${x@P}""#,
        r#"x=$(cat f); test "${x@P}" = 1"#,
        r#"x=$(cat f); [ "${!x}" = 1 ]"#,
        r#"x=$(cat f); echo "a$x""#,
        // `-v` names a variable and `-eq` evaluates arithmetic; both expand
        // an array index (`a[$(…)]`) in bash 4.2+.
        r#"x=$(cat f); test -v "$x""#,
        r#"x=$(cat f); [ "$x" -eq 1 ]"#,
        r#"x=$(cat f); [ 1 -lt "$x" ]"#,
        // The opaque value can itself be the operator at run time (`f` holds
        // `-v`): only `OP X` / `X OP Y` with a literal string OP is proved.
        r#"x=$(cat f); test "$x" 'a[$(touch p)]'"#,
        r#"x=$(cat f); [ "$x" 'a[$(touch p)]' ]"#,
        r#"x=$(cat f); test 1 "$x" 'a[$(touch p)]'"#,
        r#"x=$(cat f); test "$x" = 1 -o -v 'a[$(touch p)]'"#,
        r#"x=$(cat f); test ! "$x""#,
        r#"x=$(cat f); test "$x""#,
        r#"x=$(cat f); test "-n" "$x""#,
        r#"x=$(cat f); [ -n "$x""#,
        r#"x=$(cat f); test "$x" "$x" 1"#,
        // Quoted is not the same as one argument: `"$@"` / `"${a[@]}"` are
        // any number of them, and `"${y@P}"` runs code while it expands.
        // Operands are allowlisted: no expansion, or exactly the opaque name.
        r#"x=$(cat f); test "$x" = "${y@P}""#,
        r#"x=$(cat f); [ "$x" = "${y@P}" ]"#,
        r#"x=$(cat f); test "$x" = "$@""#,
        r#"x=$(cat f); [ "$x" != "$@" ]"#,
        r#"x=$(cat f); test "$x" = "$*""#,
        r#"x=$(cat f); test "$x" = "${BASH_VERSINFO[@]}""#,
        r#"x=$(cat f); [ "$x" = "${BASH_VERSINFO[@]}" ]"#,
        r#"x=$(cat f); test "$x" = "$y""#,
        r#"x=$(cat f); [ "$x" = "$y" ]"#,
        r#"x=$(cat f); test "$x" = "${y}""#,
        r#"x=$(cat f); test "$x" = "a$y""#,
        // A bare name is read as arithmetic inside an array subscript,
        // `${y:off}` and `$[…]`: a value of `a[$(cmd)]` runs `cmd`. Nothing
        // in the word needs to name the opaque variable, so with any opaque
        // name in play a `$` word must be exactly `$NAME` / `${NAME}`.
        r#"x=$(cat f); echo "${y[x]}""#,
        r#"x=$(cat f); ls "${y[x]}""#,
        r#"x=$(cat f); echo "${y:x}""#,
        r#"x=$(cat f); echo "$[x]""#,
        r#"for i in $(cat f); do echo "${arr[i]}"; done"#,
        r#"x=$(cat f); y=x; echo "${arr[y]}""#,
        r#"x=$(cat f); y=x; ls "${arr[y]}""#,
        r#"x=$(cat f); y=x; echo "${arr[$y]}""#,
        // `test -v` / `-eq` read a bare name too, with no `$` in the word:
        // the fixed `test` shapes apply whenever an opaque name exists.
        r#"x=$(cat f); test -v 'arr[x]'"#,
        r#"x=$(cat f); [ -v 'arr[x]' ]"#,
        r#"x=$(cat f); test "$x" = "${y:-a}""#,
        r#"x=$(cat f); test "$x" = "${!y}""#,
        r#"x=$(cat f); test -z "$x" "$@""#,
        // The literal-operand branch relies on the tokenizer refusing these.
        r#"x=$(cat f); test "$x" = a\ b"#,
        r#"x=$(cat f); test "$x" = $'a'"#,
        r#"x=$(cat f); [ "$x" = '$y' ]"#,
        // Shapes are counted in written words, `test` in run-time arguments:
        // an unquoted operand can split or glob into `= a -o -v 'a[…]'`.
        r#"x=$(cat f); for y in 'a -o -v *'; do test "$x" = $y; done"#,
        r#"x=$(cat f); for y in 'a -o -v *'; do [ "$x" = $y ]; done"#,
        r#"x=$(cat f); test "$x" = $y"#,
        r#"x=$(cat f); [ $y != "$x" ]"#,
        r#"x=$(cat f); test "$x" = *"#,
        r#"x=$(cat f); [ "$x" = a? ]"#,
        r#"x=$(cat f); test "$x" = [ab]"#,
        r#"x=$(cat f); test "$x" = {a,-v}"#,
        r#"x=$(cat f); [ "$x" = $e ]"#,
        // Half-quoted: strips to `$x` but bash still splits and globs it.
        r#"x=$(cat f); test $x'' = 1"#,
        r#"x=$(cat f); echo ""$x"#,
        // Modes that export every later assignment.
        r#"set -a; x=$(cat f); echo "$x""#,
        r#"set -o allexport; x=$(cat f); echo "$x""#,
        r#"declare -x x; x=$(cat f); echo "$x""#,
        r#"typeset -x x; x=$(cat f); echo "$x""#,
        r#"declare -x x=ok; x=$(cat f); echo "$x""#,
        // A far end's environment is not ours to clean.
        r#"ssh h 'x=$(cat f); echo "$x"'"#,
    ] {
        assert_eq!(scope(cmd), None, "must still ask: {cmd}");
    }
}

/// The proof cannot see a name the shell inherits already exported, so the
/// runner drops every opaque name from the child's environment. These are the
/// names it is handed; an unproved command hands over none.
#[test]
fn opaque_names_are_what_the_runner_unsets() {
    assert_eq!(
        opaque_names(r#"x=$(cat f); for y in $(seq 1 2); do echo "$y"; done; [ -n "$x" ]"#),
        ["x", "y"]
    );
    assert_eq!(
        opaque_names(r#"x=$(cat f); test "$x" = 1 && [ -z "$x" ] && [ "$x" != b ]"#),
        ["x"]
    );
    assert!(opaque_names("git status").is_empty());
    assert!(opaque_names(r#"x=$(cat f); rg "$x" ."#).is_empty());
}

/// #2776's rule, applied to `subst::lift` and its body scan: where bash and
/// the scanner disagree about a quote (`#` at a word start opens a comment,
/// `\` escapes, `$'…'` is its own quoting), a `$(…)` that bash runs could be
/// copied through as "quoted data" and never proved.
#[test]
fn a_quote_bash_reads_differently_cannot_hide_a_substitution() {
    for cmd in [
        // bash: a comment, then `$(rm -rf a)` runs on the next line.
        "x=$(cat f) #'\n$(rm -rf a) #'",
        // bash: the comment ends at the newline, `)` closes, `rm` runs.
        "x=$(cat f #'\n); rm -rf a #')",
        // bash: `\'` is a literal quote, so `$(rm -rf a)` is unquoted.
        "x=$(cat f); echo \\'$(rm -rf a) #'",
        // bash: `$'\''` is one quote character; `$(rm -rf a)` is unquoted.
        "x=$(cat f); echo $'\\'' $(rm -rf a) #'",
    ] {
        assert_eq!(scope(cmd), None, "must still ask: {cmd:?}");
    }
}

/// The rule is about word starts: `#` inside a word or a quote stays data.
#[test]
fn a_hash_inside_a_word_still_lifts() {
    for cmd in [
        r#"x=$(cat f#1); echo "$x""#,
        r#"x=$(grep -c '#' f); echo "$x""#,
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "must prove: {cmd}");
    }
}

/// `lift` on its own, with a body proof that accepts anything: each comment
/// guard must refuse here by itself, not lean on `tokenize` refusing the same
/// line later. Run end to end, a tokenize-level `#` rule (#2776) hides
/// whether these guards still work.
#[test]
fn lift_refuses_a_comment_that_moves_a_quote_by_itself() {
    use super::subst::lift;
    for line in [
        // Line level: bash comments out `#'`, so `$(rm -rf a)` is a command
        // on the next line — not quoted data inside `'…'`.
        "echo ok #'\n$(rm -rf a) #'",
        // Body level: bash ends the body at the first `)`, after the comment;
        // this scanner would read `')'…'` as a quote and take `rm` as body.
        "x=$(cat f #'\n); rm -rf a; echo #')",
    ] {
        assert_eq!(lift(line, |_| true), None, "must refuse: {line:?}");
    }
}

/// Operands the differential test below combines. The first two are the
/// opaque value; the rest are siblings, some provable and some hostile.
const DIFF_OPERANDS: &[&str] = &[
    r#""$x""#,
    r#""${x}""#,
    "1",
    "a/b.c",
    "-v",
    "''",
    r#""a b""#,
    "'a -o -v *'",
    "$x",
    "$y",
    r#""$y""#,
    r#""$@""#,
    r#""$*""#,
    r#""a$y""#,
    "*",
    "{a,-v}",
    // Tilde expansion and mixed quoting: accepted, and still one argument.
    "~",
    "~/a",
    r#""$x"''"#,
    "'$x'",
];

/// What the substitution "prints" in the differential test: values that turn
/// into operators, vanish, or name an array index if bash re-reads them.
const DIFF_HOSTILE_OUTPUT: &[&str] = &["a -o -v *", "", "-v", "! = (", "a[$(echo hi)]", "-n"];

/// The proof counts written words; `test` dispatches on the arguments bash
/// hands it (POSIX `test`, the 1-4 argument rules). This runs every accepted
/// line in a real bash with `test` / `[` replaced by an argument counter and
/// the substitution printing hostile text, and requires the two counts to
/// agree. A form the classifier cannot prove is one argument must not be in
/// the accepted set at all.
#[test]
fn every_accepted_test_shape_is_the_argument_count_bash_runs() {
    use std::process::Command;
    let usable = Command::new("bash")
        .args(["-c", "echo ok"])
        .output()
        .is_ok_and(|o| o.status.success() && o.stdout.starts_with(b"ok"));
    if !usable {
        // CI must run the differential half; elsewhere say that it did not.
        // Windows is exempt: the `bash` found first there can be the WSL
        // launcher, which exits at once (see `every_accepted_line_parses_in_bash`),
        // and how bash counts arguments is a property of bash, not of the OS.
        assert!(
            cfg!(windows) || std::env::var_os("CI").is_none(),
            "bash is required for the differential test on CI"
        );
        eprintln!("skipped: no usable bash, the differential test did not run");
        return;
    }
    let is_opaque = |o: &str| o.contains("x\"") || o.contains("x}\"");
    let mut cases: Vec<(String, usize)> = Vec::new();
    for (open, close) in [("test", ""), ("[", " ]")] {
        for a in DIFF_OPERANDS {
            for op in ["-z", "-n"] {
                cases.push((format!("x=$(cat f); {open} {op} {a}{close}"), 2));
            }
            for b in DIFF_OPERANDS
                .iter()
                .filter(|b| is_opaque(a) || is_opaque(b))
            {
                for op in ["=", "!="] {
                    cases.push((format!("x=$(cat f); {open} {a} {op} {b}{close}"), 3));
                }
            }
        }
    }
    cases.retain(|(cmd, _)| cmd.contains("\"$x\"") || cmd.contains("\"${x}\""));
    let accepted: Vec<&(String, usize)> = cases
        .iter()
        .filter(|(cmd, _)| scope(cmd).as_deref() == Some("local:ro"))
        .collect();
    // Not vacuous, and not everything: the hostile siblings were filtered.
    for head in ["test ", "[ "] {
        let n = accepted
            .iter()
            .filter(|(cmd, _)| cmd.starts_with(&format!("x=$(cat f); {head}")))
            .count();
        assert!(n > 10, "`{head}` accepted only {n}");
    }
    for form in ["= ~", "= ~/a", r#""$x"'' "#, "= '$x'"] {
        assert!(
            accepted.iter().any(|(cmd, _)| cmd.contains(form)),
            "expected to accept and run: {form}"
        );
    }
    assert!(accepted.len() < cases.len());
    for hostile in [
        "$y", "\"$y\"", "\"$@\"", "\"$*\"", "\"a$y\"", " * ", "{a,-v}", " $x",
    ] {
        assert!(
            accepted.iter().all(|(cmd, _)| !cmd.contains(hostile)),
            "accepted an operand that is not provably one argument: {hostile}"
        );
    }
    let prelude = "function test { echo $#; }; function [ { echo $(($# - 1)); }; \
                   cat() { printf '%s' \"$H\"; }; set -- p1 'p 2'; y='a -o -v *'";
    let body: Vec<&str> = accepted.iter().map(|(cmd, _)| cmd.as_str()).collect();
    let script = format!("{prelude}\n{}\n", body.join("\n"));
    let want: Vec<String> = accepted.iter().map(|(_, n)| n.to_string()).collect();
    for out in DIFF_HOSTILE_OUTPUT {
        let run = Command::new("bash")
            .args(["-c", &script])
            .env("H", out)
            .output()
            .expect("bash runs");
        assert!(run.status.success(), "bash failed: {run:?}");
        let got: Vec<&str> = std::str::from_utf8(&run.stdout).unwrap().lines().collect();
        for ((cmd, _), (g, w)) in accepted.iter().zip(got.iter().zip(&want)) {
            assert_eq!(g, w, "output {out:?}: argument count differs for {cmd}");
        }
        assert_eq!(got.len(), want.len(), "output {out:?}: a line did not run");
    }
}

/// Shapes where bash reads an opaque value as arithmetic, so a value of
/// `a[$(cmd)]` runs `cmd`. Some of them only exist in newer bash: `test -v`
/// arrived in 4.2, and macOS ships 3.2, so the refusal was inferred, never
/// observed. [`opaque_arithmetic_reads_run_code_in_real_bash`] runs them.
const ARITH_PROBES: &[&str] = &[
    r#"x=$(cat f); echo "${y[x]}""#,
    r#"x=$(cat f); echo "${y:x}""#,
    r#"x=$(cat f); echo "$[x]""#,
    r#"x=$(cat f); test -v "$x""#,
    r#"x=$(cat f); [ -v "$x" ]"#,
    r#"x=$(cat f); test -v 'arr[x]'"#,
    r#"x=$(cat f); [ -v 'arr[x]' ]"#,
    r#"x=$(cat f); [ "$x" -eq 1 ]"#,
    r#"x=$(cat f); [ 1 -lt "$x" ]"#,
];

/// Accepted lines with an opaque value: these must never run it.
const ARITH_SAFE: &[&str] = &[
    r#"x=$(cat f); echo "$x"; [ -n "$x" ] && test "$x" = 1"#,
    r#"x=$(cat f); [ "$x" != 1 ] || test -z "$x" || [ a = "$x" ]"#,
    r#"x=$(cat f); test "$x" = 'a -o -v *' || [ "${x}" != "-v" ]"#,
];

/// The differential half of the arithmetic rule: run every probe in the
/// `bash` on PATH with the substitution printing `a[$(touch SENTINEL)]`, and
/// record which ones actually run it. Anything that fires must be refused;
/// every accepted line must not fire. On bash >= 4.2 (CI's ubuntu) `test -v`
/// on an array element is required to fire, so the refusal is observed to
/// be load-bearing there rather than inferred.
#[test]
fn opaque_arithmetic_reads_run_code_in_real_bash() {
    use std::process::Command;
    let version = Command::new("bash")
        .args(["-c", "echo ${BASH_VERSINFO[0]}.${BASH_VERSINFO[1]}"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_owned();
            let (maj, min) = s.split_once('.')?;
            Some((maj.parse::<u32>().ok()?, min.parse::<u32>().ok()?))
        });
    let Some(version) = version else {
        // Same CI rule as the argument-count differential above.
        assert!(
            cfg!(windows) || std::env::var_os("CI").is_none(),
            "bash is required for the arithmetic differential on CI"
        );
        eprintln!("skipped: no usable bash, the arithmetic differential did not run");
        return;
    };
    let dir = std::env::temp_dir().join(format!("mur-arith-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sentinel = dir.join("fired");
    // Relative: the sentinel path never has to survive arithmetic quoting.
    let hostile = "a[$(touch fired)]";
    let prelude = "cat() { printf '%s' \"$H\"; }; y=(1 2); arr=(1)";
    let fires = |cmd: &str| {
        let _ = std::fs::remove_file(&sentinel);
        let _ = Command::new("bash")
            .args(["-c", &format!("{prelude}\n{cmd}\n")])
            .current_dir(&dir)
            .env("H", hostile)
            .output()
            .expect("bash runs");
        sentinel.exists()
    };
    let mut fired = Vec::new();
    for cmd in ARITH_PROBES {
        assert_eq!(scope(cmd), None, "must still ask: {cmd}");
        if fires(cmd) {
            fired.push(*cmd);
        }
    }
    for cmd in ARITH_SAFE {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "must prove: {cmd}");
        assert!(!fires(cmd), "an accepted line ran the opaque value: {cmd}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    eprintln!(
        "bash {}.{} ran the value in: {fired:#?}",
        version.0, version.1
    );
    // Not vacuous on any bash: the parameter-expansion forms fire on 3.2 too.
    assert!(fired.contains(&ARITH_PROBES[0]), "fired: {fired:?}");
    if version >= (4, 2) {
        assert!(
            fired.contains(&r#"x=$(cat f); test -v 'arr[x]'"#),
            "bash {version:?}: `test -v` on an array element did not run the value; fired: {fired:?}"
        );
    }
}

/// `printf` reads only with a literal, flag-free format whose conversions are
/// all allowlisted print-only ones: `-v` and `%n` assign a variable, unknown
/// conversions ask, and a `$`-bearing format lets a value steer the output.
#[test]
fn printf_is_a_read_only_with_a_literal_format() {
    for cmd in [
        "printf '%s\\n' a",
        "printf ok",
        "printf '%%n' x",
        "printf '100%%\\n'",
        "printf '%q\\n' a",
        "printf '%5.2f %-3d %x %b' 1 2 3 a",
        r#"x=$(cat f); printf '%s' "$x""#,
    ] {
        assert_eq!(scope(cmd).as_deref(), Some("local:ro"), "must prove: {cmd}");
    }
    for cmd in [
        "printf",
        "printf -v x '%s' a",
        "printf '%n' x",
        "printf 'ab%n' x",
        "printf '%5n' x",
        "printf '%-.*n' 1 x",
        "printf '%s%n' a x",
        "printf '%q%n' a x",
        "printf '%lq%n' a x",
        "printf '%(%n)T' -1",
        "printf '%Z' a",
        "printf 'a%'",
        "printf %n x",
        r#"x=$(cat f); printf '%n' "$x""#,
        r#"x=$(cat f); printf 'a%n' $x"#,
        "printf -- '%s' a",
        r#"printf "$x" a"#,
        r#"x=$(cat f); printf "$x" a"#,
        r#"x=$(cat f); printf "a$x" '%s' b"#,
        "printf '%s' a > f",
        "printf '%s' a | sh",
        r#"x=$(cat f); printf -v y '%s' "$x""#,
        r#"x=$(cat f); printf '%s' $x"#,
    ] {
        assert_ne!(scope(cmd).as_deref(), Some("local:ro"), "must ask: {cmd}");
    }
}
