//! Does an `awk` command line only read?
//!
//! The program is the first operand. It runs a command through `system` or a
//! single `|` (`print | "cmd"`, `"cmd" | getline`, gawk's `|&`), and writes a
//! file through `>`. A `|` inside a string is text (`print $1" | "$2`). One
//! inside a regex asks: telling `/a|b/` from a division followed by a pipe
//! needs an awk parser.

use super::live::UNKNOWN;

/// Checked on the whole command, file names included.
const WRITE_MARKERS: &[&str] = &["system(", ">", "close(", "|&", "ENVIRON["];

/// Names that run a command (`system ("x")` needs no `(` beside it), open
/// what the program computes, or reach either by another name. `@` is gawk's
/// `@load`, `@include` and indirect call.
const PROGRAM_MARKERS: &[&str] = &[
    "system", "getline", "ENVIRON", "ARGV", "SYMTAB", "FUNCTAB", "@",
];

/// gawk opens `/inet/tcp/0/host/80` as a socket.
const GAWK_SOCKET: &str = "/inet";

/// The field separator and a variable: data for the program. Every other flag
/// asks: `-f` runs a program from a file nobody showed, gawk's `-i inplace`
/// rewrites its input, `-l` loads a library, `-o` and `-d` write a file.
const VALUE_FLAGS: &[&str] = &["-F", "-v"];

/// The decision for the words after `awk`.
pub(super) fn only_reads(args: &[&str]) -> bool {
    let has = |m: &str| args.iter().any(|w| w.contains(m));
    if WRITE_MARKERS.iter().any(|m| has(m)) || has(GAWK_SOCKET) {
        return false;
    }
    let mut words = args.iter().copied();
    while let Some(word) = words.next() {
        if VALUE_FLAGS.contains(&word) {
            words.next();
        } else if !word.starts_with('-') {
            return program_only_reads(word);
        } else if !VALUE_FLAGS.iter().any(|f| word.starts_with(f)) {
            return false;
        }
    }
    false
}

fn program_only_reads(program: &str) -> bool {
    let code = without_strings(program).unwrap_or_else(|| program.to_string());
    // `||` is "or"; any other bar may be a pipe.
    !code.replace("||", "").contains('|')
        && !program.contains(UNKNOWN)
        && !PROGRAM_MARKERS.iter().any(|m| program.contains(m))
}

/// `program` with its strings emptied, or `None` when a `"` may be something
/// else: part of a regex, escaped, in a comment, or never closed.
fn without_strings(program: &str) -> Option<String> {
    let pieces: Vec<&str> = program.split('"').collect();
    let clear = !program.contains(['/', '\\', '#']) && pieces.len() % 2 == 1;
    clear.then(|| {
        pieces
            .into_iter()
            .step_by(2)
            .collect::<Vec<_>>()
            .join("\"\"")
    })
}

#[cfg(test)]
mod tests;
