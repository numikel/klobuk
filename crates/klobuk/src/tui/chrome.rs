//! The frame around every view: the header line, the tab bar, the waiting banner, the rules, the key
//! hints in the footer and the too-small gate. Nothing else draws those rows; a view draws only the
//! area [`render`] hands it.
//!
//! Rows from the top: header, the usage limits or why the loop is paused, tabs, the banner (only while something needs the human and the view is
//! not the Now view, which lists it itself), a newer release of klobuk (only while one is known), a rule,
//! the view; from the bottom: a rule, then the hints.

use std::time::Duration;

use klobuk_store::serve_pulse::{LoopState, ServeMode};

use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Tabs};
use ratatui::{Frame, Terminal};

use super::app::{App, View};
use super::bindings::{footer_hints, Binding, ModeKind, Slot};
use super::overlays::{self, Mode, Screen};
use super::snapshot::{trunc, LoopInfo, Need, NeedSource, Snapshot};
use super::theme::{Mark, Theme};
use super::views::board;
use crate::commands::repo::{listed_first, Blocks, Uncommitted};
use crate::ctx::{CONFIG_FILE, FACTORY_DIR};

/// Smallest terminal the views are laid out for; below it one centred line says so.
pub const MIN_WIDTH: u16 = 80;
pub const MIN_HEIGHT: u16 = 20;

const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// The braille spinner frame for the app clock: one frame per 100 ms.
fn spinner(clock: Duration) -> char {
    SPINNER[(clock.as_millis() / 100) as usize % SPINNER.len()]
}

/// A horizontal rule across `width` columns.
pub fn rule(width: u16, theme: &Theme) -> Paragraph<'static> {
    Paragraph::new(Line::styled("─".repeat(width as usize), theme.dim()))
}

/// What the header adds to the loop segment: where the loop runs and in which mode, or why it stopped,
/// cut to `room` columns. Empty when there is no pulse to say it, or no room.
fn loop_detail(info: &LoopInfo, room: usize) -> String {
    if info.pid.is_none() {
        return String::new();
    }
    let text = match &info.state {
        LoopState::Stopped {
            reason: Some(reason), ..
        } => {
            // shorter than this, a cut reason says nothing
            if room < 12 {
                return String::new();
            }
            return trunc(&format!(": {reason}"), room);
        }
        LoopState::Running { mode, .. } => {
            let place = if info.workspace_id.is_some() {
                "herdr"
            } else {
                "terminal"
            };
            match mode {
                // the segment says `loop observe` already
                ServeMode::Observe if info.state.header() == "loop observe" => format!(" ({place})"),
                _ => format!(" ({}, {place})", mode.as_str()),
            }
        }
        _ => return String::new(),
    };
    if super::snapshot::text_width(&text) > room {
        String::new()
    } else {
        text
    }
}

/// The header: repo, branch, runtime health, workers, queue, how many things need the human and the
/// background action that runs (with a spinner). `width` is what the loop's detail may fill.
fn header_line(app: &App, width: usize) -> Line<'static> {
    let (s, t) = (&app.snap, &app.theme);
    let counts = s.run_counts();
    let runtime = match s.runtime_ok {
        Some(true) => Span::styled("runtime ok", t.ok()),
        Some(false) => Span::styled("runtime DOWN", t.danger()),
        None => Span::styled("runtime ?", t.dim()),
    };
    let mut spans = vec![
        Span::styled(" klobuk · ", t.bold()),
        Span::styled(s.repo_name.clone(), t.bold()),
        Span::raw(format!(" · {} · ", s.branch)),
        runtime,
    ];
    // right after the runtime so a narrow terminal never cuts it off
    let mut loop_span = None;
    if let Some(info) = &s.serve {
        spans.push(Span::raw(" · "));
        let stopping = info.stopping.is_some() && info.state.is_running();
        // alive but idle on the owner or paused for the usage limits is warn too: nothing moves
        let held = stopping || info.state.is_waiting() || info.state.pause_line().is_some();
        let style = if info.state.is_running() && !held {
            t.dim()
        } else {
            t.warn()
        };
        let segment = if stopping {
            "loop stopping".to_string()
        } else {
            info.state.header()
        };
        loop_span = Some((spans.len(), info));
        spans.push(Span::styled(segment, style));
    }
    spans.push(Span::raw(format!(
        " · workers {}/{}",
        counts.working(),
        s.max_parallel
    )));
    // Reviewers have their own limit; they are named only when one runs, so a RUNNING list of
    // `workers + reviewers` rows can be read off the header.
    if counts.reviewers > 0 {
        spans.push(Span::raw(format!(" · reviewers {}", counts.reviewers)));
    }
    spans.push(Span::raw(format!(" · queue {}", s.queue.len())));
    let waiting = s.needs_you.len();
    if waiting > 0 {
        spans.push(Span::raw(" · "));
        spans.push(Span::styled(
            format!("{} {waiting} waiting", Mark::Needs.glyph()),
            t.mark(Mark::Needs),
        ));
    }
    if let Some(label) = &app.busy {
        spans.push(Span::raw(" · "));
        spans.push(Span::styled(format!("{} {label}…", spinner(app.clock)), t.busy()));
    }
    // last, so that it only takes the columns nothing else needs
    if let Some((at, info)) = loop_span {
        let used: usize = spans.iter().map(Span::width).sum();
        let detail = loop_detail(info, width.saturating_sub(used));
        spans[at].content.to_mut().push_str(&detail);
    }
    Line::from(spans)
}

/// The second header line: why the loop is paused, with the age of the reading it goes by; otherwise
/// the usage limits, their countdowns and their age, or that they are unknown. At most `width` columns
/// where shorter wording can do it.
fn limits_row(snap: &Snapshot, theme: &Theme, width: usize) -> Option<(String, Style)> {
    match snap.serve.as_ref().and_then(|i| i.state.pause_line()) {
        Some(pause) => {
            let age = snap
                .limits
                .as_ref()
                .and_then(|l| Some((l.age.as_ref()?, l.source?)));
            let mut line = match age {
                Some((age, by)) => format!("{pause} · {age} old ({})", by.label()),
                None => pause.to_string(),
            };
            // the words that say least go first: the age and its source stay
            let shorter = [(" window ", " "), ("usage limits", "limits"), (" old (", " (")];
            for (long, short) in shorter {
                if super::snapshot::text_width(&line) > width {
                    line = line.replacen(long, short, 1);
                }
            }
            Some((line, theme.warn()))
        }
        None => snap
            .limits
            .as_ref()
            .map(|l| (l.fit(width).to_string(), theme.dim())),
    }
}

/// The tab bar: `[1] Now  [2] Board ...`, the Inbox with its unread count, the open view highlighted.
fn tab_bar(app: &App) -> Tabs<'static> {
    let titles: Vec<Line> = View::ALL
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let extra = match v {
                View::Inbox if app.snap.unread() > 0 => format!("({})", app.snap.unread()),
                _ => String::new(),
            };
            Line::from(format!("[{}] {}{}", i + 1, v.title(), extra))
        })
        .collect();
    let selected = View::ALL.iter().position(|v| *v == app.view).unwrap_or(0);
    Tabs::new(titles)
        .select(selected)
        .highlight_style(app.theme.tab_active())
}

/// The one-line banner naming the oldest thing that needs the human, cut to `width` with
/// ` (+K more)` always kept.
fn banner_line(snap: &Snapshot, width: usize, theme: &Theme) -> Line<'static> {
    let needs = &snap.needs_you;
    let name = |n: &Need| snap.id_label(&n.issue);
    let more = needs.len().saturating_sub(1);
    let suffix = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    let room = width.saturating_sub(super::snapshot::text_width(&suffix));
    let mark = Mark::Needs.glyph();
    let head = match needs.first() {
        Some(n) if n.source == NeedSource::BlockedRun => trunc(
            &format!(
                "{mark} {} is waiting for your answer · a answer · f focus pane",
                name(n)
            ),
            room,
        ),
        Some(n) => {
            let prefix = match n.source {
                NeedSource::Question(_) => format!("{mark} {} asks: ", name(n)),
                NeedSource::Reply(_) => format!("{mark} {} waits for your reply: ", name(n)),
                _ => format!("{mark} {} {}: ", name(n), n.label),
            };
            let left = room.saturating_sub(super::snapshot::text_width(&prefix)).max(1);
            format!("{prefix}{}", trunc(&n.text, left))
        }
        None => String::new(),
    };
    Line::styled(format!("{head}{suffix}"), theme.warn())
}

/// The hint row of a window that draws its own (the help page): `key label` pairs, the key accent +
/// bold, the label dim, three blanks apart as the mockup has them (the footer packs them closer).
pub fn window_hints_line(hints: &[&Binding], theme: &Theme) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    spans.extend(hint_spans(hints, theme, "   "));
    Line::from(spans)
}

fn hint_spans(hints: &[&Binding], theme: &Theme, gap: &'static str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (i, h) in hints.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(gap));
        }
        spans.push(Span::styled(h.key, theme.key()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(h.label, theme.dim()));
    }
    spans
}

/// The last row: the prompt of a text input or a question, the status message, or the key hints.
fn footer(app: &App) -> Paragraph<'static> {
    let kind = app.mode().kind();
    let mut hints = footer_hints(app.view, kind);
    let own = (app.view == View::Board && kind == ModeKind::Normal)
        .then(|| board::footer(&app.snap, &app.board))
        .flatten();
    if let Some(mut own) = own {
        own.extend(hints.into_iter().filter(|x| x.slot == Slot::Tail));
        hints = own;
    }
    let lead = |text: String| {
        let mut spans = vec![Span::raw(text)];
        spans.extend(hint_spans(&hints, &app.theme, "  "));
        Line::from(spans)
    };
    let line = match app.mode() {
        Mode::Input { prompt, buf, .. } => lead(format!(" {prompt}: {buf}▏  ")),
        Mode::Confirm { what, .. } => lead(format!(" {what}  ")),
        Mode::Answer { id, .. } => Line::from(format!(" answering {id}")),
        Mode::Questions(asking) => Line::from(format!(" answering {}", asking.id)),
        Mode::Permission { request, .. } => Line::from(format!(" permission request #{request}")),
        Mode::Comment { .. } | Mode::Help { .. } | Mode::Gate { .. } => lead(" ".into()),
        Mode::Normal => match &app.status {
            Some(s) => Line::from(format!(" {s}")),
            None => lead(" ".into()),
        },
    };
    Paragraph::new(line)
}

/// The rows the chrome leaves to the view, and where each chrome row is.
struct Rows {
    header: Rect,
    /// The second header line: the usage limits, or why the loop is paused.
    limits: Option<Rect>,
    tabs: Rect,
    banner: Option<Rect>,
    /// The banner about uncommitted files of the main checkout, a row of its own.
    uncommitted: Option<Rect>,
    /// The newer release of klobuk, a row of its own.
    update: Option<Rect>,
    /// The rule that closes the top chrome (under the banners, or under the tabs without one).
    top_rule: Rect,
    body: Rect,
    /// The rule above the key hints.
    rule: Rect,
    footer: Rect,
}

fn split(area: Rect, limits: bool, banner: bool, uncommitted: bool, update: bool) -> Rows {
    let optional = [limits, banner, uncommitted, update].map(usize::from);
    let mut constraints = vec![Constraint::Length(1); 2 + optional.iter().sum::<usize>()];
    constraints.extend([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(1),
    ]);
    let rows = Layout::vertical(constraints).split(area);
    let n = rows.len();
    let tabs = 1 + usize::from(limits);
    Rows {
        header: rows[0],
        limits: limits.then(|| rows[1]),
        tabs: rows[tabs],
        banner: banner.then(|| rows[tabs + 1]),
        uncommitted: uncommitted.then(|| rows[tabs + 1 + usize::from(banner)]),
        update: update.then(|| rows[n - 5]),
        top_rule: rows[n - 4],
        body: rows[n - 3],
        rule: rows[n - 2],
        footer: rows[n - 1],
    }
}

/// Whether the banner row exists for `snap` on `view`: something needs the human, or the loop is
/// not running. The Now view lists both itself.
fn has_banner(snap: &Snapshot, view: View) -> bool {
    view != View::Now && (!snap.needs_you.is_empty() || snap.loop_notice().is_some())
}

/// The banner row: what needs the human wins over the state of the loop.
fn banner(snap: &Snapshot, width: usize, theme: &Theme) -> Line<'static> {
    match (snap.needs_you.is_empty(), snap.loop_notice()) {
        (true, Some(notice)) => Line::styled(
            trunc(&format!("{} {notice}", Mark::Needs.glyph()), width),
            theme.warn(),
        ),
        _ => banner_line(snap, width, theme),
    }
}

/// The banner that stays while tracked files of the main checkout are uncommitted. It never gives way
/// to the other banner, and it points at the view that shows the commands.
fn uncommitted_banner(found: &Uncommitted, width: usize, theme: &Theme) -> Line<'static> {
    let files = listed_first(&found.files, 1);
    let which = if found.files.len() > 1 { "them" } else { "it" };
    let head = format!("{} uncommitted: {files}", Mark::Needs.glyph());
    let (long, tail) = match found.blocks() {
        Blocks::Everything => (
            format!("{head} · no branch will be merged until committed · [1] Now"),
            " · no branch will be merged · [1] Now",
        ),
        Blocks::Merge => (
            format!("{head} · a branch changing {which} will not be merged · [1] Now"),
            " · will not be merged · [1] Now",
        ),
        Blocks::Pull => (
            format!("{head} · main cannot pull a branch that changes {which} · [1] Now"),
            " · blocks the pull of main · [1] Now",
        ),
    };
    let line = if super::snapshot::text_width(&long) <= width {
        long
    } else {
        let room = width.saturating_sub(super::snapshot::text_width(tail));
        format!("{}{tail}", trunc(&head, room))
    };
    Line::styled(line, theme.warn())
}

/// Draws one frame: below [`MIN_WIDTH`]x[`MIN_HEIGHT`] only the too-small line, otherwise the chrome,
/// the active view and the open window.
pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        let [_, middle, _] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1), Constraint::Fill(1)]).areas(area);
        frame.render_widget(
            Paragraph::new(format!(
                "Terminal too small (need {MIN_WIDTH}x{MIN_HEIGHT}, have {}x{}).",
                area.width, area.height
            ))
            .centered(),
            middle,
        );
        return;
    }
    // one column of it is the leading blank
    let second = limits_row(&app.snap, &app.theme, usize::from(area.width) - 1);
    // the Now view says it itself, with the commands; so does the Config view about its own file
    let uncommitted = app.snap.uncommitted.as_ref().filter(|u| match app.view {
        View::Now => false,
        View::Config => u.files != [format!("{FACTORY_DIR}/{CONFIG_FILE}")],
        _ => true,
    });
    let rows = split(
        area,
        second.is_some(),
        has_banner(&app.snap, app.view),
        uncommitted.is_some(),
        app.snap.update.is_some(),
    );
    frame.render_widget(
        Paragraph::new(header_line(app, usize::from(area.width))),
        rows.header,
    );
    if let (Some((line, style)), Some(r)) = (second, rows.limits) {
        let line = trunc(&format!(" {line}"), area.width as usize);
        frame.render_widget(Paragraph::new(Line::styled(line, style)), r);
    }
    frame.render_widget(tab_bar(app), rows.tabs);
    if let Some(r) = rows.banner {
        frame.render_widget(
            Paragraph::new(banner(&app.snap, area.width as usize, &app.theme)),
            r,
        );
    }
    if let (Some(found), Some(r)) = (uncommitted, rows.uncommitted) {
        frame.render_widget(
            Paragraph::new(uncommitted_banner(found, area.width as usize, &app.theme)),
            r,
        );
    }
    if let (Some(newer), Some(r)) = (&app.snap.update, rows.update) {
        let line = trunc(&format!(" {}", newer.line()), area.width as usize);
        frame.render_widget(Paragraph::new(Line::styled(line, app.theme.dim())), r);
    }
    frame.render_widget(rule(area.width, &app.theme), rows.top_rule);
    app.render_view(frame, rows.body);
    frame.render_widget(rule(area.width, &app.theme), rows.rule);
    frame.render_widget(footer(app), rows.footer);
    let screen = Screen {
        area,
        body: rows.body,
        view: app.view,
        snap: &app.snap,
        theme: &app.theme,
        scroll_max: &app.scroll_max,
    };
    overlays::render(frame, &screen, app.mode());
}

/// Renders one frame into a `TestBackend` and returns the cell buffer (symbols and styles).
pub fn render_to_buffer(app: &App, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test backend");
    terminal.draw(|f| render(f, app)).expect("draw");
    terminal.backend().buffer().clone()
}

/// Renders one frame into a `TestBackend` and returns it as plain text (no ANSI).
pub fn render_to_text(app: &App, width: u16, height: u16) -> String {
    let buf = render_to_buffer(app, width, height);
    let mut out = String::new();
    for y in 0..height {
        let mut line = String::new();
        for x in 0..width {
            line.push_str(buf[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}
