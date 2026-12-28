//! The ssh command line an agent's connections are pinned to.
//!
//! The runtime hands it to bash children as `GIT_SSH_COMMAND`, and
//! `mur pty start -- ssh …` runs it. Both take the arguments from here, so
//! what the holder accepts is exactly what the runtime made.

use std::path::Path;

/// git runs this through `sh -c` in place of `ssh`.
pub const GIT_SSH_COMMAND_ENV: &str = "GIT_SSH_COMMAND";

/// Where an `ssh` may live to be run for an agent.
#[cfg(unix)]
const SSH_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/local/bin"];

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

/// Is `program` an `ssh` in one of the system's own directories, which only
/// root can replace? Homebrew's directories belong to the user, so an agent
/// with a grant there could put its own `ssh` in one.
#[cfg(unix)]
pub fn is_system_ssh(program: &Path) -> bool {
    SSH_DIRS
        .iter()
        .map(Path::new)
        .any(|d| program == d.join("ssh") && only_root_writes(d) && only_root_writes(program))
}

#[cfg(unix)]
fn only_root_writes(p: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    const GROUP_OR_OTHER_WRITE: u32 = 0o022;
    std::fs::metadata(p).is_ok_and(|m| m.uid() == 0 && m.mode() & GROUP_OR_OTHER_WRITE == 0)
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

/// Is `path` the pinned `known_hosts` of some agent under `mur_home`? Which
/// agent is not checked, because the holder does not know its own: every such
/// file holds only keys the user confirmed.
///
/// The home is compared resolved: the runtime and this process may spell it
/// differently (`/var` is `/private/var` on macOS). Below it, where the agent
/// may write, a link is refused: ssh would follow it to keys nobody confirmed.
#[cfg(unix)]
fn is_an_agents(path: &Path, mur_home: &Path) -> bool {
    let named = || {
        let agent_home = path.parent()?.parent()?;
        let agents = agent_home.parent()?;
        agent_home.file_name()?;
        (path == crate::agent::known_hosts_path(agent_home)
            && agents.file_name()? == crate::paths::AGENTS)
            .then(|| agents.parent())?
    };
    let resolved = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    // `known_hosts`, `ssh` and the agent's own directory.
    const AGENT_LEVELS: usize = 3;
    let linked = || path.ancestors().take(AGENT_LEVELS).any(Path::is_symlink);
    path.is_absolute()
        && named().is_some_and(|home| resolved(home) == resolved(mur_home))
        && !linked()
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
    fn our_own_line_is_accepted() {
        let program = "/usr/bin/ssh";
        let argv = verify(&line(program, &pins()), HOME.as_ref()).unwrap();
        assert_eq!((argv[0].as_str(), &argv[1..]), (program, &pins()[..]));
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

    #[cfg(unix)]
    #[test]
    fn a_home_spelled_another_way_is_the_same_home() {
        let tmp = tempfile::tempdir().unwrap();
        let (real, link) = (tmp.path().join("real"), tmp.path().join("link"));
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let known_hosts = crate::agent::known_hosts_path(&link.join("agents/x"));
        assert!(is_an_agents(&known_hosts, &real));
        assert!(!is_an_agents(&known_hosts, tmp.path()));
        assert!(!is_an_agents(
            "agents/x/ssh/known_hosts".as_ref(),
            "".as_ref()
        ));
    }

    /// ssh opens the path it is given and follows links, so a link anywhere the
    /// agent can write would swap the confirmed keys for its own.
    #[cfg(unix)]
    #[test]
    fn a_known_hosts_reached_through_a_link_is_refused() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let theirs = home.join("theirs/ssh");
        std::fs::create_dir_all(&theirs).unwrap();
        std::fs::write(theirs.join("known_hosts"), "").unwrap();
        let agent = |name: &str| home.join("agents").join(name);
        for name in ["real", "dir", "file"] {
            std::fs::create_dir_all(agent(name)).unwrap();
        }
        for name in ["real", "file"] {
            std::fs::create_dir(agent(name).join("ssh")).unwrap();
        }
        std::fs::write(agent("real").join("ssh/known_hosts"), "").unwrap();
        symlink(&theirs, agent("dir").join("ssh")).unwrap();
        symlink(
            theirs.join("known_hosts"),
            agent("file").join("ssh/known_hosts"),
        )
        .unwrap();
        symlink(home.join("theirs"), agent("whole")).unwrap();
        let accepted = |name: &str| {
            let pins = pinned_args(&crate::agent::known_hosts_path(&agent(name))).unwrap();
            verify(&line("/usr/bin/ssh", &pins), home).is_some()
        };
        assert!(accepted("real"));
        for name in ["dir", "file", "whole"] {
            assert!(!accepted(name), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_ssh_the_user_could_replace_is_not_a_system_one() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!only_root_writes(tmp.path()));
        assert!(!is_system_ssh("/opt/homebrew/bin/ssh".as_ref()));
    }

    #[test]
    fn a_double_quote_in_the_path_has_no_pins() {
        assert_eq!(pinned_args(Path::new("/a\"b/kh")), None);
    }
}
