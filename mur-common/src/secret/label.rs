//! Forms of a secret reference that are safe to put in front of a user, a log,
//! or a model.

use super::SecretRef;

/// Shown in place of text that may be the secret itself.
const HIDDEN: &str = "(hidden: it may be the key itself)";
/// Longest name without an underscore that is still taken for a variable.
/// AWS access key ids are 20 characters of the same alphabet.
const MAX_PLAIN_ENV_NAME: usize = 16;

/// `name` if it reads as the name of an environment variable, else a
/// placeholder. A key is easily pasted where the name of its variable belongs,
/// and most keys have a lower-case letter or a dash, which such names do not.
pub fn env_name_label(name: &str) -> &str {
    let is_name = name.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && (name.contains('_') || name.len() <= MAX_PLAIN_ENV_NAME);
    if is_name { name } else { HIDDEN }
}

impl SecretRef {
    /// This reference without anything that may be a secret.
    ///
    /// [`Display`](std::fmt::Display) prints the reference verbatim, which is
    /// right where the reader is the operator looking at their own config. It
    /// is wrong elsewhere: a `cmd:` line is exactly where an inline credential
    /// lives (`cmd:vault read --token=...`), and a key can be pasted after any
    /// prefix (`env:sk-...`).
    ///
    /// Redaction by pattern does not cover this: `redact_secrets` matches known
    /// key shapes only. So what does not have the shape of a name or a rooted
    /// path is dropped, and the patterns are a net under that.
    pub fn label(&self) -> String {
        let label = match self {
            SecretRef::Cmd(c) => {
                let mut words = c.split_whitespace();
                let program = words.next().unwrap_or("");
                if words.next().is_some() {
                    format!("cmd:{program} (arguments hidden)")
                } else {
                    format!("cmd:{program}")
                }
            }
            SecretRef::Env(name) => format!("env:{}", env_name_label(name)),
            SecretRef::File(p) => {
                let path = p.to_string_lossy();
                if p.is_absolute() || path.starts_with(['/', '~', '$']) {
                    format!("file:{path}")
                } else {
                    format!("file:{HIDDEN}")
                }
            }
            SecretRef::Keychain { .. } => self.to_string(),
        };
        crate::redact::redact_secrets(&label).into_owned()
    }
}
