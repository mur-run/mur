//! Is a `gh api …` call a plain GET?
//!
//! `gh` reads its flags with pflag, where one word can carry several:
//! `-iXDELETE` is `-i -X DELETE`. So each word is read here the way pflag
//! reads it, and only flags on the lists below pass. Everything else asks:
//! `-X`/`--method` names a method, `-f`/`-F`/`--field`/`--raw-field` switch
//! the default to POST, `--input` sends a body, and a flag `gh` adds later is
//! one nobody has audited.

use crate::hitl::dest::UNKNOWN;

/// Flags without a value. They change what is printed, not what is sent.
const SWITCHES: &[&str] = &[
    "--allow-escape-sequences",
    "--include",
    "--paginate",
    "--silent",
    "--slurp",
    "--verbose",
];
const SHORT_SWITCHES: &[char] = &['i'];

/// Flags with a value that shapes the answer or picks the host.
const VALUED: &[&str] = &[
    "--cache",
    "--hostname",
    "--jq",
    "--preview",
    "--template",
    HEADER,
];
const SHORT_VALUED: &[char] = &['p', 'q', 't', SHORT_HEADER];

const HEADER: &str = "--header";
const SHORT_HEADER: char = 'H';

/// Header names that only describe the answer. Others ask, because a server
/// may take the method from one (`X-HTTP-Method-Override: DELETE`).
const READ_HEADERS: &[&str] = &["accept", "x-github-api-version"];

/// A GraphQL mutation is one query string away from a query.
const GRAPHQL: &str = "graphql";

/// The decision for the words after `gh api`.
pub(super) fn is_get<'a>(mut args: impl Iterator<Item = &'a str>) -> bool {
    let mut endpoint = None;
    while let Some(arg) = args.next() {
        if let Some(long) = arg.strip_prefix("--") {
            // A bare `--` ends the flags; no read needs it.
            if long.is_empty() || !long_flag_reads(arg, &mut args) {
                return false;
            }
        } else if let Some(cluster) = arg.strip_prefix('-') {
            if !cluster_reads(cluster, &mut args) {
                return false;
            }
        } else if endpoint.replace(arg).is_some() {
            return false; // `gh api` takes exactly one endpoint
        }
    }
    endpoint.is_some_and(|e| !e.is_empty() && !may_be(e, GRAPHQL))
}

/// Is `arg` the word `name`, or may its unknown end make it that?
fn may_be(arg: &str, name: &str) -> bool {
    match arg.strip_suffix(UNKNOWN) {
        Some(known) => name.starts_with(known),
        None => arg == name,
    }
}

/// `--name`, `--name=value` or `--name value`. pflag takes no abbreviation.
fn long_flag_reads<'a>(arg: &'a str, args: &mut impl Iterator<Item = &'a str>) -> bool {
    let (name, attached) = match arg.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (arg, None),
    };
    // `--paginate=false` too: no value of a switch changes what is sent.
    if SWITCHES.contains(&name) {
        return true;
    }
    VALUED.contains(&name)
        && attached
            .or_else(|| args.next())
            .is_some_and(|v| name != HEADER || header_reads(v))
}

/// The letters after one `-`: switches until a flag that takes a value, which
/// gets the rest of the word (`-q.a`, `-q=.a`) or else the next one.
fn cluster_reads<'a>(cluster: &'a str, args: &mut impl Iterator<Item = &'a str>) -> bool {
    let rest = cluster.trim_start_matches(SHORT_SWITCHES);
    let mut letters = rest.chars();
    let Some(flag) = letters.next() else {
        return !cluster.is_empty(); // `-i`; a lone `-` is no flag
    };
    let attached = letters.as_str();
    let value = if attached.is_empty() {
        args.next()
    } else {
        Some(attached.strip_prefix('=').unwrap_or(attached))
    };
    SHORT_VALUED.contains(&flag) && value.is_some_and(|v| flag != SHORT_HEADER || header_reads(v))
}

fn header_reads(header: &str) -> bool {
    let name = header.split(':').next().unwrap_or(header).trim();
    READ_HEADERS.iter().any(|h| name.eq_ignore_ascii_case(h))
}

#[cfg(test)]
mod tests;
