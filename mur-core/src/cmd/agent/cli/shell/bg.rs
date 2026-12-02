//! Recognises a murmur `!cmd &` line: a trailing, unquoted, unescaped single
//! `&` asks for the command to run as a background job.

/// Returns `cmd` without its trailing `&` (trimmed) when that `&` makes it a
/// background command, otherwise `None`.
///
/// `&&`, `>&`, `|&` and a quoted or backslash-escaped `&` never count, and a
/// bare `&` with nothing before it is not a command.
pub fn strip_background(cmd: &str) -> Option<&str> {
    let trimmed = cmd.trim_end();
    let amp = trimmed.len().checked_sub(1)?;
    if !trimmed.ends_with('&') {
        return None;
    }
    let prefix = &trimmed[..amp];

    // Walk everything before the `&` to learn the quoting state it lands in.
    let (mut in_single, mut in_double, mut escaped) = (false, false, false);
    for c in prefix.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            _ => {}
        }
    }
    if in_single || in_double || escaped {
        return None;
    }
    if matches!(prefix.chars().next_back(), Some('&' | '>' | '|')) {
        return None;
    }
    let prefix = prefix.trim_end();
    (!prefix.trim_start().is_empty()).then_some(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_trailing_unquoted_single_ampersand_backgrounds() {
        assert_eq!(strip_background("cargo test &"), Some("cargo test"));
        assert_eq!(strip_background("sleep 5&"), Some("sleep 5"));
        assert_eq!(strip_background("a && b &"), Some("a && b"));
        for fg in [
            "a && b",
            "a &> f",
            "echo 'a &'",
            "echo \"a &\"",
            "a &&",
            "echo a\\&",
            "&",
            "  &  ",
            "a & b",
            "a | b",
        ] {
            assert_eq!(strip_background(fg), None, "{fg}");
        }
    }

    #[test]
    fn redirections_and_pipes_before_the_ampersand_stay_foreground() {
        for fg in ["a >&", "a |&", "a 2>&"] {
            assert_eq!(strip_background(fg), None, "{fg}");
        }
    }

    #[test]
    fn closed_quotes_and_escapes_earlier_do_not_block_backgrounding() {
        assert_eq!(strip_background("echo 'x' \"y\" &"), Some("echo 'x' \"y\""));
        assert_eq!(strip_background("echo a\\\\ &"), Some("echo a\\\\"));
        assert_eq!(strip_background("echo \"it's\" &"), Some("echo \"it's\""));
    }
}
