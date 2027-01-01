//! The commands inside brackets: `( … )`, `$( … )`, `<( … )` and backticks.

use super::{open_heredoc, skip_heredoc_bodies, syntax_len, words_of};

struct Frame {
    /// What ends it; `None` for the command line itself.
    close: Option<char>,
    /// Arithmetic or the words of an array: nothing in it is a command.
    is_data: bool,
    /// The outer bracket of a `((`.
    is_arithmetic: bool,
    text: String,
    quote: Option<char>,
    piped: bool,
    /// Behind a `;;` or an `in`: the next `)` ends the pattern of a branch.
    in_case: bool,
}

impl Frame {
    fn new(close: Option<char>, is_data: bool, piped: bool) -> Self {
        Self {
            close,
            is_data,
            is_arithmetic: false,
            text: String::new(),
            quote: None,
            piped,
            in_case: false,
        }
    }

    /// Ends the command being read. The line itself is left to
    /// [`super::segments`].
    fn end_command(&mut self, out: &mut Vec<(String, bool)>) {
        let text = std::mem::take(&mut self.text);
        self.in_case = false;
        if self.close.is_some() && !self.is_data {
            out.push((text, self.piped));
        }
    }

    /// Ends the line being read. A pattern may stand on the next one.
    fn end_line(&mut self, out: &mut Vec<(String, bool)>) {
        let in_case = if self.text.trim().is_empty() {
            self.in_case
        } else {
            self.opens_case()
        };
        self.end_command(out);
        self.piped = false;
        self.in_case = in_case;
    }

    /// Is the command being read a `case x in`, with no more than a pattern
    /// behind it?
    fn opens_case(&self) -> bool {
        let words = words_of(&self.text);
        words.iter().position(|w| *w == "case").is_some_and(|at| {
            syntax_len(&words[..at]) == at
                && words[at..].contains(&"in")
                && !words[at..].contains(&"esac")
        })
    }

    /// Does a `)` here end the pattern of a `case` branch, not the bracket?
    fn ends_pattern(&self) -> bool {
        (self.in_case && self.text.split_whitespace().next() != Some("esac")) || self.opens_case()
    }

    /// Is a `((` here a command? In `[[ x =~ ((a)|b) ]]` it is a pattern.
    fn at_command(&self) -> bool {
        self.at_word_start() && self.text.rfind("[[") <= self.text.rfind("]]")
    }

    /// Is this a `((` that did not end in `))`? Then it was a subshell in a
    /// subshell, and its commands were taken for numbers.
    fn was_misread(&self) -> bool {
        self.is_arithmetic && self.text != "()"
    }

    /// May a word start here?
    fn at_word_start(&self) -> bool {
        self.text
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || c == '(')
    }
}

/// Each command of `cmd` that stands in brackets, and whether it reads a pipe.
/// Brackets inside it are left out of its text and have entries of their own,
/// so the text is read once however deep they go. `None` when a `((` cannot be
/// told from a subshell.
pub(super) fn commands(cmd: &str) -> Option<Vec<(String, bool)>> {
    let mut out = Vec::new();
    let mut stack = Vec::new();
    let mut top = Frame::new(None, false, false);
    let mut backticks = 0_usize;
    let mut heredocs = Vec::new();
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        let quoted = top.quote.is_some();
        match c {
            '\'' if top.quote == Some('\'') => {
                top.quote = None;
                top.text.push(c);
            }
            _ if top.quote == Some('\'') => top.text.push(c),
            '\\' => {
                top.text.push(c);
                top.text.extend(chars.next());
            }
            '"' => {
                top.quote = if quoted { None } else { Some('"') };
                top.text.push(c);
            }
            '\'' if !quoted => {
                top.quote = Some('\'');
                top.text.push(c);
            }
            '<' if !top.is_data && chars.peek() == Some(&'<') => {
                chars.next();
                top.text.push_str("<<");
                open_heredoc(&mut chars, &mut top.text, &mut heredocs);
            }
            '`' if backticks > 0 => {
                backticks -= 1;
                // It also ends the brackets left open inside it.
                loop {
                    let is_open = top.close != Some('`');
                    if top.was_misread() {
                        return None;
                    }
                    top.end_command(&mut out);
                    top = stack.pop().unwrap_or(top);
                    if !is_open {
                        break;
                    }
                }
            }
            '`' => {
                backticks += 1;
                top.text.push('`');
                let inner = Frame::new(Some('`'), false, top.piped);
                stack.push(std::mem::replace(&mut top, inner));
            }
            '(' if !quoted || top.text.ends_with('$') => {
                let is_substitution = top.text.ends_with('$');
                // `<((` is a subshell in a process substitution.
                let is_double = chars.peek() == Some(&'(') && !top.text.ends_with(['<', '>']);
                let is_arithmetic =
                    is_double && (is_substitution || (!top.is_data && top.at_command()));
                let is_data =
                    is_double || (!is_substitution && (top.is_data || top.text.ends_with('=')));
                top.text.push('(');
                let mut inner = Frame::new(Some(')'), is_data, top.piped);
                inner.is_arithmetic = is_arithmetic;
                stack.push(std::mem::replace(&mut top, inner));
            }
            // A comment is text: `# don't`, `# see (x`.
            '#' if !quoted && !top.is_data && top.at_word_start() => {
                while chars
                    .next_if(|n| *n != '\n' && (*n != '`' || backticks == 0))
                    .is_some()
                {}
            }
            ')' if !quoted && top.close == Some(')') && top.ends_pattern() => {
                // What follows is the command of the branch.
                top.text.clear();
                top.in_case = false;
            }
            ')' if !quoted && top.close == Some(')') => {
                if top.was_misread() {
                    return None;
                }
                top.end_command(&mut out);
                top = stack.pop().unwrap_or(top);
                top.text.push(')');
            }
            '\n' if !heredocs.is_empty() => {
                skip_heredoc_bodies(&mut chars, &mut heredocs);
                if !quoted {
                    top.end_line(&mut out);
                }
            }
            '\n' if !quoted => top.end_line(&mut out),
            ';' | '&' | '|' if !quoted => {
                let mut operator = String::from(c);
                while let Some(next) = chars.next_if(|n| matches!(n, ';' | '&' | '|')) {
                    operator.push(next);
                }
                top.end_command(&mut out);
                top.piped = matches!(operator.as_str(), "|" | "|&");
                top.in_case = operator.starts_with(";;") || operator == ";&";
            }
            _ => top.text.push(c),
        }
    }
    if top.was_misread() || stack.iter().any(Frame::was_misread) {
        return None;
    }
    // A bracket left open may be closed where nobody looked.
    top.end_command(&mut out);
    for mut frame in stack {
        frame.end_command(&mut out);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::super::is_opaque_shell;
    use super::commands;

    #[test]
    fn a_hidden_command_in_brackets_is_seen() {
        for cmd in [
            "($X)",
            "( $X )",
            "x=$($X)",
            r#"echo "$($X)""#,
            r#"echo "a $(b; eval "$X") c""#,
            "echo `$X`",
            "echo \"`eval $X`\"",
            "cat <($X)",
            "cat <(echo `$X`)",
            "cat <(($X))",
            "x=$(cat <($X))",
            r#"(echo "$X" | sh)"#,
            "cat f | (sh)",
            r#"x=$(sh -c "$X")"#,
            "A=($($X))",
            "echo $(( $($X) + 1 ))",
            r#"f(){ eval "$X"; }; f"#,
            r#"x=$(for i in 1; do eval "$X"; done)"#,
            "cat <<EOF >f\n(\nEOF\n($X)",
            "(case a in a)$X ;; esac)",
            "( case a in b) : ;; a) $X ;; esac )",
            r#"f() ( case "a b" in "a b") eval "$X" ;; esac ); f"#,
            r#"( g() { case "a b" in "a b") eval "$X" ;; esac; }; g )"#,
            r#"( time -p case "a b" in "a b") eval "$X" ;; esac )"#,
            r#"( if (true) then case "a b" in "a b") $X ;; esac; fi )"#,
            r#"( case "c d" in "c d") case "a b" in "a b") $X ;; esac ;; esac )"#,
            "echo \"$(case $a in\n b) ls ;;\n\n # it's\n \"a b\") $X ;;\nesac)\"",
            // Not arithmetic: the brackets do not close together.
            r#"((case "a b" in "a b") $X ;; esac) )"#,
            r#"echo "$(($X) )""#,
            "# it's (\n($X)",
            "(ls # it's )\n$X)",
        ] {
            assert!(is_opaque_shell(cmd), "should be opaque: {cmd}");
        }
    }

    #[test]
    fn brackets_around_what_can_be_read_change_nothing() {
        for cmd in [
            "(cd /r && ls)",
            r#"n=$(echo "$out" | wc -l)"#,
            "A=($X $Y)",
            "A+=($X)",
            "echo $(( $X + 1 ))",
            "echo $((X * (Y + 1)))",
            "(((X + 1) * 2)); echo $(( $((X)) + ((Y)) ))",
            "for ((i=0;i<$X;i++)); do echo $i; done",
            r#"[[ $X =~ ((a)|b) ]] && ls"#,
            "x=$(case $a in\n a) ls ;;\n $X) ls ;;\nesac); echo $x",
            "# see `a`) and (`mur x`\nls",
            "# it's\necho \"$(ls '$X')\" # the script's (`$X`)",
            "x=$(case $a in a) ls ;; esac); echo $X",
            "echo '($X)' '`$X`' '$($X)'",
            r#"echo "($X)""#,
            r"echo \($X\)",
            "B=./run.sh; v=$($B --version)",
            "for b in ls pwd; do echo \"$($b)\"; done",
            "x=$(cat <<'EOF'\n($X) `$X`\nEOF\n)",
        ] {
            assert!(!is_opaque_shell(cmd), "should be visible: {cmd}");
        }
    }

    #[test]
    fn hostile_nesting_stays_small() {
        const DEPTH: usize = 50_000;
        for unit in [
            "(",
            "$(",
            "`",
            "\"$(",
            "((",
            "`(",
            "a=(",
            "(a|",
            "(case a in ",
            "(#",
            ")",
        ] {
            let cmd = unit.repeat(DEPTH);
            let read = commands(&cmd).unwrap_or_default();
            let read: usize = read.iter().map(|(text, _)| text.len()).sum();
            assert!(read <= cmd.len() * 2, "{unit}: {read}");
        }
    }
}
