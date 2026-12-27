//! Reads typed text the way a shell would, only far enough to tell whether it
//! is complete and whether the shell could turn it into another command.
//!
//! Neither check looks for tricks. Text is accepted when it is recognised, so
//! a spelling nobody thought of asks. Programs that read a script of their own
//! (`python3 -c`, `sh file`) are out of reach: their text is not the shell's.

/// Words that run the next word as a command.
const RUNS_NEXT: &[&str] = &[
    "builtin", "command", "do", "else", "env", "exec", "if", "nohup", "then", "time", "until",
    "while",
];

const TEST_OPEN: &str = "[[";
const TEST_CLOSE: &str = "]]";
/// First words of a shell block, and the word that ends it.
const BLOCKS: &[(&[&str], &str)] = &[
    (&["if"], "fi"),
    (&["for", "while", "until", "select", "repeat"], "done"),
    (&["case"], "esac"),
    (&[TEST_OPEN], TEST_CLOSE),
    (&["{"], "}"),
];

/// Line ends after which a shell waits for more. `()` awaits a function body.
const AWAITS_MORE: &[&str] = &["|", "&&", "|&", "<", ">", "<&", ">&", "()"];

/// What the shell replaces before it runs a line.
const REPLACED: &[char] = &['$', '*', '?', '[', '{', '`'];

/// Variables whose value the shell runs by itself, later.
const RUN_LATER: &[&str] = &["PROMPT", "PS0", "PS1", "PS2", "PS3", "PS4", "ENV"];

/// Commands that never run their arguments, whatever those turn out to be.
/// Before adding one, check that no flag of it starts a program.
/// `awk` can, but only by `system(` or `|`, which start a command here too.
const NEVER_RUNS_ARGS: &[&str] = &[
    "[", "[[", "awk", "basename", "cat", "cd", "chmod", "chown", "cp", "cut", "date", "df", "diff",
    "dirname", "done", "du", "echo", "egrep", "export", "false", "fgrep", "fi", "file", "for",
    "grep", "head", "kill", "ln", "ls", "mkdir", "mv", "printf", "ps", "pwd", "rm", "rmdir",
    "sleep", "stat", "tail", "test", "touch", "tr", "true", "uniq", "wc",
];

/// The simple commands of `text`, as words. Quotes are not read, so a quoted
/// `;` splits too.
fn commands(text: &str) -> impl Iterator<Item = Vec<&str>> {
    text.split([';', '|', '&', '\n', '\r', '(', ')', '`'])
        .map(|c| c.split_whitespace().collect())
}

/// A command the shell may work out from this text. When the shell replaces
/// anything in it, *every* command has to be one that never runs its
/// arguments: that holds for wrappers, pipes and quoted separators alike.
pub(super) fn hidden_command(text: &str) -> Option<String> {
    if !is_replaced(text) || is_sql_select(text) {
        return None;
    }
    if let Some(name) = RUN_LATER.iter().find(|n| text.contains(**n)) {
        return Some((*name).to_owned());
    }
    // `2>&1` does not start a command. zsh runs what follows `]]`.
    let text = text
        .replace(">&", ">")
        .replace("&>", ">")
        .replace(TEST_CLOSE, ";");
    let is_assignment = |w: &str| {
        w.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let comes_before = |w: &str| {
        RUNS_NEXT.contains(&w)
            || matches!(w, "{" | "}" | "!")
            || w.chars().all(|c| matches!(c, '\'' | '"'))
            || is_assignment(w)
    };
    commands(&text).find_map(|words| {
        words
            .into_iter()
            .find(|w| !comes_before(w))
            .filter(|w| !NEVER_RUNS_ARGS.contains(w))
            .map(str::to_owned)
    })
}

/// Does the shell replace any part of `text`? A bracket joined to what is
/// before it counts: `<(ls)`, and in zsh `=(ls)` and `/usr/bin/s(ud)o`.
fn is_replaced(text: &str) -> bool {
    text.split_whitespace()
        .filter(|w| !matches!(*w, "[" | TEST_OPEN | "{"))
        .any(|w| w.contains(REPLACED) || w.trim_start_matches('(').contains('('))
}

/// One SQL query, as in `SELECT count(*) FROM t;`. To a shell it is a command
/// named SELECT, and none of these characters can run another.
fn is_sql_select(text: &str) -> bool {
    let line = text.trim();
    let line = line.strip_suffix(';').unwrap_or(line);
    line.split_whitespace()
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("select"))
        && line
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " _.,*()=<>'\"-+%".contains(c))
        && !["<(", ">(", "=("].iter().any(|s| line.contains(s))
}

/// Does `text` leave the shell with nothing pending? Whether `#` starts a
/// comment depends on the shell, so both answers have to agree.
pub(super) fn finishes_its_line(text: &str) -> bool {
    text.strip_suffix('\n').is_some_and(|t| {
        !t.ends_with('\\')
            && [true, false].into_iter().all(|comments| {
                let (outside, open) = outside_quotes(text, comments);
                !open && !expects_more(&outside)
            })
    })
}

/// Does `text` open a block it does not end, or end in an operator that needs
/// another command? A block word out of place counts as well.
fn expects_more(text: &str) -> bool {
    // `f ( )` is `f()`.
    let packed: String = text.split_whitespace().collect();
    if AWAITS_MORE.iter().any(|a| packed.ends_with(a)) {
        return true;
    }
    // `if>f` is the word `if`, then a redirection.
    let text = text.replace('<', " <").replace('>', " >");
    let mut open: Vec<&str> = Vec::new();
    for words in commands(&text) {
        // The shell reads a function's body from the next line as well.
        if words.iter().find(|w| !RUNS_NEXT.contains(w)) == Some(&"function") {
            return true;
        }
        if let Some(end) = words
            .first()
            .and_then(|w| BLOCKS.iter().map(|(_, end)| *end).find(|end| end == w))
            && open.pop() != Some(end)
        {
            return true;
        }
        for w in &words {
            let block = BLOCKS.iter().find(|(starts, _)| starts.contains(w));
            if let Some((_, end)) = block {
                open.push(end);
            }
            // `if while …` opens two; the first ordinary word ends the search.
            if !RUNS_NEXT.contains(w) && !matches!(*w, "{" | "!") {
                break;
            }
        }
        // `]]` is the one end that is not a command of its own.
        if open.last() == Some(&TEST_CLOSE) && words.iter().skip(1).any(|w| *w == TEST_CLOSE) {
            open.pop();
        }
    }
    !open.is_empty()
}

/// `text` with quoted characters blanked and comments removed, and whether a
/// quote or bracket is still open after it, read as POSIX sh does.
fn outside_quotes(text: &str, comments: bool) -> (String, bool) {
    const BLANK: char = '_';
    let mut out = String::with_capacity(text.len());
    // The character that closes each thing still open.
    let mut open: Vec<char> = Vec::new();
    let mut word_start = true;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let quoted = open.iter().any(|o| matches!(o, '\'' | '"'));
        let top = open.last().copied();
        if top != Some('\'') && c == '\\' {
            chars.next();
            out.extend([BLANK, BLANK]);
            word_start = false;
            continue;
        }
        if comments && c == '#' && word_start && !matches!(top, Some('\'' | '"')) {
            while chars.next_if(|c| *c != '\n').is_some() {}
            continue;
        }
        match (top, c) {
            (Some(t), c) if t == c => drop(open.pop()),
            (Some('\''), _) => {}
            // Inside "…" only `$(`, `${` and a backtick open anything.
            (Some('"'), '$') => {
                if let Some(b) = chars.next_if(|b| matches!(b, '(' | '{')) {
                    open.push(if b == '(' { ')' } else { '}' });
                    out.push(BLANK);
                }
            }
            (Some('"'), '`') => open.push('`'),
            (Some('"'), _) => {}
            (_, '\'' | '"' | '`') => open.push(c),
            (_, '(') => open.push(')'),
            (_, '{') => open.push('}'),
            // `case` closes a pattern with a `)` nothing opened.
            _ => {}
        }
        out.push(if quoted { BLANK } else { c });
        word_start = c.is_whitespace() || ";|&()`".contains(c);
    }
    (out, !open.is_empty())
}
