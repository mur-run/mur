//! The ssh command line an agent's connections are pinned to.
//!
//! The runtime hands it to bash children as `GIT_SSH_COMMAND`, and
//! `mur pty start -- ssh …` runs it. Both take the arguments from here, so
//! what the holder accepts is exactly what the runtime made.

use std::path::Path;

/// git runs this through `sh -c` in place of `ssh`.
pub const GIT_SSH_COMMAND_ENV: &str = "GIT_SSH_COMMAND";

/// Where an `ssh` may live to be run for an agent: directories an agent has no
/// business writing to. A home directory is not one.
#[cfg(unix)]
const SSH_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/local/bin", "/opt/homebrew/bin"];

const KNOWN_HOSTS_OPTION: &str = "UserKnownHostsFile=";

/// An ssh that does not know an option refuses to start, so the two newest
/// are named here first. Where they are known this does not switch them off.
const IGNORE_UNKNOWN: &str = "IgnoreUnknown=KnownHostsCommand,NoHostAuthenticationForProxyCommand";

const OPTIONS: &[&str] = &[
    "GlobalKnownHostsFile=none",
    "StrictHostKeyChecking=yes",
    "UpdateHostKeys=no",
    "IdentityFile=none",
    "BatchMode=yes",
    // Each of these is a way to accept a key we did not pin.
    "KnownHostsCommand=none",
    "VerifyHostKeyDNS=no",
    "NoHostAuthenticationForLocalhost=no",
    "NoHostAuthenticationForProxyCommand=no",
    // A shared connection is reused without looking at the host key.
    "ControlMaster=no",
    "ControlPath=none",
    // `~.` at the start of a typed line would drop the connection.
    "EscapeChar=none",
];

/// Arguments placed before the caller's. Order is fixed: for `-o`, OpenSSH
/// keeps the first value it sees and command-line `-o` beats any `-F` file,
/// so a later caller `-o` or `-F` cannot change these.
///
/// `None` when the path cannot be written as an ssh `-o` value.
pub fn pinned_args(known_hosts: &Path) -> Option<Vec<String>> {
    let ours = format!("{KNOWN_HOSTS_OPTION}{}", ssh_quote(known_hosts)?);
    let mut args = Vec::new();
    for option in [IGNORE_UNKNOWN, &ours]
        .into_iter()
        .chain(OPTIONS.iter().copied())
    {
        args.extend(["-o".to_owned(), option.to_owned()]);
    }
    args.extend(["-F".to_owned(), "none".to_owned()]);
    Some(args)
}

/// Is `program` an `ssh` in one of the system's own directories?
#[cfg(unix)]
pub fn is_system_ssh(program: &Path) -> bool {
    SSH_DIRS.iter().any(|d| program == Path::new(d).join("ssh"))
}

/// The argv in `command` (a [`GIT_SSH_COMMAND_ENV`] value) when it is a
/// [system ssh](is_system_ssh) and exactly [`pinned_args`] for a `known_hosts`
/// of an agent under `mur_home`. `None` for anything
/// before, between or after them: for `-o` the first value wins, so finding
/// the pins somewhere in the line would prove nothing.
///
/// Unix only, like `mur pty`, its one caller.
#[cfg(unix)]
pub fn verify(command: &str, mur_home: &Path) -> Option<Vec<String>> {
    let argv = shell_words::split(command).ok()?;
    let (program, args) = argv.split_first()?;
    let known_hosts = args
        .iter()
        .find_map(|a| a.strip_prefix(KNOWN_HOSTS_OPTION))?
        .strip_prefix('"')?
        .strip_suffix('"')?;
    let known_hosts = Path::new(known_hosts);
    let ours = is_system_ssh(Path::new(program))
        && is_an_agents(known_hosts, mur_home)
        && pinned_args(known_hosts).is_some_and(|pins| pins == args);
    ours.then_some(argv)
}

/// Is `path` the pinned `known_hosts` of some agent under `mur_home`?
#[cfg(unix)]
fn is_an_agents(path: &Path, mur_home: &Path) -> bool {
    let agents = mur_home.join(crate::paths::AGENTS);
    path.strip_prefix(&agents)
        .ok()
        .and_then(|rest| rest.components().next())
        .is_some_and(|c| {
            matches!(c, std::path::Component::Normal(name)
                if path == crate::agent::known_hosts_path(&agents.join(name)))
        })
}

/// A path as one ssh `-o` value. ssh splits `-o` values itself and lists of
/// files are space-separated, so the path is wrapped in `"`. Measured: a bare
/// `'` gives `invalid quotes`; inside `"` a space or `'` is kept. A `"` in the
/// path is rejected however it is quoted, so that path yields `None`.
fn ssh_quote(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    (!s.contains('"')).then(|| format!("\"{s}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn line(program: &str, args: &[String]) -> String {
        let words: Vec<&str> = std::iter::once(program)
            .chain(args.iter().map(String::as_str))
            .collect();
        shell_words::join(words)
    }

    #[cfg(unix)]
    const HOME: &str = "/a b/it's";

    fn pins() -> Vec<String> {
        pinned_args(Path::new("/a b/it's/agents/x/ssh/known_hosts")).unwrap()
    }

    #[test]
    fn options_an_older_ssh_lacks_are_ignorable_before_they_are_used() {
        assert_eq!(
            pins(),
            [
                "-o",
                "IgnoreUnknown=KnownHostsCommand,NoHostAuthenticationForProxyCommand",
                "-o",
                "UserKnownHostsFile=\"/a b/it's/agents/x/ssh/known_hosts\"",
                "-o",
                "GlobalKnownHostsFile=none",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "UpdateHostKeys=no",
                "-o",
                "IdentityFile=none",
                "-o",
                "BatchMode=yes",
                "-o",
                "KnownHostsCommand=none",
                "-o",
                "VerifyHostKeyDNS=no",
                "-o",
                "NoHostAuthenticationForLocalhost=no",
                "-o",
                "NoHostAuthenticationForProxyCommand=no",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-o",
                "EscapeChar=none",
                "-F",
                "none",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn our_own_line_is_accepted_whatever_the_paths() {
        for program in ["/usr/bin/ssh", "/opt/homebrew/bin/ssh"] {
            let argv = verify(&line(program, &pins()), HOME.as_ref()).unwrap();
            assert_eq!((argv[0].as_str(), &argv[1..]), (program, &pins()[..]));
        }
    }

    #[cfg(unix)]
    #[test]
    fn anything_but_exactly_our_line_is_refused() {
        let with = |f: &dyn Fn(&mut Vec<String>)| {
            let mut a = pins();
            f(&mut a);
            line("/usr/bin/ssh", &a)
        };
        let loose = || ["-o".to_owned(), "StrictHostKeyChecking=no".to_owned()];
        for bad in [
            String::new(),
            "ssh".to_owned(),
            "/usr/bin/ssh".to_owned(),
            line("ssh", &pins()),
            line("./ssh", &pins()),
            line("/usr/bin/sshx", &pins()),
            line("/tmp/x/ssh", &pins()),
            line("/usr/bin/../../tmp/ssh", &pins()),
            with(&|a| a[3] = "UserKnownHostsFile=\"/tmp/kh\"".into()),
            with(&|a| a[3] = "UserKnownHostsFile=\"/tmp/agents/x/ssh/known_hosts\"".into()),
            with(&|a| a[3] = "UserKnownHostsFile=\"/a b/it's/agents/../ssh/known_hosts\"".into()),
            with(&|a| a[3] = "UserKnownHostsFile=\"/a b/it's/agents/x/y/ssh/known_hosts\"".into()),
            format!("env {}", line("/usr/bin/ssh", &pins())),
            with(&|a| drop(a.splice(0..0, loose()))),
            with(&|a| drop(a.splice(4..4, loose()))),
            with(&|a| a.push("-v".into())),
            with(&|a| drop(a.drain(4..6))),
            with(&|a| a[3] = "UserKnownHostsFile=\"/a\" \"/b\"".into()),
            with(&|a| a[3] = "UserKnownHostsFile=\"rel/known_hosts\"".into()),
            with(&|a| a[3] = "UserKnownHostsFile=/unquoted".into()),
            "/usr/bin/ssh 'unclosed".to_owned(),
        ] {
            assert_eq!(verify(&bad, HOME.as_ref()), None, "{bad}");
        }
    }

    #[test]
    fn a_double_quote_in_the_path_has_no_pins() {
        assert_eq!(pinned_args(Path::new("/a\"b/kh")), None);
    }
}
