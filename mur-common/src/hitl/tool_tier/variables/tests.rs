//! A command's tier must not depend on whether its words come from variables.

use super::{UNREADABLE, with_values};
use crate::hitl::tool_tier::{
    classify, classify_bash_trigger, classify_with_trigger, judge_text, text_as_written,
};
use crate::hitl::{RiskTier, tier_may_be_granted};

fn tier(cmd: &str) -> RiskTier {
    classify("bash", Some(&serde_json::json!({ "command": cmd })))
}

/// A command that asks, and other ways to write it.
const SPELLINGS: &[(&str, &[&str])] = &[
    (
        "rm -rf y",
        &[
            // Nothing sets the variable, so it is empty.
            "r$@m -rf y",
            "r$1m -rf y",
            "r${x}m -rf y",
            "r\"${x}\"m -rf y",
            "r$x\"m\" -rf y",
            "/bin/r$@m -rf y",
            "bash -c 'r$@m -rf y'",
            "find . -exec r$@m {} +",
            "cat <<E\nr\nE\nr$@m -rf y",
            "r$(true)m -rf y",
            "r`true`m -rf y",
            // The expansion brings its own value.
            "r${x:-m} -rf y",
            "${x:=rm} -rf y",
            "r${x:+q}m -rf y",
            "x=1; r${x:+m} -rf y",
            // The line sets it, or may not get to where it does.
            "v=m; r$v -rf y > log",
            "x=m; r$@$x -rf y",
            "R=rm; $R -rf y > log",
            "false && x=q; r${x}m -rf y",
            "x=r; x+=m; $x -rf y > log",
            // A line continuation, and an escaped backslash, which is none.
            "R=rm; $\\\nR -rf y > log",
            "echo a\\\\\nr$@m -rf y",
            // Only the search is data, not what follows it.
            "c=rm; grep \"$c\" f > log; $c -rf y > log",
            "c=rm; grep x f > log | xargs $c",
            "echo hi > $(r$@m -rf y)",
            ": ${v:=m}; r$v -rf y > log",
            // Its value is a variable nothing sets.
            "a=$*; ${a-ok}rm -rf y",
            "a=m; b=r$a; $b -rf y > log",
        ],
    ),
    (
        "sudo id",
        &[
            "sud${x}o id",
            "$@sudo id",
            "S=\"sudo -n\"; $S id > log",
            "for h in sudo doas; do ${h} id; done > f",
            "read IFS <<< :; c=sudo; time -p $c id",
        ],
    ),
    (
        "git push origin main",
        &[
            "git pu$@sh origin main",
            "g$@it push origin main",
            "A=push; git $A origin main > log 2>&1",
            "G=\"git -C /r\"; $G push origin main",
            "args=(push origin main); git \"${args[@]}\"",
            "g(){ git -C /r \"$@\"; }; g push origin main",
            "function g { git \"$1\" origin main; }; g push",
            "set -- push origin main; git \"$@\"",
            "bash -c 'A=push; git $A origin main'",
            "bash <<'E'\nA=push\ngit $A origin main\nE",
        ],
    ),
    (
        "git reset --hard",
        &["git reset --ha$@rd", "M=hard; git reset --$M"],
    ),
    (
        "git checkout src/a.rs",
        &[
            "git check$@out -- src/a.rs",
            "f=src/a.rs; git checkout $f > log",
        ],
    ),
    (
        "service nginx restart",
        &[
            "service $svc restart",
            "service \"$svc\" restart > log",
            "service nginx $x restart",
            "service nginx re$@start",
            "for s in nginx php; do service $s restart; done > log",
        ],
    ),
    ("eval $X", &["ev$@al $X", "E=eval; $E $X"]),
    (
        "bash -c \"$X\"",
        &["ba$@sh -c \"$X\"", "S=bash; $S -c \"$X\""],
    ),
    ("echo $X | sh", &["echo $X | s$@h", "S=sh; echo $X | $S"]),
    (
        "terraform apply",
        &["terra$@form apply", "b=; t${b-ok}erraform apply"],
    ),
    (
        "mur pty send a x",
        &["P=pty; mur $P send a x", "mur p$@ty send a x > log"],
    ),
];

#[test]
fn a_variable_never_lowers_the_tier() {
    let mut lowered = Vec::new();
    for (plain, spellings) in SPELLINGS {
        let want = tier(plain);
        assert!(!tier_may_be_granted(want), "does not ask: {plain}");
        for cmd in *spellings {
            let got = tier(cmd);
            if got < want {
                lowered.push(format!("{cmd:?}: {got:?}, plain is {want:?}"));
            }
        }
    }
    assert!(lowered.is_empty(), "{}", lowered.join("\n"));
}

/// Most lines with a variable are ordinary work and must not start to ask.
#[test]
fn an_ordinary_variable_adds_no_prompt() {
    for cmd in [
        "./tool-$ARCH run > log",
        "$HOME/bin/tool run",
        "python$V x.py",
        "git $OPTS status > f",
        "f=a.txt; touch $f",
        "for f in a b; do touch $f; done > log",
        "g(){ git \"$@\"; }; g status > f",
        "x+=$(cat f); touch g",
        "make -j\"$N\" > log 2>&1",
        "echo \"$x service is about to start\" > f",
        // Printed or searched for, not run.
        "c=rm; echo $c > f",
        "c=sudo; printf %s \"$c\" <<< x",
        "c=npm; cat f | grep \"$c\" > out.txt 2>&1",
        "export GIT_SSH_COMMAND=\"ssh -i $HOME/key\"; git fetch",
        "git commit --message=\"rm $x and more\"",
    ] {
        assert_eq!(tier(cmd), RiskTier::Write, "{cmd}");
    }
}

/// The text as written stays first, so nothing found in it can be lost.
#[test]
fn the_written_text_is_kept() {
    let cmd = "c=touch; $c f";
    let got = with_values(cmd, cmd);
    assert!(got.starts_with(cmd), "{got}");
    assert!(got.ends_with("touch f"), "{got}");
    assert_eq!(with_values("ls -la", "ls -la"), "ls -la");
}

/// Too many values to read is a reason to ask, not to look away.
#[test]
fn a_line_past_the_limits_asks() {
    let many = format!("{}touch $a", "a=x; ".repeat(5000));
    let input = serde_json::json!({ "command": many });
    assert_eq!(
        classify_with_trigger("bash", Some(&input)),
        (RiskTier::Destructive, Some(UNREADABLE.to_string()))
    );
}

/// The text of a file being written is not a list of variables.
#[test]
fn a_long_file_is_written_without_a_prompt() {
    let body = "a=1\n".repeat(5000);
    let cmd = format!("cat > $TMPDIR/f <<'E'\n{body}E");
    assert_eq!(tier(&cmd), RiskTier::Write);
}

/// A script that builds its arguments one by one is ordinary work.
#[test]
fn a_value_built_up_in_many_steps_is_read() {
    let steps: String = (0..40)
        .map(|i| format!("args+=(--opt{i} src/file{i}.rs); "))
        .collect();
    assert_eq!(
        tier(&format!("{steps}touch \"${{args[@]}}\"")),
        RiskTier::Write
    );
    let last = format!("args=(push); {steps}git \"${{args[@]}}\"");
    assert_eq!(tier(&last), RiskTier::NetworkEgress);
}

/// The gate waits for the tier, so a line built to be slow must not stall it.
#[test]
fn a_line_full_of_variables_is_read_quickly() {
    let start = std::time::Instant::now();
    for unit in [
        "a=$a$a; ",
        "a+=b; ",
        "a=1; $a; ",
        "$a",
        "${a:-",
        "$(",
        "a=(",
        "f(){ f $@; }; f a; ",
        "for a in $a $b; do b=$a; done; ",
    ] {
        let line = unit.repeat(50_000 / unit.len());
        with_values(&line, &line);
    }
    assert!(start.elapsed() < std::time::Duration::from_secs(20));
}

/// Pieces of a line, joined in every order: values, quotes left open, and
/// commands that one more word can make harmless or harmful.
const PIECES: &[&str] = &[
    "x=rm;",
    "x=-n;",
    "x='a b'",
    "x=log",
    "$x",
    "\"$x\"",
    "git $x",
    "git clean",
    "git restore --staged $x f",
    "git push",
    "chmod +x $x",
    "chmod 777 f",
    "service $x restart",
    "find . $x",
    "-delete",
    "mur pty $x a",
    "r${y}m f",
    ";",
    "|",
    "> f",
    "'",
    "\"",
    "\\",
    "# ",
    "<<E\n",
];

/// Writing the variables out only adds to what the deny-lists read, so no
/// line may get a lower tier from it than from its text alone.
#[test]
fn writing_out_the_values_only_raises_the_tier() {
    let (mut raised, mut lowered) = (0, Vec::new());
    for a in PIECES {
        for b in PIECES {
            for c in PIECES {
                let line = format!("{a} {b} {c}");
                let cmd = line.trim();
                let commands = crate::hitl::heredoc_data::scan_text(cmd);
                let alone = judge_text(cmd, &text_as_written(cmd, &commands)).0;
                let got = classify_bash_trigger(cmd).0;
                raised += usize::from(got > alone);
                if got < alone {
                    lowered.push(format!("{cmd:?}: {alone:?} became {got:?}"));
                }
            }
        }
    }
    assert!(lowered.is_empty(), "{}", lowered.join("\n"));
    assert!(
        raised > 0,
        "no line used its values, so nothing was compared"
    );
}
