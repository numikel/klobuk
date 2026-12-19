#[test]
fn finds_by_word() {
    assert_eq!(notes::title(" bread "), "bread");
}

#[test]
fn waits_for_the_index() {
    println!("waiting for the index");
    std::thread::sleep(std::time::Duration::from_secs(30));
}

#[test]
fn crashes_on_a_broken_index() {
    std::process::abort();
}

/// Its captured output looks like a libtest failure list and a nextest status line.
#[test]
fn prints_a_report_that_looks_like_output() {
    println!("failures:");
    println!("    not_a_test");
    println!("        FAIL [   0.001s] notes::search not_a_test_either");
    panic!("the report does not match");
}
