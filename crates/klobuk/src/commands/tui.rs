//! `klobuk tui [--once] [--view <board|agents|inbox|queue|log>] [--serve]`
//!
//! `--serve` makes sure a loop runs before the TUI opens: it attaches to the running one, or starts
//! `klobuk serve --dispatch` in a Herdr workspace of its own (see `commands::serve::start_loop`). A
//! start that fails does not fail the TUI: it opens and says what to run by hand.

use klobuk_store::serve_pulse::ServeMode;
use serde::Serialize;

use crate::cli::{Cli, TuiArgs};
use crate::commands::serve::{look_at_loop, loop_is_up, start_loop, MANUAL_START};
use crate::ctx::Ctx;
use crate::output::{AppError, Rendered};
use crate::tui::{self, app::View, LoopNote};

#[derive(Serialize)]
struct Frame {
    frame: String,
    /// What `--serve` found or did.
    #[serde(rename = "loop", skip_serializing_if = "Option::is_none")]
    serve: Option<String>,
}

/// Attaches to the loop that runs, or starts one.
fn ensure_loop(ctx: &Ctx) -> LoopNote {
    let text = |text: String| LoopNote {
        text,
        started_in: None,
    };
    if loop_is_up(&ctx.root) {
        let (pulse, _) = look_at_loop(&ctx.root);
        return text(match pulse {
            Some(p) if p.mode == ServeMode::Observe => format!(
                "a loop without --dispatch already runs (pid {}); X stops it, then S starts one that dispatches",
                p.pid
            ),
            Some(p) => format!("attached to the running loop (pid {})", p.pid),
            None => "attached to the loop that is starting".into(),
        });
    }
    let started = klobuk_runtime::loop_host_from_config(&ctx.config.worker.runtime, &ctx.root)
        .map_err(|e| format!("Herdr is not available ({e}); run `{MANUAL_START}` in a separate terminal"))
        .and_then(|host| start_loop(&ctx.root, host.as_ref()).map_err(|e| e.message));
    match started {
        Ok(ws) => LoopNote {
            text: format!("starting the loop in Herdr workspace {}", ws.workspace_id),
            started_in: Some(ws.workspace_id),
        },
        Err(message) => text(message),
    }
}

pub fn run(cli: &Cli, a: &TuiArgs) -> Result<Rendered, AppError> {
    let view =
        match &a.view {
            Some(v) => Some(View::parse(v).ok_or_else(|| {
                AppError::usage(format!("unknown view `{v}` (board|agents|inbox|queue|log)"))
            })?),
            None => None,
        };
    let ctx = Ctx::load(cli)?;
    let note = a.serve.then(|| ensure_loop(&ctx));
    if a.once {
        let text = tui::run_once(&ctx, view)?;
        let serve = note.map(|n| n.text);
        let shown = match &serve {
            Some(line) => format!("{line}\n{}", text.trim_end()),
            None => text.trim_end().to_string(),
        };
        return Rendered::new(&Frame { frame: text, serve }, shown);
    }
    if std::env::var("HERDR_ENV").ok().as_deref() != Some("1") && ctx.config.worker.runtime == "herdr" {
        eprintln!(
            "klobuk tui: not running inside a Herdr pane (HERDR_ENV != 1); agent focus will not work from here"
        );
    }
    tui::run_interactive(&ctx, view, note)?;
    Rendered::new(&serde_json::Value::Null, "")
}
