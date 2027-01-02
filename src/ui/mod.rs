//! Rendering. Everything here is a pure function of [`App`] state, except
//! that list offsets and viewport heights are written back for scrolling.

mod agents;
mod answer;
mod arch;
mod branches;
pub mod detail;
mod explain;
mod feed;
mod fix;
mod hotspots;
mod pane;
mod prompt;
mod search;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Tab, UpdateStatus, View, WatchStatus};
use crate::arch::guard::Count;
use crate::theme;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Draws the whole interface.
pub fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let [header, tabs, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    draw_header(frame, header, app);
    let hints = match app.views.last_mut() {
        Some(View::Detail(d)) => {
            draw_crumbs(frame, tabs, &[app.tab.title(), &d.entry.short]);
            detail::draw_detail(frame, body, d, app.now);
            detail::DETAIL_HINTS
        }
        Some(View::File(f)) => {
            draw_crumbs(frame, tabs, &["File", split_path(&f.path).1]);
            detail::draw_file(frame, body, f);
            detail::FILE_HINTS
        }
        Some(View::Explain(v)) => {
            draw_crumbs(frame, tabs, &[app.tab.title(), &v.entry.short, "Explain"]);
            let asking = app.explain.question_asked(v.key);
            let fixes = app.explain.concern_fixes(v.key);
            let guard = app.guardrails.check(v.key, app.arch.error.is_some());
            explain::draw(frame, body, v, (asking, fixes, guard), app.now, app.tick);
            explain::EXPLAIN_HINTS
        }
        Some(View::Answer(v)) => {
            draw_crumbs(frame, tabs, &[app.tab.title(), &v.entry.short, "Ask"]);
            answer::draw(frame, body, v, app.now, app.tick);
            answer::ANSWER_HINTS
        }
        None => {
            draw_tabs(frame, tabs, app);
            match app.tab {
                Tab::Feed => feed::draw(frame, body, app),
                Tab::Hotspots => hotspots::draw(frame, body, app),
                Tab::Search => search::draw(frame, body, app),
                Tab::Branches => branches::draw(frame, body, app),
                Tab::Arch => arch::draw(frame, body, app),
            }
        }
    };
    draw_footer(
        frame,
        footer,
        hints,
        (app.notice.as_deref(), agent_work(app).as_deref()),
    );
    if app.branches.confirm.is_some() {
        branches::draw_confirm(frame, frame.area(), app);
    }
    if app.branches.collisions.is_some() {
        branches::draw_collisions(frame, frame.area(), app);
    }
    if app.fix.draft.is_some() {
        fix::draw_draft(frame, frame.area(), app);
    }
    if app.ask.draft.is_some() {
        answer::draw_draft(frame, frame.area(), app);
    }
    if app.agents.picker.is_some() {
        agents::draw_picker(frame, frame.area(), app);
    }
    if let Some(View::Explain(v)) = app.views.last() {
        explain::draw_question(frame, frame.area(), v);
    }
    if app.views.is_empty() {
        arch::draw_overlays(frame, frame.area(), app);
    }
    if app.help {
        draw_help(frame);
    }
}

/// The current spinner frame.
fn spinner(tick: usize) -> &'static str {
    SPINNER[tick % SPINNER.len()]
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let mut left = vec![
        Span::styled(" ◆ vert ", theme::accent_bold()),
        Span::styled("│ ", theme::muted()),
        Span::styled(app.repo.name.clone(), theme::bold()),
    ];
    if let Some(branch) = &app.repo.branch {
        left.push(Span::styled(format!("  ⎇ {branch}"), theme::muted()));
    }
    let mut right = Vec::new();
    if let Some(UpdateStatus::Available) = &app.update {
        right.push(Span::styled("↑ update available  ", theme::muted()));
    }
    if !app.feed.fresh.is_empty() {
        right.push(Span::styled(
            format!("✦ {} new  ", app.feed.fresh.len()),
            Style::default().fg(theme::HIGHLIGHT),
        ));
    }
    if let Some(fixes) = fixes_at_work(app) {
        right.push(Span::styled(
            format!("{fixes}  "),
            Style::default().fg(theme::INFO),
        ));
    }
    if app.feed.loading() {
        right.push(Span::styled(
            format!("{} syncing ", spinner(app.tick)),
            theme::muted(),
        ));
    } else {
        right.push(match &app.watch {
            WatchStatus::Live => Span::styled("● live ", Style::default().fg(theme::ADDED)),
            WatchStatus::Disabled => Span::styled("○ paused ", theme::muted()),
            WatchStatus::Failed(_) => {
                Span::styled("○ not watching ", Style::default().fg(theme::WARN))
            }
        });
    }
    frame.render_widget(Line::from(left), area);
    frame.render_widget(Line::from(right).alignment(Alignment::Right), area);
}

fn draw_tabs(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let mut spans = vec![Span::raw(" ")];
    for (i, tab) in Tab::ALL.iter().enumerate() {
        let active = *tab == app.tab;
        spans.push(Span::styled(format!(" {} ", i + 1), theme::muted()));
        let style = if active {
            theme::accent_bold().add_modifier(Modifier::UNDERLINED)
        } else {
            theme::text()
        };
        spans.push(Span::styled(tab.title(), style));
        spans.push(Span::raw("   "));
    }
    let [row, _] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    frame.render_widget(Line::from(spans), row);
}

fn draw_crumbs(frame: &mut Frame<'_>, area: Rect, parts: &[&str]) {
    let mut spans = vec![Span::raw("  ")];
    let last = parts.len().saturating_sub(1);
    for (i, part) in parts.iter().enumerate() {
        let style = if i == last {
            theme::bold()
        } else {
            theme::muted()
        };
        spans.push(Span::styled((*part).to_owned(), style));
        if i != last {
            spans.push(Span::styled("  ›  ", theme::muted()));
        }
    }
    let [row, _] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    frame.render_widget(Line::from(spans), row);
}

/// Key hints shown in the footer: `(keys, description)`.
pub type Hints = &'static [(&'static str, &'static str)];

/// What the agents are working on, for the footer of every view: the fixes
/// running and the questions being answered. A request sent from any view
/// shows there that it was picked up, until it is done, after the notice
/// that confirmed it is gone.
fn agent_work(app: &App) -> Option<String> {
    let spin = spinner(app.tick);
    let fixes = fixes_at_work(app);
    let questions = app.explain.questions_running().map(|(n, since)| match n {
        1 => format!("{spin} answering {}", clock(app.now - since)),
        n => format!("{spin} answering {n} questions"),
    });
    let parts: Vec<String> = [fixes, questions].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The fixes running, as the header and the footer show them: where and
/// for how long, or how many.
fn fixes_at_work(app: &App) -> Option<String> {
    let spin = spinner(app.tick);
    match app.fix.running.as_slice() {
        [] => None,
        [one] => Some(format!(
            "{spin} fixing in {} {}",
            one.checkout,
            clock(app.now - one.since)
        )),
        many => Some(format!("{spin} {} fixes running", many.len())),
    }
}

/// Draws the key hints, and on the right the notice, if any, then what the
/// agents are working on, if anything.
fn draw_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    hints: Hints,
    (notice, work): (Option<&str>, Option<&str>),
) {
    let mut spans = vec![Span::raw(" ")];
    for (i, (keys, desc)) in hints.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ·  ", theme::muted()));
        }
        spans.push(Span::styled(*keys, theme::accent()));
        spans.push(Span::styled(format!(" {desc}"), theme::muted()));
    }
    frame.render_widget(Line::from(spans), area);
    let room = usize::from(area.width).saturating_sub(2);
    // The work keeps its place on the right; the notice gets what is left.
    let work = work.map(|w| truncate(w, room));
    let left = room.saturating_sub(work.as_ref().map_or(0, |w| width(w) + 3));
    let mut right = Vec::new();
    if let Some(notice) = notice.filter(|_| left > 0) {
        // A long notice (an agent's summary) keeps its start, where it says
        // what happened, and loses its end.
        right.push(Span::styled(
            truncate(notice, left),
            Style::default().fg(theme::WARN),
        ));
        if work.is_some() {
            right.push(Span::styled(" · ", theme::muted()));
        }
    }
    if let Some(work) = work {
        right.push(Span::styled(work, Style::default().fg(theme::INFO)));
    }
    if !right.is_empty() {
        right.push(Span::raw(" "));
        frame.render_widget(Line::from(right).alignment(Alignment::Right), area);
    }
}

const HELP: &[(&str, &[(&str, &str)])] = &[
    (
        "Everywhere",
        &[
            ("1 2 3 4 5 / tab", "switch tab"),
            ("j k ↑ ↓", "move"),
            ("ctrl-d ctrl-u", "half page"),
            ("g G", "top / bottom"),
            ("⏎", "open"),
            ("esc q", "back / quit"),
            ("r", "reload"),
            ("M", "agent and model"),
        ],
    ),
    ("Feed", &[("n", "next new change"), ("esc", "clear filter")]),
    (
        "File",
        &[
            ("n N", "next / prev change"),
            ("v a f A", "as in a diff (opened from one)"),
            ("e", "edit at cursor"),
            ("← →", "scroll sideways"),
        ],
    ),
    (
        "Hotspots",
        &[
            ("w", "time window"),
            ("m", "files / modules"),
            ("⏎", "filter feed"),
            ("o e", "view / edit file"),
        ],
    ),
    (
        "Branches",
        &[
            ("⏎", "uncommitted, else branch, else PR"),
            ("b", "branch vs base"),
            ("p", "pull request diff"),
            ("c", "what this row collides with"),
            ("d", "remove worktree/branch"),
            ("f", "filter rows"),
            ("/", "narrow by name or PR #"),
        ],
    ),
    (
        "Change",
        &[
            ("tab h l", "files / diff pane"),
            ("/", "find a file by name"),
            ("J K", "scroll diff"),
            ("n N", "next / prev hunk"),
            ("← →", "scroll sideways"),
            ("⏎ e", "view / edit file at cursor"),
            ("v", "select from cursor, v ends"),
            ("x", "explain the change"),
            ("a", "ask about the lines or file"),
            ("A", "answers asked here"),
            ("f", "fix the lines or file"),
        ],
    ),
    (
        "Explain",
        &[
            ("tab h l", "outline / detail"),
            ("j k", "move"),
            ("⏎", "go to the code"),
            ("J K", "scroll"),
            ("a", "ask a follow-up question"),
            ("r", "explain it as it is now"),
            ("space", "mark a concern or guardrail to fix"),
            ("f", "fix marked, else selected"),
            ("c", "see the last fix"),
        ],
    ),
    (
        "Answers",
        &[
            ("j k", "move between code pointers"),
            ("⏎", "go to the code"),
            ("J K", "scroll"),
            ("a", "ask more about the same place"),
            ("esc", "back to the diff (A reopens)"),
        ],
    ),
    (
        "Agent (M)",
        &[
            ("← →", "choose the agent"),
            ("type", "the model; blank for its default"),
            ("⏎", "use until vert exits"),
            ("esc", "cancel"),
        ],
    ),
    (
        "Fix",
        &[
            ("type", "what should change"),
            ("⏎", "send to the agent"),
            ("ctrl-w ctrl-u", "delete word / all"),
            ("esc", "cancel"),
        ],
    ),
    (
        "Search",
        &[
            ("type", "filter"),
            ("tab", "files / text"),
            ("ctrl-w ctrl-u", "delete word / all"),
            ("ctrl-e", "edit result"),
        ],
    ),
    (
        "Arch",
        &[
            ("h l J K", "outline / detail · scroll"),
            ("a g r", "ask / describe (no committed model) / rescan"),
            ("w f", "write .vert/arch.toml / fix"),
        ],
    ),
];

fn draw_help(frame: &mut Frame<'_>) {
    let sections: Vec<Vec<Line<'static>>> = HELP
        .iter()
        .map(|(section, keys)| {
            std::iter::once(Line::from(Span::styled(*section, theme::accent_bold())))
                .chain(keys.iter().map(|(k, desc)| {
                    Line::from(vec![
                        Span::styled(format!("  {k:<16}"), theme::bold()),
                        Span::styled(*desc, theme::muted()),
                    ])
                }))
                .collect()
        })
        .collect();
    // Sections one under another, blank lines between.
    let stack = |sections: &[Vec<Line<'static>>]| {
        let mut lines: Vec<Line<'static>> = Vec::new();
        for (i, section) in sections.iter().enumerate() {
            if i > 0 {
                lines.push(Line::raw(""));
            }
            lines.extend(section.iter().cloned());
        }
        lines
    };
    let one = stack(&sections);
    let area = frame.area();
    // Two columns when one doesn't fit, split at the section that best
    // halves the height.
    let columns = if one.len() + 4 > usize::from(area.height) {
        let half = one.len() / 2;
        let split = (1..sections.len())
            .min_by_key(|&i| stack(&sections[..i]).len().abs_diff(half))
            .unwrap_or(1);
        vec![stack(&sections[..split]), stack(&sections[split..])]
    } else {
        vec![one]
    };
    let rows = columns.iter().map(Vec::len).max().unwrap_or(0);
    let height = u16::try_from(rows + 4).unwrap_or(u16::MAX);
    let width = u16::try_from(48 * columns.len()).unwrap_or(u16::MAX);
    let rect = centered(area, width, height);
    frame.render_widget(Clear, rect);
    let block = panel(true)
        .title(" Keys ")
        .title_bottom(Line::from(" any key to close ").alignment(Alignment::Right))
        .padding(Padding::new(2, 2, 1, 1));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let areas = Layout::horizontal(vec![Constraint::Fill(1); columns.len()]).split(inner);
    for (lines, column) in columns.into_iter().zip(areas.iter()) {
        frame.render_widget(Paragraph::new(lines), *column);
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

/// A rounded panel, accented when focused.
fn panel(focused: bool) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::border(focused))
        .title_style(if focused {
            theme::accent_bold()
        } else {
            theme::bold()
        })
}

/// Renders a centred, friendly message inside `area`.
fn empty_state(frame: &mut Frame<'_>, area: Rect, title: &str, detail: &str) {
    let text = Text::from(vec![
        Line::from(Span::styled(title.to_owned(), theme::bold())),
        Line::from(Span::styled(detail.to_owned(), theme::muted())),
    ])
    .alignment(Alignment::Center);
    let top = area.height.saturating_sub(2) / 2;
    let [_, mid] = Layout::vertical([Constraint::Length(top), Constraint::Min(2)]).areas(area);
    frame.render_widget(Paragraph::new(text), mid);
}

/// Display width of `s` in terminal columns.
#[must_use]
pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Truncates `s` to at most `max` columns, ending in `…` when cut.
#[must_use]
pub fn truncate(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > max - 1 {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    out
}

/// Wraps `text` into lines of at most `max` columns, breaking at spaces and
/// splitting words longer than a line. Line breaks in `text` are kept.
///
/// ```
/// assert_eq!(vert::ui::wrap("one two three", 7), ["one two", "three"]);
/// assert_eq!(vert::ui::wrap("abcdefgh", 3), ["abc", "def", "gh"]);
/// ```
#[must_use]
pub fn wrap(text: &str, max: usize) -> Vec<String> {
    let max = max.max(1);
    let mut out = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        let mut used = 0;
        for word in paragraph.split_whitespace() {
            let w = width(word);
            if used > 0 && used + 1 + w <= max {
                line.push(' ');
                line.push_str(word);
                used += 1 + w;
                continue;
            }
            if used > 0 {
                out.push(std::mem::take(&mut line));
                used = 0;
            }
            for c in word.chars() {
                let cw = c.width().unwrap_or(0);
                if used + cw > max && used > 0 {
                    out.push(std::mem::take(&mut line));
                    used = 0;
                }
                line.push(c);
                used += cw;
            }
        }
        out.push(line);
    }
    out
}

/// Truncates from the left (keeping the end, which matters most for paths).
#[must_use]
pub fn truncate_left(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut kept: Vec<char> = Vec::new();
    let mut used = 0;
    for c in s.chars().rev() {
        let w = c.width().unwrap_or(0);
        if used + w > max - 1 {
            break;
        }
        used += w;
        kept.push(c);
    }
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
}

/// Pads `s` with spaces to exactly `w` columns (truncating if longer).
#[must_use]
pub fn pad(s: &str, w: usize) -> String {
    let t = truncate(s, w);
    let fill = w.saturating_sub(width(&t));
    format!("{t}{}", " ".repeat(fill))
}

/// Splits a path into (directory with trailing slash, file name).
#[must_use]
pub fn split_path(path: &str) -> (&str, &str) {
    path.rfind('/')
        .map_or(("", path), |i| (&path[..=i], &path[i + 1..]))
}

/// A path rendered with a muted directory and a bold file name, fitted to `max` columns.
fn path_spans(path: &str, max: usize, name_style: Style) -> Vec<Span<'static>> {
    let (dir, name) = split_path(path);
    let name_w = width(name);
    if name_w >= max {
        return vec![Span::styled(truncate(name, max), name_style)];
    }
    vec![
        Span::styled(truncate_left(dir, max - name_w), theme::muted()),
        Span::styled(name.to_owned(), name_style),
    ]
}

/// GitHub-style churn bar: `cells` squares split between additions and removals.
fn churn_bar(added: u64, removed: u64, cells: usize) -> Vec<Span<'static>> {
    let total = added + removed;
    if total == 0 {
        return vec![Span::styled("■".repeat(cells), theme::muted())];
    }
    let cells_u64 = cells as u64;
    let mut green = usize::try_from((added * cells_u64).div_ceil(total)).unwrap_or(cells);
    if removed > 0 && green == cells {
        green = cells - 1;
    }
    vec![
        Span::styled("■".repeat(green), Style::default().fg(theme::ADDED)),
        Span::styled(
            "■".repeat(cells - green),
            Style::default().fg(theme::REMOVED),
        ),
    ]
}

/// `+12 −4` with colours, omitting zero sides.
fn stat_spans(added: u64, removed: u64) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    if added > 0 || removed == 0 {
        spans.push(Span::styled(
            format!("+{added}"),
            Style::default().fg(theme::ADDED),
        ));
    }
    if removed > 0 {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(
            format!("−{removed}"),
            Style::default().fg(theme::REMOVED),
        ));
    }
    spans
}

/// Minutes and seconds, as `m:ss`.
///
/// ```
/// assert_eq!(vert::ui::clock(75), "1:15");
/// assert_eq!(vert::ui::clock(-3), "0:00");
/// ```
#[must_use]
pub fn clock(secs: i64) -> String {
    let secs = secs.max(0);
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Module names for display, with the repository root shown as `(root)`.
#[must_use]
pub fn module_list(modules: &[String], sep: &str) -> String {
    modules
        .iter()
        .map(|m| if m == "." { "(root)" } else { m.as_str() })
        .collect::<Vec<_>>()
        .join(sep)
}

/// Total display width of spans.
fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| width(&s.content)).sum()
}

/// Paints the selected row of a list grey across `width` columns, so every
/// column of it reads at a glance; other rows come back unchanged. Muted text
/// would vanish on the grey, so it takes the default colour instead.
fn highlight(line: Line<'static>, selected: bool, width: usize) -> Line<'static> {
    if !selected {
        return line;
    }
    let pad = width.saturating_sub(line.width());
    let Line {
        style,
        alignment,
        spans,
    } = line;
    let mut spans: Vec<Span<'static>> = spans
        .into_iter()
        .map(|span| {
            let mut style = span.style.bg(theme::ROW);
            if style.fg == Some(theme::MUTED) {
                style.fg = None;
            }
            span.style(style)
        })
        .collect();
    if pad > 0 {
        spans.push(Span::styled(
            " ".repeat(pad),
            Style::default().bg(theme::ROW),
        ));
    }
    Line {
        style: style.bg(theme::ROW),
        alignment,
        spans,
    }
}

/// An architecture badge as spans: `⊘` violations in the removed colour,
/// `△` drift in the warning colour, `◇` API changes in the info colour,
/// `?` files the check couldn't read in the warning colour, each followed
/// by a space; nothing for an empty badge.
fn badge_spans(badge: Option<crate::arch::guard::Badge>) -> Vec<Span<'static>> {
    badge
        .map(crate::arch::guard::Badge::parts)
        .unwrap_or_default()
        .into_iter()
        .map(|(count, n)| {
            let (mark, style) = count_mark(count);
            Span::styled(format!("{mark}{n} "), style)
        })
        .collect()
}

/// The mark of what an architecture check counts, and how it looks.
fn count_mark(count: Count) -> (char, Style) {
    let (mark, colour) = match count {
        Count::Violations => ('⊘', theme::REMOVED),
        Count::Drift => ('△', theme::WARN),
        Count::Api => ('◇', theme::INFO),
        Count::Unread => ('?', theme::WARN),
    };
    (mark, Style::default().fg(colour))
}

/// How [`crate::arch::check::CheckReport::clean_claim`] and its mark look.
fn clean_style(report: &crate::arch::check::CheckReport) -> Style {
    Style::default().fg(if report.unchecked() == 0 {
        theme::ADDED
    } else {
        theme::WARN
    })
}

/// Left selection marker.
fn marker(selected: bool) -> Span<'static> {
    if selected {
        Span::styled("▌", theme::accent())
    } else {
        Span::raw(" ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlight_paints_the_selected_row_across_the_width() {
        let line = Line::from(vec![
            Span::styled("ab", theme::muted()),
            Span::styled("cd", theme::accent()),
        ]);
        assert_eq!(highlight(line.clone(), false, 10), line, "unselected rows");

        let lit = highlight(line, true, 6);
        assert_eq!(lit.width(), 6, "padded to the width");
        assert_eq!(lit.style.bg, Some(theme::ROW));
        assert!(lit.spans.iter().all(|s| s.style.bg == Some(theme::ROW)));
        assert_eq!(lit.spans[0].style.fg, None, "muted text stays readable");
        assert_eq!(lit.spans[1].style.fg, Some(theme::ACCENT));

        // Rows already as wide as the pane get no padding.
        let full = highlight(Line::raw("abcdef"), true, 4);
        assert_eq!(full.spans.len(), 1);
    }

    #[test]
    fn truncation_respects_width() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 6), "hello…");
        assert_eq!(truncate("日本語テキスト", 5), "日本…");
        assert_eq!(truncate("abc", 0), "");
        assert_eq!(truncate_left("src/deep/path/file.rs", 10), "…h/file.rs");
        assert_eq!(truncate_left("short", 10), "short");
        assert_eq!(truncate_left("abc", 0), "");
        assert_eq!(pad("ab", 4), "ab  ");
        assert_eq!(pad("abcdef", 4), "abc…");
    }

    #[test]
    fn paths_split_and_fit() {
        assert_eq!(split_path("src/ui/mod.rs"), ("src/ui/", "mod.rs"));
        assert_eq!(split_path("README.md"), ("", "README.md"));
        let spans = path_spans("src/ui/mod.rs", 9, theme::bold());
        assert_eq!(spans_width(&spans), 9);
        let tight = path_spans("src/averyveryverylongname.rs", 6, theme::bold());
        assert_eq!(tight.len(), 1);
    }

    #[test]
    fn churn_bars_and_stats() {
        let text = |spans: Vec<Span<'_>>| {
            spans
                .iter()
                .map(|s| s.content.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(text(churn_bar(10, 0, 5)), ["■■■■■", ""]);
        assert_eq!(text(churn_bar(10, 1, 5)), ["■■■■", "■"]);
        assert_eq!(text(churn_bar(1, 10, 5)), ["■", "■■■■"]);
        assert_eq!(text(churn_bar(0, 0, 3)), ["■■■"]);
        assert_eq!(text(stat_spans(3, 0)), ["+3"]);
        assert_eq!(text(stat_spans(0, 2)), ["−2"]);
        assert_eq!(text(stat_spans(3, 2)), ["+3", " ", "−2"]);
        assert_eq!(text(stat_spans(0, 0)), ["+0"]);
    }

    #[test]
    fn wording_helpers() {
        let modules = vec![".".to_owned(), "src".to_owned()];
        assert_eq!(module_list(&modules, ", "), "(root), src");
    }

    #[test]
    fn centering_and_spinner() {
        let r = centered(Rect::new(0, 0, 100, 50), 40, 10);
        assert_eq!(r, Rect::new(30, 20, 40, 10));
        let clipped = centered(Rect::new(0, 0, 20, 5), 40, 10);
        assert_eq!(clipped, Rect::new(0, 0, 20, 5));
        assert_eq!(spinner(0), spinner(SPINNER.len()));
    }
}

#[cfg(test)]
mod render_tests {
    //! Renders every view at several terminal sizes to catch layout panics
    //! and check that the key content appears.
    use std::collections::BTreeSet;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::draw;
    use crate::app::{App, Msg, Tab, View, WatchStatus};
    use crate::git::RepoInfo;
    use crate::git::testutil::TestRepo;
    use crate::labels::Labeler;
    use crate::search::{TextMatch, TextResults};
    use crate::{git, search};

    const SIZES: [(u16, u16); 4] = [(160, 40), (100, 30), (60, 16), (20, 6)];

    fn press(app: &mut App, code: KeyCode) {
        app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn screen(app: &mut App, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        terminal.draw(|f| draw(f, app)).expect("draw");
        let buf = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// An app loaded from a real repository with history and dirty files.
    fn real_app() -> (TestRepo, App) {
        let t = TestRepo::new();
        t.write("src/main.rs", "fn main() {\n    println!(\"hi\");\n}\n");
        t.write("README.md", "# demo\n");
        t.commit_at("init: scaffold", 1_000);
        t.write(
            "src/main.rs",
            "fn main() {\n    println!(\"hello\");\n}\n\nfn extra() {}\n",
        );
        t.write("docs/guide.md", "guide\n");
        t.write("lib/a.rs", "pub fn a() {}\n");
        t.commit_at("feat: a wide change across modules", 2_000);
        t.write("src/main.rs", "fn main() {}\n");
        let labeler = Labeler::new(2, 4, 8, 3, 1).expect("labeler");
        let (mut app, _) = App::new(
            RepoInfo {
                name: "demo".to_owned(),
                branch: Some("main".to_owned()),
            },
            1,
            1000,
            3_000,
            false,
        );
        app.tab = Tab::Feed;
        app.update(Msg::Commits(
            git::feed::load_commits(&t.repo, 10, &labeler).map_err(|e| e.to_string()),
        ));
        app.update(Msg::Worktree(
            git::feed::load_worktree(&t.repo, &labeler, 3_000).map_err(|e| e.to_string()),
        ));
        (t, app)
    }

    #[test]
    fn feed_renders_at_all_sizes() {
        let (_t, mut app) = real_app();
        for (w, h) in SIZES {
            let s = screen(&mut app, w, h);
            if w >= 100 {
                assert!(s.contains("working"), "{w}x{h}:\n{s}");
                assert!(s.contains("a wide change"), "{w}x{h}:\n{s}");
                assert!(s.contains("wide"), "{w}x{h}:\n{s}");
            }
        }
        let wide = screen(&mut app, 160, 40);
        assert!(wide.contains("Preview"));
        assert!(wide.contains("live"));
        assert!(wide.contains("Modules"));
    }

    #[test]
    fn feed_states_render() {
        let (mut app, _) = App::new(
            RepoInfo {
                name: "x".to_owned(),
                branch: None,
            },
            1,
            100,
            0,
            false,
        );
        app.tab = Tab::Feed;
        assert!(screen(&mut app, 100, 20).contains("Reading history"));
        assert!(screen(&mut app, 100, 20).contains("syncing"));
        app.update(Msg::Commits(Ok(Vec::new())));
        app.update(Msg::Worktree(Ok(None)));
        assert!(screen(&mut app, 160, 20).contains("Nothing here yet"));
        press(&mut app, KeyCode::Char('3'));
        assert!(screen(&mut app, 100, 20).contains("No activity"));
        press(&mut app, KeyCode::Char('2'));
        app.update(Msg::Commits(Err("disk on fire".to_owned())));
        assert!(screen(&mut app, 100, 20).contains("disk on fire"));
        app.watch = WatchStatus::Disabled;
        assert!(screen(&mut app, 100, 20).contains("paused"));
        app.watch = WatchStatus::Failed("limit".to_owned());
        assert!(screen(&mut app, 100, 20).contains("not watching"));
        app.update(Msg::Notice("heads up".to_owned()));
        assert!(screen(&mut app, 100, 20).contains("heads up"));
        press(&mut app, KeyCode::Char('?'));
        assert!(screen(&mut app, 100, 40).contains("any key to close"));
    }

    #[test]
    fn help_lists_every_section_in_two_columns_when_one_does_not_fit() {
        let (_t, mut app) = real_app();
        press(&mut app, KeyCode::Char('?'));
        // Tall enough for one column: everything, one under another.
        let tall = screen(&mut app, 100, 120);
        for (section, _) in super::HELP {
            assert!(tall.contains(section), "{section}: {tall}");
        }
        let row_of = |s: &str, needle: &str| s.lines().position(|l| l.contains(needle));
        assert!(row_of(&tall, "Everywhere") < row_of(&tall, "Agent (M)"));
        // A usual terminal: two columns, every section still shown.
        let short = screen(&mut app, 120, 45);
        for (section, _) in super::HELP {
            assert!(short.contains(section), "{section}: {short}");
        }
        assert!(short.contains("A reopens"), "{short}");
        let column_of = |needle: &str| {
            short
                .lines()
                .find_map(|l| l.find(needle).map(|i| l[..i].chars().count()))
                .expect("shown")
        };
        assert_ne!(column_of("Everywhere"), column_of("Search"), "{short}");
    }

    #[test]
    fn filtered_feed_and_new_markers_render() {
        let (_t, mut app) = real_app();
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('w'));
        press(&mut app, KeyCode::Char('w'));
        press(&mut app, KeyCode::Char('w'));
        press(&mut app, KeyCode::Enter);
        let s = screen(&mut app, 120, 20);
        assert!(s.contains("esc clears"), "{s}");
        app.feed.filter = Some(crate::app::Filter {
            key: "nope".to_owned(),
            grouping: crate::hotspots::Grouping::Files,
        });
        assert!(screen(&mut app, 120, 20).contains("No changes touch nope"));
        app.feed.filter = None;
        let id = app.feed.commits[0].id.clone();
        app.feed.fresh.insert(id);
        let s = screen(&mut app, 120, 20);
        assert!(s.contains("✦ 1 new"), "{s}");
    }

    #[test]
    fn hotspots_render() {
        let (_t, mut app) = real_app();
        press(&mut app, KeyCode::Char('3'));
        press(&mut app, KeyCode::Char('w'));
        press(&mut app, KeyCode::Char('w'));
        press(&mut app, KeyCode::Char('w'));
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 120, 20);
        assert!(s.contains("main.rs"), "{s}");
        assert!(s.contains("changes"), "{s}");
        press(&mut app, KeyCode::Char('m'));
        assert!(screen(&mut app, 120, 20).contains("src/"));
    }

    #[test]
    fn search_renders_both_modes() {
        let (t, mut app) = real_app();
        press(&mut app, KeyCode::Char('/'));
        assert!(screen(&mut app, 100, 20).contains("file name…"));
        app.update(Msg::Files(search::list_files(t.path())));
        let all = screen(&mut app, 100, 20);
        assert!(
            all.contains("README.md") && all.contains("4 of 4 files"),
            "{all}"
        );
        press(&mut app, KeyCode::Char('m'));
        press(&mut app, KeyCode::Char('a'));
        let s = screen(&mut app, 100, 20);
        assert!(s.contains("main.rs"), "{s}");
        assert!(s.contains("of 4 files"), "{s}");
        for c in "zzzz".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(screen(&mut app, 100, 20).contains("No matches"));

        press(&mut app, KeyCode::Tab);
        assert!(screen(&mut app, 100, 20).contains("searching"));
        let generation = app.search.generation;
        let result = TextResults {
            matches: vec![
                TextMatch {
                    path: "src/main.rs".to_owned(),
                    line: 1,
                    text: "    fn main() {}".to_owned(),
                    ranges: vec![(7, 11)],
                },
                TextMatch {
                    path: "src/main.rs".to_owned(),
                    line: 5,
                    text: "fn extra() {}".to_owned(),
                    ranges: vec![(0, 2)],
                },
            ],
            literal: true,
            truncated: true,
            cancelled: false,
        };
        app.update(Msg::Text {
            generation,
            result: Ok(result),
        });
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 100, 20);
        assert!(s.contains("2 matches · literal · capped"), "{s}");
        assert!(s.contains("│"), "grouped path column:\n{s}");
        app.update(Msg::Text {
            generation,
            result: Err("bad regex".to_owned()),
        });
        assert!(screen(&mut app, 100, 20).contains("bad regex"));
        app.search.query.clear();
        app.search.error = None;
        app.search.text = TextResults::default();
        assert!(screen(&mut app, 100, 20).contains("Search file contents"));
    }

    #[test]
    fn a_pull_request_opened_by_number_shows_no_age() {
        let (_t, mut app) = real_app();
        let mut entry = git::feed::Entry::blank(git::Target::PullRequest(13));
        entry.summary = "Pull request #13".to_owned();
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n";
        app.update(Msg::Diff {
            entry: Box::new(entry),
            result: git::diff::parse(diff).map_err(|e| e.to_string()),
            refresh: false,
            file: None,
        });
        let s = screen(&mut app, 120, 20);
        assert!(s.contains("Pull request #13"), "{s}");
        assert!(s.contains("#13 · checkout unknown · +"), "{s}");
        assert!(!s.contains(" ago"), "{s}");
    }

    #[test]
    fn no_fixing_agent_fits_an_80_column_footer() {
        let (t, mut app) = real_app();
        let none = crate::explain::agent::select_editor(crate::explain::agent::Choice::Auto, None);
        app.set_fixer(&none.map(|agent| crate::fix::Fixer {
            commit: true,
            agent,
            model: None,
            timeout: std::time::Duration::from_secs(1),
            max_excerpt_bytes: 1,
        }));
        let entry = app.feed.commits[0].clone();
        let files = git::diff::load(&t.repo, entry.target).map_err(|e| e.to_string());
        app.update(Msg::Diff {
            entry: Box::new(entry),
            result: files,
            refresh: false,
            file: None,
        });
        press(&mut app, KeyCode::Char('f'));
        let s = screen(&mut app, 80, 24);
        assert!(s.contains("install Claude Code, Codex or pi"), "{s}");
    }

    #[test]
    fn the_fix_prompt_warns_when_pi_is_not_kept_in_the_checkout() {
        let (t, mut app) = real_app();
        app.set_fixer(&Ok(crate::fix::Fixer {
            commit: true,
            agent: crate::explain::agent::Agent::Pi,
            model: None,
            timeout: std::time::Duration::from_secs(1),
            max_excerpt_bytes: 1024,
        }));
        let entry = app.feed.commits[0].clone();
        let files = git::diff::load(&t.repo, entry.target).map_err(|e| e.to_string());
        app.update(Msg::Diff {
            entry: Box::new(entry),
            result: files,
            refresh: false,
            file: None,
        });
        press(&mut app, KeyCode::Char('f'));
        let s = screen(&mut app, 80, 24);
        assert!(s.contains("pi, unconfined edits"), "{s}");
        assert!(s.contains("can't be kept inside"), "{s}");
        app.set_fixer(&Ok(crate::fix::Fixer {
            commit: true,
            agent: crate::explain::agent::Agent::Claude,
            model: None,
            timeout: std::time::Duration::from_secs(1),
            max_excerpt_bytes: 1024,
        }));
        assert!(!screen(&mut app, 80, 24).contains("can't be kept inside"));
    }

    #[test]
    fn the_fix_prompt_and_running_fixes_render() {
        let (t, mut app) = real_app();
        app.set_fixer(&Ok(crate::fix::Fixer {
            commit: true,
            agent: crate::explain::agent::Agent::Claude,
            model: Some("sonnet".to_owned()),
            timeout: std::time::Duration::from_secs(1),
            max_excerpt_bytes: 1024,
        }));
        let entry = app.feed.commits[0].clone();
        let files = git::diff::load(&t.repo, entry.target).map_err(|e| e.to_string());
        app.update(Msg::Diff {
            entry: Box::new(entry),
            result: files,
            refresh: false,
            file: None,
        });
        assert!(screen(&mut app, 140, 30).contains("f fix"));
        press(&mut app, KeyCode::Char('f'));
        for c in "split this into two functions, one per concern, "
            .repeat(4)
            .chars()
        {
            press(&mut app, KeyCode::Char(c));
        }
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 140, 30);
        assert!(s.contains(" Fix "), "{s}");
        assert!(s.contains("claude · sonnet edits this checkout"), "{s}");
        assert!(s.contains("docs/guide.md"), "{s}");
        assert!(
            s.contains("one per concern, ▏"),
            "the cursor follows the text: {s}"
        );
        assert!(s.contains("⏎ send · esc cancel"), "{s}");

        press(&mut app, KeyCode::Enter);
        let s = screen(&mut app, 140, 30);
        assert!(!s.contains(" Fix "), "{s}");
        assert!(s.contains("fixing in this checkout"), "{s}");
        app.fix.running.push(crate::app::Running {
            id: 99,
            root: Some("/wt/x".into()),
            checkout: "x".to_owned(),
            since: app.now,
            concerns: None,
        });
        assert!(screen(&mut app, 140, 30).contains("2 fixes running"));
        app.notice = Some(format!("Fixed in x: {}", "long ".repeat(40)));
        let footer = screen(&mut app, 60, 10)
            .lines()
            .last()
            .unwrap_or_default()
            .to_owned();
        assert!(
            footer.trim_start().starts_with("Fixed in x: long"),
            "{footer}"
        );
        assert!(footer.contains('…'), "{footer}");
    }

    #[test]
    fn detail_and_file_views_render() {
        let (t, mut app) = real_app();
        let entry = app.feed.commits[0].clone();
        let files = git::diff::load(&t.repo, entry.target).map_err(|e| e.to_string());
        app.update(Msg::Diff {
            entry: Box::new(entry),
            result: files,
            refresh: false,
            file: None,
        });
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Files 3"), "{s}");
        assert!(s.contains("a wide change"), "{s}");
        press(&mut app, KeyCode::Char('/'));
        for c in "zzzz".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Files 0/3"), "{s}");
        assert!(s.contains("/ zzzz_"), "{s}");
        assert!(s.contains("No files match"), "{s}");
        app.update(Msg::Key(KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        )));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('G'));
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('J'));
        screen(&mut app, 140, 30);

        app.update(Msg::File {
            path: "src/main.rs".to_owned(),
            content: Ok("fn main() {}\n\tlet x = 1;\n".to_owned()),
            line: 2,
            marks: BTreeSet::from([2]),
            root: None,
        });
        // The commit underneath doesn't touch this file, so opening it
        // marked nothing; mark a line by hand to draw one.
        if let Some(View::File(f)) = app.views.last_mut() {
            f.marks = BTreeSet::from([2]);
        }
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 100, 20);
        assert!(s.contains("Rust"), "{s}");
        assert!(s.contains("1 changed lines"), "{s}");
        assert!(s.contains("›"), "{s}");
        assert!(s.contains("2/2"), "the cursor's line: {s}");
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 100, 20);
        assert!(
            s.contains("2 lines selected · v end · a ask · f fix · esc clear"),
            "{s}"
        );
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);

        app.update(Msg::File {
            path: "empty.txt".to_owned(),
            content: Ok(String::new()),
            line: 1,
            marks: BTreeSet::new(),
            root: None,
        });
        assert!(screen(&mut app, 100, 20).contains("Empty file"));
        press(&mut app, KeyCode::Esc);
        app.update(Msg::File {
            path: "b.bin".to_owned(),
            content: Err("It's a binary file.".to_owned()),
            line: 1,
            marks: BTreeSet::new(),
            root: None,
        });
        assert!(screen(&mut app, 100, 20).contains("binary"));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);

        app.update(Msg::Diff {
            entry: Box::new(app.feed.commits[0].clone()),
            result: Ok(Vec::new()),
            refresh: false,
            file: None,
        });
        assert!(screen(&mut app, 100, 20).contains("No changes"));
    }

    #[test]
    fn labels_preview_and_file_kinds_render() {
        use crate::git::feed::Entry;
        use crate::git::{FileStat, FileStatus, Target};
        use crate::labels::Size;

        let file = |path: &str, status, binary| FileStat {
            path: path.to_owned(),
            old_path: None,
            status,
            added: 3,
            removed: 1,
            binary,
        };
        let mk = |id: &str, size, reverted, is_revert| Entry {
            target: Target::Commit(git2::Oid::ZERO_SHA1),
            id: id.to_owned(),
            short: id.to_owned(),
            summary: format!("change {id}"),
            body: "Why this change matters.\nSecond line.".to_owned(),
            author: "claude".to_owned(),
            time: 0,
            files: (0..40)
                .map(|i| match i % 4 {
                    0 => file(&format!("src/f{i}.rs"), FileStatus::Deleted, false),
                    1 => file(&format!("src/f{i}.rs"), FileStatus::Renamed, false),
                    2 => file(&format!("img/f{i}.png"), FileStatus::Added, true),
                    _ => file(&format!("f{i}.rs"), FileStatus::Modified, false),
                })
                .collect(),
            added: 3,
            removed: 1,
            modules: vec![".".to_owned(), "src".to_owned()],
            size,
            wide: true,
            reverted,
            is_revert,
            root: None,
        };
        let (mut app, _) = App::new(
            RepoInfo {
                name: "x".to_owned(),
                branch: None,
            },
            1,
            100,
            0,
            false,
        );
        app.tab = Tab::Feed;
        app.update(Msg::Commits(Ok(vec![
            mk("aaaaaaa", Size::Xl, true, false),
            mk("bbbbbbb", Size::Medium, false, true),
            mk("ccccccc", Size::Small, false, false),
        ])));
        app.update(Msg::Worktree(Ok(None)));
        let s = screen(&mut app, 200, 30);
        for needle in [
            "↺ reverted",
            "↩ revert",
            "▲ xl",
            "▴ medium",
            "⇄ wide",
            "claude",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        assert!(s.contains("Why this change matters."), "{s}");
        assert!(s.contains("(root)"), "{s}");
        assert!(s.contains("more"), "file overflow line:\n{s}");
        assert!(s.contains("bin"), "{s}");

        app.feed.filter = Some(crate::app::Filter {
            key: "src".to_owned(),
            grouping: crate::hotspots::Grouping::Modules,
        });
        assert!(screen(&mut app, 200, 30).contains("module"));
        app.feed.filter = None;

        let mut renamed = mk("ddddddd", Size::Small, false, false);
        renamed.files[0].old_path = Some("src/old.rs".to_owned());
        app.update(Msg::Diff {
            entry: Box::new(renamed.clone()),
            result: Ok(vec![crate::git::diff::FileDiff {
                stat: renamed.files[0].clone(),
                hunks: Vec::new(),
            }]),
            refresh: false,
            file: None,
        });
        assert!(screen(&mut app, 140, 20).contains("← src/old.rs"));
        app.views.clear();

        let mut wt = mk("worktree", Size::Small, false, false);
        wt.target = Target::WorkingTree;
        app.update(Msg::Diff {
            entry: Box::new(wt),
            result: Ok(Vec::new()),
            refresh: false,
            file: None,
        });
        assert!(screen(&mut app, 140, 20).contains("Uncommitted changes"));
    }

    #[test]
    fn the_footer_shows_the_agents_at_work_until_they_finish() {
        let (t, mut app) = real_app();
        app.set_explainer(&Ok(crate::app::pi_for_tests()));
        app.set_fixer(&Ok(crate::fix::Fixer {
            commit: true,
            agent: crate::explain::agent::Agent::Claude,
            model: None,
            timeout: std::time::Duration::from_secs(1),
            max_excerpt_bytes: 1024,
        }));
        let footer = |app: &mut App| {
            screen(app, 140, 30)
                .lines()
                .last()
                .unwrap_or_default()
                .to_owned()
        };
        assert!(!footer(&mut app).contains('⠋'), "idle: nothing at work");
        let entry = app.feed.commits[0].clone();
        let files = git::diff::load(&t.repo, entry.target).expect("diff");
        let key = crate::explain::diff_key(&entry, &files);
        app.update(Msg::Diff {
            entry: Box::new(entry),
            result: Ok(files),
            refresh: false,
            file: None,
        });
        // A fix of selected lines in the diff.
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('f'));
        for c in "rename it".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        let f = footer(&mut app);
        assert!(f.contains("Asked the agent to fix this"), "{f}");
        assert!(f.contains("fixing in this checkout 0:00"), "{f}");
        // The notice goes with the next key; the fix still shows, and its
        // time runs.
        press(&mut app, KeyCode::Char('j'));
        app.update(Msg::Tick(app.now + 7));
        let f = footer(&mut app);
        assert!(!f.contains("Asked the agent"), "{f}");
        assert!(f.contains("fixing in this checkout 0:07"), "{f}");
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        // A question too, still showing once its panel is left.
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.views.last(), Some(View::Detail(_))));
        let f = footer(&mut app);
        assert!(f.contains("fixing in this checkout 0:07 · "), "{f}");
        assert!(f.contains("answering 0:00"), "{f}");
        // Elsewhere too (the first esc clears the selection).
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert!(app.views.is_empty());
        assert!(footer(&mut app).contains("answering 0:00"));
        app.update(Msg::Answered {
            key,
            result: Err("timed out".to_owned()),
        });
        let id = app.fix.running.first().map(|r| r.id).expect("running");
        app.update(Msg::Fixed {
            id,
            result: Err("gave up".to_owned()),
        });
        let f = footer(&mut app);
        assert!(!f.contains("fixing in") && !f.contains("answering"), "{f}");
        assert!(f.contains("Couldn't fix in this checkout"), "{f}");
    }

    #[test]
    fn several_agents_at_work_are_counted_in_the_footer() {
        let (_t, mut app) = real_app();
        let running = |id| crate::app::Running {
            id,
            root: None,
            checkout: "x".to_owned(),
            since: app.now,
            concerns: None,
        };
        let (a, b) = (running(1), running(2));
        app.fix.running.extend([a, b]);
        app.explain.question_for_tests(1, app.now);
        app.explain.question_for_tests(2, app.now - 5);
        assert_eq!(app.explain.questions_running(), Some((2, app.now - 5)));
        let s = screen(&mut app, 140, 30);
        assert!(
            s.contains("2 fixes running · ⠋ answering 2 questions"),
            "{s}"
        );
        // Too narrow for both: the work keeps its place over the notice.
        app.notice = Some("a long notice ".repeat(10));
        let s = screen(&mut app, 30, 10);
        assert!(
            s.lines().last().is_some_and(|l| l.contains("2 fixes")),
            "{s}"
        );
    }

    #[test]
    fn selections_answers_and_the_ask_prompt_render() {
        use crate::explain::question::Question;
        let (t, mut app) = real_app();
        app.set_explainer(&Ok(crate::app::pi_for_tests()));
        let entry = app.feed.commits[0].clone();
        let files = git::diff::load(&t.repo, entry.target).expect("diff");
        let key = crate::explain::diff_key(&entry, &files);
        app.update(Msg::Diff {
            entry: Box::new(entry),
            result: Ok(files.clone()),
            refresh: false,
            file: None,
        });
        assert!(screen(&mut app, 140, 30).contains("v select"), "hints");
        // Down to src/main.rs, whose diff has a few lines.
        let main = files
            .iter()
            .position(|f| f.stat.path == "src/main.rs")
            .expect("main");
        for _ in 0..main {
            press(&mut app, KeyCode::Char('j'));
        }
        press(&mut app, KeyCode::Char('v'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 140, 30);
        assert!(
            s.contains("3 rows selected · v end · a ask · f fix · esc clear"),
            "{s}"
        );
        press(&mut app, KeyCode::Char('v'));
        let s = screen(&mut app, 140, 30);
        assert!(
            s.contains("3 rows selected · a ask · f fix · esc clear"),
            "v again ends it: {s}"
        );
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }

        press(&mut app, KeyCode::Char('a'));
        for c in "why?".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Ask pi about src/main.rs:1-5"), "{s}");
        assert!(s.contains("It sees the whole diff and these lines"), "{s}");
        assert!(s.contains("why?▏"), "{s}");
        press(&mut app, KeyCode::Enter);
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Q why?"), "{s}");
        assert!(s.contains("about src/main.rs:1-5"), "{s}");
        assert!(s.contains("pi is answering"), "{s}");
        assert!(s.contains("ask more"), "hints: {s}");
        app.update(Msg::Answered {
            key,
            result: Ok(Question {
                question: "why?".to_owned(),
                answer: "To greet.\n\nPolitely.".to_owned(),
                refs: vec![crate::explain::Ref {
                    path: "src/main.rs".to_owned(),
                    hunk: Some(0),
                    label: "@@ hunk".to_owned(),
                }],
                about: Some("src/main.rs:1-5".to_owned()),
            }),
        });
        let s = screen(&mut app, 140, 30);
        for needle in ["To greet.", "Politely.", "Code", "› src/main.rs"] {
            assert!(s.contains(needle), "{needle}: {s}");
        }
        assert!(!s.contains("is answering"), "{s}");
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        // A failed follow-up says why, under the answers.
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Enter);
        app.update(Msg::Answered {
            key,
            result: Err("timed out".to_owned()),
        });
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Couldn't answer: timed out"), "{s}");
        assert!(s.contains("To greet."), "{s}");

        // A whole file, with nothing selected, says so.
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('a'));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("can read the file"), "{s}");
    }

    #[test]
    fn the_answer_panel_follows_the_selected_pointer() {
        use crate::explain::question::Question;
        let (_t, mut app) = real_app();
        app.set_explainer(&Ok(crate::app::pi_for_tests()));
        let entry = app.feed.worktree.clone().expect("dirty");
        app.update(Msg::Diff {
            entry: Box::new(entry.clone()),
            result: Ok(Vec::new()),
            refresh: false,
            file: None,
        });
        // An empty change has nothing to ask about; open the panel by hand.
        let at = |label: &str| crate::explain::Ref {
            path: "src/main.rs".to_owned(),
            hunk: None,
            label: label.to_owned(),
        };
        let long = "word ".repeat(200);
        let mut view = crate::app::AnswerView::new(
            1,
            entry,
            Vec::new(),
            crate::explain::question::About {
                place: "src/main.rs".to_owned(),
                excerpt: String::new(),
            },
        );
        view.answered = (0..3)
            .map(|i| crate::app::Answered {
                question: Question {
                    question: format!("q{i}"),
                    answer: long.clone(),
                    refs: vec![at(&format!("pointer {i}"))],
                    about: None,
                },
                agent: if i == 0 { "claude" } else { "pi" }.to_owned(),
            })
            .collect();
        view.scroll = usize::MAX;
        app.views.push(crate::app::View::Answer(Box::new(view)));
        let s = screen(&mut app, 80, 16);
        assert!(s.contains("Uncommitted changes"), "{s}");
        assert!(s.contains("pointer 2"), "starts at the end: {s}");
        press(&mut app, KeyCode::Char('g'));
        let s = screen(&mut app, 80, 16);
        assert!(s.contains("pointer 0") && !s.contains("pointer 2"), "{s}");
        assert!(s.contains("answered by pi"), "{s}");
        assert!(
            screen(&mut app, 80, 120).contains("answered by claude"),
            "each answer names its own agent"
        );
        press(&mut app, KeyCode::Char('G'));
        let s = screen(&mut app, 80, 16);
        assert!(s.contains("pointer 2"), "{s}");
    }

    #[test]
    fn a_long_selection_previews_its_first_lines() {
        let (t, mut app) = real_app();
        app.set_explainer(&Ok(crate::app::pi_for_tests()));
        app.ask.draft = Some(crate::app::AskDraft {
            entry: app.feed.commits[0].clone(),
            files: Vec::new(),
            about: crate::explain::question::About {
                place: "a.rs:1-9".to_owned(),
                excerpt: "@@ -1 +1 @@\n-a\n+b\n c\n+d\n+e\n+f\n".to_owned(),
            },
            text: String::new(),
        });
        drop(t);
        let s = screen(&mut app, 100, 30);
        assert!(
            s.contains("-a") && s.contains("+b") && s.contains("+d"),
            "{s}"
        );
        assert!(!s.contains("+e"), "{s}");
        assert!(s.contains("… 2 more lines"), "{s}");
    }

    #[test]
    fn the_agent_picker_renders() {
        use crate::explain::agent::{Choice, Pick, Setting};
        let (_t, mut app) = real_app();
        app.set_agents(
            Setting {
                pick: Pick::Agent(Choice::Pi),
                model: Some("anthropic/x".to_owned()),
            },
            true,
        );
        press(&mut app, KeyCode::Char('M'));
        let s = screen(&mut app, 100, 30);
        for needle in [
            "Agent",
            "--explain-cmd",
            "[pi]",
            " claude ",
            "Model (blank for the agent's default)",
            "provider/model",
            "anthropic/x▏",
            "←→ agent",
        ] {
            assert!(s.contains(needle), "{needle}: {s}");
        }
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
    }

    /// The real app with the newest commit's diff open and an explanation
    /// asked for: the app, the diff, and the request's key.
    fn explaining() -> (TestRepo, App, Vec<git::diff::FileDiff>, u64) {
        let (t, mut app) = real_app();
        app.set_explainer(&Ok(crate::app::pi_for_tests()));
        let entry = app.feed.commits[0].clone();
        let files = git::diff::load(&t.repo, entry.target).expect("diff");
        app.update(Msg::Diff {
            entry: Box::new(entry),
            result: Ok(files.clone()),
            refresh: false,
            file: None,
        });
        assert!(screen(&mut app, 140, 30).contains("x explain"));
        let effects = app.update(Msg::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));
        let [crate::app::Effect::Explain { key, .. }] = effects.as_slice() else {
            panic!("asked: {effects:?}")
        };
        let key = *key;
        (t, app, files, key)
    }

    #[test]
    fn explanations_render_while_asking_and_after_failing() {
        let (_t, mut app, _, key) = explaining();
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Asking pi to explain this change"), "{s}");
        assert!(s.contains("Explain"), "crumbs: {s}");
        assert!(s.contains("go to code"), "hints: {s}");

        app.update(Msg::Explained {
            key,
            result: Err("pi failed (exit status: 1): not logged in".to_owned()),
        });
        let s = screen(&mut app, 100, 20);
        assert!(s.contains("Couldn't explain this change"), "{s}");
        assert!(s.contains("not logged in"), "{s}");
        assert!(s.contains("failed"), "{s}");
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
    }

    #[test]
    fn explanations_render_walkthrough_and_diagram() {
        use crate::explain::{Answer, Explanation};

        let (_t, mut app, files, key) = explaining();
        let answer = r#"{
          "intent": "Say hello instead of hi, and add modules for docs and a library.",
          "steps": [
            {"title": "Greeting", "detail": "main now prints hello.",
             "refs": [{"file": "src/main.rs", "hunk": 1}, {"file": "nowhere.rs"}]},
            {"title": "New modules", "detail": "", "refs": []}
          ],
          "diagram": {"kind": "components", "title": "What depends on what",
            "nodes": [
              {"id": "main", "label": "main", "change": "changed", "refs": [{"file": "src/main.rs"}]},
              {"id": "lib", "label": "lib::a", "change": "added", "refs": [{"file": "lib/a.rs"}]},
              {"id": "old", "label": "legacy", "change": "removed"},
              {"id": "docs", "label": "guide", "change": "same"}
            ],
            "edges": [
              {"from": "main", "to": "lib", "label": "will call", "change": "added"},
              {"from": "lib", "to": "main", "label": "", "change": "same"},
              {"from": "main", "to": "old", "label": "used to call", "change": "removed"}
            ]},
          "concerns": [{"text": "extra() is never called.", "refs": [{"file": "src/main.rs", "hunk": 1}]}]
        }"#;
        let explanation = Explanation::validate(answer, &files).expect("valid");
        assert_eq!(explanation.unexplained.len(), 1, "docs/guide.md");
        app.update(Msg::Explained {
            key,
            result: Ok(Answer {
                explanation,
                cached: true,
                agent: None,
            }),
        });
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 140, 30);
        for needle in [
            "Walkthrough",
            "◆ Overview",
            " 1 Greeting",
            "⚠ Concerns 1",
            "? Unexplained 1",
            "1 bad pointer dropped",
            "Intent",
            "Say hello",
            "Diagram · components",
            "What depends on what",
            "main ~",
            "├─▶ lib::a +  will call",
            "│   ↓",
            "│   main ~ ↺",
            "└─▶ legacy −  used to call",
            "guide",
            "+ added",
            "2 steps · 1 concern · 1 hunk unexplained",
            "from cache",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        let press = |app: &mut App, code| {
            app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        };
        // The detail pane follows the selected pointer.
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        screen(&mut app, 140, 8);
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("▌"), "{s}");
        press(&mut app, KeyCode::Tab);

        // Without a model, the guardrails say so.
        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("○ Guardrails"), "{s}");
        assert!(s.contains("there is no architecture model"), "{s}");

        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Step 1 of 2"), "{s}");
        assert!(s.contains("main now prints hello."), "{s}");
        assert!(s.contains("› src/main.rs  @@"), "{s}");
        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("pointed at no code"), "{s}");
        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Worth a second look"), "{s}");
        assert!(s.contains("⚠ extra() is never called."), "{s}");
        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Not covered by the walkthrough"), "{s}");
        assert!(s.contains("› docs/guide.md  @@ -0,0 +1 @@"), "{s}");
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
    }

    #[test]
    fn follow_up_questions_render() {
        use crate::explain::question::Question;
        use crate::explain::{Answer, Explanation};

        let (_t, mut app, files, key) = explaining();
        let explanation =
            Explanation::validate(r#"{"intent": "Say hello."}"#, &files).expect("valid");
        app.update(Msg::Explained {
            key,
            result: Ok(Answer {
                explanation,
                cached: false,
                agent: None,
            }),
        });
        let press = |app: &mut App, code| {
            app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
        };
        assert!(screen(&mut app, 140, 30).contains("a ask"), "hint");
        press(&mut app, KeyCode::Char('a'));
        for c in "why hello?".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let s = screen(&mut app, 100, 24);
        for needle in [
            " Ask ",
            "Ask pi about this change",
            "It sees the change and its explanation",
            "why hello?▏",
            "⏎ send · esc cancel",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        press(&mut app, KeyCode::Enter);
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("answering your question 0:00"), "{s}");
        assert!(!s.contains("Ask pi about"), "the prompt closed: {s}");
        let path = files[0].stat.path.clone();
        app.update(Msg::Answered {
            key,
            result: Ok(Question {
                question: "why hello?".to_owned(),
                answer: "It is friendlier.\n\nAnd longer.".to_owned(),
                refs: vec![crate::explain::Ref {
                    path: path.clone(),
                    hunk: Some(0),
                    label: "@@ hunk".to_owned(),
                }],
                about: None,
            }),
        });
        let s = screen(&mut app, 140, 30);
        for needle in [
            "Q1 why hello?",
            "Question 1 of 1",
            "Q why hello?",
            "It is friendlier.",
            "And longer.",
            "Code",
            &format!("› {path}  @@ hunk"),
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        assert!(!s.contains("answering"), "{s}");
        press(&mut app, KeyCode::Char('a'));
        let s = screen(&mut app, 100, 24);
        assert!(s.contains("its explanation and 1 earlier answer"), "{s}");
        press(&mut app, KeyCode::Esc);
        // An answer without code has no Code heading.
        app.update(Msg::Answered {
            key,
            result: Ok(Question {
                question: "and?".to_owned(),
                answer: "Nothing else.".to_owned(),
                refs: Vec::new(),
                about: None,
            }),
        });
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Question 2 of 2") && !s.contains(" Code"), "{s}");
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
    }

    #[test]
    fn diagram_less_explanations_say_so() {
        use crate::explain::Explanation;

        let (_t, mut app) = real_app();
        let wt = app.feed.worktree.clone().expect("dirty");
        let mut view = crate::app::ExplainView {
            key: 0,
            entry: wt,
            files: Vec::new(),
            agent: "pi".to_owned(),
            status: crate::app::Status::Ready(
                Box::new(Explanation::validate(r#"{"intent": "Tidy."}"#, &[]).expect("valid")),
                false,
            ),
            pos: crate::app::ListPos::default(),
            pane: crate::app::Pane::Outline,
            target: 0,
            scroll: 0,
            height: 0,
            rows: 0,
            question: None,
            marked: std::collections::BTreeSet::new(),
            reload: None,
        };
        view.entry.root = None;
        app.views.push(crate::app::View::Explain(Box::new(view)));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Uncommitted changes"), "{s}");
        assert!(s.contains("No diagram"), "{s}");
        assert!(s.contains("every hunk explained"), "{s}");
        assert!(s.contains("just now"), "{s}");
    }

    #[test]
    fn concerns_show_their_marks_and_how_their_fixes_went() {
        use crate::explain::Explanation;
        use crate::git::commit::Outcome;

        let (_t, mut app) = real_app();
        app.set_fixer(&Ok(crate::fix::Fixer {
            commit: true,
            agent: crate::explain::agent::Agent::Claude,
            model: None,
            timeout: std::time::Duration::from_secs(1),
            max_excerpt_bytes: 1024,
        }));
        let mut entry = app.feed.worktree.clone().expect("dirty");
        entry.root = None;
        let json = r#"{"intent": "Tidy.", "concerns": [
            {"text": "First"}, {"text": "Second"}, {"text": "Third"}, {"text": "Fourth"}]}"#;
        app.views.push(crate::app::View::Explain(Box::new(
            crate::app::ExplainView {
                key: 0,
                entry,
                files: Vec::new(),
                agent: "pi".to_owned(),
                status: crate::app::Status::Ready(
                    Box::new(Explanation::validate(json, &[]).expect("valid")),
                    false,
                ),
                pos: crate::app::ListPos {
                    selected: 2,
                    ..crate::app::ListPos::default()
                },
                pane: crate::app::Pane::Detail,
                target: 0,
                scroll: 0,
                height: 0,
                rows: 0,
                question: None,
                marked: BTreeSet::new(),
                reload: None,
            },
        )));
        press(&mut app, KeyCode::Char(' '));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("[x] ⚠ First"), "{s}");
        assert!(s.contains("[ ] ⚠ Second"), "{s}");
        assert!(s.contains("space mark"), "the footer tells how: {s}");

        // Fixes concern `target`, then answers it with `result`.
        let fix = |app: &mut App, target: usize, result: Result<Outcome, String>| {
            if let Some(crate::app::View::Explain(v)) = app.views.last_mut() {
                v.target = target;
            }
            if target > 0 {
                press(app, KeyCode::Char(' '));
            }
            press(app, KeyCode::Char('f'));
            let effects = app.update(Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
            let [crate::app::Effect::Fix { id, .. }] = effects.as_slice() else {
                panic!("expected a fix, got {effects:?}");
            };
            let id = *id;
            move |app: &mut App| {
                app.update(Msg::Fixed {
                    id,
                    result: result.map(|outcome| crate::fix::Done {
                        summary: "did it".to_owned(),
                        outcome,
                    }),
                });
            }
        };
        let answer = fix(
            &mut app,
            0,
            Ok(Outcome::Committed {
                id: git2::Oid::from_str("a1b2c3d4e5").expect("oid"),
                branch: "main".to_owned(),
                stale_index: false,
            }),
        );
        app.now += 75;
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("⋯ fixing 1:15"), "{s}");
        assert!(
            s.contains("fixing in this checkout 1:15"),
            "the header: {s}"
        );
        assert!(s.contains("[ ] ⚠ First"), "sent, so unmarked: {s}");
        answer(&mut app);
        fix(
            &mut app,
            1,
            Ok(Outcome::Kept("HEAD is detached".to_owned())),
        )(&mut app);
        fix(&mut app, 2, Ok(Outcome::Unchanged))(&mut app);
        fix(&mut app, 3, Err("timed out".to_owned()))(&mut app);
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("✓ committed a1b2c3d to main: did it"), "{s}");
        assert!(
            s.contains("○ left uncommitted (HEAD is detached): did it"),
            "{s}"
        );
        assert!(s.contains("– nothing changed: did it"), "{s}");
        assert!(s.contains("✗ couldn't fix: timed out"), "{s}");
    }

    #[test]
    fn wraps_text_to_a_width() {
        assert_eq!(super::wrap("", 5), [] as [String; 0]);
        assert_eq!(super::wrap("a b\n\nc", 10), ["a b", "", "c"]);
        assert_eq!(super::wrap("aa bb cc", 5), ["aa bb", "cc"]);
        assert_eq!(super::wrap("x", 0), ["x"]);
        assert_eq!(super::wrap("日本語", 4), ["日本", "語"]);
    }

    #[test]
    fn the_header_reports_available_updates() {
        let (mut app, _) = App::new(
            RepoInfo {
                name: "x".to_owned(),
                branch: None,
            },
            1,
            100,
            0,
            false,
        );
        app.update = Some(crate::app::UpdateStatus::Available);
        assert!(screen(&mut app, 100, 12).contains("update available"));
        app.update = Some(crate::app::UpdateStatus::Current);
        assert!(!screen(&mut app, 100, 12).contains("update available"));
    }

    #[test]
    fn search_shows_indexing_before_files_arrive() {
        let (_t, mut app) = real_app();
        press(&mut app, KeyCode::Char('/'));
        assert!(screen(&mut app, 100, 20).contains("indexing"));
        app.update(Msg::Files(Vec::new()));
        assert!(screen(&mut app, 100, 20).contains("Find a file"));
    }

    /// A Branches tab with every kind of row: the current checkout, a dirty
    /// linked worktree with a draft PR, a remote branch, a detached checkout
    /// and a PR without a local branch.
    fn branches_app() -> App {
        use crate::app::{Refresh, pull_entry};
        use crate::git::branches::{Branch, Branches, Worktree};
        use crate::github::{Checks, PullRequest};
        use crate::labels::Size;

        let pr = |number: u64, head: &str, draft: bool, checks| PullRequest {
            open_checks: Some(Vec::new()),
            conflicts: None,
            bot: false,
            number,
            title: format!("Pull request number {number}"),
            author: "claude".to_owned(),
            draft,
            head: head.to_owned(),
            head_sha: "a1b2c3d".to_owned(),
            base: "main".to_owned(),
            url: String::new(),
            review: None,
            fork: false,
            updated: 2_500,
            added: 9,
            removed: 4,
            checks,
        };
        let changes = |summary: &str, size| {
            let mut e = pull_entry(&pr(0, "", false, None));
            summary.clone_into(&mut e.summary);
            e.size = size;
            e.added = 120;
            e.removed = 30;
            e
        };
        let mk = |name: &str, ahead_behind, worktree: Option<Worktree>| Branch {
            name: name.to_owned(),
            branch: Some(name.to_owned()),
            remote: name.starts_with("origin/"),
            ahead_behind,
            changes: Some(changes(&format!("work on {name}"), Size::Large)),
            worktree,
        };
        let wt = |name: &str, current: bool, dirty: bool| Worktree {
            name: name.to_owned(),
            path: std::path::PathBuf::from(name),
            current,
            main: current && name == "main",
            dirty: dirty.then(|| changes("dirty", Size::Small)),
        };
        let (mut app, _) = App::new(
            RepoInfo {
                name: "x".to_owned(),
                branch: None,
            },
            1,
            100,
            3_000,
            false,
        );
        app.set_refresh(Refresh {
            branches: Some(5),
            pulls: Some(60),
        });
        // Every kind of row shows under `all`; the open pull request
        // default has its own test.
        app.branches.filter = crate::app::RowFilter::All;
        press(&mut app, KeyCode::Char('1'));
        assert!(screen(&mut app, 120, 20).contains("Scanning branches"));
        assert!(screen(&mut app, 120, 20).contains("PRs loading"));
        app.update(Msg::Branches(Ok(Branches {
            base: Some("origin/main".to_owned()),
            branches: vec![
                mk("main", Some((0, 2)), Some(wt("main", true, false))),
                mk(
                    "agent/auth",
                    Some((3, 1)),
                    Some(wt("agent-wt", false, true)),
                ),
                mk("origin/feat", Some((2, 0)), None),
                Branch {
                    ahead_behind: None,
                    changes: None,
                    ..mk("detached", None, None)
                },
            ],
        })));
        app.update(Msg::Pulls(Ok((
            "o/r".to_owned(),
            vec![
                pr(42, "agent/auth", true, Some(Checks::Failing)),
                pr(43, "elsewhere", false, Some(Checks::Passing)),
            ],
        ))));
        app
    }

    #[test]
    fn collisions_show_on_rows_and_in_the_totals() {
        use crate::git::overlap::{Collision, Level, Overlaps};
        let collision = |first: &str, second: &str, level| Collision {
            first: first.to_owned(),
            second: second.to_owned(),
            level,
            files: Vec::new(),
        };
        let mut app = branches_app();
        assert!(!screen(&mut app, 120, 20).contains('⚠'));
        app.update(Msg::Overlaps(Ok(Overlaps {
            collisions: vec![
                collision("agent/auth", "origin/feat", Level::Conflict),
                collision("agent/auth", "main", Level::Overlap),
            ],
            unchecked: 2,
        })));
        let s = screen(&mut app, 120, 20);
        let line = |name: &str| s.lines().find(|l| l.contains(name)).unwrap_or_default();
        assert!(line("agent/auth").contains("⚠1"), "{s}");
        assert!(line("origin/feat").contains("⚠1"), "{s}");
        assert!(line(" main").contains("≈1"), "{s}");
        assert!(!line("detached").contains('⚠'), "{s}");
        assert!(s.contains("⚠ 1 conflict "), "{s}");
        assert!(s.contains("≈ 1 overlap "), "{s}");
        assert!(s.contains("2 unchecked"), "{s}");

        app.update(Msg::Overlaps(Err("no repo".to_owned())));
        assert!(screen(&mut app, 120, 20).contains("Collisions: no repo"));
    }

    #[test]
    fn the_collision_list_renders_and_scrolls() {
        use crate::app::{CollisionList, CollisionRow, ListPos};
        use crate::git::overlap::Level;
        let row = |i: usize, level| CollisionRow {
            other: "agent/auth".to_owned(),
            path: format!("src/file{i}.rs"),
            level,
        };
        let mut app = branches_app();
        app.branches.collisions = Some(CollisionList {
            name: "main".to_owned(),
            rows: (0..30)
                .map(|i| {
                    row(
                        i,
                        if i == 0 {
                            Level::Conflict
                        } else {
                            Level::Overlap
                        },
                    )
                })
                .collect(),
            pos: ListPos::default(),
        });
        let s = screen(&mut app, 120, 30);
        assert!(s.contains("main collides with"), "{s}");
        assert!(s.contains("⚠ agent/auth"), "{s}");
        assert!(s.contains("≈ agent/auth"), "{s}");
        assert!(s.contains("src/file0.rs"), "{s}");
        assert!(!s.contains("src/file29.rs"), "{s}");
        press(&mut app, KeyCode::Char('G'));
        let s = screen(&mut app, 120, 30);
        assert!(s.contains("src/file29.rs"), "{s}");
        assert!(!s.contains("src/file0.rs"), "{s}");
    }

    #[test]
    fn branch_name_filter_and_removal_dialog_render() {
        let mut app = branches_app();
        // / narrows by name, with a cursor while editing.
        press(&mut app, KeyCode::Char('/'));
        let s = screen(&mut app, 120, 20);
        assert!(s.contains("· _"), "cursor: {s}");
        for c in "agent".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        let s = screen(&mut app, 120, 20);
        assert!(s.contains("Branches 1"), "{s}");
        assert!(s.contains("agent/auth"), "{s}");
        // No matches say so.
        for c in "zzz".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(screen(&mut app, 120, 20).contains("No rows match"));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);

        // d asks before removing anything; risky rows are refused.
        press(&mut app, KeyCode::Char('d'));
        assert!(app.branches.confirm.is_none(), "current checkout");
        assert!(
            app.notice
                .as_deref()
                .is_some_and(|n| n.contains("running in"))
        );
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('d'));
        assert!(app.branches.confirm.is_none(), "dirty worktree");
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('d'));
        assert!(app.branches.confirm.is_none(), "remote branch");
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('d'));
        assert!(app.branches.confirm.is_none(), "PR-only row");
        // A plain branch asks.
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('d'));
        assert!(app.branches.confirm.is_some());
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 100, 20);
        assert!(s.contains("Delete branch detached?"), "{s}");
        assert!(s.contains("y remove"), "{s}");

        // A worktree with a branch warns about both, and about its PR.
        app.branches.confirm = Some(crate::app::Removal {
            worktree: Some(("agent-wt".to_owned(), "/x/agent-wt".into())),
            branch: Some(crate::app::BranchRemoval {
                name: "agent/auth".to_owned(),
                tip: None,
            }),
            unmerged: Some(3),
            pull: Some(42),
        });
        let s = screen(&mut app, 100, 20);
        assert!(
            s.contains("Remove worktree agent-wt and delete branch agent/auth?"),
            "{s}"
        );
        assert!(s.contains("⚠ 3 commits not on origin/main"), "{s}");
        assert!(s.contains("#42"), "{s}");
        // y confirms; anything else cancels.
        press(&mut app, KeyCode::Char('y'));
        assert!(app.branches.confirm.is_none());
    }

    #[test]
    fn the_selected_branch_row_is_grey_across_the_pane() {
        let mut app = branches_app();
        let (w, h) = (160, 20);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("terminal");
        terminal.draw(|f| draw(f, &mut app)).expect("draw");
        let buf = terminal.backend().buffer().clone();
        let row_of = |needle: &str| {
            (0..h)
                .find(|&y| {
                    (0..w)
                        .map(|x| buf[(x, y)].symbol())
                        .collect::<String>()
                        .contains(needle)
                })
                .expect(needle)
        };
        let grey = |y: u16| (1..w - 1).all(|x| buf[(x, y)].bg == crate::theme::ROW);
        assert!(grey(row_of("work on main")), "the selected row");
        assert!(!grey(row_of("work on origin/feat")), "other rows");
    }

    #[test]
    fn branches_render() {
        use crate::app::PullStatus;
        use crate::git::branches::Branches;
        use crate::github::PullsError;
        use crate::labels::Size;

        let mut app = branches_app();
        let mut dirty = crate::app::pull_entry(&app.branches.pulls[0]);
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 200, 20);
        for needle in [
            "Branches 5",
            "● here",
            "worktree",
            "remote",
            "pr ",
            "merged",
            "↑3 ↓1",
            "↑2",
            "●0",
            "#42 ✗ draft",
            "#43 ✓",
            "Pull request number 43",
            "work on origin/feat",
            "▲ large",
            "vs origin/main",
            "2 open PRs on o/r",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }

        let statuses = [
            (Err(PullsError::NoToken), "gh auth login"),
            (
                Err(PullsError::Unsupported(
                    "origin is not on github.com".to_owned(),
                )),
                "No PRs: origin",
            ),
            (
                Err(PullsError::Failed("rate limit".to_owned())),
                "PRs: rate limit",
            ),
        ];
        for (result, needle) in statuses {
            app.update(Msg::Pulls(result));
            let s = screen(&mut app, 160, 20);
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        app.branches.pull_status = PullStatus::Off;
        assert!(screen(&mut app, 160, 20).contains("PRs off"));

        // Branches, then worktrees, then pull requests; with none listed,
        // the hint says how to see everything.
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('f'));
        assert!(screen(&mut app, 160, 20).contains("· worktrees"));
        app.branches.list.branches.retain(|b| b.worktree.is_none());
        assert!(screen(&mut app, 160, 20).contains("f changes the filter"));
        press(&mut app, KeyCode::Char('f'));
        let s = screen(&mut app, 160, 20);
        assert!(s.contains("· pull requests"), "{s}");
        assert!(s.contains("No open pull requests"), "{s}");
        assert!(s.contains("f shows all branches"), "{s}");
        press(&mut app, KeyCode::Char('f'));

        app.update(Msg::Branches(Err("no repo".to_owned())));
        assert!(screen(&mut app, 160, 20).contains("no repo"));
        app.update(Msg::Branches(Ok(Branches::default())));
        assert!(screen(&mut app, 160, 20).contains("Nothing to show"));

        // A linked worktree's diff names the worktree and the tab.
        "Uncommitted changes in agent-wt".clone_into(&mut dirty.summary);
        dirty.size = Size::Small;
        dirty.target = crate::git::Target::WorkingTree;
        dirty.root = Some(std::path::PathBuf::from("/wt"));
        app.update(Msg::Diff {
            entry: Box::new(dirty),
            result: Ok(Vec::new()),
            refresh: false,
            file: None,
        });
        let s = screen(&mut app, 140, 20);
        assert!(s.contains("Uncommitted changes in agent-wt"), "{s}");
        assert!(s.contains("Branches  ›"), "{s}");
    }

    const ARCH_MODEL: &str = r#"version = 1

[components.app]
paths = ["src/app.rs"]
role = "The state machine"
owns = ["App", "Gone"]

[components.jobs]
paths = ["src/jobs.rs"]
role = "Runs the I/O"

[components.lib]
paths = ["src/lib.rs"]

[[flows]]
id = "effects"
steps = ["app", "jobs"]
summary = "Effects become I/O"

[[boundaries]]
id = "pure-app"
from = "app"
forbid_imports = ["std::fs"]
reason = "App stays testable"

[[boundaries]]
id = "jobs-alone"
from = "app"
forbid_components = ["jobs"]

[[invariants]]
id = "one-loop"
scope = ["app"]
rule = "One event loop"
verified_by = ["src/app.rs"]

[[decisions]]
id = "ansi"
summary = "Only 16 colours"
"#;

    /// The Arch tab over a small crate, read against `model` (or none).
    fn arch_app(model: Option<&str>, app_rs: &str) -> (TestRepo, App) {
        let t = TestRepo::new();
        t.write("Cargo.toml", "[package]\nname = \"demo\"\n");
        t.write("src/lib.rs", "mod app;\nmod jobs;\n");
        t.write("src/app.rs", app_rs);
        t.write("src/jobs.rs", "use crate::app::App;\npub fn run() {}\n");
        if let Some(m) = model {
            t.write(crate::arch::MODEL_PATH, m);
        }
        t.commit_at("init", 1_000);
        let (mut app, _) = App::new(
            RepoInfo {
                name: "demo".to_owned(),
                branch: Some("main".to_owned()),
            },
            1,
            1000,
            3_000,
            false,
        );
        app.set_explainer(&Err("no agent".to_owned()));
        press(&mut app, KeyCode::Char('5'));
        let settings = crate::arch::Settings {
            cache: None,
            max_files: 100,
            depth: 1,
        };
        let a = crate::arch::analyze(t.path(), t.repo.commondir(), &settings).expect("analysis");
        app.update(Msg::ArchLoaded(Ok(Box::new(a))));
        (t, app)
    }

    fn select_arch(app: &mut App, item: crate::app::ArchItem) {
        let i = app
            .arch
            .items()
            .iter()
            .position(|it| *it == item)
            .expect("item");
        app.arch.pos.selected = i;
    }

    #[test]
    fn the_arch_tab_renders_while_reading_and_when_it_fails() {
        let (mut app, _) = App::new(
            RepoInfo {
                name: "x".to_owned(),
                branch: None,
            },
            1,
            100,
            0,
            false,
        );
        press(&mut app, KeyCode::Char('5'));
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        assert!(screen(&mut app, 100, 20).contains("Reading the code"));
        app.update(Msg::ArchLoaded(Err("bad toml at line 3".to_owned())));
        let s = screen(&mut app, 100, 20);
        assert!(s.contains("Couldn't read the architecture"), "{s}");
        assert!(s.contains("bad toml at line 3"), "{s}");
        assert!(s.contains("5 Arch"), "tab bar: {s}");
    }

    #[test]
    fn the_arch_tab_renders_a_scan_without_a_model() {
        let (_t, mut app) = arch_app(None, "pub struct App;\n");
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 160, 30);
        for needle in [
            "inferred from the files",
            "g asks the agent to describe it",
            "✓ no boundary violations",
            "◆ System map",
            "Components and what they depend on",
            "w writes the model",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
    }

    #[test]
    fn escape_sequences_in_a_model_or_the_code_never_reach_the_terminal() {
        let model = ARCH_MODEL.replace("pure-app", "pure\\u001b[2Japp");
        assert_ne!(model, ARCH_MODEL);
        let (_t, mut app) = arch_app(Some(&model), "use std::fs;\npub struct App;\n");
        select_arch(&mut app, crate::app::ArchItem::Boundary(0));
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("pure·[2Japp"), "{s}");
        // What the code holds, as an import or a file name, isn't the
        // model's to clean.
        let a = app.arch.analysis.as_mut().expect("analysis");
        for v in &mut a.report.violations {
            v.import = "std\u{1b}[2J".to_owned();
            v.path = "src/\u{1b}]0;x\u{7}.rs".to_owned();
        }
        app.arch.error = Some("bad \u{1b}[2J".to_owned());
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("std"), "{s}");
        assert!(!s.contains(|c: char| c.is_control() && c != '\n'), "{s:?}");
    }

    #[test]
    fn a_partial_read_is_never_drawn_as_a_clean_pass() {
        let (_t, mut app) = arch_app(Some(ARCH_MODEL), "pub struct App;\n");
        let a = app.arch.analysis.as_mut().expect("analysis");
        assert_eq!(a.report.violations, []);
        a.report.truncated(2);
        a.report.unread(vec!["src/link".to_owned()]);
        let s = screen(&mut app, 160, 30);
        for needle in [
            "? no boundary violations in what was read",
            "? 3 unchecked files",
            "? pure-app",
            "2 files left out past --arch-max-files",
            "src/link",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        select_arch(&mut app, crate::app::ArchItem::Boundary(0));
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("? The code keeps to it in what was read"), "{s}");
        assert!(!s.contains("✓"), "{s}");
    }

    #[test]
    fn the_arch_tab_renders_a_clean_model() {
        let (_t, mut app) = arch_app(Some(ARCH_MODEL), "pub struct App;\npub struct Gone;\n");
        let s = screen(&mut app, 160, 30);
        for needle in [
            "3 components",
            "from .vert/arch.toml",
            "✓ no boundary violations",
            "✓ pure-app",
            "▣ app",
            "→ effects",
            "≡ Decisions 1",
            "jobs",
            "1 import",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        assert!(!s.contains("△ Drift"), "{s}");
        select_arch(&mut app, crate::app::ArchItem::Flow(0));
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("Effects become I/O"), "{s}");
        select_arch(&mut app, crate::app::ArchItem::Invariants);
        let s = screen(&mut app, 160, 30);
        assert!(
            s.contains("One event loop") && s.contains("checked by src/app.rs"),
            "{s}"
        );
        select_arch(&mut app, crate::app::ArchItem::Decisions);
        assert!(screen(&mut app, 160, 30).contains("Only 16 colours"));
        select_arch(&mut app, crate::app::ArchItem::Boundary(0));
        assert!(screen(&mut app, 160, 30).contains("The code keeps to it"));
    }

    #[test]
    fn the_arch_tab_renders_violations_and_drift() {
        let (_t, mut app) = arch_app(
            Some(ARCH_MODEL),
            "use std::fs;\nuse crate::jobs;\npub struct App;\n",
        );
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 160, 30);
        for needle in [
            "⊘ 2 violations",
            "△ ",
            "⊘ pure-app 1",
            "⊘ jobs-alone 1",
            "△ Drift",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        select_arch(&mut app, crate::app::ArchItem::Boundary(0));
        press(&mut app, KeyCode::Char('l'));
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("app must not use std::fs"), "{s}");
        assert!(s.contains("src/app.rs:1"), "{s}");
        assert!(s.contains("f asks the agent to fix"), "{s}");
        select_arch(&mut app, crate::app::ArchItem::Component(0));
        let s = screen(&mut app, 160, 40);
        for needle in [
            "The state machine",
            "✓ App",
            "Gone (no file exports it)",
            "Depends on",
            "Used by",
            "Files 1",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        // A component with many files draws the ones on screen, and the
        // one the cursor reaches.
        let name = app
            .arch
            .component_files
            .keys()
            .next()
            .cloned()
            .expect("one");
        let many: Vec<String> = (0..2000).map(|i| format!("src/many/f{i:04}.rs")).collect();
        app.arch.component_files.insert(name, many);
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("Files 2000"), "{s}");
        assert!(!s.contains("f1999.rs"), "{s}");
        let last = app.arch.stops().len() - 1;
        app.arch.target = last;
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("src/many/f1999.rs:1"), "{s}");
        assert!(s.contains("src/many/f1990.rs:1"), "rows above it too: {s}");
        select_arch(&mut app, crate::app::ArchItem::Drift);
        let s = screen(&mut app, 160, 30);
        assert!(
            s.contains("the model no longer says what the code does"),
            "{s}"
        );
        // A model that stops reading keeps the last read, and says so.
        app.update(Msg::ArchLoaded(Err("bad toml at line 9".to_owned())));
        let s = screen(&mut app, 160, 30);
        assert!(
            s.contains("can't read the model now") && s.contains("bad toml at line 9"),
            "{s}"
        );
        app.update(Msg::ArchLoaded(Err("x".to_owned())));
        // The question prompt and the confirmation draw over the tab.
        app.arch.question = Some("why?".to_owned());
        let s = screen(&mut app, 120, 30);
        assert!(s.contains("Ask the agent about the architecture"), "{s}");
        app.arch.question = None;
        app.arch.confirm_export = true;
        let s = screen(&mut app, 120, 30);
        assert!(s.contains("Replace .vert/arch.toml"), "{s}");
        screen(&mut app, 20, 6);
        let read = app.arch.analysis.as_ref().expect("read");
        let asked = Box::new(crate::app::ArchQuestion {
            model: read.model.clone(),
            report: read.report.clone(),
            question: "Why two?".to_owned(),
        });
        app.arch
            .answers
            .push((asked, "Because.\n\nReally.".to_owned()));
        app.arch.confirm_export = false;
        select_arch(&mut app, crate::app::ArchItem::Question(0));
        let s = screen(&mut app, 120, 30);
        assert!(s.contains("Because.") && s.contains("Q1 Why two?"), "{s}");
        assert!(!s.contains("The model has changed"), "{s}");
        // An answer about a model that has changed since says so.
        app.arch.answers[0]
            .0
            .model
            .ignore_paths
            .push("old/**".to_owned());
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("The model has changed since"), "{s}");
    }

    #[test]
    fn feed_rows_carry_architecture_badges() {
        let (_t, mut app) = real_app();
        let id = app.feed.commits[0].id.clone();
        app.guardrails.badges.insert(
            id,
            crate::arch::guard::Badge {
                violations: 2,
                drift: 1,
                api: 3,
                unread: 0,
            },
        );
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("⊘2 △1 ◇3"), "{s}");
    }

    #[test]
    fn a_branch_row_s_badge_covers_its_uncommitted_and_committed_changes() {
        use crate::git::Target;
        use crate::git::branches::{Branch, Branches, Worktree};
        use crate::git::feed::Entry;

        let (_t, mut app) = real_app();
        let entry = |id: &str| {
            let mut e = Entry::blank(Target::WorkingTree);
            e.id = id.to_owned();
            e.root = Some("/w/agent".into());
            e
        };
        app.update(Msg::Branches(Ok(Branches {
            base: None,
            branches: vec![Branch {
                name: "agent".to_owned(),
                branch: Some("agent".to_owned()),
                remote: false,
                ahead_behind: Some((1, 0)),
                changes: Some(entry("branch:agent")),
                worktree: Some(Worktree {
                    name: "agent".to_owned(),
                    path: "/w/agent".into(),
                    current: false,
                    main: false,
                    dirty: Some(entry("worktree:agent")),
                }),
            }],
        })));
        let badge = |violations, api| crate::arch::guard::Badge {
            violations,
            drift: 0,
            api,
            unread: 0,
        };
        let badges = &mut app.guardrails.badges;
        badges.insert("worktree:agent".to_owned(), badge(1, 2));
        badges.insert("branch:agent".to_owned(), badge(0, 5));
        app.branches.filter = crate::app::RowFilter::All;
        press(&mut app, KeyCode::Char('1'));
        let s = screen(&mut app, 160, 30);
        assert!(s.contains("⊘1 ◇5"), "{s}");
    }

    #[test]
    fn explanations_render_guardrails_and_behaviours() {
        use crate::arch::check::{CheckReport, Violation, ViolationKind};
        use crate::explain::{Answer, Explanation};

        let (_t, mut app, files, key) = explaining();
        let guard = crate::arch::guard::Guard {
            report: CheckReport {
                violations: vec![Violation {
                    path: "src/main.rs".to_owned(),
                    line: 1,
                    rule: "pure-app".to_owned(),
                    kind: ViolationKind::ForbiddenImport,
                    import: "std::fs".to_owned(),
                    from: "main".to_owned(),
                    target: None,
                    reason: "stay pure".to_owned(),
                }],
                ..CheckReport::default()
            },
            ..crate::arch::guard::Guard::default()
        };
        // While the agent works, vert's own check shows at once.
        app.guardrails.model = Some((std::sync::Arc::default(), crate::arch::Source::Committed));
        app.guardrails
            .guards
            .insert(key, Some(Box::new(guard.clone())));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("Shape and guardrails, checked by vert"), "{s}");
        assert!(s.contains("src/main.rs:1 pure-app"), "{s}");
        assert!(s.contains("⊘1"), "{s}");
        let answer = r#"{
          "intent": "Say hello.",
          "arch_impact": "No new coupling.",
          "behaviors": [
            {"title": "Greets louder", "kind": "ui", "before": "hi", "after": "hello",
             "refs": [{"file": "src/main.rs", "hunk": 1}], "verified_by_tests": []}
          ],
          "invariant_checks": [
            {"id": "one-loop", "rule": "One loop", "status": "tension", "detail": "a second loop", "refs": []},
            {"id": "pure", "rule": "Pure", "status": "holds", "detail": "", "refs": []}
          ],
          "steps": [],
          "concerns": []
        }"#;
        let mut explanation = Explanation::validate(answer, &files).expect("valid");
        explanation.ground(Some(guard), &files);
        app.update(Msg::Explained {
            key,
            result: Ok(Answer {
                explanation,
                cached: false,
                agent: None,
            }),
        });
        for (w, h) in SIZES {
            screen(&mut app, w, h);
        }
        let s = screen(&mut app, 140, 30);
        for needle in [
            "⊘ Guardrails 1",
            "◇ Behaviours 1",
            "Shape",
            "No new coupling.",
            "1 behaviour",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 140, 30);
        for needle in [
            "[ ] ⊘ src/main.rs:1 pure-app",
            "[ ] △ one-loop: a second loop",
            "✓ pure",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        press(&mut app, KeyCode::Char('l'));
        press(&mut app, KeyCode::Char(' '));
        assert!(screen(&mut app, 140, 30).contains("[x] ⊘ src/main.rs:1"));
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Char('j'));
        let s = screen(&mut app, 140, 30);
        for needle in [
            "Greets louder",
            "before hi",
            "after  hello",
            "no test checks it",
        ] {
            assert!(s.contains(needle), "missing {needle}:\n{s}");
        }
        // Without a check, the pane says why.
        press(&mut app, KeyCode::Char('k'));
        let model = || {
            let m = crate::arch::model::ArchModel {
                ignore_paths: vec!["gen/**".to_owned()],
                ..crate::arch::model::ArchModel::default()
            };
            Some((Box::new(m), crate::arch::Source::Committed))
        };
        app.update(Msg::ModelLoaded(Ok(model())));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("vert is checking this change"), "{s}");
        app.update(Msg::ChangeChecked {
            key,
            generation: app.guardrails.generation,
            guard: None,
        });
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("vert can't check this change"), "{s}");
        app.update(Msg::ModelLoaded(Ok(None)));
        let s = screen(&mut app, 140, 30);
        assert!(s.contains("there is no architecture model"), "{s}");
    }
}
