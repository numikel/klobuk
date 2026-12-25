//! `[[gate]] paths`: which changed files make a gate needed.

use klobuk_core::config::Config;
use klobuk_core::GateResult;

fn config(gate_extra: &str) -> Result<Config, klobuk_core::config::ConfigError> {
    Config::from_toml(&format!(
        "[repo]\nprefix = \"asf\"\n\n[[gate]]\nname = \"web\"\ncmd = [\"npm\", \"test\"]\n{gate_extra}"
    ))
}

fn files(list: &[&str]) -> Vec<String> {
    list.iter().map(|f| f.to_string()).collect()
}

#[test]
fn a_gate_without_paths_is_always_needed() {
    let gate = &config("").unwrap().gates[0];
    assert_eq!(gate.paths, None);
    assert_eq!(gate.skip_reason(Some(&files(&["docs/a.md"]))), None);
    assert_eq!(gate.skip_reason(Some(&[])), None);
    assert_eq!(gate.skip_reason(None), None);
}

#[test]
fn a_gate_with_paths_is_needed_only_for_a_matching_file() {
    let gate = &config("paths = [\"frontend/**\", \"package.json\"]\n")
        .unwrap()
        .gates[0];
    for matching in ["frontend/src/app.ts", "frontend/index.html", "package.json"] {
        assert_eq!(gate.skip_reason(Some(&files(&["docs/a.md", matching]))), None);
    }
    for other in [files(&["docs/a.md", "backend/frontend.py"]), files(&[])] {
        assert_eq!(
            gate.skip_reason(Some(&other)).as_deref(),
            Some("no changed file matches its paths: frontend/**, package.json")
        );
    }
}

#[test]
fn unknown_changed_files_make_every_gate_needed() {
    let gate = &config("paths = [\"frontend/**\"]\n").unwrap().gates[0];
    assert_eq!(gate.skip_reason(None), None);
}

#[test]
fn an_empty_list_and_a_broken_pattern_are_refused() {
    let empty = config("paths = []\n").unwrap_err().to_string();
    assert!(empty.contains("gate `web`: `paths` must list"), "{empty}");
    let broken = config("paths = [\"frontend/[\"]\n").unwrap_err().to_string();
    assert!(broken.contains("gate `web`: `paths`"), "{broken}");
    assert!(broken.contains("frontend/["), "{broken}");
}

#[test]
fn a_skipped_result_is_neither_passed_nor_failed() {
    let skipped = GateResult::skipped("web", "no changed file matches its paths: a/**");
    assert!(!skipped.ok && !skipped.failed());
    let json = serde_json::to_value(&skipped).unwrap();
    assert_eq!(json["ok"], false);
    assert_eq!(json["skipped"], "no changed file matches its paths: a/**");
    assert_eq!(serde_json::from_value::<GateResult>(json).unwrap(), skipped);
}

#[test]
fn a_result_stored_before_skips_existed_still_reads() {
    let old: GateResult =
        serde_json::from_str(r#"{"name":"fmt","ok":false,"exit_code":1,"duration_ms":5,"tail":""}"#).unwrap();
    assert_eq!(old.skipped, None);
    assert!(old.failed());
    assert!(!serde_json::to_string(&old).unwrap().contains("skipped"));
}
