//! The `[commits]` rules: what a commit message has to look like, checked by verification.
//!
//! Pure: the caller reads the commits from git and hands them over.

use globset::{GlobBuilder, GlobMatcher};

use crate::config::CommitCfg;

/// The types a Conventional Commits subject may start with.
pub const TYPES: [&str; 11] = [
    "build", "chore", "ci", "docs", "feat", "fix", "perf", "refactor", "revert", "style", "test",
];

/// One commit the branch adds, as git reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// The abbreviated hash.
    pub hash: String,
    pub subject: String,
    /// The whole message, subject included.
    pub message: String,
}

/// The matcher of one `forbidden_trailers` pattern: a glob over the whole `Token: value` line, case ignored.
pub(crate) fn trailer_matcher(pattern: &str) -> Result<GlobMatcher, globset::Error> {
    Ok(GlobBuilder::new(pattern)
        .case_insensitive(true)
        .build()?
        .compile_matcher())
}

/// The trailers of `message` as `Token: value` lines: the `token:` lines of its last paragraph, never of
/// the subject, a folded value joined to one line. Wider than git, which drops a paragraph that mixes
/// prose and trailers: a forbidden trailer must not hide behind a line of text.
fn trailers(message: &str) -> Vec<String> {
    let lines: Vec<&str> = message.trim_end().lines().map(str::trim_end).collect();
    let Some(blank) = lines.iter().rposition(|l| l.is_empty()) else {
        return Vec::new();
    };
    let mut found: Vec<String> = Vec::new();
    let mut folding = false;
    for line in &lines[blank + 1..] {
        if folding && line.starts_with([' ', '\t']) {
            if let Some(last) = found.last_mut() {
                last.push(' ');
                last.push_str(line.trim_start());
            }
            continue;
        }
        let trailer = line.split_once(':').and_then(|(token, value)| {
            let token = token.trim_end();
            let is_token = !token.is_empty() && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
            is_token.then(|| format!("{token}: {}", value.trim()))
        });
        folding = trailer.is_some();
        found.extend(trailer);
    }
    found
}

/// `type: text` or `type(scope): text`, with an optional `!` before the colon; the type is one of [`TYPES`]
/// in any case, as the Conventional Commits specification asks.
fn is_conventional(subject: &str) -> bool {
    let Some((head, text)) = subject.split_once(": ") else {
        return false;
    };
    let head = head.strip_suffix('!').unwrap_or(head);
    let kind = match head.split_once('(') {
        None => head,
        Some((kind, rest)) => match rest.strip_suffix(')') {
            Some(scope) if !scope.trim().is_empty() && !scope.contains(['(', ')']) => kind,
            _ => return false,
        },
    };
    !text.trim().is_empty() && TYPES.iter().any(|t| t.eq_ignore_ascii_case(kind))
}

/// The rules that are on, one line each, for the briefs; empty when none is.
pub fn describe(rules: &CommitCfg) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(max) = rules.max_subject_chars {
        out.push(format!("the subject has at most {max} characters"));
    }
    if rules.conventional_subject {
        out.push(format!(
            "the subject follows Conventional Commits, `type(scope): text` or `type: text`, with one of the types {}",
            TYPES.join(", ")
        ));
    }
    if !rules.forbidden_trailers.is_empty() {
        let patterns: Vec<String> = rules
            .forbidden_trailers
            .iter()
            .map(|p| format!("`{p}`"))
            .collect();
        out.push(format!(
            "no trailer matches any of these patterns (case ignored, `*` is any text): {}",
            patterns.join(", ")
        ));
    }
    out
}

/// Every breach of `rules` by `commits`, one line each, naming the commit, the rule and its limit.
pub fn check(rules: &CommitCfg, commits: &[Commit]) -> Vec<String> {
    // a pattern that does not compile is refused when the config is loaded
    let forbidden: Vec<(&String, GlobMatcher)> = rules
        .forbidden_trailers
        .iter()
        .filter_map(|p| trailer_matcher(p).ok().map(|m| (p, m)))
        .collect();
    let mut out = Vec::new();
    for c in commits {
        let mut breach = |what: String| out.push(format!("commit {} \"{}\": {what}", c.hash, c.subject));
        let length = c.subject.chars().count();
        if let Some(max) = rules.max_subject_chars.filter(|max| length > *max as usize) {
            breach(format!(
                "the subject has {length} characters, [commits] max_subject_chars allows {max}"
            ));
        }
        if rules.conventional_subject && !is_conventional(&c.subject) {
            breach(format!(
                "[commits] conventional_subject asks for `type(scope): text` or `type: text`, type one of {}",
                TYPES.join(", ")
            ));
        }
        for trailer in trailers(&c.message) {
            if let Some((pattern, _)) = forbidden.iter().find(|(_, m)| m.is_match(&trailer)) {
                // the token only: the value may be a name or an address, and this text is exported
                let token = trailer.split(':').next().unwrap_or_default();
                breach(format!(
                    "its `{token}` trailer matches `{pattern}`, which [commits] forbidden_trailers forbids"
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(message: &str) -> Commit {
        Commit {
            hash: "1a2b3c4".into(),
            subject: message.lines().next().unwrap_or_default().into(),
            message: message.into(),
        }
    }

    fn breaches(rules: &CommitCfg, message: &str) -> Vec<String> {
        check(rules, &[commit(message)])
    }

    #[test]
    fn nothing_is_checked_while_every_rule_is_off() {
        let bad = format!("{}\n\nCo-Authored-By: Claude <a@example.com>", "x".repeat(200));
        assert!(breaches(&CommitCfg::default(), &bad).is_empty());
        assert!(describe(&CommitCfg::default()).is_empty());
    }

    #[test]
    fn a_subject_of_exactly_the_limit_passes_and_one_over_it_does_not() {
        let rules = CommitCfg {
            max_subject_chars: Some(10),
            ..CommitCfg::default()
        };
        // characters, not bytes
        assert!(breaches(&rules, &"ż".repeat(10)).is_empty());
        let found = breaches(&rules, &"ż".repeat(11));
        assert_eq!(found.len(), 1, "{found:?}");
        for part in ["1a2b3c4", "żżż", "11 characters", "max_subject_chars allows 10"] {
            assert!(found[0].contains(part), "{part}: {}", found[0]);
        }
    }

    #[test]
    fn scoped_and_unscoped_conventional_subjects_pass() {
        let rules = CommitCfg {
            conventional_subject: true,
            ..CommitCfg::default()
        };
        for good in [
            "feat: add the export",
            "fix(parser): keep empty rows",
            "refactor(core)!: drop the old field",
            "Docs: explain the setting",
        ] {
            assert!(breaches(&rules, good).is_empty(), "{good}");
        }
        for bad in [
            "add the export",
            "feature: add the export",
            "feat:add the export",
            "feat: ",
            "feat(): add",
            "feat(parser: add",
            "Revert \"feat: add the export\"",
        ] {
            let found = breaches(&rules, bad);
            assert_eq!(found.len(), 1, "{bad}: {found:?}");
            assert!(found[0].contains("conventional_subject"), "{}", found[0]);
        }
    }

    #[test]
    fn a_trailer_matches_without_regard_to_case_and_its_value_is_not_repeated() {
        let rules = CommitCfg {
            forbidden_trailers: vec!["Co-Authored-By:*claude*".into()],
            ..CommitCfg::default()
        };
        for message in [
            "feat: x\n\nco-authored-by: CLAUDE <bot@example.com>",
            "feat: x\r\n\r\nbody\r\n\r\nCo-authored-by:Claude <bot@example.com>\r\n",
            // prose in the same paragraph, and a folded value
            "feat: x\n\nGenerated with a tool\nCo-Authored-By: Claude <bot@example.com>",
            "feat: x\n\nCo-Authored-By: The\n  Claude Model <bot@example.com>\nReviewed-by: Sam",
        ] {
            let found = breaches(&rules, message);
            assert_eq!(found.len(), 1, "{message:?}: {found:?}");
            assert!(found[0].contains("`Co-Authored-By:*claude*`"), "{}", found[0]);
            assert!(!found[0].contains("example.com"), "{}", found[0]);
        }
        for clean in [
            "feat: x\n\nCo-Authored-By: Sam Doe <sam@example.com>",
            // not a trailer: the body above the last paragraph, and the subject itself
            "feat: x\n\nCo-Authored-By: Claude\n\nA closing remark.",
            "Co-Authored-By: Claude",
        ] {
            assert!(breaches(&rules, clean).is_empty(), "{clean:?}");
        }
    }

    #[test]
    fn every_breach_of_every_commit_is_listed() {
        let rules = CommitCfg {
            max_subject_chars: Some(5),
            conventional_subject: true,
            forbidden_trailers: vec!["Made-with:*".into()],
        };
        let found = check(
            &rules,
            &[commit("first one\n\nMade-with: x"), commit("second one")],
        );
        assert_eq!(found.len(), 5, "{found:?}");
        assert_eq!(describe(&rules).len(), 3);
    }
}
