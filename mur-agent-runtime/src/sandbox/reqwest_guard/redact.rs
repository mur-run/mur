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
pub(super) const ERROR_BODY_MAX: usize = 500;

/// How much of a reply is looked at, in bytes. Far more than is shown, so that
/// masking works on whole keys, yet a huge reply costs little.
pub(super) const ERROR_BODY_SCAN_MAX: usize = 64 * 1024;

/// How much of a reply that is longer than that may be shown, in bytes. The
/// rest of the scan only serves to recognise a key that starts before here.
const CUT_BODY_SHOWN_MAX: usize = ERROR_BODY_SCAN_MAX / 2;

/// How much of a secret must appear before it is masked. A proxy may cut a
/// long URL short, so a leading part counts; anything shorter than this would
/// also match ordinary words.
const MIN_SECRET_PART: usize = 8;

/// How many times text may be escaped, one escape inside another, and still
/// be recognised.
const MAX_ESCAPE_LAYERS: usize = 8;

/// Longest spelling of one character that is undone. [`MIN_SECRET_PART`] of
/// them fit in the part of a scan that is not shown, so enough of a key that
/// starts in the shown part is always there to recognise it.
const MAX_ESCAPE_LEN: usize = (ERROR_BODY_SCAN_MAX - CUT_BODY_SHOWN_MAX) / MIN_SECRET_PART;

/// Longest name of an HTML entity that [`entity_at`] knows.
const MAX_ENTITY_NAME: usize = 4;

const MASK: &str = "[redacted]";

/// The body of an error reply, safe to log. An error page often repeats the
/// URL it was asked for, so whatever `base_url` holds beyond its origin is
/// masked, and so is each of `secrets`. Masking comes before shortening: the
/// other way round, the cut could leave part of a key that no longer matches.
pub fn error_body(body: &str, base_url: &str, secrets: &[&str]) -> String {
    error_body_within(ERROR_BODY_MAX, body, base_url, secrets)
}

/// [`error_body`] in at most `max` characters.
pub(super) fn error_body_within(
    max: usize,
    body: &str,
    base_url: &str,
    secrets: &[&str],
) -> String {
    let scanned = &body[..body.floor_char_boundary(ERROR_BODY_SCAN_MAX)];
    let cut = scanned.len() < body.len();
    let shown = if cut { CUT_BODY_SHOWN_MAX } else { body.len() };
    let masked = mask(scanned, shown, &secret_forms(base_url, secrets));
    if masked.chars().count() + usize::from(cut) > max {
        let start: String = masked.chars().take(max - 1).collect();
        format!("{start}…")
    } else if cut {
        format!("{masked}…")
    } else {
        masked
    }
}

/// One way a secret may read.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Form {
    chars: Vec<char>,
    /// How long the text that reads as `chars` must be. Undoing escapes can
    /// turn a long key into a word or a single letter, which must not then be
    /// masked wherever it occurs.
    min_written: usize,
}

/// What to look for: each secret as written, and with each layer of escapes
/// undone.
fn secret_forms(base_url: &str, secrets: &[&str]) -> Vec<Form> {
    let mut texts: Vec<&str> = secrets.to_vec();
    let url = reqwest::Url::parse(base_url).ok();
    let basic = url.as_ref().map(basic_auth).unwrap_or_default();
    texts.extend(basic.iter().map(String::as_str));
    if let Some(url) = &url {
        // A password is always a secret. The other parts may be ordinary
        // words such as `v1`, so short ones are left readable.
        texts.extend(url.password());
        let query = url.query().unwrap_or_default().split('&');
        let values = query.map(|pair| pair.split_once('=').map_or(pair, |(_, value)| value));
        texts.extend(
            std::iter::once(url.username())
                .chain(url.path().split('/'))
                .chain(values)
                .filter(|part| url_decoded_len(part) >= MIN_SECRET_PART),
        );
    }
    let mut forms = Vec::new();
    for text in texts.into_iter().filter(|text| !text.is_empty()) {
        let min_written = url_decoded_len(text).min(MIN_SECRET_PART);
        for layer in layers(&text.chars().collect::<Vec<_>>()) {
            let chars = read(&layer, 0).map(|step| step.c).collect();
            forms.push(Form { chars, min_written });
        }
    }
    forms.sort_unstable();
    forms.dedup();
    forms
}

/// The credentials reqwest sends as `Authorization: Basic …` for a URL with
/// userinfo, with and without the padding that a server may drop.
fn basic_auth(url: &reqwest::Url) -> Vec<String> {
    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
    if url.username().is_empty() && url.password().is_none() {
        return Vec::new();
    }
    let password = url.password().unwrap_or_default();
    let pair = format!("{}:{}", url_decoded(url.username()), url_decoded(password));
    vec![STANDARD.encode(&pair), STANDARD_NO_PAD.encode(&pair)]
}

/// A URL part's real value: only the URL's own escapes are undone.
fn url_decoded(part: &str) -> String {
    let layer = literal(&part.chars().collect::<Vec<_>>());
    let (mut i, mut decoded) = (0, String::new());
    while let Some(step) = layer.get(i) {
        let step = percent_at(&layer, i).unwrap_or(*step);
        decoded.push(step.c);
        i = step.next;
    }
    decoded
}

/// Length of a URL part's real value. Undoing more than the URL's own escapes
/// could make a long key look like a short word.
fn url_decoded_len(part: &str) -> usize {
    url_decoded(part).chars().count()
}

/// What reading from one position gives: a character, and where to read on.
#[derive(Clone, Copy, PartialEq)]
struct Step {
    c: char,
    next: usize,
}

/// One [`Step`] for every position in a text, including those inside an
/// escape: in `%ABCD` a key may start at the `A`.
type Layer = Vec<Step>;

fn literal(text: &[char]) -> Layer {
    let step = |(i, &c)| Step { c, next: i + 1 };
    text.iter().enumerate().map(step).collect()
}

/// `text` as written, then with its URL, JSON and HTML escapes undone once,
/// twice and so on. A server may repeat a key in any of these, or in one
/// inside another, so every layer is compared instead of listing every
/// spelling.
fn layers(text: &[char]) -> Vec<Layer> {
    let mut layers = vec![literal(text)];
    for _ in 0..MAX_ESCAPE_LAYERS {
        let last = &layers[layers.len() - 1];
        let next: Layer = (0..last.len())
            .map(|i| {
                let undone = escape_at(last, i).filter(|step| step.next - i <= MAX_ESCAPE_LEN);
                undone.unwrap_or(last[i])
            })
            .collect();
        if next == *last {
            break;
        }
        layers.push(next);
    }
    layers
}

fn read(layer: &[Step], from: usize) -> impl Iterator<Item = Step> + '_ {
    let first = layer.get(from).copied();
    std::iter::successors(first, move |step| layer.get(step.next).copied())
}

/// The character that an escape at `i` stands for.
fn escape_at(layer: &[Step], i: usize) -> Option<Step> {
    match layer[i].c {
        // A space in a query.
        '+' => Some(Step { c: ' ', ..layer[i] }),
        '%' => percent_at(layer, i),
        '\\' => json_at(layer, i),
        '&' => entity_at(layer, i),
        _ => None,
    }
}

/// `%XX`, or as many of them as one UTF-8 character takes.
fn percent_at(layer: &[Step], i: usize) -> Option<Step> {
    let byte = |i: usize| {
        let percent = layer.get(i).filter(|step| step.c == '%')?;
        let (value, next) = hex(layer, percent.next, 2)?;
        Some((value as u8, next))
    };
    let (first, after_first) = byte(i)?;
    let width = match first {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    };
    let whole = || {
        let (mut bytes, mut next) = (vec![first], after_first);
        while bytes.len() < width {
            let (more, after) = byte(next)?;
            bytes.push(more);
            next = after;
        }
        let c = std::str::from_utf8(&bytes).ok()?.chars().next()?;
        Some(Step { c, next })
    };
    // A byte that is not UTF-8 still needs one form for `%ff` and `%FF`.
    Some(whole().unwrap_or(Step {
        c: char::from(first),
        next: after_first,
    }))
}

fn json_at(layer: &[Step], i: usize) -> Option<Step> {
    let kind = *layer.get(layer[i].next)?;
    let c = match kind.c {
        '/' | '"' | '\\' => kind.c,
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'b' => '\u{8}',
        'f' => '\u{c}',
        'u' => return json_unicode_at(layer, i),
        _ => return None,
    };
    Some(Step { c, ..kind })
}

/// `\uXXXX`, or two of them for a character that UTF-16 writes as a pair.
fn json_unicode_at(layer: &[Step], i: usize) -> Option<Step> {
    let unit = |i: usize| {
        let mut start = read(layer, i);
        let slash = start.next()?.c == '\\';
        let u = start.next().filter(|step| slash && step.c == 'u')?;
        hex(layer, u.next, 4)
    };
    let (first, next) = unit(i)?;
    if let Some(c) = char::from_u32(first) {
        return Some(Step { c, next });
    }
    let (second, next) = unit(next)?;
    let c = char::decode_utf16([first as u16, second as u16]).next()?;
    Some(Step { c: c.ok()?, next })
}

fn entity_at(layer: &[Step], i: usize) -> Option<Step> {
    let mut steps = read(layer, i).skip(1).peekable();
    if steps.next_if(|step| step.c == '#').is_some() {
        let hex = steps.next_if(|step| matches!(step.c, 'x' | 'X')).is_some();
        let radix = if hex { 16 } else { 10 };
        let (mut code, mut any) = (0u32, false);
        // Any number of zeros may come first.
        while let Some(digit) = steps.peek()?.c.to_digit(radix) {
            code = code.checked_mul(radix)?.checked_add(digit)?;
            any = true;
            steps.next();
        }
        let end = steps.next().filter(|step| any && step.c == ';')?;
        let c = char::from_u32(code)?;
        return Some(Step { c, next: end.next });
    }
    let mut name = String::new();
    let next = loop {
        let step = steps.next()?;
        if step.c == ';' {
            break step.next;
        }
        if name.len() >= MAX_ENTITY_NAME {
            return None;
        }
        name.push(step.c);
    };
    let c = match name.as_str() {
        "amp" => '&',
        "quot" => '"',
        "apos" => '\'',
        "lt" => '<',
        "gt" => '>',
        _ => return None,
    };
    Some(Step { c, next })
}

/// The number that `digits` hex digits from `i` on make, and where they end.
fn hex(layer: &[Step], i: usize, digits: usize) -> Option<(u32, usize)> {
    let mut steps = read(layer, i);
    (0..digits).try_fold((0, i), |(n, _), _| {
        let step = steps.next()?;
        Some((n * 16 + step.c.to_digit(16)?, step.next))
    })
}

/// The first `shown` bytes of `body` with every secret that starts there
/// masked.
fn mask(body: &str, shown: usize, secrets: &[Form]) -> String {
    let (offsets, chars): (Vec<usize>, Vec<char>) = body.char_indices().unzip();
    let layers = layers(&chars);
    let shown = offsets.partition_point(|&at| at < shown);
    // Where the secret that starts at `start` ends, if there is one.
    let secret_end = |start: usize| {
        let ends = secrets.iter().filter_map(|form| {
            let (len, end) = matched(&layers, start, &form.chars);
            let whole = len == form.chars.len() && end - start >= form.min_written;
            (whole || len >= MIN_SECRET_PART).then_some(end)
        });
        ends.max()
    };
    let offset = |i: usize| offsets.get(i).copied().unwrap_or(body.len());
    let mut out = String::with_capacity(offset(shown));
    let (mut copied, mut i) = (0, 0);
    while i < shown {
        let Some(mut end) = secret_end(i) else {
            i += 1;
            continue;
        };
        out.push_str(&body[offset(copied)..offset(i)]);
        out.push_str(MASK);
        // A longer match may start inside this one: a key that begins with a
        // repeated character also matches a little before its real start.
        while i < end.min(shown) {
            end = end.max(secret_end(i).unwrap_or(end));
            i += 1;
        }
        copied = end;
    }
    if copied < shown {
        out.push_str(&body[offset(copied)..offset(shown)]);
    }
    out
}

/// How many characters from `start` on can be read as the start of `secret`,
/// and where they end. Each may come from any layer: in `a&amp;b%42` the key
/// `a&b%` has one escape to undo and one that only looks like it.
fn matched(layers: &[Layer], start: usize, secret: &[char]) -> (usize, usize) {
    let (mut at, mut next) = (vec![start], Vec::new());
    for (len, c) in secret.iter().enumerate() {
        for step in at
            .iter()
            .flat_map(|&i| layers.iter().filter_map(move |l| l.get(i)))
        {
            if step.c == *c && !next.contains(&step.next) {
                next.push(step.next);
            }
        }
        if next.is_empty() {
            return (len, at.into_iter().max().unwrap_or(start));
        }
        std::mem::swap(&mut at, &mut next);
        next.clear();
    }
    (secret.len(), at.into_iter().max().unwrap_or(start))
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
        for lead in ERROR_BODY_MAX - KEY.len() - 1..=ERROR_BODY_MAX {
            let body = format!("{}{KEY}{}", "é".repeat(lead), "x".repeat(50));
            let shown = error_body(&body, "http://gw.test", &[KEY]);
            assert!(!shown.contains("k-"), "{lead}: {shown}");
            assert_eq!(shown.chars().count(), ERROR_BODY_MAX);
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
    fn a_key_that_itself_looks_escaped_is_still_long_enough_to_mask() {
        let base = "http://gw.test/v1?key=abc%252Fdef";
        for seen in ["abc%2Fdef", "abc%252Fdef", r"ab\u0063%2Fdef"] {
            let shown = error_body(&format!("bad key: {seen}"), base, &[]);
            assert_eq!(shown, "bad key: [redacted]", "{seen}");
        }
    }

    #[test]
    fn text_before_a_key_cannot_swallow_its_start() {
        for (body, key, want) in [
            ("bad: %ABCDsecret123", "ABCDsecret123", "bad: %[redacted]"),
            ("bad: %ABCD%2Fsecret", "ABCD/secret", "bad: %[redacted]"),
            (r"bad: \nsecret123", "nsecret123", r"bad: \[redacted]"),
            (r"bad: \u00e9secret12", "e9secret12", r"bad: \u00[redacted]"),
        ] {
            assert_eq!(error_body(body, "http://gw.test", &[key]), want);
        }
    }

    #[test]
    fn masks_every_json_escape_and_common_html_entity() {
        for (seen, key) in [
            (r"abc\uD83D\uDE00SECRET", "abc😀SECRET"),
            (r"abc\\ud83d\\ude00SECRET", "abc😀SECRET"),
            (r"a\nb\rc\td\be\fSECRET", "a\nb\rc\td\u{8}e\u{c}SECRET"),
            ("a&lt;b&gt;c&apos;SECRET", "a<b>c'SECRET"),
            ("a&amp;lt;b&quot;SECRET", "a<b\"SECRET"),
        ] {
            assert_eq!(error_body(seen, "http://gw.test", &[key]), MASK, "{seen}");
        }
    }

    /// `text` with every byte written as `%XX`, `times` over.
    fn percent_encoded(text: &str, times: usize) -> String {
        (0..times).fold(text.to_string(), |text, _| {
            text.bytes().map(|b| format!("%{b:02X}")).collect()
        })
    }

    /// The long run collapses into one mask, which brings the end of what may
    /// be shown close to the start.
    #[test]
    fn a_key_across_the_scan_limit_does_not_show_its_start() {
        for key in ["ABCDEFGHSECRET", "PQRS"] {
            let nested = format!("{}{}", &key[..3], percent_encoded(&key[3..], 4));
            for spelling in [key.to_string(), percent_encoded(key, 2), nested] {
                let step = spelling.len() / 8 + 1;
                for inside in (0..=spelling.len()).step_by(step) {
                    let lead = "a".repeat(CUT_BODY_SHOWN_MAX - inside);
                    let rest = " and more".repeat(ERROR_BODY_SCAN_MAX / 8);
                    let body = format!("{lead}{spelling}{rest}");
                    let shown = error_body(&body, "http://gw.test", &["aaaaaaaa", key]);
                    let left = shown.replace(MASK, "");
                    assert_eq!(left, "…", "{spelling} {inside}");
                }
            }
        }
    }

    #[test]
    fn enough_of_a_key_fits_in_the_part_of_a_scan_that_is_not_shown() {
        let longest = |c: char| {
            let code = format!("{}", c as u32);
            let zeros = "0".repeat(MAX_ESCAPE_LEN - code.len() - 3);
            format!("&#{zeros}{code};")
        };
        let key = "ABCDEFGHSECRET";
        let spelling: String = key.chars().map(longest).collect();
        let lead = "a".repeat(CUT_BODY_SHOWN_MAX - 1);
        let body = format!("{lead}{spelling}");
        let shown = error_body(&body, "http://gw.test", &["aaaaaaaa", key]);
        assert_eq!(shown.replace(MASK, ""), "…");
    }

    #[test]
    fn a_number_in_an_html_entity_may_start_with_zeros() {
        for seen in ["&#00000065;BCDEFGH", "&#x0000000041;BCDEFGH"] {
            let shown = error_body(seen, "http://gw.test", &["ABCDEFGH"]);
            assert_eq!(shown, MASK, "{seen}");
        }
    }

    #[test]
    fn a_long_key_that_unescapes_to_one_letter_does_not_mask_that_letter() {
        let body = "Access denied: API key %2525252541";
        let want = "Access denied: API key [redacted]";
        assert_eq!(
            error_body(body, "http://gw.test/?key=%2525252541", &[]),
            want
        );
        assert_eq!(error_body(body, "http://gw.test", &["%2525252541"]), want);
    }

    #[test]
    fn text_after_a_key_cannot_swallow_its_end() {
        for seen in ["pa&amp;ss%42", r"pa\u0026ss%42", "pa%26ss%42"] {
            for (base, secret) in [
                ("http://gw.test", "pa&ss%"),
                ("http://u:pa%26ss%25@gw.test", ""),
            ] {
                assert_eq!(error_body(seen, base, &[secret]), "[redacted]42", "{seen}");
            }
        }
    }

    #[test]
    fn the_start_of_a_key_counts_even_if_only_part_of_it_is_escaped() {
        let shown = error_body(
            r"bad: \u0041BC%41XY...",
            "http://gw.test",
            &["ABC%41XYZmore"],
        );
        assert_eq!(shown, "bad: [redacted]...");
    }

    /// Keys full of characters that escapes are made of, in random spellings,
    /// between texts that may look like a part of an escape.
    #[test]
    fn masks_random_keys_in_random_spellings() {
        use rand::{Rng, SeedableRng, seq::SliceRandom};
        const CHARS: [&str; 16] = [
            "a", "b", "4", "1", "u", "n", "%", "+", "/", "&", "<", "\"", ";", "#", "é", "😀",
        ];
        const BEFORE: [&str; 8] = ["", "x", "%", "%4", "\\", "\\u00", "&", "&#"];
        const AFTER: [&str; 8] = ["", "!", "42", "2F", "u0041", "n", "amp;", "#65;"];
        let json = |s: &str| {
            let units = s.encode_utf16();
            units.map(|u| format!("\\u{u:04x}")).collect::<String>()
        };
        let html = |s: &str| {
            let codes = s.chars().map(|c| format!("&#{};", c as u32));
            codes.collect::<String>()
        };
        let quoted = |s: &str| {
            let quoted = serde_json::to_string(s).unwrap();
            quoted[1..quoted.len() - 1].to_string()
        };
        for seed in 0..3000 {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            let mut respell = |s: &str| match rng.gen_range(0..5) {
                0 => percent_encoded(s, 1),
                1 => json(s),
                2 => html(s),
                3 => quoted(s),
                _ => s.to_string(),
            };
            let mut rng = rand::rngs::StdRng::seed_from_u64(!seed);
            let len = rng.gen_range(MIN_SECRET_PART..20);
            let key: Vec<&str> = (0..len).map(|_| *CHARS.choose(&mut rng).unwrap()).collect();
            // First each character on its own, then the whole.
            let each: String = key.iter().map(|c| respell(c)).collect();
            let seen = respell(&each);
            let key = key.concat();
            let before = BEFORE.choose(&mut rng).unwrap();
            let after = AFTER.choose(&mut rng).unwrap();
            let body = format!("bad {before}{seen}{after}");
            let shown = error_body(&body, "http://gw.test", &[&key]);
            // An escape that starts in `before`, or ends in `after`, may be
            // masked with the key.
            let left = shown.replace(&MASK.repeat(2), MASK);
            let left = left.strip_prefix("bad ").and_then(|s| s.split_once(MASK));
            let clean = left.is_some_and(|(b, a)| before.starts_with(b) && after.ends_with(a));
            assert!(clean, "{seed}: {key} in {body}: {shown}");
        }
    }

    /// reqwest sends a URL's userinfo as this header, and a server may repeat
    /// the headers it got.
    #[test]
    fn masks_the_basic_auth_header_made_from_the_url() {
        for userinfo in [
            "user:abc",
            "u:z",
            ":abc",
            "k-must-not-leak",
            "user:p%40ss%2Bw%C3%B6rd%3F%3E~",
            "us%65r:%E9%91%B0%E5%8C%99",
        ] {
            let base = format!("http://{userinfo}@gw.test/v1");
            let request = reqwest::Client::new().get(&base).build().unwrap();
            let header = request.headers()[reqwest::header::AUTHORIZATION].to_str();
            let sent = header.unwrap().strip_prefix("Basic ").unwrap();
            let unpadded = sent.trim_end_matches('=');
            for seen in [sent, unpadded, &sent.replace('=', "%3D")] {
                let body = format!("denied: Basic {seen}, no model");
                let shown = error_body(&body, &base, &[]);
                assert_eq!(shown, "denied: Basic [redacted], no model", "{userinfo}");
            }
        }
    }

    #[test]
    fn a_url_without_userinfo_adds_no_basic_auth_to_mask() {
        // What an empty user and password would encode to.
        let shown = error_body("Og== Og", "http://gw.test/v1", &[]);
        assert_eq!(shown, "Og== Og");
    }

    #[test]
    fn the_length_limit_includes_the_ellipsis() {
        let whole = "é".repeat(ERROR_BODY_MAX);
        assert_eq!(error_body(&whole, "http://gw.test", &[]), whole);
        let shown = error_body(&format!("{whole}é"), "http://gw.test", &[]);
        assert_eq!(shown, "é".repeat(ERROR_BODY_MAX - 1) + "…");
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
