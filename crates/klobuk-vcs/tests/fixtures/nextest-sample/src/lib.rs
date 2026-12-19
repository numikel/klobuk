//! An invented crate whose tests fail, hang and abort on purpose, to record real nextest output for
//! `tests/nextest.rs`. To record it again, from this directory:
//!
//! ```text
//! cargo nextest run              # ../nextest-failing.txt
//! cargo nextest run -E 'test(finds_by_word) + test(trims_the_title)'   # ../nextest-passing.txt
//! ```
//!
//! Each file is the run's stdout followed by its stderr, as the gate runner joins them, with the
//! directory of the crate replaced by `C:\work\notes`.

pub fn title(raw: &str) -> &str {
    raw.trim()
}

#[cfg(test)]
mod tests {
    #[test]
    fn trims_the_title() {
        assert_eq!(super::title("  milk  "), "milk");
    }

    #[test]
    fn rejects_an_empty_title() {
        assert_eq!(super::title("   "), "untitled");
    }
}
