//! What reviewers settled for the acceptance criteria, as the store keeps it.

use klobuk_core::*;
use klobuk_store::SqliteStore;

fn store() -> SqliteStore {
    let s = SqliteStore::open_in_memory().unwrap();
    s.init_repo("/r", "asf", "main").unwrap();
    s
}

fn criterion(text: &str) -> Acceptance {
    Acceptance {
        text: text.into(),
        verify: None,
        tick: None,
    }
}

fn tick(round: u32) -> Tick {
    Tick {
        check: Check {
            kind: CheckKind::Ran,
            detail: Some("cargo test export".into()),
        },
        round,
        at: "2026-12-22T14:05:00Z".into(),
        run_id: "01RUN".into(),
    }
}

fn issue_with(s: &SqliteStore, texts: &[&str]) -> Issue {
    s.create_issue(&NewIssue {
        title: "t".into(),
        acceptance: texts.iter().map(|t| criterion(t)).collect(),
        ..NewIssue::default()
    })
    .unwrap()
}

fn reviewed(results: &[(&str, Option<Tick>)]) -> Vec<Acceptance> {
    results
        .iter()
        .map(|(text, tick)| Acceptance {
            tick: tick.clone(),
            ..criterion(text)
        })
        .collect()
}

fn ticks(s: &SqliteStore, id: &IssueId) -> Vec<Option<Tick>> {
    let i = s.get_issue(id).unwrap().unwrap();
    i.acceptance.into_iter().map(|a| a.tick).collect()
}

#[test]
fn recording_ticks_writes_once_and_the_next_round_replaces_them() {
    let s = store();
    let i = issue_with(&s, &["a", "b"]);
    // matched by text, not by position
    let first = reviewed(&[("b", None), ("a", Some(tick(1)))]);
    assert!(s.record_ticks(&i.id, &first).unwrap());
    assert!(!s.record_ticks(&i.id, &first).unwrap());
    assert_eq!(ticks(&s, &i.id), [Some(tick(1)), None]);
    assert!(s.record_ticks(&i.id, &reviewed(&[("b", Some(tick(2)))])).unwrap());
    assert_eq!(ticks(&s, &i.id), [None, Some(tick(2))]);
}

#[test]
fn editing_the_criteria_keeps_the_ticks_of_unchanged_texts_only() {
    let s = store();
    let i = issue_with(&s, &["a", "b"]);
    s.record_ticks(&i.id, &reviewed(&[("a", Some(tick(1))), ("b", Some(tick(1)))]))
        .unwrap();
    let patch = IssuePatch {
        acceptance: Some(vec![criterion("new"), criterion("b changed"), criterion("a")]),
        ..IssuePatch::default()
    };
    s.update_issue(&i.id, &patch).unwrap();
    assert_eq!(ticks(&s, &i.id), [None, None, Some(tick(1))]);
}

#[test]
fn an_export_written_before_ticks_loads_and_is_written_back_without_the_field() {
    let s = store();
    let old = concat!(
        r#"{"kind":"meta","format":1,"prefix":"asf","next_seq":2,"exported_at":"2026-12-01T10:00:00Z"}"#,
        "\n",
        r#"{"kind":"issue","id":"asf-1","uid":"01J","title":"t","body":"","type":"task","status":"done","priority":2,"parent":null,"file_scope":[],"acceptance":[{"text":"a"},{"text":"b","verify":"make b"}],"estimate":null,"labels":[],"source":null,"created_at":"2026-12-01T10:00:00Z","updated_at":"2026-12-01T10:00:00Z","closed_at":null}"#,
        "\n"
    );
    s.import_jsonl(&mut old.as_bytes(), ImportMode::Upsert).unwrap();
    assert_eq!(ticks(&s, &"asf-1".parse().unwrap()), [None, None]);
    let mut out = Vec::new();
    s.export_jsonl(&mut out, &ExportOpts::default()).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains(r#""acceptance":[{"text":"a"},{"text":"b","verify":"make b"}]"#),
        "{out}"
    );
}

#[test]
fn ticks_survive_an_export_and_an_import() {
    let s = store();
    let i = issue_with(&s, &["a"]);
    s.record_ticks(&i.id, &reviewed(&[("a", Some(tick(2)))])).unwrap();
    let mut out = Vec::new();
    s.export_jsonl(&mut out, &ExportOpts::default()).unwrap();
    let other = store();
    other
        .import_jsonl(&mut out.as_slice(), ImportMode::Upsert)
        .unwrap();
    assert_eq!(ticks(&other, &i.id), [Some(tick(2))]);
}
