//! The Branches tab: one row per worktree, branch or open pull request.

use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use super::feed::chips;
use super::{
    Hints, centered, empty_state, highlight, marker, pad, panel, spans_width, spinner, stat_spans,
    truncate, width,
};
use crate::age::relative;
use crate::app::{App, PullStatus, Row, RowFilter};
use crate::git::feed::Entry;
use crate::git::overlap::{Level, Overlaps};
use crate::github::Checks;
use crate::labels::plural;
use crate::theme;

const HINTS: Hints = &[
    ("j/k", "move"),
    ("⏎", "open"),
    ("b", "branch diff"),
    ("p", "PR diff"),
    ("f", "filter kinds"),
    ("/", "filter names or PR #"),
    ("c", "collisions"),
    ("d", "remove"),
    ("r", "refresh"),
    ("?", "keys"),
];
/// Marks lines of work that would fail to merge.
const CONFLICT_GLYPH: &str = "⚠";
/// Marks lines of work that change the same file.
const OVERLAP_GLYPH: &str = "≈";
/// Most rows the collision list shows at once.
const MAX_COLLISION_ROWS: usize = 14;
const COLLISION_HINT: &str = "j/k move · ⏎ open diff · esc close";
/// Width of the kind column (`worktree`, `branch`, …).
const KIND_W: usize = 9;
/// Widest the branch-name column grows.
const MAX_NAME_W: usize = 32;
/// Narrowest the description column gets before it is dropped.
const MIN_DESC_W: usize = 12;
/// Confirmation footer of the removal dialog.
const CONFIRM_HINT: &str = "y remove · any other key cancels";
/// Room the removal dialog leaves around its text.
const CONTENT_PAD: usize = 6;

pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, app: &mut App) -> Hints {
    let rows = app.branches.rows();
    let mut title = vec![
        Span::raw(" Branches "),
        Span::styled(format!("{} ", rows.len()), theme::muted()),
    ];
    if app.branches.filter != RowFilter::All {
        title.push(Span::styled(
            format!("· {} ", app.branches.filter.title()),
            Style::default().fg(theme::HIGHLIGHT),
        ));
    }
    if !app.branches.name_filter.is_empty() || app.branches.filter_editing {
        let cursor = if app.branches.filter_editing { "_" } else { "" };
        title.push(Span::styled("· ", theme::muted()));
        title.push(Span::styled(
            format!("{}{cursor} ", app.branches.name_filter),
            theme::accent(),
        ));
    }
    if app.branches.loading() {
        title.push(Span::styled(
            format!("{} ", spinner(app.tick)),
            theme::muted(),
        ));
    }
    let block = panel(true)
        .title(Line::from(title))
        .title_bottom(status_line(app).alignment(Alignment::Right));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if !app.branches.loaded && app.branches.error.is_none() {
        let text = format!("{} Scanning branches and worktrees", spinner(app.tick));
        empty_state(frame, inner, &text, "");
        return HINTS;
    }
    if let Some(err) = &app.branches.error {
        empty_state(frame, inner, "Couldn't read branches", err);
        return HINTS;
    }
    if rows.is_empty() {
        let (title, detail) = if !app.branches.name_filter.is_empty() {
            ("No rows match", "esc clears the name filter")
        } else if app.branches.filter == RowFilter::All {
            (
                "Nothing to show",
                "Branches, worktrees and open pull requests will appear here.",
            )
        } else if app.branches.filter == RowFilter::Pulls {
            ("No open pull requests", "f shows all branches")
        } else {
            ("Nothing to show", "f changes the filter")
        };
        empty_state(frame, inner, title, detail);
        return HINTS;
    }

    let height = usize::from(inner.height);
    let total = rows.len();
    drop(rows);
    let offset = app.branches.pos.scrolled(height, total);
    let selected = app.branches.pos.selected;
    let rows = app.branches.rows();
    let on_screen = &rows[offset..(offset + height).min(total)];
    let overlaps = &app.branches.overlaps;
    let columns = Columns::fit(on_screen, overlaps);
    let lines: Vec<Line<'_>> = on_screen
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let selected = offset + i == selected;
            let width = usize::from(inner.width);
            let badge = |e: Option<&Entry>| {
                e.and_then(|e| app.guardrails.badges.get(&e.id).copied())
                    .unwrap_or_default()
            };
            let badge = Some(badge(r.dirty()).worst(badge(r.changes())));
            highlight(
                row(
                    r,
                    (flag(r, overlaps), badge),
                    columns,
                    selected,
                    width,
                    app.now,
                ),
                selected,
                width,
            )
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
    HINTS
}

/// Base branch and pull request status, for the bottom border.
fn status_line(app: &App) -> Line<'static> {
    let mut spans = Vec::new();
    if let Some(base) = &app.branches.list.base {
        spans.push(Span::styled(" vs ", theme::muted()));
        spans.push(Span::styled(base.clone(), theme::bold()));
        spans.push(Span::styled(" ·", theme::muted()));
    }
    spans.extend(overlap_status(app));
    let (text, style) = match &app.branches.pull_status {
        PullStatus::Off => ("PRs off (--no-network)".to_owned(), theme::muted()),
        PullStatus::Waiting => ("PRs loading…".to_owned(), theme::muted()),
        PullStatus::Ready(repo) => (
            format!("{} open PRs on {repo}", app.branches.pulls.len()),
            theme::muted(),
        ),
        PullStatus::NoToken => (
            "PRs: set GH_TOKEN or run `gh auth login`".to_owned(),
            Style::default().fg(theme::WARN),
        ),
        PullStatus::Unsupported(why) => (format!("No PRs: {why}"), theme::muted()),
        PullStatus::Failed(why) => (format!("PRs: {why}"), Style::default().fg(theme::WARN)),
    };
    spans.push(Span::styled(format!(" {text} "), style));
    Line::from(spans)
}

/// Collision totals, pairs left unchecked and any error for the bottom border;
/// nothing when none of those apply.
fn overlap_status(app: &App) -> Vec<Span<'static>> {
    let overlaps = &app.branches.overlaps;
    let conflicts = overlaps.count(Level::Conflict);
    let shared = overlaps.count(Level::Overlap);
    let mut parts = Vec::new();
    if let Some(why) = &app.branches.overlap_error {
        parts.push((
            format!("Collisions: {why}"),
            Style::default().fg(theme::WARN),
        ));
    }
    if conflicts > 0 {
        parts.push((
            format!("{CONFLICT_GLYPH} {}", plural(conflicts, "conflict")),
            Style::default().fg(theme::REMOVED),
        ));
    }
    if shared > 0 {
        parts.push((
            format!("{OVERLAP_GLYPH} {}", plural(shared, "overlap")),
            theme::muted(),
        ));
    }
    if overlaps.unchecked > 0 {
        parts.push((format!("{} unchecked", overlaps.unchecked), theme::muted()));
    }
    parts
        .into_iter()
        .flat_map(|(text, style)| {
            [
                Span::styled(format!(" {text}"), style),
                Span::styled(" ·", theme::muted()),
            ]
        })
        .collect()
}

/// The collision marker of a row: its most serious level, and with how many
/// lines of work.
fn flag(r: &Row<'_>, overlaps: &Overlaps) -> Option<(String, Style)> {
    let (level, count) = overlaps.flag(&r.branch?.name)?;
    let (glyph, style) = level_mark(level);
    Some((format!("{glyph}{count}"), style))
}

/// Widths of the variable columns, sized to the rows on screen.
#[derive(Debug, Clone, Copy)]
struct Columns {
    name: usize,
    flag: usize,
    dirty: usize,
    track: usize,
    chips: usize,
    counts: usize,
}

impl Columns {
    fn fit(rows: &[Row<'_>], overlaps: &Overlaps) -> Self {
        let max = |f: &dyn Fn(&Row<'_>) -> usize| rows.iter().map(f).max().unwrap_or(0);
        Self {
            name: max(&|r| width(&name(r))).min(MAX_NAME_W),
            flag: max(&|r| flag(r, overlaps).map_or(0, |(text, _)| width(&text))),
            dirty: max(&|r| width(&dirty(r))),
            track: max(&|r| width(&tracking(r))),
            chips: max(&|r| r.changes().map_or(0, |e| spans_width(&chips(e)))),
            counts: max(&|r| {
                let (a, d) = counts(r);
                spans_width(&stat_spans(a, d))
            }),
        }
    }
}

fn kind(r: &Row<'_>) -> (&'static str, Style) {
    match r.branch {
        Some(b) => match &b.worktree {
            Some(w) if w.current => ("● here", Style::default().fg(theme::ADDED)),
            Some(_) => ("worktree", Style::default().fg(theme::INFO)),
            None if b.remote => ("remote", theme::muted()),
            None => ("branch", theme::text()),
        },
        None => ("pr", Style::default().fg(theme::HIGHLIGHT)),
    }
}

fn name(r: &Row<'_>) -> String {
    r.name().to_owned()
}

fn dirty(r: &Row<'_>) -> String {
    r.dirty()
        .map(|e| format!("●{}", e.files.len()))
        .unwrap_or_default()
}

fn tracking(r: &Row<'_>) -> String {
    match r.branch.and_then(|b| b.ahead_behind) {
        Some((0, _)) => "merged".to_owned(),
        Some((ahead, 0)) => format!("↑{ahead}"),
        Some((ahead, behind)) => format!("↑{ahead} ↓{behind}"),
        None => String::new(),
    }
}

/// How a pull request's CI state is drawn: ✓ passing, ✗ failing, ● running.
fn check_glyph(checks: Checks) -> (&'static str, ratatui::style::Color) {
    match checks {
        Checks::Passing => ("✓", theme::ADDED),
        Checks::Failing => ("✗", theme::REMOVED),
        Checks::Pending => ("●", theme::WARN),
    }
}

fn counts(r: &Row<'_>) -> (u64, u64) {
    match (r.changes(), r.pull) {
        (Some(e), _) => (e.added, e.removed),
        (None, Some(p)) => (p.added, p.removed),
        (None, None) => (0, 0),
    }
}

fn row(
    r: &Row<'_>,
    (marked, badge): (Option<(String, Style)>, Option<crate::arch::guard::Badge>),
    c: Columns,
    selected: bool,
    width_total: usize,
    now: i64,
) -> Line<'static> {
    let (kind_text, kind_style) = kind(r);
    let name_style = if selected {
        theme::accent_bold()
    } else {
        theme::bold()
    };
    let merged = r.branch.is_some_and(crate::git::branches::Branch::merged);
    let mut spans = vec![
        marker(selected),
        Span::styled(pad(kind_text, KIND_W), kind_style),
        Span::styled(pad(&name(r), c.name), name_style),
        Span::raw("  "),
    ];
    if c.flag > 0 {
        let (text, style) = marked.unwrap_or_default();
        spans.push(Span::styled(pad(&text, c.flag + 2), style));
    }
    if c.dirty > 0 {
        spans.push(Span::styled(
            pad(&dirty(r), c.dirty + 2),
            Style::default().fg(theme::WARN),
        ));
    }
    if c.track > 0 {
        let style = if merged {
            theme::muted().add_modifier(Modifier::ITALIC)
        } else {
            theme::muted()
        };
        spans.push(Span::styled(pad(&tracking(r), c.track + 2), style));
    }

    let (added, removed) = counts(r);
    let stats = stat_spans(added, removed);
    let mut right = vec![Span::raw(
        " ".repeat(2 + c.counts.saturating_sub(spans_width(&stats))),
    )];
    right.extend(stats);
    right.push(Span::styled(
        format!("  {:>4} ", relative(now, r.time())),
        theme::muted(),
    ));

    let mut desc_w = width_total.saturating_sub(spans_width(&spans) + spans_width(&right));
    let chip_spans = r.changes().map(chips).unwrap_or_default();
    let show_chips = c.chips > 0 && desc_w >= MIN_DESC_W + c.chips + 2;
    if show_chips {
        desc_w -= c.chips + 2;
    }
    let mut desc = super::badge_spans(badge);
    if let Some(p) = r.pull {
        desc.push(Span::styled(
            format!("#{} ", p.number),
            Style::default().fg(theme::HIGHLIGHT),
        ));
        if let Some(checks) = p.checks {
            let (glyph, colour) = check_glyph(checks);
            desc.push(Span::styled(
                format!("{glyph} "),
                Style::default().fg(colour),
            ));
        }
        if p.draft {
            desc.push(Span::styled("draft ", theme::muted()));
        }
    }
    let text = r.pull.map_or_else(
        || r.changes().map(|e| e.summary.clone()).unwrap_or_default(),
        |p| p.title.clone(),
    );
    let room = desc_w.saturating_sub(spans_width(&desc));
    desc.push(Span::styled(truncate(&text, room), theme::text()));
    let used = spans_width(&desc);
    if desc_w >= MIN_DESC_W {
        spans.extend(desc);
        spans.push(Span::raw(" ".repeat(desc_w.saturating_sub(used))));
    } else {
        spans.push(Span::raw(" ".repeat(desc_w)));
    }
    if show_chips {
        let w = spans_width(&chip_spans);
        spans.push(Span::raw("  "));
        spans.extend(chip_spans);
        spans.push(Span::raw(" ".repeat(c.chips.saturating_sub(w))));
    }
    spans.extend(right);
    Line::from(spans)
}

/// The glyph and style of a collision level.
fn level_mark(level: Level) -> (&'static str, Style) {
    match level {
        Level::Conflict => (CONFLICT_GLYPH, Style::default().fg(theme::REMOVED)),
        Level::Overlap => (OVERLAP_GLYPH, theme::muted()),
    }
}

/// What the selected line of work collides with, over everything else.
pub(super) fn draw_collisions(frame: &mut Frame<'_>, area: Rect, app: &mut App) {
    let Some(list) = app.branches.collisions.as_mut() else {
        return;
    };
    let total = list.rows.len();
    let height = total
        .min(MAX_COLLISION_ROWS)
        .min(usize::from(area.height).saturating_sub(CONTENT_PAD));
    let offset = list.pos.scrolled(height, total);
    let other_w = list.rows.iter().map(|r| width(&r.other)).max().unwrap_or(0);
    let lines: Vec<Line<'_>> = list.rows[offset..(offset + height).min(total)]
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let (glyph, style) = level_mark(r.level);
            Line::from(vec![
                marker(offset + i == list.pos.selected),
                Span::styled(format!("{glyph} "), style),
                Span::styled(pad(&r.other, other_w + 2), theme::bold()),
                Span::styled(r.path.clone(), theme::text()),
            ])
        })
        .collect();
    let title = format!(" {} collides with ", list.name);
    let content = lines.iter().map(Line::width).max().unwrap_or(0);
    let box_w = content.max(width(COLLISION_HINT)).max(width(&title)) + CONTENT_PAD;
    let box_h = lines.len() + 2;
    let lines: Vec<Line<'_>> = lines
        .into_iter()
        .enumerate()
        .map(|(i, l)| highlight(l, offset + i == list.pos.selected, content))
        .collect();
    let area = centered(
        area,
        u16::try_from(box_w).unwrap_or(u16::MAX),
        u16::try_from(box_h).unwrap_or(u16::MAX),
    );
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(
            panel(true).title(title).title_bottom(
                Line::from(format!(" {COLLISION_HINT} ")).alignment(Alignment::Right),
            ),
        ),
        area,
    );
}

/// The `d` key's confirmation: what will go, and what is risky about it.
pub(super) fn draw_confirm(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let Some(removal) = &app.branches.confirm else {
        return;
    };
    let question = match (&removal.worktree, &removal.branch) {
        (Some((worktree, _)), Some(branch)) => {
            format!(
                "Remove worktree {worktree} and delete branch {}?",
                branch.name
            )
        }
        (Some((worktree, _)), None) => format!("Remove worktree {worktree}?"),
        (None, Some(branch)) => format!("Delete branch {}?", branch.name),
        (None, None) => String::new(),
    };
    let mut lines = vec![Line::from(Span::styled(question, theme::bold()))];
    if let Some((_, path)) = &removal.worktree {
        lines.push(Line::from(Span::styled(
            truncate(&path.display().to_string(), 56),
            theme::muted(),
        )));
    }
    let warn = |text: String| Line::from(Span::styled(text, Style::default().fg(theme::WARN)));
    if removal.unmerged.is_some_and(|ahead| ahead > 0) {
        let base = app
            .branches
            .list
            .base
            .as_deref()
            .unwrap_or("the base branch");
        lines.push(warn(format!(
            "⚠ {} commits not on {base}",
            removal.unmerged.unwrap_or(0)
        )));
    }
    if let Some(number) = removal.pull {
        lines.push(warn(format!("⚠ open pull request #{number}")));
    }
    let content = lines.iter().map(Line::width).max().unwrap_or(0);
    let box_w = content.max(width(CONFIRM_HINT)) + CONTENT_PAD;
    let box_h = lines.len() + 4;
    let area = centered(
        area,
        u16::try_from(box_w).unwrap_or(u16::MAX),
        u16::try_from(box_h).unwrap_or(u16::MAX),
    );
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines).block(
            panel(true)
                .title(" Remove ")
                .title_bottom(Line::from(format!(" {CONFIRM_HINT} ")).alignment(Alignment::Right)),
        ),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_glyphs() {
        assert_eq!(check_glyph(Checks::Passing), ("✓", theme::ADDED));
        assert_eq!(check_glyph(Checks::Failing), ("✗", theme::REMOVED));
        assert_eq!(check_glyph(Checks::Pending), ("●", theme::WARN));
    }
}
