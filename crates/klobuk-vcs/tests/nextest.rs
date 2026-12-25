//! The gate runner on cargo-nextest output. The two files under `fixtures/` are real runs of
//! `fixtures/nextest-sample` (see its `src/lib.rs`); the short outputs built here follow nextest's
//! own status lines, the status right-aligned in twelve columns.

use std::time::Duration;

use klobuk_core::GateSpec;
use klobuk_vcs::gates::{failed_tests, run_gates_with_pauses, FailedTest, LinkerLockPauses, TestBinary};
use klobuk_vcs::run_gates;

const FAILING: &str = include_str!("fixtures/nextest-failing.txt");
const PASSING: &str = include_str!("fixtures/nextest-passing.txt");
const FAILING_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/nextest-failing.txt");
const PASSING_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/nextest-passing.txt");

fn lib(name: &str) -> FailedTest {
    FailedTest {
        name: name.into(),
        binary: Some(TestBinary::Unit {
            krate: "notes".into(),
        }),
    }
}

fn search(name: &str) -> FailedTest {
    FailedTest {
        name: name.into(),
        binary: Some(TestBinary::Integration {
            file: "tests/search.rs".into(),
        }),
    }
}

/// The four failures of the recorded run, in the order nextest reported them.
fn recorded() -> Vec<FailedTest> {
    vec![
        search("prints_a_report_that_looks_like_output"),
        lib("tests::rejects_an_empty_title"),
        search("crashes_on_a_broken_index"),
        search("waits_for_the_index"),
    ]
}

/// A gate that prints a file and exits with `code`, then optionally stays alive.
fn replay(file: &str, code: i32, sleep_s: u32) -> GateSpec {
    let program = format!(
        "import sys, time; sys.stderr.buffer.write(open(sys.argv[1], 'rb').read()); \
         sys.stderr.flush(); time.sleep({sleep_s}); sys.exit({code})"
    );
    GateSpec {
        name: "test".into(),
        cmd: ["python", "-c", &program, file].map(String::from).to_vec(),
        timeout_s: 60,
        shell: None,
        slow_tests: None,
        slow_after_s: None,
        skip: None,
    }
}

/// Every failure counts, the timed-out test and the aborted one included, and nothing a test printed
/// is read as a failure (the recorded run prints a fake `failures:` list and a fake `FAIL` line).
#[test]
fn a_failing_run_names_every_failed_test_with_its_binary() {
    assert_eq!(failed_tests(FAILING), recorded());
}

#[test]
fn a_timed_out_test_is_a_failed_test() {
    let line = "     TIMEOUT [   2.088s] (6/6) notes::search waits_for_the_index\n";
    assert!(FAILING.contains(line), "the recorded run has a timeout");
    assert_eq!(failed_tests(line), vec![search("waits_for_the_index")]);
}

#[test]
fn a_passing_run_has_no_failed_tests() {
    assert_eq!(failed_tests(PASSING), vec![]);
}

#[test]
fn every_failing_status_counts_and_no_passing_one_does() {
    let failing = [
        "FAIL",
        "FAIL + LEAK",
        "XFAIL",
        "LEAK-FAIL",
        "TIMEOUT",
        "SIGSEGV",
        "ABORT",
        "ABORT SIG 40",
        "TRY 2 FAIL",
        "TRY 2 TMT",
        "TRY 2 SEGV",
        "FLKY-FL 2/2",
    ];
    for status in failing {
        let line = format!("{status:>12} [   1.000s] (  9/100) notes tests::t\n");
        assert_eq!(failed_tests(&line), vec![lib("tests::t")], "{status}");
        // the final summary of some versions has no counter
        let line = format!("{status:>12} [   1.000s] notes tests::t\n");
        assert_eq!(failed_tests(&line), vec![lib("tests::t")], "{status}, no counter");
    }
    for status in [
        "PASS",
        "LEAK",
        "SLOW",
        "SLOW + LEAK",
        "SLOW+TMPASS",
        "TIMEOUT-PASS",
        "TERMINATING",
        "Summary",
        "SETUP PASS",
    ] {
        let line = format!("{status:>12} [   1.000s] (  9/100) notes tests::t\n");
        assert_eq!(failed_tests(&line), vec![], "{status}");
    }
}

#[test]
fn a_retried_test_that_passed_in_the_end_is_not_failed() {
    let out = "  TRY 1 FAIL [   0.003s] notes tests::flaky\n\
               \x20 TRY 1 FAIL [   0.003s] notes tests::broken\n\
               \x20 TRY 2 PASS [   0.002s] notes tests::flaky\n\
               \x20 TRY 2 FAIL [   0.003s] notes tests::broken\n\
               \x20  FLAKY 2/2 [   0.002s] notes tests::flaky\n";
    assert_eq!(failed_tests(out), vec![lib("tests::broken")]);
}

/// Binary ids of nextest: the package alone is its library, `bin/`, `example/` and `bench/` name
/// the other targets, anything else is an integration test.
#[test]
fn a_binary_id_says_where_the_test_lives() {
    let unit = |krate: &str| Some(TestBinary::Unit { krate: krate.into() });
    let file = |f: &str| Some(TestBinary::Integration { file: f.into() });
    for (id, expected) in [
        ("notes-core", unit("notes-core")),
        ("notes::bin/notes-cli", unit("notes")),
        ("notes::search", file("tests/search.rs")),
        ("notes::example/demo", file("examples/demo.rs")),
        ("notes::bench/index", file("benches/index.rs")),
    ] {
        let line = format!("        FAIL [   1.000s] (1/1) {id} a::b\n");
        assert_eq!(failed_tests(&line)[0].binary, expected, "{id}");
    }
}

#[test]
fn the_same_test_name_in_two_binaries_is_listed_twice() {
    let out = "        FAIL [   1.000s] (1/2) notes tests::round_trip\n\
               \x20       FAIL [   1.000s] (2/2) store tests::round_trip\n";
    let names: Vec<_> = failed_tests(out).into_iter().map(|t| t.name).collect();
    assert_eq!(names, ["tests::round_trip", "tests::round_trip"]);
}

/// `CARGO_TERM_COLOR=always` makes nextest colour a piped run too.
#[test]
fn colored_status_lines_are_read() {
    let out = "\x1b[31;1m        FAIL\x1b[0m [   0.105s] (3/6) \x1b[35;1mnotes\x1b[0m \x1b[36mtests\x1b[0m\x1b[36m::\x1b[0m\x1b[34;1mrejects\x1b[0m\n";
    assert_eq!(failed_tests(out), vec![lib("tests::rejects")]);
}

/// The Queue and Inbox views and the BLOCKER read the `failures:` list at the end of the tail, so a
/// failed nextest run ends with one, also for the timed-out and the aborted test.
#[test]
fn the_tail_of_a_failed_gate_ends_with_the_list_of_failed_tests() {
    let dir = tempfile::tempdir().unwrap();
    let results = run_gates(&[replay(FAILING_FILE, 100, 0)], dir.path());
    assert!(!results[0].ok);
    let tail = &results[0].tail;
    let list = &tail[tail.find("[klobuk] failed tests").expect(tail)..];
    for t in recorded() {
        assert!(list.contains(&format!("\n    {}", t.name)), "{}: {list}", t.name);
    }
    assert!(!list.contains("not_a_test"), "{list}");
    // reading the tail again (foreign test detection) gives the same four tests
    let mut again = failed_tests(tail);
    again.sort_by(|a, b| a.name.cmp(&b.name));
    let mut expected = recorded();
    expected.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(again, expected, "{tail}");
    // the BLOCKER keeps the last 15 lines only
    let last: Vec<&str> = tail.lines().rev().take(15).collect();
    for t in recorded() {
        assert!(last.iter().any(|l| l.trim() == t.name), "{}: {tail}", t.name);
    }
}

#[test]
fn a_passing_gate_gets_no_list() {
    let dir = tempfile::tempdir().unwrap();
    let results = run_gates(&[replay(PASSING_FILE, 0, 0)], dir.path());
    assert!(results[0].ok);
    assert!(!results[0].tail.contains("failed tests"), "{}", results[0].tail);
}

#[test]
fn a_slow_status_line_counts_for_the_slow_test_limits() {
    let dir = tempfile::tempdir().unwrap();
    let mut gate = replay(FAILING_FILE, 100, 30);
    gate.slow_tests = Some(1);
    let results = run_gates(&[gate], dir.path());
    assert!(!results[0].ok);
    assert!(
        results[0]
            .tail
            .starts_with("gate `test` stopped: 1 test ran for more than 1 s:\nwaits_for_the_index\n"),
        "{}",
        results[0].tail
    );
}

/// nextest builds through cargo, so a scanner lock on a test executable reads the same way.
#[test]
fn a_linker_lock_while_nextest_builds_is_still_retried() {
    let dir = tempfile::tempdir().unwrap();
    let code = "import os, sys\n\
e = os.path.exists('ran'); open('ran', 'w').close()\n\
if e: sys.exit(0)\n\
print('LINK : fatal error LNK1104: cannot open file foo.exe', file=sys.stderr)\n\
print('error: command `cargo test --no-run --message-format json-render-diagnostics --workspace` exited with code 101', file=sys.stderr)\n\
sys.exit(101)";
    let gate = GateSpec {
        name: "test".into(),
        cmd: ["python", "-c", code].map(String::from).to_vec(),
        timeout_s: 60,
        shell: None,
        slow_tests: None,
        slow_after_s: None,
        skip: None,
    };
    let pauses = [Duration::from_millis(1)];
    let pauses = LinkerLockPauses {
        moved: &pauses,
        absent: &pauses,
    };
    let results = run_gates_with_pauses(&[gate], dir.path(), &pauses);
    assert!(results[0].ok, "{}", results[0].tail);
}
