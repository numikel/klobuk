//! `klobuk config show` and `klobuk config set <key> <value>`.
//!
//! `show` works on `.factory/config.toml` only. `set` is the text edit of
//! `klobuk_core::config_edit::set_key`, written back as UTF-8 without BOM and with LF endings, and only
//! when the edit succeeded — a refused key or value leaves the file byte-identical. A change of a
//! value is then recorded in the store ([`log_change`], shared with the TUI Config view).

use std::path::PathBuf;

use klobuk_core::config_edit::{apply_note, change_event, editable_keys, lookup, set_key};
use klobuk_core::{Config, IssueStore, StoreError};
use serde::Serialize;
use serde_json::Value;

use super::repo::{uncommitted, Uncommitted};
use crate::cli::{Cli, ConfigCmd};
use crate::ctx::{start_dir, Ctx, CONFIG_FILE, FACTORY_DIR};
use crate::git;
use crate::output::{AppError, ErrorCode, Rendered};

pub fn run(cli: &Cli, cmd: &ConfigCmd) -> Result<Rendered, AppError> {
    match cmd {
        ConfigCmd::Show => show(cli),
        ConfigCmd::Set { key, value } => set(cli, key, value),
    }
}

/// The repository root and the config file's text with the BOM dropped and line endings normalised to LF.
fn read_config(cli: &Cli) -> Result<(PathBuf, String), AppError> {
    let root = git::locate_root(&start_dir(cli)?)?;
    let path = root.join(FACTORY_DIR).join(CONFIG_FILE);
    if !path.exists() {
        return Err(AppError::not_found(format!(
            "no {FACTORY_DIR}/{CONFIG_FILE} in {} (run `klobuk repo init`)",
            root.display()
        )));
    }
    let raw = std::fs::read_to_string(&path)?;
    let text = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    Ok((root, text))
}

/// The value of the dotted `key` in `config`; `null` for an unset optional such as `worker.model`.
pub(crate) fn value_of(config: &Config, key: &str) -> Result<Value, AppError> {
    let root = serde_json::to_value(config).map_err(|e| AppError::new(ErrorCode::Backend, e.to_string()))?;
    Ok(lookup(&root, key).cloned().unwrap_or(Value::Null))
}

pub(crate) fn display(value: &Value) -> String {
    match value {
        Value::Null => "(unset)".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Records that `actor` changed `key` from `old` to `new`; a value that stayed records nothing.
pub(crate) fn log_change(
    store: &impl IssueStore,
    actor: &str,
    key: &str,
    old: &Value,
    new: &Value,
) -> Result<(), StoreError> {
    match change_event(key, old, new, actor) {
        Some(event) => store.append_event(&event).map(drop),
        None => Ok(()),
    }
}

#[derive(Serialize)]
struct KeyView {
    key: &'static str,
    value: Value,
    description: &'static str,
}

fn show(cli: &Cli) -> Result<Rendered, AppError> {
    let (_, text) = read_config(cli)?;
    let config = Config::from_toml(&text)?;
    let mut rows = Vec::new();
    for (key, description) in editable_keys() {
        rows.push(KeyView {
            key,
            value: value_of(&config, key)?,
            description,
        });
    }
    let width = rows.iter().map(|r| r.key.len()).max().unwrap_or(0);
    let human = rows
        .iter()
        .map(|r| format!("{:<width$}  {:<16}  {}", r.key, display(&r.value), r.description))
        .collect::<Vec<_>>()
        .join("\n");
    Rendered::new(&rows, human)
}

#[derive(Serialize)]
struct SetView {
    key: String,
    old: Value,
    new: Value,
    note: &'static str,
    /// Set when git tracks the config file and it differs from the last commit.
    uncommitted: Option<Uncommitted>,
}

fn set(cli: &Cli, key: &str, value: &str) -> Result<Rendered, AppError> {
    let (root, text) = read_config(cli)?;
    let old = value_of(&Config::from_toml(&text)?, key)?;
    let edited = set_key(&text, key, value)?;
    let config = Config::from_toml(&edited)?;
    let new = value_of(&config, key)?;
    // opened before the write: a store that cannot be opened refuses the change instead of losing its record
    let ctx = Ctx::load(cli)?;
    let file = format!("{FACTORY_DIR}/{CONFIG_FILE}");
    std::fs::write(root.join(&file), edited.as_bytes())?;
    // the file is written: a failed record is said, it does not fail the command
    if let Err(e) = log_change(&ctx.store, &ctx.author(), key, &old, &new) {
        eprintln!("klobuk: the change of {key} is saved but not logged: {e}");
    }
    // the file is written: a failed check is said, it does not fail the command
    let uncommitted = match uncommitted(&root, &config, &[]) {
        Ok(found) => found.and_then(|u| u.only(|f| f == file)),
        Err(e) => {
            eprintln!("klobuk: cannot check whether {file} is committed: {}", e.message);
            None
        }
    };
    // The same sentence the TUI Config view shows, so the two cannot disagree.
    let note = apply_note(key);
    let mut human = format!("{key}: {} -> {}\n{note}", display(&old), display(&new));
    if let Some(u) = &uncommitted {
        human.push_str(&format!("\n{}", u.message));
    }
    Rendered::new(
        &SetView {
            key: key.to_string(),
            old,
            new,
            note,
            uncommitted,
        },
        human,
    )
}
