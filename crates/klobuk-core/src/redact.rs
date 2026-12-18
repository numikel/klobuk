//! Scrubbing of text that goes into the committable export (`.factory/issues.jsonl`).
//!
//! Pure functions, no IO and no environment: [`redact_home_paths`] rewrites a path under a home
//! directory so the account name is gone (`C:\Users\anna\src\a.rs` becomes `~\src\a.rs`),
//! [`redact_watched_words`] replaces the words one owner keeps private with a neutral marker, and
//! [`scan_findings`] names the kinds of watched word, e-mail address and secret-like string a text
//! holds. A finding never carries the matched value. The caller reads the private file and the
//! environment and passes the lists in.

use std::borrow::Cow;

use caseless::Caseless;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

// ---- home paths ----

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// Characters of an account name: `anna`, `john.doe`, `RUNNER~1` (the 8.3 short form), `Zoë`, also
/// decomposed (the combining mark is part of the name).
fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || is_combining_mark(c) || matches!(c, '.' | '_' | '-' | '~')
}

/// Whether the byte at `i` continues a name (a lone `.` before a non-name byte ends a sentence).
fn continues_name(b: &[u8], i: usize) -> bool {
    match b.get(i) {
        None => false,
        Some(c) if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'~') || *c >= 0x80 => true,
        Some(b'.') => b
            .get(i + 1)
            .is_some_and(|n| n.is_ascii_alphanumeric() || matches!(n, b'_' | b'-' | b'~') || *n >= 0x80),
        Some(_) => false,
    }
}

/// Byte length of the account name at the start of `rest`, or `None` when there is none. With
/// `sep` (the separator that preceded the name), `Max Muster` is one name when that same separator
/// closes it, it has at most two spaces and every word after the first starts with a capital or a
/// digit. Otherwise the name ends at the first space, so prose after a path
/// (`C:\Users\anna and src/lib.rs`) is never swallowed. Without `sep` it always ends at the first space.
fn name_len(rest: &str, sep: Option<char>) -> Option<usize> {
    let mut len = rest.find(|c: char| !is_name_char(c)).unwrap_or(rest.len());
    if let Some(sep) = sep {
        let seg = rest
            .find(|c: char| !(is_name_char(c) || c == ' '))
            .unwrap_or(rest.len());
        let name = &rest[..seg];
        let words_ok = name
            .split(' ')
            .skip(1)
            .all(|w| w.chars().next().is_some_and(|c| !c.is_lowercase()));
        if rest[seg..].starts_with(sep)
            && name.matches(' ').count() <= 2
            && !name.starts_with(' ')
            && words_ok
        {
            len = seg;
        }
    }
    let name = rest[..len].trim_end_matches('.');
    (!name.is_empty()).then_some(name.len())
}

fn leading_seps(s: &str) -> usize {
    s.len() - s.trim_start_matches(is_sep).len()
}

/// `X:\Users\<name>` or `X:/Users/<name>` (any drive, either slash, `\\` runs, any case of `Users`).
fn windows_home(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
        return None;
    }
    let seps = leading_seps(&s[2..]);
    let after = &s[2 + seps..];
    if seps == 0 || !after.get(..5)?.eq_ignore_ascii_case("users") {
        return None;
    }
    let seps2 = leading_seps(&after[5..]);
    if seps2 == 0 {
        return None;
    }
    let sep = after[5..].chars().nth(seps2 - 1);
    let n = name_len(&after[5 + seps2..], sep)?;
    Some(2 + seps + 5 + seps2 + n)
}

/// `/home/<name>` and `/Users/<name>`.
fn unix_home(s: &str) -> Option<usize> {
    ["/home/", "/Users/"].iter().find_map(|root| {
        let rest = s.strip_prefix(root)?;
        name_len(rest, None).map(|n| root.len() + n)
    })
}

/// `/c/Users/<name>` (Git Bash) and `/mnt/c/Users/<name>` (WSL).
fn msys_home(s: &str) -> Option<usize> {
    let skip = if s.starts_with("/mnt/") { 4 } else { 0 };
    let b = &s.as_bytes()[skip..];
    if b.len() < 3 || b[0] != b'/' || !b[1].is_ascii_alphabetic() || b[2] != b'/' {
        return None;
    }
    let rest = &s[skip + 3..];
    if !rest.get(..5)?.eq_ignore_ascii_case("users") || rest.as_bytes().get(5) != Some(&b'/') {
        return None;
    }
    let n = name_len(&rest[6..], None)?;
    Some(skip + 3 + 6 + n)
}

/// The home directories the caller knows (the current user's), in every spelling a text may use
/// them: as given, both slash styles and, for a drive path, the Git Bash `/c/...` form. Longest first
/// so a home that holds another one wins. The flag says the match ignores ASCII case (drive paths).
fn home_variants(homes: &[&str]) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for home in homes {
        let home = home.trim().trim_end_matches(is_sep);
        if home.len() < 3 {
            continue; // "", "/", "C:" would rewrite far too much
        }
        let b = home.as_bytes();
        let drive = b[1] == b':' && b[0].is_ascii_alphabetic();
        let fwd = home.replace('\\', "/");
        let mut forms = vec![home.to_string(), fwd.clone(), home.replace('/', "\\")];
        if drive {
            forms.push(format!("/{}{}", home[..1].to_ascii_lowercase(), &fwd[2..]));
        }
        for f in forms {
            if !out.iter().any(|(x, _)| *x == f) {
                out.push((f, drive));
            }
        }
    }
    out.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
    out
}

fn known_home(s: &str, variants: &[(String, bool)]) -> Option<usize> {
    let b = s.as_bytes();
    variants.iter().find_map(|(home, ignore_case)| {
        let head = b.get(..home.len())?;
        let same = if *ignore_case {
            head.eq_ignore_ascii_case(home.as_bytes())
        } else {
            head == home.as_bytes()
        };
        (same && !continues_name(b, home.len())).then_some(home.len())
    })
}

/// A path starts after whitespace, a quote, `=`, `:` and the like, not in the middle of a word or of
/// another path. `file:///home/x` counts as a start.
fn path_starts_here(text: &str, i: usize) -> bool {
    let before = &text[..i];
    match before.chars().next_back() {
        None => true,
        Some(c) if c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '~') => false,
        Some('/') => before.ends_with("file://") || before.ends_with("file:///"),
        Some(_) => true,
    }
}

/// Rewrites every path under a home directory in `text` to `~` plus the rest of the path.
///
/// `homes` are the home directories the caller knows (the current user's, from the environment);
/// besides them, any `X:\Users\<name>`, `X:/Users/<name>`, `/home/<name>`, `/Users/<name>`,
/// `/c/Users/<name>` and `/mnt/c/Users/<name>` is rewritten, 8.3 short names (`RUNNER~1`) included.
/// A path that is not under a home directory, and text without paths, comes back borrowed and
/// unchanged. The function reads no environment: an empty or one-character-root `homes` entry is
/// ignored.
pub fn redact_home_paths<'a>(text: &'a str, homes: &[&str]) -> Cow<'a, str> {
    let variants = home_variants(homes);
    let mut out = String::new();
    let (mut last, mut i) = (0, 0);
    while i < text.len() {
        let starts = text.is_char_boundary(i)
            && (text.as_bytes()[i].is_ascii_alphabetic() || text.as_bytes()[i] == b'/')
            && path_starts_here(text, i);
        let hit = if starts {
            let s = &text[i..];
            known_home(s, &variants)
                .or_else(|| windows_home(s))
                .or_else(|| msys_home(s))
                .or_else(|| unix_home(s))
        } else {
            None
        };
        if let Some(len) = hit {
            out.push_str(&text[last..i]);
            out.push('~');
            i += len;
            last = i;
        } else {
            i += 1;
        }
    }
    if last == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[last..]);
    Cow::Owned(out)
}

// ---- watched words ----

/// What replaces a watched word in the export: the same for every word, so neither which word was
/// hit nor how long it was can be read back.
pub const WATCH_MARKER: &str = "[redacted]";

/// A letter, a digit or a combining mark: what a watched word may not be glued to. `_`, `-` and `.`
/// separate words, so `anna_k` and `anna-maria` hold the word `anna` while `annals` and `anna2` do not.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || is_combining_mark(c)
}

/// A variation selector only picks the glyph of the character before it.
fn is_variation_selector(c: char) -> bool {
    matches!(c, '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}')
}

/// Appends the canonical caseless form of `s` (Unicode 3.13, D145: NFD, full case folding, NFD),
/// without variation selectors. Two strings that differ only in case or Unicode form give the same.
fn fold_into(s: &str, out: &mut Vec<char>) {
    out.extend(
        s.chars()
            .filter(|c| !is_variation_selector(*c))
            .nfd()
            .default_case_fold()
            .nfd(),
    );
}

fn fold(s: &str) -> Vec<char> {
    let mut out = Vec::new();
    fold_into(s, &mut out);
    out
}

/// A text in canonical caseless form that still knows where each piece of it came from. A piece is a
/// cluster: one character and the combining marks glued to it. Normalization never moves anything
/// across a cluster, so the clusters fold one by one, and a match that starts and ends between two
/// clusters is an exact span of the original.
struct Folded {
    chars: Vec<char>,
    /// (byte offset in the original, index in `chars`) of every cluster, then the end of both.
    clusters: Vec<(usize, usize)>,
}

impl Folded {
    fn new(text: &str) -> Folded {
        let mut chars = Vec::with_capacity(text.len());
        let mut clusters = Vec::new();
        let mut starts = text
            .char_indices()
            .filter(|&(i, c)| i == 0 || !is_combining_mark(c))
            .map(|(i, _)| i)
            .peekable();
        while let Some(at) = starts.next() {
            let end = starts.peek().copied().unwrap_or(text.len());
            clusters.push((at, chars.len()));
            fold_into(&text[at..end], &mut chars);
        }
        clusters.push((text.len(), chars.len()));
        Folded { chars, clusters }
    }

    /// Whether cluster `n` belongs to a word; `false` past the last one.
    fn is_word(&self, n: usize) -> bool {
        self.clusters
            .get(n..n + 2)
            .is_some_and(|w| self.chars[w[0].1..w[1].1].iter().copied().any(is_word_char))
    }

    /// The cluster after the watched word that starts at cluster `n` as a whole word, or `None`.
    /// An entry that begins (or ends) with a non-letter has no word boundary to check on that side.
    fn watched_at(&self, n: usize, pats: &[Vec<char>]) -> Option<usize> {
        let from = self.clusters[n].1;
        let before_ok = n == 0 || !self.is_word(n - 1);
        pats.iter().find_map(|pat| {
            if !self.chars[from..].starts_with(pat) {
                return None;
            }
            let to = from + pat.len();
            let end = self.clusters.partition_point(|&(_, k)| k < to);
            let whole = self.clusters[end].1 == to; // not inside a cluster
            let start_ok = before_ok || !is_word_char(pat[0]);
            let end_ok = !is_word_char(*pat.last()?) || !self.is_word(end);
            (whole && start_ok && end_ok).then_some(end)
        })
    }
}

/// The entries in the form the text is compared in, longest first so `anna maria` wins over `anna`.
fn watch_patterns(words: &[&str]) -> Vec<Vec<char>> {
    let mut pats: Vec<Vec<char>> = words
        .iter()
        .map(|w| fold(w.trim()))
        .filter(|p| !p.is_empty())
        .collect();
    pats.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    pats.dedup();
    pats
}

/// Replaces every watched word in `text` with [`WATCH_MARKER`].
///
/// `words` are the entries of the owner's private list (and the account name); the function reads
/// no file and no environment. A word matches as a whole word, ignoring case (full Unicode case
/// folding) and the Unicode form of the entry and of the text: `anna` matches `Anna,` and `ANNA`,
/// but not `annals`, `anna2` or the domain `annalsk.example`, and a letter with a diacritic matches
/// precomposed or decomposed, but never the letter without it. The replaced span is the word as the
/// text spells it, its combining marks included. An entry may hold several words (`anna maria`);
/// blank entries are ignored. Text without a watched word comes back borrowed and unchanged.
pub fn redact_watched_words<'a>(text: &'a str, words: &[&str]) -> Cow<'a, str> {
    let pats = watch_patterns(words);
    if pats.is_empty() {
        return Cow::Borrowed(text);
    }
    let folded = Folded::new(text);
    let mut out = String::new();
    let (mut last, mut n) = (0, 0);
    while n + 1 < folded.clusters.len() {
        if let Some(end) = folded.watched_at(n, &pats) {
            out.push_str(&text[last..folded.clusters[n].0]);
            out.push_str(WATCH_MARKER);
            last = folded.clusters[end].0;
            n = end;
        } else {
            n += 1;
        }
    }
    if last == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[last..]);
    Cow::Owned(out)
}

// ---- e-mail addresses and secret-like strings ----

/// What the owner keeps private, passed in by the caller. The default holds nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct PrivateLists<'a> {
    /// Words that are redacted from the export and reported as [`FindingKind::WatchedWord`].
    pub words: &'a [&'a str],
    /// E-mail addresses (`me@corp.example`) and whole domains (`corp.example`) that do not warn.
    pub allowed_emails: &'a [&'a str],
}

/// What a scanned text holds. The match itself is never kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FindingKind {
    /// A word from the private watch list (or the account name).
    WatchedWord,
    Email,
    /// A well-known key prefix (`sk-`, `ghp_`, `AKIA`, ...) followed by a long token.
    ApiKey,
    /// A PEM private-key header.
    PrivateKey,
    /// `token=`, `password=`, `api_key=` and similar followed by a long value.
    SecretAssignment,
}

impl FindingKind {
    /// Stable slug for JSON and human output.
    pub fn label(self) -> &'static str {
        match self {
            FindingKind::WatchedWord => "watched-word",
            FindingKind::Email => "email",
            FindingKind::ApiKey => "api-key",
            FindingKind::PrivateKey => "private-key",
            FindingKind::SecretAssignment => "secret-assignment",
        }
    }
}

/// Shortest value that counts as "long" after `token=` and its relatives.
const MIN_SECRET_VALUE: usize = 16;

/// (prefix, shortest tail) of well-known credentials. The tail is `[A-Za-z0-9_-]`.
const KEY_PREFIXES: &[(&str, usize)] = &[
    ("sk-", 20),
    ("ghp_", 30),
    ("gho_", 30),
    ("ghu_", 30),
    ("ghs_", 30),
    ("ghr_", 30),
    ("github_pat_", 20),
    ("glpat-", 20),
    ("xoxb-", 10),
    ("xoxp-", 10),
    ("xoxa-", 10),
    ("xoxs-", 10),
    ("AKIA", 16),
    ("ASIA", 16),
    ("AIza", 35),
    ("npm_", 30),
    ("hf_", 30),
    ("pypi-", 30),
    ("sk_live_", 16),
    ("rk_live_", 16),
];

const SECRET_KEYS: &[&str] = &[
    "token", "password", "passwd", "secret", "api_key", "api-key", "apikey",
];

fn is_key_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

/// Addresses the export may hold without a warning: GitHub's private no-reply form and the
/// reserved example domains (the fixtures of this repository use `t@example.com`).
fn is_exempt_domain(domain: &str) -> bool {
    let d = domain.to_ascii_lowercase();
    d == "users.noreply.github.com"
        || d == "example.com"
        || d == "example.org"
        || d.ends_with(".example.com")
        || d.ends_with(".example.org")
}

/// Whether `local@domain` is on the owner's allow list: an entry with a local part is one exact
/// address, an entry without one (`corp.example` or `@corp.example`) is that whole domain only, not
/// its subdomains. Case and Unicode form do not matter, as for the watched words.
fn is_allowed(local: &str, domain: &str, allowed: &[&str]) -> bool {
    let (local, domain) = (fold(local), fold(domain));
    allowed.iter().map(|a| a.trim()).any(|a| match a.rfind('@') {
        Some(p) if p > 0 => fold(&a[..p]) == local && fold(a[p + 1..].trim_end_matches('.')) == domain,
        _ => fold(a.trim_start_matches('@').trim_end_matches('.')) == domain,
    })
}

/// A letter of any script or an ASCII digit, with the marks of a decomposed letter: what a mailbox or
/// a domain label is spelled with.
fn is_address_char(c: char) -> bool {
    c.is_alphabetic() || c.is_ascii_digit() || is_combining_mark(c)
}

fn has_email(text: &str, allowed: &[&str]) -> bool {
    text.match_indices('@').any(|(at, _)| {
        // bytes, not characters: the local part is cut out of `text` below
        let local: usize = text[..at]
            .chars()
            .rev()
            .take_while(|c| is_address_char(*c) || "._%+-".contains(*c))
            .map(char::len_utf8)
            .sum();
        if local == 0 {
            return false;
        }
        let rest = &text[at + 1..];
        let dlen = rest
            .find(|c: char| !(is_address_char(c) || c == '.' || c == '-'))
            .unwrap_or(rest.len());
        let domain = rest[..dlen].trim_end_matches('.');
        // `git@github.com:owner/repo` is a remote URL, not a mailbox
        let scp = rest[dlen..]
            .strip_prefix(':')
            .and_then(|r| r.chars().next())
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '/' || c == '~');
        let tld = domain.rsplit('.').next().unwrap_or("");
        !scp && domain.contains('.')
            && domain.split('.').all(|l| !l.is_empty())
            && tld.chars().filter(|c| c.is_alphabetic()).count() >= 2
            && tld.chars().all(|c| c.is_alphabetic() || is_combining_mark(c))
            && !is_exempt_domain(domain)
            && !is_allowed(&text[at - local..at], domain, allowed)
    })
}

fn has_api_key(text: &str) -> bool {
    KEY_PREFIXES.iter().any(|(prefix, min)| {
        text.match_indices(prefix).any(|(i, _)| {
            let starts = text[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '_' | '-')));
            starts
                && text[i + prefix.len()..]
                    .chars()
                    .take_while(|c| is_key_char(*c))
                    .count()
                    >= *min
        })
    })
}

fn has_private_key(text: &str) -> bool {
    text.match_indices("-----BEGIN ").any(|(i, _)| {
        text[i..]
            .lines()
            .next()
            .is_some_and(|line| line.contains("PRIVATE KEY-----"))
    })
}

fn has_secret_assignment(text: &str) -> bool {
    let lower = text.to_ascii_lowercase(); // same byte offsets as `text`
    SECRET_KEYS.iter().any(|key| {
        lower.match_indices(key).any(|(i, _)| {
            let mut rest = &text[i + key.len()..];
            let quoted = rest.starts_with(['"', '\'']);
            if quoted {
                rest = &rest[1..];
            }
            rest = rest.trim_start_matches([' ', '\t']);
            // `key=value`; `"key": "value"` only when the key itself was quoted
            let Some(rest) = rest
                .strip_prefix('=')
                .or_else(|| rest.strip_prefix(':').filter(|_| quoted))
            else {
                return false;
            };
            let rest = rest.trim_start_matches([' ', '\t']);
            let rest = rest.strip_prefix(['"', '\'']).unwrap_or(rest);
            rest.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/' | '=' | '.'))
                .count()
                >= MIN_SECRET_VALUE
        })
    })
}

/// The kinds of watched word, e-mail address and secret-like string `text` holds: each kind at most
/// once, in a fixed order, so the same text always gives the same list. The values are not returned.
/// Scan the text before [`redact_watched_words`] takes the words out.
pub fn scan_findings(text: &str, lists: &PrivateLists) -> Vec<FindingKind> {
    let watched = matches!(redact_watched_words(text, lists.words), Cow::Owned(_));
    [
        (FindingKind::WatchedWord, watched),
        (FindingKind::Email, has_email(text, lists.allowed_emails)),
        (FindingKind::ApiKey, has_api_key(text)),
        (FindingKind::PrivateKey, has_private_key(text)),
        (FindingKind::SecretAssignment, has_secret_assignment(text)),
    ]
    .into_iter()
    .filter_map(|(kind, found)| found.then_some(kind))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn redact(text: &str) -> String {
        redact_home_paths(text, &[]).into_owned()
    }

    #[test]
    fn windows_backslash_and_slash_any_drive() {
        assert_eq!(redact(r"open C:\Users\anna\src\a.rs now"), r"open ~\src\a.rs now");
        assert_eq!(redact("open C:/Users/anna/src/a.rs now"), "open ~/src/a.rs now");
        assert_eq!(redact(r"D:\Users\anna\x"), r"~\x");
        assert_eq!(redact(r"c:\users\anna\x"), r"~\x");
        assert_eq!(redact(r"\\?\C:\Users\anna\x"), r"\\?\~\x");
        assert_eq!(
            redact(r"C:\\Users\\anna\\x"),
            r"~\\x",
            "doubled backslashes of a quoted command"
        );
    }

    #[test]
    fn unix_and_mac_homes() {
        assert_eq!(redact("cat /home/anna/.ssh/config"), "cat ~/.ssh/config");
        assert_eq!(redact("cat /Users/anna/Library/x"), "cat ~/Library/x");
        assert_eq!(redact("PATH=/usr/bin:/home/anna/bin"), "PATH=/usr/bin:~/bin");
        assert_eq!(redact("\"/home/anna/x\" and '/home/anna/y'"), "\"~/x\" and '~/y'");
        assert_eq!(redact("see file:///home/anna/x"), "see file://~/x");
    }

    #[test]
    fn git_bash_and_wsl_forms() {
        assert_eq!(redact("cd /c/Users/anna/proj"), "cd ~/proj");
        assert_eq!(redact("cd /mnt/d/Users/anna/proj"), "cd ~/proj");
    }

    /// macOS spells a file name with combining marks: the account name must go whole.
    #[test]
    fn a_decomposed_account_name_goes_whole() {
        assert_eq!(redact("cat /Users/Mu\u{308}ller/x"), "cat ~/x");
        assert_eq!(redact("in /home/Zoe\u{308}, ok"), "in ~, ok");
        assert_eq!(redact("C:\\Users\\Max Mu\u{308}ller\\x"), r"~\x");
    }

    #[test]
    fn the_8_3_short_form_counts() {
        assert_eq!(
            redact(r"C:\Users\RUNNER~1\AppData\Local\Temp\x"),
            r"~\AppData\Local\Temp\x"
        );
        assert_eq!(redact("/home/RUNNER~1/x"), "~/x");
    }

    #[test]
    fn a_name_with_spaces_goes_whole_when_a_separator_closes_it() {
        assert_eq!(redact(r"C:\Users\Max Muster\Desktop\a.txt"), r"~\Desktop\a.txt");
        assert_eq!(redact("C:/Users/Zoë Müller/a"), "~/a");
        // not closed by a separator: only the first word is the name, the prose stays
        assert_eq!(redact(r"the dir C:\Users\anna is big"), "the dir ~ is big");
        assert_eq!(redact(r"C:\Users\anna and D:\work"), r"~ and D:\work");
    }

    /// Prose after a home path must survive, also when a separator follows it further on.
    #[test]
    fn a_spaced_name_never_swallows_prose_up_to_the_next_separator() {
        assert_eq!(
            redact("files in C:\\Users\\anna and src/lib.rs"),
            "files in ~ and src/lib.rs"
        );
        assert_eq!(redact(r"C:\Users\anna and src\lib.rs"), r"~ and src\lib.rs");
        assert_eq!(redact(r"C:\Users\anna in the repo\x"), r"~ in the repo\x");
        // the closing separator must be the one that follows `Users`, and later words are capitalised
        assert_eq!(redact(r"C:\Users\Eva Maria Muster\Desktop"), r"~\Desktop");
        assert_eq!(redact("C:/Users/Max Muster/x"), "~/x");
        assert_eq!(
            redact(r"C:\Users\Max Muster/x"),
            r"~ Muster/x",
            "mixed separators: only the first word"
        );
    }

    #[test]
    fn a_trailing_period_is_not_part_of_the_name() {
        assert_eq!(redact("it lives in /home/anna."), "it lives in ~.");
        assert_eq!(redact("in /home/john.doe/x, ok"), "in ~/x, ok");
    }

    #[test]
    fn the_current_users_home_is_rewritten_in_every_spelling() {
        let homes = [r"D:\Dev\me\"];
        let r = |t: &str| redact_home_paths(t, &homes).into_owned();
        assert_eq!(r(r"D:\Dev\me\proj\a.rs"), r"~\proj\a.rs");
        assert_eq!(r("D:/Dev/me/proj/a.rs"), "~/proj/a.rs");
        assert_eq!(r("d:\\dev\\ME\\proj"), "~\\proj");
        assert_eq!(r("/d/Dev/me/proj"), "~/proj");
        assert_eq!(r("home is D:\\Dev\\me."), "home is ~.");
        // another account whose name starts the same is not the current user's home
        assert_eq!(r(r"D:\Dev\mel\x"), r"D:\Dev\mel\x");
        assert_eq!(r(r"D:\Dev\me2\x"), r"D:\Dev\me2\x");
        let posix = redact_home_paths("cd /srv/people/kim/x", &["/srv/people/kim"]);
        assert_eq!(posix, "cd ~/x");
    }

    #[test]
    fn a_root_or_empty_home_is_ignored() {
        for home in ["", "/", "C:", r"C:\", " "] {
            let t = r"keep /usr/lib and C:\Windows\x";
            assert_eq!(redact_home_paths(t, &[home]), t, "{home:?}");
        }
    }

    #[test]
    fn paths_outside_a_home_directory_are_left_alone() {
        for t in [
            r"C:\Windows\System32\cmd.exe",
            r"D:\Projects\widgets\x",
            "/usr/local/bin/klobuk",
            "/home/",
            "/home",
            "/Users/",
            r"C:\Users",
            r"C:\Users\",
            "src/home/anna/x",
            "/var/home/anna/x",
            r"xC:\Users\anna\x",
            "~/already/short",
            "see /homework/anna",
        ] {
            assert_eq!(redact(t), t, "{t}");
        }
    }

    #[test]
    fn text_without_paths_is_borrowed_and_unchanged() {
        for t in ["", "plain text, nothing here", "ünïcode — ok ✓", "a/b and c\\d"] {
            let out = redact_home_paths(t, &["/home/anna"]);
            assert!(matches!(out, Cow::Borrowed(_)), "{t}");
            assert_eq!(out, t);
        }
    }

    #[test]
    fn a_path_that_appears_several_times_is_rewritten_every_time() {
        let t = r"C:\Users\anna\a and C:\Users\anna\b, again C:/Users/anna/c; /home/anna/d /home/ben/e";
        assert_eq!(redact(t), r"~\a and ~\b, again ~/c; ~/d ~/e");
        let twice = redact_home_paths("/srv/u/x /srv/u/y", &["/srv/u"]);
        assert_eq!(twice, "~/x ~/y");
    }

    #[test]
    fn the_result_is_stable_when_applied_again() {
        let once = redact(r"C:\Users\anna\a /home/ben/b");
        assert_eq!(redact(&once), once);
    }

    // ---- findings ----

    fn kinds(t: &str) -> Vec<&'static str> {
        scan_findings(t, &PrivateLists::default())
            .into_iter()
            .map(FindingKind::label)
            .collect()
    }

    fn kinds_with(t: &str, words: &[&str], allowed: &[&str]) -> Vec<&'static str> {
        let lists = PrivateLists {
            words,
            allowed_emails: allowed,
        };
        scan_findings(t, &lists)
            .into_iter()
            .map(FindingKind::label)
            .collect()
    }

    #[test]
    fn real_addresses_are_found() {
        assert_eq!(kinds("write to anna.k@corp.io please"), ["email"]);
        assert_eq!(kinds("<dev+tag@mail.co.uk>"), ["email"]);
        assert_eq!(kinds("a@b.com: thanks"), ["email"]);
    }

    #[test]
    fn noreply_example_and_fixture_addresses_do_not_warn() {
        for t in [
            "12345+anna@users.noreply.github.com",
            "t@example.com",
            "x@sub.example.com",
            "t@example.org",
            "t@x",
            "a@b",
            "git@github.com:acme/widgets.git",
            "serde@1.0.200",
            "install @types/node@20.1",
            "no address here",
        ] {
            assert!(kinds(t).is_empty(), "{t}: {:?}", kinds(t));
        }
    }

    #[test]
    fn well_known_key_prefixes_are_found() {
        for t in [
            "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0abcdefghijklmnop",
            "AKIAIOSFODNN7EXAMPLE",
            "xoxb-123456789012-abcdef",
        ] {
            assert_eq!(kinds(t), ["api-key"], "{t}");
        }
        for t in [
            "sk-short",
            "disk-usage-report-for-all-nodes-today",
            "ghp_short",
            "task-queue-management-system",
        ] {
            assert!(kinds(t).is_empty(), "{t}");
        }
    }

    #[test]
    fn a_pem_private_key_header_is_found() {
        assert_eq!(kinds("-----BEGIN RSA PRIVATE KEY-----\nMIIE"), ["private-key"]);
        assert_eq!(kinds("-----BEGIN OPENSSH PRIVATE KEY-----"), ["private-key"]);
        assert!(kinds("-----BEGIN CERTIFICATE-----").is_empty());
        assert!(kinds("-----BEGIN PUBLIC KEY-----").is_empty());
    }

    #[test]
    fn long_values_after_secret_names_are_found() {
        for t in [
            "token=abcdef0123456789abcdef",
            "PASSWORD = hunter2hunter2hunter2",
            "export GITHUB_TOKEN=Zm9vYmFyYmF6cXV4MTIzNDU2",
            "api_key='abcdef0123456789abcd'",
            r#"{"token": "abcdef0123456789abcdef"}"#,
            "https://x.test/?apikey=abcdef0123456789abcd&b=1",
        ] {
            assert_eq!(kinds(t), ["secret-assignment"], "{t}");
        }
        for t in [
            "token=short",
            "password=",
            "max_tokens=100000000000000000",
            "token: refreshed_successfully_now_ok",
            "password=${PASSWORD_FROM_ENV_VARIABLE}",
            "the token is rotated daily",
        ] {
            assert!(kinds(t).is_empty(), "{t}: {:?}", kinds(t));
        }
    }

    #[test]
    fn each_kind_is_reported_once_in_a_fixed_order() {
        let t = "a@corp.io b@corp.io token=abcdef0123456789abcdef sk-abcdefghijklmnopqrstuvwxyz";
        assert_eq!(kinds(t), ["email", "api-key", "secret-assignment"]);
        let lists = PrivateLists::default();
        assert_eq!(scan_findings(t, &lists), scan_findings(t, &lists));
    }

    #[test]
    fn a_finding_never_holds_the_value() {
        // FindingKind has no payload, so there is nothing to print: pin the label set
        let all = [
            FindingKind::WatchedWord,
            FindingKind::Email,
            FindingKind::ApiKey,
            FindingKind::PrivateKey,
            FindingKind::SecretAssignment,
        ];
        let labels: Vec<_> = all.iter().map(|k| k.label()).collect();
        assert_eq!(
            labels,
            [
                "watched-word",
                "email",
                "api-key",
                "private-key",
                "secret-assignment"
            ]
        );
    }

    // ---- watched words ----

    fn watch(text: &str, words: &[&str]) -> String {
        redact_watched_words(text, words).into_owned()
    }

    #[test]
    fn a_watched_word_is_replaced_whole_and_ignoring_case() {
        assert_eq!(
            watch("Anna, ANNA's and anna.", &["anna"]),
            "[redacted], [redacted]'s and [redacted]."
        );
        assert_eq!(
            watch("Hi anna", &["ANNA"]),
            "Hi [redacted]",
            "the entry's case does not matter either"
        );
        assert_eq!(watch("by anna.k@corp.io", &["anna"]), "by [redacted].k@corp.io");
        assert_eq!(
            watch("anna_k and anna-maria", &["anna"]),
            "[redacted]_k and [redacted]-maria"
        );
    }

    /// The point of the whole-word rule: a longer word, or a domain that holds the word, stays.
    #[test]
    fn longer_words_and_domains_that_contain_the_word_are_untouched() {
        for t in [
            "annals of history",
            "see annalsk.example",
            "write to bob@annalsk.example",
            "banna and hanna",
            "anna2 and 2anna",
            "annalena",
        ] {
            let out = redact_watched_words(t, &["anna"]);
            assert!(matches!(out, Cow::Borrowed(_)), "{t}");
            assert_eq!(out, t);
        }
        // a whole label of a domain is still the word
        assert_eq!(
            watch("mail anna.example.org", &["anna"]),
            "mail [redacted].example.org"
        );
    }

    #[test]
    fn unicode_letters_match_ignoring_case_and_bound_the_word() {
        assert_eq!(
            watch("Łukasz i ŁUKASZ, łukasz.", &["łukasz"]),
            "[redacted] i [redacted], [redacted]."
        );
        assert_eq!(watch("Zoë and ZOË", &["zoë"]), "[redacted] and [redacted]");
        for t in ["Łukaszewski", "éanna", "Annaé", "Żółć"] {
            assert_eq!(watch(t, &["łukasz", "anna"]), t, "{t}");
        }
        // a combining mark glued to the word makes it another word
        assert_eq!(watch("zoe\u{308}", &["zoe"]), "zoe\u{308}");
        // lowercasing that grows the text (İ becomes i + a dot) does not shift the replacement
        assert_eq!(watch("x İ y", &["i\u{307}"]), "x [redacted] y");
    }

    #[test]
    fn every_word_gets_the_same_marker_whatever_its_length() {
        let out = watch("anna and kowalczyk-nowak", &["anna", "kowalczyk"]);
        assert_eq!(out, "[redacted] and [redacted]-nowak");
        assert_eq!(WATCH_MARKER, "[redacted]");
    }

    #[test]
    fn an_entry_of_several_words_wins_over_its_first_word() {
        assert_eq!(
            watch("Anna Maria Kowal", &["anna", "anna maria"]),
            "[redacted] Kowal"
        );
        assert_eq!(
            watch("Anna  Maria", &["anna maria"]),
            "Anna  Maria",
            "inner spacing must match"
        );
    }

    #[test]
    fn an_entry_that_is_not_a_word_needs_no_boundary_on_that_side() {
        assert_eq!(watch("mail <x>@host", &["<x>"]), "mail [redacted]@host");
        assert_eq!(watch("a.b-c and a.b-cd", &["a.b-c"]), "[redacted] and a.b-cd");
    }

    #[test]
    fn blank_entries_and_an_empty_list_change_nothing() {
        for words in [&[][..], &[""][..], &["  ", "\t"][..]] {
            let out = redact_watched_words("anna was here", words);
            assert!(matches!(out, Cow::Borrowed(_)), "{words:?}");
            assert_eq!(out, "anna was here");
        }
        assert_eq!(
            watch("anna", &["", " anna "]),
            "[redacted]",
            "entries are trimmed"
        );
    }

    #[test]
    fn redaction_is_deterministic_and_stable_when_applied_again() {
        let words = ["anna", "kowalczyk", "anna"];
        let once = watch("Anna Kowalczyk wrote; anna again", &words);
        assert_eq!(once, "[redacted] [redacted] wrote; [redacted] again");
        assert_eq!(watch(&once, &words), once);
        assert_eq!(
            watch("kowalczyk anna", &words),
            watch("kowalczyk anna", &["kowalczyk", "anna"])
        );
    }

    #[test]
    fn a_watched_word_is_reported_once_and_never_by_value() {
        let words = ["anna"];
        assert_eq!(kinds_with("anna and Anna", &words, &[]), ["watched-word"]);
        assert!(kinds_with("annals", &words, &[]).is_empty());
        assert!(kinds_with("anna", &[], &[]).is_empty());
        assert_eq!(
            kinds_with("anna@corp.io token=abcdef0123456789abcdef", &words, &[]),
            ["watched-word", "email", "secret-assignment"]
        );
    }

    // ---- Unicode forms of a watched word ----

    /// One invented name (Zędwiń) precomposed, decomposed, mixed both ways, and in capitals.
    const FORMS: &[&str] = &[
        "Z\u{119}dwi\u{144}",
        "Ze\u{328}dwin\u{301}",
        "Z\u{119}dwin\u{301}",
        "Ze\u{328}dwi\u{144}",
        "Z\u{118}DWI\u{143}",
        "ZE\u{328}DWIN\u{301}",
    ];

    #[test]
    fn a_watched_word_is_found_in_every_unicode_form_of_entry_and_text() {
        for entry in FORMS {
            for word in FORMS {
                let text = format!("Ask {word}, now");
                assert_eq!(
                    watch(&text, &[entry]),
                    "Ask [redacted], now",
                    "entry {entry:?} against text {word:?}"
                );
            }
        }
    }

    #[test]
    fn the_order_of_two_marks_on_one_letter_does_not_matter() {
        // a with an acute above and a dot below, spelled four ways
        let forms = [
            "\u{1ea1}\u{301}",
            "\u{e1}\u{323}",
            "a\u{301}\u{323}",
            "a\u{323}\u{301}",
        ];
        for entry in forms {
            for word in forms {
                let entry = format!("q{entry}rbel");
                let text = format!("by q{word}rbel.");
                assert_eq!(watch(&text, &[&entry]), "by [redacted].", "{entry:?} {text:?}");
            }
        }
    }

    #[test]
    fn full_case_folding_covers_pairs_that_lowercasing_misses() {
        // sharp s folds to "ss"; the long s and the fi ligature fold to plain letters
        for (entry, word) in [
            ("gro\u{df}mut", "GROSSMUT"),
            ("grossmut", "Gro\u{df}mut"),
            ("GROSSMUT", "GRO\u{1e9e}MUT"),
            ("wasp", "wa\u{17f}p"),
            ("finwick", "\u{fb01}nwick"),
        ] {
            let text = format!("({word})");
            assert_eq!(watch(&text, &[entry]), "([redacted])", "{entry:?} {word:?}");
        }
        // half of a folded letter is not a match
        assert_eq!(watch("gro\u{df}", &["gros"]), "gro\u{df}");
    }

    #[test]
    fn the_replaced_span_is_the_word_with_its_marks_and_nothing_else() {
        let text = "e\u{301}: (Ze\u{328}dwin\u{301}) \u{17c}e\u{301} Ze\u{328}dwin\u{301}";
        assert_eq!(
            watch(text, &["z\u{119}dwi\u{144}"]),
            "e\u{301}: ([redacted]) \u{17c}e\u{301} [redacted]"
        );
    }

    #[test]
    fn decomposed_text_without_a_hit_is_borrowed_and_byte_identical() {
        for t in [
            "Ze\u{328}dwin\u{301}ski",
            "a\u{301}\u{323} and \u{212b}ngstrom",
            "\u{301}leading mark, \u{ac00} hangul",
        ] {
            let out = redact_watched_words(t, &["z\u{119}dwi\u{144}", "\u{c5}ng"]);
            assert!(matches!(out, Cow::Borrowed(_)), "{t:?}");
            assert_eq!(out.as_bytes(), t.as_bytes());
        }
    }

    #[test]
    fn the_whole_word_rule_holds_in_both_forms() {
        // the unmarked entry is another word than the same letters with a mark, in either form
        for t in ["zedwin\u{301}", "zedwi\u{144}", "ze\u{328}dwin", "z\u{119}dwin"] {
            assert_eq!(watch(t, &["zedwin"]), t, "{t:?}");
        }
        // inside a longer word, also next to a decomposed letter
        for t in [
            "Ze\u{328}dwin\u{301}ski",
            "oZe\u{328}dwin\u{301}",
            "e\u{301}Ze\u{328}dwin\u{301}",
            "Ze\u{328}dwin\u{301}e\u{301}",
        ] {
            assert_eq!(watch(t, &["Z\u{119}dwi\u{144}"]), t, "{t:?}");
        }
        // a marked entry does not match the unmarked letters
        assert_eq!(watch("zedwin", &["z\u{119}dwi\u{144}"]), "zedwin");
    }

    /// A variation selector only picks a glyph: it does not make another word, and it goes with the
    /// letter it follows.
    #[test]
    fn a_variation_selector_does_not_hide_a_word() {
        assert_eq!(watch("zedwin\u{fe0f}!", &["zedwin"]), "[redacted]!");
        assert_eq!(watch("zed\u{fe0e}win", &["zedwin"]), "[redacted]");
        assert_eq!(
            watch("\u{2602}\u{fe0f}zedwin", &["zedwin"]),
            "\u{2602}\u{fe0f}[redacted]"
        );
    }

    /// Characters whose normalization or folding is not one to one: marks in every order, U+0345
    /// (a mark that folds to a letter), composed marks, Hangul jamo, a variation selector.
    const TRICKY: &[char] = &[
        'a', 'e', ' ', '\u{e9}', '\u{301}', '\u{323}', '\u{345}', '\u{1fc3}', '\u{344}', '\u{f73}',
        '\u{ac00}', '\u{1161}', '\u{11a8}', '\u{df}', '\u{130}', '\u{212b}', '\u{fe0f}',
    ];

    proptest! {
        /// The matcher folds cluster by cluster; that must give what folding the whole text gives.
        #[test]
        fn folding_by_cluster_equals_folding_the_whole_text(
            chars in proptest::collection::vec(proptest::sample::select(TRICKY.to_vec()), 0..16),
        ) {
            let text: String = chars.into_iter().collect();
            prop_assert_eq!(Folded::new(&text).chars, fold(&text));
        }
    }

    #[test]
    fn a_decomposed_hit_gives_both_the_marker_and_the_warning() {
        let words = ["z\u{119}dwi\u{144}"];
        let text = "ask Ze\u{328}dwin\u{301}";
        assert_eq!(watch(text, &words), "ask [redacted]");
        assert_eq!(kinds_with(text, &words, &[]), ["watched-word"]);
    }

    // ---- the e-mail allow list ----

    #[test]
    fn the_allow_list_matches_in_every_unicode_form_and_case() {
        for (entry, text) in [
            ("j\u{f3}zef@corp.example", "Jo\u{301}zef@corp.example"),
            ("jo\u{301}zef@corp.example", "J\u{d3}ZEF@corp.example"),
            ("z\u{f3}\u{142}w.example", "a@zo\u{301}\u{142}w.example"),
            ("@Zo\u{301}\u{142}w.example", "a@z\u{f3}\u{142}w.example."),
            ("strasse@corp.example", "stra\u{df}e@corp.example"),
        ] {
            assert!(kinds_with(text, &[], &[entry]).is_empty(), "{entry:?} {text:?}");
        }
    }

    #[test]
    fn an_address_with_other_letters_warns_unless_it_is_the_allowed_one() {
        // the whole local part is compared, not the ASCII tail after the last accented letter
        for allowed in ["zef@corp.example", "jozef@corp.example"] {
            for t in ["j\u{f3}zef@corp.example", "jo\u{301}zef@corp.example"] {
                assert_eq!(kinds_with(t, &[], &[allowed]), ["email"], "{t:?}");
            }
        }
        // a domain with accented letters is an address too, in either form
        for t in [
            "a@biuro.z\u{f3}\u{142}w.example",
            "a@biuro.zo\u{301}\u{142}w.example",
        ] {
            assert_eq!(kinds_with(t, &[], &[]), ["email"], "{t:?}");
        }
    }

    #[test]
    fn an_allowed_address_or_whole_domain_does_not_warn() {
        let allowed = ["me@corp.example", "Team.Example"];
        assert!(kinds_with("ping ME@corp.example now", &[], &allowed).is_empty());
        assert!(kinds_with("a@team.example and b@TEAM.example.", &[], &allowed).is_empty());
        assert!(kinds_with("c@x.team.example", &[], &["@x.team.example"]).is_empty());
    }

    #[test]
    fn the_allow_list_is_not_wider_than_its_entries() {
        let allowed = ["me@corp.example", "team.example"];
        // another mailbox on a domain that is allowed only as one address
        assert_eq!(kinds_with("you@corp.example", &[], &allowed), ["email"]);
        // a subdomain of an allowed domain is another domain
        assert_eq!(kinds_with("a@mail.team.example", &[], &allowed), ["email"]);
        // a domain that merely ends with the allowed one
        assert_eq!(kinds_with("a@myteam.example", &[], &allowed), ["email"]);
        // one allowed and one not in the same text still warns
        assert_eq!(
            kinds_with("me@corp.example, you@corp.example", &[], &allowed),
            ["email"]
        );
        // blank and bare-@ entries allow nothing
        assert_eq!(kinds_with("a@corp.io", &[], &["", "@", " "]), ["email"]);
    }

    #[test]
    fn the_built_in_allowances_stay_with_an_allow_list_in_force() {
        let allowed = ["me@corp.example"];
        for t in [
            "12345+anna@users.noreply.github.com",
            "t@example.com",
            "x@sub.example.org",
        ] {
            assert!(kinds_with(t, &[], &allowed).is_empty(), "{t}");
        }
    }
}
