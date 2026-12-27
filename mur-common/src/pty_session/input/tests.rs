use super::*;

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(ToString::to_string).collect()
}

fn reasons(a: &[&str]) -> Vec<Reason> {
    judge(&args(a), false, Marks::default())
}

/// `None` for plain input, else whether it ends the approval.
fn ends(a: &[&str]) -> Option<bool> {
    let r = reasons(a);
    (!r.is_empty()).then(|| r.iter().any(Reason::ends_approval))
}

fn moved(a: &[&str]) -> Vec<Reason> {
    let marks = Marks {
        moved: true,
        ..Marks::default()
    };
    judge(&args(a), false, marks)
}

fn started(cmd: &[&str]) -> (bool, bool) {
    let m = marks_at_start(&args(cmd));
    (m.local, m.moved)
}

#[test]
fn readable_text_on_finished_lines_is_plain() {
    for a in [
        &["ls -la /srv", "Enter"][..],
        &["ls", "C-m"],
        &["ls", "C-j"],
        &["l", "s", "Space", "-l", "Enter"],
        &["ls\npwd\n"],
        &["ls\r"],
        &["Enter"],
        &["C-c"],
        &["C-C"],
        &["SELECT 1;", "Enter"],
        &["docker ps", "Enter"],
        &["chmod 600 f", "Enter"],
        &["exit", "Enter"],
        &["echo \"don't\"", "Enter"],
        &["echo 'a\\'", "Enter"],
        &["echo `date`", "Enter"],
        &["curl http://x", "Enter"],
        &["cat summary.txt", "Enter"],
        &["ls # a comment", "Enter"],
        &["ls *.log | grep -v '('", "Enter"],
        &["sleep 5 &", "Enter"],
        &["x=$(date); echo ${x}", "Enter"],
        &["echo $x $(date)", "Enter"],
        &["ls *.log 2>&1", "Enter"],
        &["rm -f /tmp/build-*", "Enter"],
        &["export PATH=$PATH:/opt/bin", "Enter"],
        &["SELECT count(*) FROM t;", "Enter"],
        &["SELECT * FROM t WHERE id IN (1, 2);", "Enter"],
        &["timeout 5 make test", "Enter"],
        &["{ if true; then ls; fi; }", "Enter"],
        &["awk '{print $1}' f", "Enter"],
        &["for f in *.log; do wc -l $f; done", "Enter"],
        &["if [ -f a ]; then cat a; fi", "Enter"],
        &["[[ -f a ]] && echo waiting for it", "Enter"],
        &["env A=1 make", "Enter"],
    ] {
        assert_eq!(reasons(a), [], "{a:?}");
    }
}

#[test]
fn every_special_key_ends_the_approval() {
    for a in [
        &["Up", "Enter"][..],
        &["Up"],
        &["Up", "C-o"],
        &["C-b", "n"],
        &["C-r"],
        &["Tab"],
        &["C-i"],
        &["Escape"],
        &["C-d"],
        &["M-x"],
        &["M-Enter"],
        &["BSpace"],
        &["C-c", "Enter"],
        &["C-c", "C-c"],
        &["\u{3}"],
        &["\u{1b}[A", "Enter"],
        &["\u{9b}A", "Enter"],
        &["a\tb", "Enter"],
    ] {
        assert!(
            matches!(reasons(a)[..], [Reason::Key(_), ..]) && ends(a) == Some(true),
            "{a:?}: {:?}",
            reasons(a)
        );
    }
}

/// Walks every key alone and modified, and every printable character with
/// `C-` and `M-`: a list of what is plain, not of what is not.
#[test]
fn only_these_modified_keys_are_plain() {
    let mut names: Vec<String> = keys::NAMES.iter().map(ToString::to_string).collect();
    names.extend((' '..='~').map(String::from));
    let mut plain = Vec::new();
    for n in &names {
        for spelled in [n.clone(), format!("C-{n}"), format!("M-{n}")] {
            let is_key = keys::encode(&args(&[&spelled]), false, false) != spelled.as_bytes();
            let r = judge(&args(&[&spelled, "Enter"]), false, Marks::default());
            if is_key && !r.iter().any(|r| matches!(r, Reason::Key(_))) {
                plain.push(spelled);
            }
        }
    }
    plain.sort();
    assert_eq!(plain, ["C-J", "C-M", "C-j", "C-m", "Enter", "Space"]);
}

#[test]
fn an_unfinished_line_ends_the_approval() {
    for a in [
        &["ls"][..],
        &["q"],
        &[""],
        &["cd / ; "],
        &["ls\npwd"],
        &["ls \\", "Enter"],
        &["echo \"a", "Enter"],
        &["echo 'a", "Enter"],
        &["echo `a", "Enter"],
        &["echo \"`a\"", "Enter"],
        &["cat > s.sh <<EOF", "Enter"],
        &["cat <<-'E'", "Enter"],
        &["ls |", "Enter"],
        &["ls &&", "Enter"],
        &["ls ||", "Enter"],
        &["echo (", "Enter"],
        &["echo $((1", "Enter"],
        &["echo ${a", "Enter"],
        &["x() {", "Enter"],
        &["if true", "Enter"],
        &["ls; while true; do", "Enter"],
        &["while true; do echo done", "Enter"],
        &["for i in 1 2", "Enter"],
        &["case x in", "Enter"],
        &["[[ a", "Enter"],
        &["ls |&", "Enter"],
        &["ls && # x", "Enter"],
        &["echo a >", "Enter"],
        &["cat <", "Enter"],
        &["f()", "Enter"],
        &["f ( )", "Enter"],
        &["{ ls }", "Enter"],
        &["{ if true; }", "Enter"],
        &["function f", "Enter"],
        &["time function f", "Enter"],
        &["if>f", "Enter"],
        &["while<f", "Enter"],
        &["select x in a b", "Enter"],
        &["while true; do # ; done", "Enter"],
        &["while true; do echo \"; done \"", "Enter"],
        &["fi\nif true", "Enter"],
        &["echo ( }", "Enter"],
        &["echo \"$(ls\"", "Enter"],
        &["echo \"${a\"", "Enter"],
        // A comment for bash, not for an interactive zsh: both must agree.
        &["ls # it's", "Enter"],
        &["ls # it's", "Enter", "echo 'a", "Enter"],
    ] {
        assert!(reasons(a).contains(&Reason::Unfinished), "{a:?}");
        assert_eq!(ends(a), Some(true), "{a:?}");
    }
}

#[test]
fn what_can_repeat_a_command_ends_the_approval() {
    for t in [
        "!!",
        "a != b",
        "^a^b",
        "ls\n^a^b",
        "r",
        "FC",
        "history",
        "ihy",
        "Invoke-History",
        "f\\c -s",
    ] {
        let r = reasons(&[t, "Enter"]);
        assert!(matches!(r[..], [Reason::History(_)]), "{t}: {r:?}");
        assert_eq!(ends(&[t, "Enter"]), Some(true), "{t}");
    }
}

#[test]
fn what_can_change_user_or_host_ends_the_approval() {
    for t in [
        "sudo -i",
        "/usr/bin/sudo -i",
        "SUDO -i",
        "ls && su - x",
        "ssh b",
        "grep ssh app.log",
        "{sudo,-i}",
        "=sudo -i",
        "a=sudo; $a -i",
        "s''udo ls",
        "s\\udo ls",
        "su\\\ndo -i",
        "$(sudo -i)",
        "docker exec -it x sh",
        "docker start -ai web",
        "docker compose up",
        "docker-compose exec web sh",
        "kubectl -n a exec -it web -- sh",
        "kubectl \\\n exec -it web -- sh",
        "aws ssm start-session --target i-1",
        "toolbox enter",
        "virsh console vm",
        "tmux attach",
        "su-exec root sh",
        // Spelled so that only the shell knows the command.
        "s${x}udo -i",
        "$'\\163udo' -i",
        "/usr/bin/sud? -i",
        "/usr/bin/s[u]do -i",
        "/usr/bin/sud* -i",
        "ls; s${x}udo -i",
        "env -i s${x}udo -i",
        "A=1 s${x}udo -i",
        "if s${x}udo -i; then ls; fi",
        // The same behind something that runs its arguments.
        "timeout 5 s${x}udo -i",
        "xargs s${x}udo",
        ">f s${x}udo -i",
        "s{ud,}o -i",
        "nice s{ud,}o -i",
        "exec -a ls s${x}udo -i",
        "nice >|ls s${x}udo -i",
        "nice >&ls s${x}udo -i",
        "xargs <(date) s${x}udo",
        "xargs `date` ls s${x}udo",
        "nice env \"A=; ls \" s${x}udo -i",
        "x=$(date) s${x}udo -i",
        "case x in x) s${x}udo -i;; esac",
        "if [[ -f a ]] s${x}udo -i; fi",
        "ls() { s${x}udo -i; }",
        "alias ls=s${x}udo",
        "eval \"s${x}udo -i\"",
        "echo s${x}udo -i | sh",
        "/usr/bin/s(ud)o -i",
        "awk 'BEGIN{system(\"s\" \"udo -i\")}'",
        "SELECT $(s${x}udo -i)",
        "SELECT 1; s${x}udo -i",
        "PROMPT_COMMAND=s${x}udo",
        "printf -v PROMPT_COMMAND s${x}udo",
    ] {
        let r = reasons(&[t, "Enter"]);
        assert!(matches!(r[..], [Reason::Moves(_)]), "{t}: {r:?}");
        assert_eq!(ends(&[t, "Enter"]), Some(true), "{t}");
    }
    // Two lines are two commands.
    assert_eq!(reasons(&["docker ps\nrun", "Enter"]), []);
}

#[test]
fn leaving_counts_only_after_the_terminal_moved() {
    for t in [
        "exit", "logout", "suspend", "fg %1", "ls; exit", "~.", "ls\n~.",
    ] {
        assert_eq!(reasons(&[t, "Enter"]), [], "{t}");
        let r = moved(&[t, "Enter"]);
        assert!(matches!(r[..], [Reason::Returns(_)]), "{t}: {r:?}");
        assert!(r[0].ends_approval());
    }
    assert_eq!(moved(&["ls", "Enter"]), []);
    assert_eq!(moved(&["C-c"]), []);
}

#[test]
fn host_trust_and_other_scripts_ask_without_ending_the_approval() {
    for t in [
        "git -c core.SSHCommand=x fetch",
        "echo stricthostkeychecking no",
        "cat ~/.SSH/config",
        "cat /etc/s\\sh_config",
        "export GIT_SSH=x",
        "echo a >> known_hosts",
    ] {
        let r = reasons(&[t, "Enter"]);
        assert!(matches!(r[..], [Reason::HostTrust(_)]), "{t}: {r:?}");
        assert_eq!(ends(&[t, "Enter"]), Some(false), "{t}");
    }
    for t in ["echo 你好", "，", "\u{202e}ls"] {
        assert_eq!(reasons(&[t, "Enter"]), [Reason::NotAscii], "{t}");
    }
    // Unfinished as well, so what follows would complete unseen text.
    assert_eq!(ends(&["你好"]), Some(true));
}

#[test]
fn literal_names_are_text() {
    let r = judge(&args(&["Up", "\n"]), true, Marks::default());
    assert_eq!(r, []);
}

#[test]
fn a_terminal_not_started_with_ssh_is_local() {
    for cmd in [&["ssh", "h"][..], &["/usr/bin/ssh", "h"]] {
        assert_eq!(started(cmd), (false, false), "{cmd:?}");
    }
    for cmd in [&["bash"][..], &["mysql", "-h", "db"], &["./notssh", "h"]] {
        assert_eq!(started(cmd), (true, false), "{cmd:?}");
    }
}

#[test]
fn a_terminal_that_may_already_have_moved_is_marked() {
    for cmd in [
        &["ssh", "-t", "h", "tmux new"][..],
        &["ssh", "h", "docker exec -it web sh"],
        &["ssh", "tmux"],
        &["ssh", "-F", "f", "h"],
        &["ssh", "h", "-S", "/x"],
        &["ssh", "-tS", "/x", "h"],
        &["/usr/bin/ssh", "-F", "f", "h"],
        &["ssh", "h", "ls -la"],
    ] {
        assert_eq!(started(cmd), (false, true), "{cmd:?}");
    }
    for cmd in [
        &["docker", "exec", "-it", "web", "sh"][..],
        &["docker", "start", "-ai", "web"],
        &["/usr/bin/sudo", "-i"],
        &["env", "ssh", "h"],
        &["bash", "-c", "s''udo -i"],
        &["mosh", "h"],
    ] {
        assert_eq!(started(cmd), (true, true), "{cmd:?}");
    }
    assert_eq!(
        started(&["ssh", "-p", "22", "-l", "u", "-tt", "h"]),
        (false, false)
    );
}

#[test]
fn an_ssh_client_is_found_wherever_it_is_named() {
    for cmd in [
        &["env", "ssh", "h"][..],
        &["bash", "-c", "ssh h"],
        &["bash", "-c", "s\\sh h"],
        &["slogin", "h"],
        &["less", "/etc/ssh"],
    ] {
        assert!(mentions_ssh(&args(cmd)), "{cmd:?}");
    }
    for cmd in [&["mosh", "h"][..], &["bash"], &["cat", "sshd.log"]] {
        assert!(!mentions_ssh(&args(cmd)), "{cmd:?}");
    }
}
