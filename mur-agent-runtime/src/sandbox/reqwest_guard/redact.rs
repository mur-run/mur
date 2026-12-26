//! Wording for a failed request that leaves out what its URL can hold.

/// `e` with its URL cut down to the origin. reqwest prints the path and query,
/// and either can hold a key.
pub fn error_with_origin(e: &reqwest::Error) -> String {
    let text = e.to_string();
    match e.url() {
        Some(url) => text.replace(url.as_str(), &url.origin().ascii_serialization()),
        None => text,
    }
}

/// The origin of a configured URL, for a message that must say which server
/// it means. Userinfo, path and query are left out: any of them can hold a key.
pub fn url_origin(raw: &str) -> String {
    match reqwest::Url::parse(raw).map(|u| u.origin()) {
        Ok(origin) if origin.is_tuple() => origin.ascii_serialization(),
        Ok(_) => "(URL with an unsupported scheme)".into(),
        Err(_) => "(invalid URL)".into(),
    }
}

/// Longest error reply worth repeating in a message, in characters.
const ERROR_BODY_MAX: usize = 500;

/// How much of a reply is looked at, in bytes. Far more than is shown, so that
/// masking works on whole keys, yet a huge reply costs little.
pub(super) const ERROR_BODY_SCAN_MAX: usize = 64 * 1024;

/// How much of a secret must appear before it is masked. A proxy may cut a
/// long URL short, so a leading part counts; anything shorter than this would
/// also match ordinary words.
const MIN_SECRET_PART: usize = 8;

/// How many times text may be escaped, one escape inside another, and still
/// be recognised.
const MAX_ESCAPE_LAYERS: usize = 8;

/// Longest HTML entity looked for, such as `&#x10ffff;`.
const MAX_ENTITY_LEN: usize = 10;

const MASK: &str = "[redacted]";

/// The body of an error reply, safe to log. An error page often repeats the
/// URL it was asked for, so whatever `base_url` holds beyond its origin is
/// masked, and so is each of `secrets`. Masking comes before shortening: the
/// other way round, the cut could leave part of a key that no longer matches.
pub fn error_body(body: &str, base_url: &str, secrets: &[&str]) -> String {
    let scanned = &body[..body.floor_char_boundary(ERROR_BODY_SCAN_MAX)];
    let masked = mask(scanned, &secret_texts(base_url, secrets));
    match masked.char_indices().nth(ERROR_BODY_MAX) {
        Some((end, _)) => format!("{}…", &masked[..end]),
        None if scanned.len() < body.len() => format!("{masked}…"),
        None => masked,
    }
}

/// What to look for, unescaped.
fn secret_texts(base_url: &str, secrets: &[&str]) -> Vec<Vec<char>> {
    let plain = |s: &str| unescape(s).iter().map(|u| u.c).collect::<Vec<char>>();
    let mut texts: Vec<Vec<char>> = secrets.iter().map(|s| plain(s)).collect();
    if let Ok(url) = reqwest::Url::parse(base_url) {
        // A password is always a secret. The other parts may be ordinary
        // words such as `v1`, so short ones are left readable.
        texts.extend(url.password().map(plain));
        let query = url.query().unwrap_or_default().split('&');
        let values = query.map(|pair| pair.split_once('=').map_or(pair, |(_, value)| value));
        texts.extend(
            std::iter::once(url.username())
                .chain(url.path().split('/'))
                .chain(values)
                .map(plain)
                .filter(|p| p.len() >= MIN_SECRET_PART),
        );
    }
    texts.retain(|t| !t.is_empty());
    texts
}

/// One character of unescaped text, and the bytes it was written as.
#[derive(Clone, Copy)]
struct Unit {
    c: char,
    start: usize,
    end: usize,
}

/// `text` with its URL, JSON and HTML escapes undone. A server may repeat a
/// key in any of these, or in one inside another, so both sides are compared
/// in this form instead of listing every spelling.
fn unescape(text: &str) -> Vec<Unit> {
    let mut units: Vec<Unit> = text
        .char_indices()
        .map(|(start, c)| Unit {
            c,
            start,
            end: start + c.len_utf8(),
        })
        .collect();
    for _ in 0..MAX_ESCAPE_LAYERS {
        let mut out = Vec::with_capacity(units.len());
        let mut changed = false;
        let mut i = 0;
        while i < units.len() {
            let (c, len) = match escape_at(&units[i..]) {
                Some(found) => {
                    changed = true;
                    found
                }
                None => (units[i].c, 1),
            };
            out.push(Unit {
                c,
                start: units[i].start,
                end: units[i + len - 1].end,
            });
            i += len;
        }
        units = out;
        if !changed {
            break;
        }
    }
    units
}

/// The character that an escape at the start of `units` stands for, and how
/// many units the escape takes.
fn escape_at(units: &[Unit]) -> Option<(char, usize)> {
    match units.first()?.c {
        // A space in a query.
        '+' => Some((' ', 1)),
        '%' => percent_at(units),
        '\\' => match units.get(1)?.c {
            c @ ('/' | '"' | '\\') => Some((c, 2)),
            'u' => Some((char::from_u32(hex(units, 2, 4)?)?, 6)),
            _ => None,
        },
        '&' => entity_at(units),
        _ => None,
    }
}

/// `%XX`, or as many of them as one UTF-8 character takes.
fn percent_at(units: &[Unit]) -> Option<(char, usize)> {
    let byte = |n: usize| {
        let percent = units.get(n * 3).is_some_and(|u| u.c == '%');
        percent
            .then(|| hex(units, n * 3 + 1, 2))
            .flatten()
            .map(|b| b as u8)
    };
    let first = byte(0)?;
    let width = match first {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    };
    let bytes: Option<Vec<u8>> = (0..width).map(byte).collect();
    let decoded = bytes.and_then(|b| std::str::from_utf8(&b).ok()?.chars().next());
    // A byte that is not UTF-8 still needs one form for `%ff` and `%FF`.
    Some(decoded.map_or((char::from(first), 3), |c| (c, width * 3)))
}

fn entity_at(units: &[Unit]) -> Option<(char, usize)> {
    let end = units.iter().take(MAX_ENTITY_LEN).position(|u| u.c == ';')?;
    let name: String = units[1..end].iter().map(|u| u.c).collect();
    let c = match name.as_str() {
        "amp" => '&',
        "quot" => '"',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(digits) => u32::from_str_radix(digits, 16),
                None => number.parse(),
            };
            char::from_u32(code.ok()?)?
        }
    };
    Some((c, end + 1))
}

fn hex(units: &[Unit], at: usize, digits: usize) -> Option<u32> {
    let digits = units.get(at..at + digits)?;
    digits
        .iter()
        .try_fold(0, |n, u| Some(n * 16 + u.c.to_digit(16)?))
}

fn mask(body: &str, secrets: &[Vec<char>]) -> String {
    let units = unescape(body);
    let match_at = |i: usize| {
        let found = secrets.iter().filter_map(|s| matched_len(&units[i..], s));
        found.max().map(|len| i + len)
    };
    let mut out = String::with_capacity(body.len());
    let (mut copied, mut i) = (0, 0);
    while i < units.len() {
        let Some(mut end) = match_at(i) else {
            i += 1;
            continue;
        };
        out.push_str(&body[copied..units[i].start]);
        out.push_str(MASK);
        // A longer match may start inside this one: a key that begins with a
        // repeated character also matches a little before its real start.
        while i < end {
            end = match_at(i).map_or(end, |e| e.max(end));
            i += 1;
        }
        copied = units[end - 1].end;
    }
    out.push_str(&body[copied..]);
    out
}

/// How many units at the start are `secret`, or enough of its beginning.
fn matched_len(units: &[Unit], secret: &[char]) -> Option<usize> {
    let same = units.iter().zip(secret).take_while(|(u, c)| u.c == **c);
    let len = same.count();
    (len == secret.len() || len >= MIN_SECRET_PART).then_some(len)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "k-must-not-leak";

    #[test]
    fn masks_each_part_of_the_url_that_can_hold_a_key() {
        for base in [
            format!("http://user:{KEY}@gw.test/v1"),
            format!("http://{KEY}@gw.test/v1"),
            format!("http://gw.test/{KEY}/v1"),
            format!("http://gw.test/v1?key={KEY}"),
            format!("http://gw.test/v1?{KEY}"),
        ] {
            let shown = error_body(&format!("bad gateway: {base}/embeddings"), &base, &[]);
            assert!(!shown.contains(KEY), "{base}: {shown}");
            assert!(shown.contains("bad gateway"), "{base}: {shown}");
            assert!(shown.contains("gw.test"), "{base}: {shown}");
        }
    }

    #[test]
    fn a_short_password_is_masked_but_ordinary_path_words_are_not() {
        let shown = error_body("v1: no model; pw abc", "http://u:abc@gw.test/v1", &[]);
        assert_eq!(shown, "v1: no model; pw [redacted]");
    }

    #[test]
    fn masks_a_key_that_the_server_cut_short() {
        let shown = error_body("GET /?token=k-must-no... failed", "http://gw.test", &[KEY]);
        assert_eq!(shown, "GET /?token=[redacted]... failed");
    }

    #[test]
    fn masks_both_the_encoded_and_the_decoded_spelling() {
        let body = "p%40ss+w0rd and p@ss+w0rd";
        let shown = error_body(body, "http://u:p%40ss+w0rd@gw.test", &[]);
        assert_eq!(shown, "[redacted] and [redacted]");
        let shown = error_body("a%20b and a b", "http://gw.test", &["a b"]);
        assert_eq!(shown, "[redacted] and [redacted]");
    }

    #[test]
    fn a_key_across_the_length_limit_is_masked_before_the_cut() {
        for lead in ERROR_BODY_MAX - KEY.len()..=ERROR_BODY_MAX {
            let body = format!("{}{KEY}{}", "é".repeat(lead), "x".repeat(50));
            let shown = error_body(&body, "http://gw.test", &[KEY]);
            assert!(!shown.contains("k-"), "{lead}: {shown}");
            assert_eq!(shown.chars().count(), ERROR_BODY_MAX + 1);
        }
    }

    #[test]
    fn masks_a_key_whatever_escaping_the_server_used() {
        let base = "http://gw.test/v1?key=abc%2Fdefghijkl";
        for seen in [
            "abc/defghijkl",
            r"abc\/defghijkl",
            r"abc\\\/defghijkl",
            r"abc\u002fdefghijkl",
            "abc%2Fdefghijkl",
            "abc%2fdefghijkl",
            "abc%252Fdefghijkl",
            "%61bc%2Fdefghijkl",
            "abc&#x2F;defghijkl",
            "abc&#47;defghijkl",
        ] {
            let shown = error_body(&format!("bad key {seen}!"), base, &[]);
            assert_eq!(shown, "bad key [redacted]!", "{seen}");
        }
    }

    #[test]
    fn a_plus_and_a_space_are_the_same_in_a_key() {
        for seen in [
            "one two three",
            "one+two+three",
            "one%20two%20three",
            "one%2Btwo%2bthree",
        ] {
            for base in [
                "http://gw.test/?k=one+two+three",
                "http://gw.test/?k=one%20two%20three",
            ] {
                assert_eq!(error_body(seen, base, &[]), "[redacted]", "{seen} {base}");
            }
        }
    }

    #[test]
    fn a_repeated_character_before_a_key_does_not_shift_the_mask() {
        let key = "aaaaaaaaaSECRET";
        let shown = error_body(&format!("x aaa{key} y"), "http://gw.test", &[key]);
        assert_eq!(shown, "x [redacted] y");
    }

    #[test]
    fn a_short_word_stays_readable_even_if_the_url_encodes_it() {
        let shown = error_body("err: no model", "http://gw.test/%65%72%72", &[]);
        assert_eq!(shown, "err: no model");
    }

    #[test]
    fn masks_a_key_that_is_not_ascii_without_splitting_a_character() {
        let base = "http://gw.test/v1?key=%E9%91%B0%E5%8C%99-long-enough";
        let shown = error_body("é鑰匙-long-enoughé 鑰匙-long-enoé", base, &[]);
        assert_eq!(shown, "é[redacted]é [redacted]é");
    }

    #[test]
    fn text_that_only_looks_escaped_is_shown_as_it_was() {
        let body = r"50% of a+b & c; \d %zz %e9 \u12 &#xZZ; &nope; 100%";
        assert_eq!(error_body(body, "http://gw.test", &[KEY]), body);
    }

    #[test]
    fn only_the_start_of_a_huge_body_is_looked_at() {
        // One run of the key, so masking leaves less than the display limit.
        let body = "k".repeat(ERROR_BODY_SCAN_MAX * 2);
        let shown = error_body(&body, "http://gw.test", &["kkkkkkkk"]);
        assert_eq!(shown, "[redacted]…");
    }

    #[test]
    fn an_empty_secret_or_a_bad_url_changes_nothing() {
        assert_eq!(error_body("no model", "not a url", &[""]), "no model");
    }

    #[test]
    fn a_url_without_an_origin_says_why_without_repeating_it() {
        assert_eq!(url_origin("http://h:port/s3cret"), "(invalid URL)");
        assert_eq!(
            url_origin("user:s3cret@h/v1"),
            "(URL with an unsupported scheme)"
        );
    }
}
