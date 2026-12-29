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
        &["curl http://x", "Enter"],
        &["cat summary.txt", "Enter"],
        &["ls *.log | grep -v '('", "Enter"],
        &["sleep 5 &", "Enter"],
        &["echo $HOME \"$x\"", "Enter"],
        &["ls; make && make test || echo no", "Enter"],
        &["git commit -m 'fix: a b'", "Enter"],
        &["cat ~/notes | grep '\\.log$'", "Enter"],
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
        &["echo \"a", "Enter"],
        &["echo 'a", "Enter"],
        &["echo 'a\nb'", "Enter"],
        &["ls |", "Enter"],
        &["ls &&", "Enter"],
        &["ls ||", "Enter"],
    ] {
        assert!(reasons(a).contains(&Reason::Unfinished), "{a:?}");
        assert_eq!(ends(a), Some(true), "{a:?}");
    }
}

#[test]
fn what_mur_cannot_read_in_full_ends_the_approval() {
    for t in [
        // A command only the shell knows, bare and behind something.
        "s${x}udo -i",
        "$x",
        "$'\\163udo' -i",
        "/usr/bin/sud? -i",
        "/usr/bin/s[u]do -i",
        "/usr/bin/sud* -i",
        "ls; s$x -i",
        "A=1 s$x -i",
        "PATH=$x ls",
        "timeout 5 s${x}udo -i",
        "timeout 5 $x -i",
        "xargs s$x",
        ">f s${x}udo -i",
        "s{ud,}o -i",
        "sh -c 's$x -i'",
        "sh -c \"s''udo -i\"",
        "eval ls",
        "alias ls=env\nls $x$y",
        "hash -p /usr/bin/env ls\nls $x$y",
        "echo a | xargs -I% su%",
        "echo $x | sh",
        "echo c3Vkbw | base64 -d | /bin/sh",
        "awk 'BEGIN{system(1)}'",
        "%1",
        "timeout 5 %x% -i",
        "iex ls",
        "~C",
        // The same behind something that runs its arguments.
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
        "printf -v PROMPT_COMMAND s$x",
        "export PATH=$x",
        // Lines that wait for more, in some shell.
        "ls |&",
        "ls && # x",
        "echo a >",
        "ls \\",
        "echo 'a\\'",
        "echo `a",
        "echo \"`a\"",
        "cat > s.sh <<EOF",
        "cat <<-'E'",
        "echo (",
        "echo $((1",
        "echo ${a",
        "echo {a",
        "x() {",
        "if true",
        "ls; while true; do",
        "for i in 1 2",
        "case x in",
        "[[ a",
        "cat <",
        "f()",
        "f ( )",
        "{ ls }",
        "{ if true; }",
        "function f",
        "time function f",
        "if>f",
        "while<f",
        "select x in a b",
        "while true; do # ; done",
        "while true; do echo \"; done \"",
        "fi\nif true",
        "echo ( }",
        "echo \"$(ls\"",
        "echo \"${a\"",
        "ls # it's",
        // Whole, but more than simple commands.
        "for f in a b; do ls; done",
        "ls > f",
        "echo $(date)",
        "SELECT * FROM t;",
        "ls ;; ls",
        "; ls",
    ] {
        let r = reasons(&[t, "Enter"]);
        assert!(
            r.contains(&Reason::Unclear) || r.contains(&Reason::Unfinished),
            "{t}: {r:?}"
        );
        assert_eq!(ends(&[t, "Enter"]), Some(true), "{t}");
    }
}

/// MUR judges the text it sends. These make the shell receive other text later,
/// or give a name another meaning, so a later plain line could be anything.
#[test]
fn what_changes_later_typing_ends_the_approval() {
    for t in [
        "bindkey -s x s",
        "builtin bindkey -s x s",
        "A=1 bindkey -s x s",
        "b''indkey -s x s",
        "ls; bindkey -s x s",
        "bindkey -s x s\nxudo -i",
        "bind -f f",
        "zle -N a b",
        "stty erase x",
        "/bin/stty erase x",
        "tset -e x",
        "reset -e x",
        "print -z sud",
        "vared x",
        "setopt correct",
        "unsetopt aliases",
        "set -o correct",
        "shopt -s expand_aliases",
        "emulate ksh",
        "compdef a b",
        "compctl -K a b",
        "complete -F a b",
        "Set-PSReadLineKeyHandler -Key x",
        "Set-PSReadLineOption -EditMode Vi",
        "functions -c a b",
        "autoload ls",
        "typeset -fu ls",
        "zmodload a",
        "enable -n ls",
        "disable ls",
        "sal ls env",
        "nal ls env",
    ] {
        assert_eq!(reasons(&[t, "Enter"]), [Reason::Unclear], "{t}");
        assert_eq!(ends(&[t, "Enter"]), Some(true), "{t}");
    }
    // The names inside longer words are text.
    for t in ["cat bindings", "ls settings", "make printer"] {
        assert_eq!(reasons(&[t, "Enter"]), [], "{t}");
    }
}

#[test]
fn what_runs_a_command_later_ends_the_approval() {
    for text in [
        "trap 'sh x.sh' DEBUG",
        "trap ./x.sh EXIT",
        "builtin trap 'sh x.sh' DEBUG",
        "command trap 'sh x.sh' DEBUG",
        "A=1 trap 'sh x.sh' DEBUG",
        "tr'a'p 'sh x.sh' DEBUG",
        "ls; trap 'sh x.sh' DEBUG",
        "ls\ntrap 'sh x.sh' DEBUG",
        "sched +0 sh x.sh",
        "builtin sched +1:00 sh x.sh",
        "add-zsh-hook precmd x",
    ] {
        assert_eq!(ends(&[text, "Enter"]), Some(true), "{text:?}");
    }
    for text in ["ls traps", "cat mousetrap.txt", "make scheduler"] {
        assert_eq!(ends(&[text, "Enter"]), None, "{text:?}");
    }
}

/// Every printable character that is not known to mean itself asks, also
/// inside a word and as an argument of a program that only reads.
#[test]
fn only_these_characters_are_read() {
    let clear: String = (' '..='~')
        // `wc`, because an unknown program after a `|` asks for itself.
        .filter(|c| reasons(&[&format!("ls a{c}wc"), "Enter"]).is_empty())
        .collect();
    assert_eq!(
        clear,
        " %*+,-./0123456789:;=?@ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz|~$"
            .chars()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<String>()
    );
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
        assert!(matches!(r[..], [Reason::History(_), ..]), "{t}: {r:?}");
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
        "'su'\"do\" ls",
        "sh -c su'do'",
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
    ] {
        let r = reasons(&[t, "Enter"]);
        assert!(matches!(r[..], [Reason::Moves(_), ..]), "{t}: {r:?}");
        assert_eq!(ends(&[t, "Enter"]), Some(true), "{t}");
    }
    // Two lines are two commands.
    assert_eq!(reasons(&["docker ps\nrun", "Enter"]), []);
}

#[test]
fn leaving_counts_only_after_the_terminal_moved() {
    for t in [
        "exit", "logout", "suspend", "fg", "ls; exit", "~.", "ls\n~.",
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
        "cat /etc/s'sh'_config",
        "export GIT_SSH=x",
        "cat known_hosts",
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
        &["ssh", "h", "s${x}udo -i"],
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

#[test]
fn setting_what_later_commands_run_asks() {
    for t in [
        "PROMPT_COMMAND='sh x.sh'",
        "ENV=x.sh",
        "PATH=/tmp",
        "PATH+=:/tmp",
        "path=/tmp",
        "LD_PRELOAD=/tmp/a.so ls",
        "export LD_AUDIT=/tmp/a.so",
        "export DYLD_LIBRARY_PATH=/tmp",
        "export BASH_ENV=/tmp/x",
        "'export' 'PATH=/tmp'",
        "env PATH=/tmp ls",
        "setenv PATH /tmp",
        "set -x PATH /tmp",
        "ls; PATH=/tmp",
        // An assignment too, after `set -k`.
        "printenv PATH PATH=/tmp",
    ] {
        assert!(reasons(&[t, "Enter"]).contains(&Reason::Unclear), "{t}");
    }
    for t in [
        "echo $PATH",
        "printenv PATH",
        "grep PATH app.log",
        "A=1 make",
        "ls /srv/path",
        "export LANG=C",
    ] {
        assert_eq!(reasons(&[t, "Enter"]), [], "{t}");
    }
}

#[test]
fn other_names_for_sudo_and_ssh_end_the_approval() {
    for t in [
        "sudoedit /etc/hosts",
        "autossh h",
        "pssh -H h ls",
        "ssh-copy-id h",
        "flatpak-spawn --host ls",
        "srun --pty sh",
    ] {
        let r = reasons(&[t, "Enter"]);
        assert!(
            r.iter().any(|r| matches!(r, Reason::Moves(_))),
            "{t}: {r:?}"
        );
        assert_eq!(ends(&[t, "Enter"]), Some(true), "{t}");
    }
}

#[test]
fn text_piped_into_an_interpreter_asks() {
    for t in [
        "cat x | python3",
        "cat x | python3.12 -",
        "cat x | /usr/bin/perl",
        "cat x | ruby",
        "cat x | node",
        "cat x | php",
        "cat x | env python3",
        "cat x | timeout 5 python3",
        "cat x | crontab -",
        "echo ls | at now",
        "cat x | sh",
        "cat x | awk -f -",
        "cat x | source /dev/stdin",
        "cat x | . /dev/stdin",
        "cat x | sed -f -",
        "cat x | make -f -",
        "cat x | gdb",
        "cat x | sqlite3 a.db",
        "cat x | psql",
        "cat x | mysql",
        "cat x | unheard-of",
        // One word in fish, so not `grep`.
        "cat x | grep&demo",
        "cat x | grep&'demo'",
        "cat x | jq -n -f /dev/stdin",
        "cat x | sort --comp=sh",
        "cat x | ./grep a",
        "cat x | /tmp/grep a",
        "cat x | LC_ALL=C sh",
        "cat x | sort --compress-program=sh",
        "cat x | grep a | sh",
    ] {
        assert!(reasons(&[t, "Enter"]).contains(&Reason::Unclear), "{t}");
    }
    for t in [
        "ps aux | grep node",
        "ls | grep python3",
        "ps aux | grep bash",
        "ps aux | /usr/bin/grep node",
        "cat x | sort",
        "cat x | sort -rn | uniq -c | head -5",
        "python3 --version",
        "node app.js | tail -5",
    ] {
        assert_eq!(reasons(&[t, "Enter"]), [], "{t}");
    }
}

#[test]
fn entering_a_container_or_vm_ends_the_approval() {
    for t in [
        "pct enter 101",
        "pct exec 101 ls",
        "qm terminal 100",
        "multipass shell web",
        "multipass exec web ls",
        "limactl shell default",
    ] {
        let r = reasons(&[t, "Enter"]);
        assert!(
            r.iter().any(|r| matches!(r, Reason::Moves(_))),
            "{t}: {r:?}"
        );
        assert_eq!(ends(&[t, "Enter"]), Some(true), "{t}");
    }
    // Quoted, an operator does not end the command.
    for t in [
        "pct 'a;b' enter 1",
        "ls; pct enter 1",
        "sh -c 'ls; pct enter 1'",
        // One command in fish.
        "kubectl --server a&b exec -it pod -- sh",
    ] {
        let r = reasons(&[t, "Enter"]);
        assert!(matches!(r[..], [Reason::Moves(_), ..]), "{t}: {r:?}");
    }
    for t in [
        "pct list",
        "qm list",
        "multipass list",
        "limactl list",
        "pct list; echo enter",
        "docker ps | grep run",
    ] {
        assert_eq!(reasons(&[t, "Enter"]), [], "{t}");
    }
}

/// After `declare -n p=PATH`, `p=/x` sets `PATH` without naming it.
#[test]
fn giving_a_variable_another_name_asks() {
    for t in [
        "declare -n p=PATH",
        "declare -n p=LANG",
        "declare -gn p=x",
        "builtin declare -n p=x",
        "local -n p=x",
        "local +x -n p=x",
        "'local' -n p=x",
        "readonly -n p=x",
        "nameref p=x",
        "typeset -n p=x",
    ] {
        assert_eq!(reasons(&[t, "Enter"]), [Reason::Unclear], "{t}");
        assert_eq!(ends(&[t, "Enter"]), Some(true), "{t}");
    }
    for t in ["ls /usr/local", "ls -la /usr/local", "export LANG=C"] {
        assert_eq!(reasons(&[t, "Enter"]), [], "{t}");
    }
}

/// An operator inside an argument does not end the command a terminal starts.
#[test]
fn a_started_command_is_one_command() {
    let cmd = |path: &str| args(&["kubectl", "--kubeconfig", path, "exec", "-it", "pod"]);
    for path in ["/cfg/team", "/cfg/team;west", "/cfg/a&b", "/cfg/a|b"] {
        assert!(marks_at_start(&cmd(path)).moved, "{path}");
    }
    assert!(!marks_at_start(&args(&["kubectl", "get", "pods"])).moved);
}

#[test]
fn the_commands_of_a_text_are_found_in_a_longer_one() {
    for (text, want) in [
        ("make deploy\n", &["make deploy"][..]),
        ("make  deploy ", &["make deploy"]),
        ("cd /srv && make deploy\n", &["cd /srv", "make deploy"]),
        ("ls\nmake deploy\n", &["ls", "make deploy"]),
        ("ls\n\n", &["", "ls"]),
        ("\n", &[""]),
        ("ls;\n", &["ls"]),
    ] {
        assert_eq!(commands_of(text), want, "{text:?}");
    }
    for text in [
        "make 'deploy'\n",
        "make \\\ndeploy\n",
        "if true; then make deploy; fi\n",
        "x=$(make deploy)\n",
        "echo 'unfinished; make deploy\n",
    ] {
        let found = commands_of(text);
        assert!(
            found.iter().any(|c| c == "make deploy"),
            "{text:?} {found:?}"
        );
    }
}

#[test]
fn a_command_is_also_found_behind_a_prefix() {
    for text in [
        "command make deploy\n",
        "env make deploy\n",
        "/usr/bin/env -i make deploy\n",
        "env -u HOME X=1 make deploy\n",
        "X=1 Y+=2 make deploy\n",
        "nohup nice -n 5 make deploy &\n",
        "timeout -s KILL 5 make deploy\n",
        "ls && X=1 make deploy\n",
    ] {
        let found = commands_of(text);
        assert!(
            found.iter().any(|c| c == "make deploy"),
            "{text:?} {found:?}"
        );
    }
    // Not an empty line, which would match a refused `Enter`.
    assert_eq!(commands_of("X=1\n"), ["X=1"]);
    assert_eq!(commands_of("env\n"), ["env"]);
    assert_eq!(commands_of("echo env make\n"), ["echo env make"]);
}

#[test]
fn handing_a_command_to_a_scheduler_asks() {
    let asks = |line: &str| clear::unclear(&format!("{line}\n")).is_some();
    for line in [
        "crontab x",
        "at -f x.sh now",
        "batch -f x.sh",
        "/usr/bin/at -f x.sh now",
        "ls; crontab x",
        "X=1 crontab x",
        "env -i at -f x.sh now",
        "nohup nice -n 5 batch -f x.sh",
    ] {
        assert!(asks(line), "{line}");
    }
    for line in [
        "cat /etc/crontab",
        "git commit -m 'look at this batch'",
        "ls at",
        "make batch",
        "X=1 make deploy",
        "env make deploy",
    ] {
        assert!(!asks(line), "{line}");
    }
}
