//! Questions on a terminal that only the user may answer: whether to trust a
//! host, and passwords.

/// OpenSSH's questions about a host key, without white space. It has no
/// message catalogs, so the wording does not follow the locale.
const HOST_KEY: &[&str] = &[
    "Areyousureyouwanttocontinueconnecting(yes/no",
    "Pleasetype'yes'or'no':",
    "Pleasetype'yes','no'orthefingerprint:",
    "Acceptupdatedhostkeys?(yes/no):",
];

/// Longer than every entry of [`HOST_KEY`].
const LONGEST_HOST_KEY: usize = 64;

/// Parts of a line that asks for a secret, in lower case, without white space.
const SECRET: &[&str] = &[
    "password",
    "passphrase",
    "passcode",
    "verificationcode",
    "one-time",
    "otp",
    "mfa",
    "密碼",
    "密码",
    "パスワード",
];
/// The same, but only as whole words.
const SECRET_WORDS: &[&str] = &["pin", "token"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question {
    HostKey,
    Secret,
}

impl Question {
    /// What an agent that tried to answer is told.
    pub fn refusal(self) -> &'static str {
        match self {
            Question::HostKey => {
                "ssh is asking whether to trust a host. Only the user can answer that. \
                 Stop and tell the user, or request the host with ssh_request, which pins \
                 its key. C-c cancels the program that is running; `mur pty stop` closes \
                 the terminal."
            }
            Question::Secret => {
                "the terminal is asking for a password or code. Only the user can type \
                 that. Stop and tell the user what is asking. C-c cancels the program that \
                 is running; `mur pty stop` closes the terminal."
            }
        }
    }
}

/// Finds a host-key question in the output as it arrives, and remembers it:
/// later output can move the cursor away while ssh still waits.
#[derive(Default)]
pub struct HostKeyWatch {
    recent: String,
    seen: bool,
}

impl HostKeyWatch {
    /// Take in one printed character.
    pub fn print(&mut self, c: char) {
        if self.seen || c.is_whitespace() {
            return;
        }
        self.recent.push(c);
        self.seen = HOST_KEY.iter().any(|q| self.recent.ends_with(q));
        if self.recent.len() > 2 * LONGEST_HOST_KEY {
            // ASCII questions, so anything cut inside a wider character
            // could not have been part of one.
            let mut cut = self.recent.len() - LONGEST_HOST_KEY;
            while !self.recent.is_char_boundary(cut) {
                cut += 1;
            }
            self.recent.drain(..cut);
        }
    }

    pub fn seen(&self) -> bool {
        self.seen
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// What the cursor's line asks, given its text before and after the cursor.
pub fn on_line(before: &str, after: &str) -> Option<Question> {
    let squeeze = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
    let (head, tail) = (squeeze(before), squeeze(after));
    let line = format!("{head}{tail}");
    if HOST_KEY.iter().any(|q| line.contains(q)) {
        return Some(Question::HostKey);
    }
    if !head.ends_with([':', '：', '?']) {
        return None;
    }
    let lower = line.to_lowercase();
    let spaced = format!("{before}{after}").to_lowercase();
    let has_word = || {
        spaced
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| SECRET_WORDS.contains(&w))
    };
    (SECRET.iter().any(|w| lower.contains(w)) || has_word()).then_some(Question::Secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASK: &str = "Are you sure you want to continue connecting (yes/no/[fingerprint])? ";
    const ALL: &[&str] = &[
        ASK,
        "Are you sure you want to continue connecting (yes/no)? ",
        "Please type 'yes' or 'no': ",
        "Please type 'yes', 'no' or the fingerprint: ",
        "Accept updated hostkeys? (yes/no): ",
    ];

    fn watch(text: &str) -> HostKeyWatch {
        let mut w = HostKeyWatch::default();
        text.chars().for_each(|c| w.print(c));
        w
    }

    #[test]
    fn every_host_key_question_is_found_in_the_output_and_on_the_line() {
        for q in ALL {
            assert!(watch(q).seen(), "{q}");
            assert_eq!(on_line(q, ""), Some(Question::HostKey), "{q}");
            assert_eq!(on_line(&format!("{q}ye"), ""), Some(Question::HostKey));
        }
    }

    /// The questions here are OpenSSH's own words, not a guess at them.
    #[test]
    fn the_installed_ssh_asks_with_these_words() {
        let Ok(binary) = std::fs::read("/usr/bin/ssh") else {
            eprintln!("skip: no /usr/bin/ssh");
            return;
        };
        for q in [
            "Are you sure you want to continue connecting (yes/no",
            "Please type 'yes' or 'no': ",
            "Please type 'yes', 'no' or the fingerprint: ",
            "Accept updated hostkeys? (yes/no): ",
        ] {
            assert!(watch(q).seen(), "{q}");
            assert!(
                binary.windows(q.len()).any(|w| w == q.as_bytes()),
                "ssh does not say {q:?}"
            );
        }
    }

    #[test]
    fn enough_output_is_kept_for_the_longest_question() {
        assert!(
            HOST_KEY
                .iter()
                .all(|q| q.is_ascii() && q.len() < LONGEST_HOST_KEY)
        );
        for wide in ["", "界"] {
            for n in 0..200 {
                assert!(
                    watch(&format!("{wide}{}{ASK}", "x".repeat(n))).seen(),
                    "{n}"
                );
            }
        }
    }

    #[test]
    fn a_question_in_the_output_is_remembered_until_cleared() {
        let mut w = watch(&"x".repeat(10_000));
        assert!(!w.seen());
        ASK.chars().for_each(|c| w.print(c));
        (0..10_000).for_each(|_| w.print('y'));
        assert!(w.seen());
        w.clear();
        assert!(!w.seen());
        // The part before the `C-c` does not count towards a later match.
        let (a, b) = ASK.split_at(20);
        let mut w = watch(a);
        w.clear();
        b.chars().for_each(|c| w.print(c));
        assert!(!w.seen());
    }

    #[test]
    fn a_line_that_asks_for_a_secret_is_recognised() {
        for q in [
            "[sudo] password for x: ",
            "Password:",
            "deploy@prod's password: ",
            "Enter passphrase for key '/k': ",
            "Enter  passphrase\u{a0}for key :",
            "Verification code: ",
            "Verificationcode: ",
            "One-time password (OATH) for `x': ",
            "TOTP: ",
            "Enter MFA code: ",
            "Enter PIN for 'token': ",
            "API token? ",
            "密碼：",
            "x 的密码: ",
            "パスワード:",
            "Reset the password? [y/N]:",
        ] {
            assert_eq!(on_line(q, ""), Some(Question::Secret), "{q}");
        }
    }

    #[test]
    fn a_line_about_secrets_that_does_not_ask_is_not() {
        for q in [
            "Password changed.",
            "mysql> ",
            ":",
            "$ cat password.txt",
            "pinging host: ",
            "tokens used: ",
            "Overwrite file? ",
            "",
        ] {
            assert_eq!(on_line(q, ""), None, "{q}");
        }
        // The cursor is not at the question.
        assert_eq!(on_line("$ ", "password:"), None);
    }
}
