//! The explain view: an outline of the agent's walkthrough on the left, the
//! selected part on the right, with the diagram drawn as a tree of arrows.

use std::collections::{BTreeMap, BTreeSet};

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{
    Hints, clock, empty_state, highlight, marker, panel, plural, spinner, truncate, width, wrap,
};
use crate::app::{ConcernFix, ExplainView, Item, Pane, Status, concern_key, guard_marks, items};
use crate::arch::check::ApiChangeKind;
use crate::arch::guard::Guard;
use crate::explain::InvariantStatus;
use crate::explain::question::Question;
use crate::explain::{Change, Diagram, Explanation, Ref, tree};
use crate::git::commit::Outcome;
use crate::git::short_id;
use crate::highlight::sanitize;
use crate::theme;

/// Footer hints for the explain view.
pub const EXPLAIN_HINTS: Hints = &[
    ("tab", "pane"),
    ("j/k", "move"),
    ("⏎", "go to code"),
    ("J/K", "scroll"),
    ("a", "ask"),
    ("r", "explain again"),
    ("space", "mark"),
    ("f", "fix"),
    ("c", "last fix"),
    ("esc", "back"),
];

/// What the concerns pane shows beside each concern: whether it is marked
/// to fix, and how a fix asked for it went.
#[derive(Debug, Clone, Copy)]
pub struct ConcernMarks<'a> {
    /// Concerns marked with `space`.
    pub marked: &'a BTreeSet<String>,
    /// Fixes asked for concerns of this diff, by [`concern_key`].
    pub fixes: Option<&'a BTreeMap<String, ConcernFix>>,
    /// The time now (Unix seconds), for how long a fix has run.
    pub now: i64,
}

/// Draws the explain view.
///
/// `asking` is since when the agent has been answering a follow-up question,
/// and `fixes` how the fixes asked for its concerns went.
/// `guard` is vert's own architecture check of the change, shown while
/// the agent works.
pub fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    v: &mut ExplainView,
    (asking, fixes, guard): (
        Option<i64>,
        Option<&BTreeMap<String, ConcernFix>>,
        Option<&Guard>,
    ),
    now: i64,
    tick: usize,
) {
    let [summary, body] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(area);
    let guard = v.explanation().and_then(|e| e.guard.as_deref()).or(guard);
    draw_summary(frame, summary, v, (asking, guard), now, tick);
    match &v.status {
        Status::Asking(since) => {
            let block = panel(true);
            let inner = block.inner(body);
            frame.render_widget(block, body);
            let waiting = format!(
                "{} so far · esc goes back to the diff; the answer is kept when it comes",
                clock(now - since)
            );
            let asking = format!(
                "{} Asking {} to explain this change…",
                spinner(tick),
                v.agent
            );
            match guard {
                // What vert found itself needs no agent: shown at once.
                Some(g) => {
                    let mut out = Detail::new(usize::from(inner.width), None);
                    out.blank();
                    out.text(&asking, theme::bold());
                    out.text(&waiting, theme::muted());
                    out.blank();
                    out.heading("Shape and guardrails, checked by vert");
                    guard_facts(
                        &mut out,
                        g,
                        None,
                        ConcernMarks {
                            marked: &v.marked,
                            fixes,
                            now,
                        },
                    );
                    frame.render_widget(Paragraph::new(out.lines), inner);
                }
                None => empty_state(frame, inner, &asking, &waiting),
            }
        }
        Status::Failed(why) => {
            let block = panel(true);
            let inner = block.inner(body);
            frame.render_widget(block, body);
            let w = usize::from(inner.width).saturating_sub(4).max(1);
            let mut lines = vec![
                Line::raw(""),
                Line::from(Span::styled(
                    "  Couldn't explain this change",
                    theme::bold(),
                )),
                Line::raw(""),
            ];
            lines.extend(
                wrap(&crate::highlight::sanitize(why), w)
                    .into_iter()
                    .map(|l| Line::from(Span::styled(format!("  {l}"), theme::muted()))),
            );
            lines.push(Line::raw(""));
            lines.push(Line::from(vec![
                Span::styled("  r", theme::accent()),
                Span::styled(" tries again", theme::muted()),
            ]));
            frame.render_widget(Paragraph::new(lines), inner);
        }
        Status::Ready(..) => draw_ready(frame, body, v, fixes, now),
    }
}

/// Draws the follow-up question being written over everything else.
pub fn draw_question(frame: &mut Frame<'_>, area: Rect, v: &ExplainView) {
    let Some(typed) = &v.question else {
        return;
    };
    let earlier = v.explanation().map_or(0, |e| e.questions.len());
    super::prompt::draw_prompt(
        frame,
        area,
        (" Ask ", super::prompt::SEND),
        typed,
        |inner| {
            let context = if earlier == 0 {
                "It sees the change and its explanation".to_owned()
            } else {
                format!(
                    "It sees the change, its explanation and {}",
                    plural(earlier, "earlier answer")
                )
            };
            vec![
                Line::from(Span::styled(
                    truncate(&format!("Ask {} about this change", v.agent), inner),
                    theme::bold(),
                )),
                Line::from(Span::styled(truncate(&context, inner), theme::muted())),
            ]
        },
    );
}

/// How a concern's fix went, in a line and its colour.
fn fix_status(fix: &ConcernFix, now: i64) -> (String, Style) {
    match fix {
        ConcernFix::Fixing { since } => (
            format!("⋯ fixing {}", clock(now - since)),
            Style::default().fg(theme::INFO),
        ),
        ConcernFix::Done(done) => match &done.outcome {
            Outcome::Committed { id, branch, .. } => (
                format!(
                    "✓ committed {} to {}: {}",
                    short_id(*id),
                    sanitize(branch),
                    done.summary
                ),
                Style::default().fg(theme::ADDED),
            ),
            Outcome::Unchanged => (
                format!("– nothing changed: {}", done.summary),
                theme::muted(),
            ),
            Outcome::Kept(why) => (
                format!("○ left uncommitted ({}): {}", sanitize(why), done.summary),
                Style::default().fg(theme::WARN),
            ),
        },
        ConcernFix::Failed(why) => (
            format!("✗ couldn't fix: {why}"),
            Style::default().fg(theme::REMOVED),
        ),
    }
}

fn draw_summary(
    frame: &mut Frame<'_>,
    area: Rect,
    v: &ExplainView,
    (asking, guard): (Option<i64>, Option<&Guard>),
    now: i64,
    tick: usize,
) {
    let e = &v.entry;
    let title = if e.is_own_worktree() {
        "Uncommitted changes"
    } else {
        e.summary.as_str()
    };
    let [l1, l2, l3] = Layout::vertical([Constraint::Length(1); 3]).areas(area);
    if let Some(g) = guard {
        let mut spans = vec![Span::raw(" ")];
        let badge = g.badge();
        if badge.violations == 0 {
            spans.push(Span::styled(
                "✓ no boundary broken ",
                Style::default().fg(theme::ADDED),
            ));
        }
        spans.extend(super::badge_spans(Some(badge)));
        let untested = v.explanation().map_or(0, |e| e.untested_behaviors);
        if untested > 0 {
            spans.push(Span::styled(
                format!("· {} ", plural(untested, "untested behaviour")),
                Style::default().fg(theme::WARN),
            ));
        }
        frame.render_widget(Line::from(spans), l3);
    }
    frame.render_widget(
        Line::from(vec![
            Span::raw(" "),
            Span::styled(
                truncate(title, usize::from(area.width).saturating_sub(2)),
                theme::bold(),
            ),
        ]),
        l1,
    );
    let mut state = match &v.status {
        Status::Asking(since) => format!("{} asking {}", spinner(tick), clock(now - since)),
        Status::Ready(_, true) => "from cache · r explains again".to_owned(),
        Status::Ready(_, false) => "just now".to_owned(),
        Status::Failed(_) => "failed".to_owned(),
    };
    if let Some(since) = asking {
        state = format!(
            "{state} · {} answering your question {}",
            spinner(tick),
            clock(now - since)
        );
    }
    frame.render_widget(
        Line::from(vec![
            Span::raw(" "),
            Span::styled(e.short.clone(), Style::default().fg(theme::WARN)),
            Span::styled(
                format!(" · explained by {} · {state}", v.agent),
                theme::muted(),
            ),
        ]),
        l2,
    );
}

fn draw_ready(
    frame: &mut Frame<'_>,
    area: Rect,
    v: &mut ExplainView,
    fixes: Option<&BTreeMap<String, ConcernFix>>,
    now: i64,
) {
    // Borrowed by field, so the scroll positions stay writable.
    let Status::Ready(e, _) = &v.status else {
        return;
    };
    let outline = items(e);
    let item = outline
        .get(v.pos.selected)
        .copied()
        .unwrap_or(Item::Overview);
    let outline_w = (area.width * 3 / 10).clamp(24, 40).min(area.width / 2);
    let [left, right] =
        Layout::horizontal([Constraint::Length(outline_w), Constraint::Min(10)]).areas(area);

    let mut block = panel(v.pane == Pane::Outline).title(" Walkthrough ");
    if e.dropped > 0 {
        block = block.title_bottom(
            Line::from(Span::styled(
                format!(" {} dropped ", plural(e.dropped, "bad pointer")),
                theme::muted(),
            ))
            .alignment(Alignment::Right),
        );
    }
    let inner = block.inner(left);
    frame.render_widget(block, left);
    let height = usize::from(inner.height);
    let offset = v.pos.scrolled(height, outline.len());
    let w = usize::from(inner.width).saturating_sub(1);
    let rows: Vec<Line<'_>> = outline
        .iter()
        .enumerate()
        .skip(offset)
        .take(height)
        .map(|(i, it)| {
            let selected = i == v.pos.selected;
            let (text, style) = outline_row(e, *it);
            let style = if selected {
                style.add_modifier(Modifier::BOLD)
            } else {
                style
            };
            let line = Line::from(vec![
                marker(selected),
                Span::styled(truncate(&text, w), style),
            ]);
            highlight(line, selected, w + 1)
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), inner);

    let block = panel(v.pane == Pane::Detail).title(format!(" {} ", item_title(e, item)));
    let inner = block.inner(right);
    frame.render_widget(block, right);
    let selected = (v.pane == Pane::Detail).then_some(v.target);
    let marks = ConcernMarks {
        marked: &v.marked,
        fixes,
        now,
    };
    let (lines, target_rows) = detail_lines(e, item, usize::from(inner.width), selected, marks);
    let h = usize::from(inner.height);
    v.height = h;
    v.rows = lines.len();
    if let Some(&row) = selected.and_then(|t| target_rows.get(t)) {
        if row < v.scroll {
            v.scroll = row;
        } else if h > 0 && row >= v.scroll + h {
            v.scroll = row + 1 - h;
        }
    }
    v.scroll = v.scroll.min(lines.len().saturating_sub(h.max(1)));
    let visible: Vec<Line<'static>> = lines.into_iter().skip(v.scroll).take(h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn outline_row(e: &Explanation, item: Item) -> (String, Style) {
    match item {
        Item::Overview => ("◆ Overview".to_owned(), theme::accent()),
        Item::Guardrails => {
            let broken = e.guard.as_ref().map_or(0, |g| g.report.violations.len())
                + e.invariant_checks
                    .iter()
                    .filter(|c| c.status == InvariantStatus::Violated)
                    .count();
            if broken > 0 {
                (
                    format!("⊘ Guardrails {broken}"),
                    Style::default().fg(theme::REMOVED),
                )
            } else if e.guard.is_none() {
                // Nothing was checked: no tick for it.
                ("○ Guardrails".to_owned(), theme::muted())
            } else {
                ("✓ Guardrails".to_owned(), Style::default().fg(theme::ADDED))
            }
        }
        Item::Behaviors => (
            format!("◇ Behaviours {}", e.behaviors.len()),
            Style::default().fg(theme::INFO),
        ),
        Item::Step(i) => (
            format!(
                "{:>2} {}",
                i + 1,
                e.steps.get(i).map_or("", |s| s.title.as_str())
            ),
            theme::text(),
        ),
        Item::Concerns => (
            format!("⚠ Concerns {}", e.concerns.len()),
            Style::default().fg(theme::WARN),
        ),
        Item::Unexplained => (
            format!("? Unexplained {}", e.unexplained.len()),
            Style::default().fg(theme::HIGHLIGHT),
        ),
        Item::Question(i) => (
            format!(
                "Q{} {}",
                i + 1,
                e.questions.get(i).map_or("", |q| q.question.as_str())
            ),
            Style::default().fg(theme::INFO),
        ),
    }
}

fn item_title(e: &Explanation, item: Item) -> String {
    match item {
        Item::Overview => "Overview".to_owned(),
        Item::Guardrails => "Shape and guardrails".to_owned(),
        Item::Behaviors => "What it does differently".to_owned(),
        Item::Step(i) => format!("Step {} of {}", i + 1, e.steps.len()),
        Item::Concerns => "Worth a second look".to_owned(),
        Item::Unexplained => "Not covered by the walkthrough".to_owned(),
        Item::Question(i) => format!("Question {} of {}", i + 1, e.questions.len()),
    }
}

/// Builds the right pane: text lines, and the row of each place the cursor
/// stops, in the order [`crate::app::stops`] lists them.
fn detail_lines(
    e: &Explanation,
    item: Item,
    pane_width: usize,
    selected: Option<usize>,
    marks: ConcernMarks<'_>,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut out = Detail::new(pane_width, selected);
    match item {
        Item::Overview => overview(&mut out, e),
        Item::Guardrails => guardrails(&mut out, e, marks),
        Item::Behaviors => behaviors(&mut out, e),
        Item::Step(i) => {
            if let Some(step) = e.steps.get(i) {
                out.text(&step.title, theme::bold());
                if !step.detail.is_empty() {
                    out.blank();
                    out.text(&step.detail, theme::text());
                }
                out.blank();
                out.heading("Code");
                if step.refs.is_empty() {
                    out.text(
                        "The agent pointed at no code for this step.",
                        theme::muted(),
                    );
                }
                for r in &step.refs {
                    out.reference(r);
                }
            }
        }
        Item::Concerns => {
            for (i, note) in e.concerns.iter().enumerate() {
                if i > 0 {
                    out.blank();
                }
                // A concern without code is a stop of its own: its text.
                let selected_stop = note.refs.is_empty() && out.target();
                let first = out.lines.len();
                let mark = if marks.marked.contains(&concern_key(note)) {
                    "[x] ⚠ "
                } else {
                    "[ ] ⚠ "
                };
                out.prefixed(mark, Style::default().fg(theme::WARN), &note.text);
                if selected_stop {
                    out.mark_at(first);
                }
                if let Some(fix) = marks.fixes.and_then(|f| f.get(&concern_key(note))) {
                    let (text, style) = fix_status(fix, marks.now);
                    out.indented(4, &text, style);
                }
                for r in &note.refs {
                    out.reference(r);
                }
            }
        }
        Item::Unexplained => {
            out.text(
                "No step or diagram box covers these hunks. They may be harmless, or work \
                 nobody asked for: read them yourself.",
                theme::muted(),
            );
            out.blank();
            for r in &e.unexplained {
                out.reference(r);
            }
            unaccounted(&mut out, e);
        }
        Item::Question(i) => {
            if let Some(q) = e.questions.get(i) {
                out.question(q);
            }
        }
    }
    (out.lines, out.targets)
}

/// Accumulates the right pane's lines. Every line starts with a one-column
/// selection marker.
pub(super) struct Detail {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) targets: Vec<usize>,
    selected: Option<usize>,
    width: usize,
}

impl Detail {
    /// An empty pane `pane_width` columns wide, with code pointer
    /// `selected` highlighted.
    pub(super) fn new(pane_width: usize, selected: Option<usize>) -> Self {
        Self {
            lines: Vec::new(),
            targets: Vec::new(),
            selected,
            width: pane_width.saturating_sub(2).max(8),
        }
    }

    pub(super) fn push(&mut self, spans: Vec<Span<'static>>) {
        let mut line = vec![Span::raw(" ")];
        line.extend(spans);
        self.lines.push(Line::from(line));
    }

    pub(super) fn blank(&mut self) {
        self.lines.push(Line::raw(""));
    }

    pub(super) fn heading(&mut self, text: &str) {
        self.push(vec![Span::styled(text.to_owned(), theme::accent_bold())]);
    }

    pub(super) fn text(&mut self, text: &str, style: Style) {
        for l in wrap(text, self.width) {
            self.push(vec![Span::styled(l, style)]);
        }
    }

    /// Wrapped text after a marker, continuation lines indented to match.
    pub(super) fn prefixed(&mut self, mark: &str, style: Style, text: &str) {
        let indent = width(mark);
        for (i, l) in wrap(text, self.width.saturating_sub(indent).max(1))
            .into_iter()
            .enumerate()
        {
            let lead = if i == 0 {
                Span::styled(mark.to_owned(), style)
            } else {
                Span::raw(" ".repeat(indent))
            };
            self.push(vec![lead, Span::styled(l, theme::text())]);
        }
    }

    /// Wrapped text in `style`, every line indented by `indent` columns.
    pub(super) fn indented(&mut self, indent: usize, text: &str, style: Style) {
        for l in wrap(text, self.width.saturating_sub(indent).max(1)) {
            self.push(vec![Span::raw(" ".repeat(indent)), Span::styled(l, style)]);
        }
    }

    /// Marks the next line as the code pointer with the next target index,
    /// returning whether it is the selected one.
    pub(super) fn target(&mut self) -> bool {
        let index = self.targets.len();
        self.targets.push(self.lines.len());
        self.selected == Some(index)
    }

    /// Starts the last pushed line with the selection marker.
    pub(super) fn mark_last(&mut self) {
        self.mark_at(self.lines.len().saturating_sub(1));
    }

    /// Starts line `row` with the selection marker.
    pub(super) fn mark_at(&mut self, row: usize) {
        if let Some(line) = self.lines.get_mut(row)
            && let Some(first) = line.spans.first_mut()
        {
            *first = marker(true);
        }
    }

    /// What was asked, and where in the change, when asked from the diff.
    pub(super) fn asked(&mut self, question: &str, place: Option<&str>) {
        self.prefixed("Q ", Style::default().fg(theme::INFO), question);
        if let Some(place) = place {
            self.indented(2, &format!("about {place}"), theme::muted());
        }
    }

    /// A question, its answer and the code the answer points at.
    pub(super) fn question(&mut self, q: &Question) {
        self.asked(&q.question, q.about.as_deref());
        self.answer(q);
    }

    /// An answer and the code it points at, under its question.
    pub(super) fn answer(&mut self, q: &Question) {
        self.blank();
        for (n, paragraph) in q.answer.split("\n\n").enumerate() {
            if n > 0 {
                self.blank();
            }
            self.text(paragraph, theme::text());
        }
        if !q.refs.is_empty() {
            self.blank();
            self.heading("Code");
        }
        for r in &q.refs {
            self.reference(r);
        }
    }

    /// A place in a file the cursor can stop at: its path and line, and
    /// what is there.
    pub(super) fn place(&mut self, path: &str, line: usize, label: &str, style: Style) {
        let selected = self.target();
        let at = format!("{path}:{line}");
        let at_w = width(&at);
        let label = truncate(label, self.width.saturating_sub(at_w + 4));
        let at_style = if selected {
            theme::accent_bold()
        } else {
            theme::bold()
        };
        self.push(vec![
            Span::styled("› ", theme::accent()),
            Span::styled(truncate(&at, self.width.saturating_sub(2)), at_style),
            Span::styled(format!("  {label}"), style),
        ]);
        if selected {
            self.mark_last();
        }
    }

    pub(super) fn reference(&mut self, r: &Ref) {
        let selected = self.target();
        let path_w = width(&r.path);
        let label = truncate(&r.label, self.width.saturating_sub(path_w + 4));
        let style = if selected {
            theme::accent_bold()
        } else {
            theme::bold()
        };
        self.push(vec![
            Span::styled("› ", theme::accent()),
            Span::styled(truncate(&r.path, self.width.saturating_sub(2)), style),
            Span::styled(format!("  {label}"), theme::muted()),
        ]);
        if selected {
            self.mark_last();
        }
    }
}

fn overview(out: &mut Detail, e: &Explanation) {
    out.heading("Intent");
    out.text(&e.intent, theme::text());
    out.blank();
    if let Some(shape) = &e.arch_impact {
        out.heading("Shape");
        out.text(shape, theme::text());
        out.blank();
    }
    match &e.diagram {
        Some(d) => diagram(out, d),
        None => out.text(
            "No diagram: the agent judged the change clear enough without one.",
            theme::muted(),
        ),
    }
    out.blank();
    let mut counts = Vec::new();
    if !e.behaviors.is_empty() {
        counts.push(plural(e.behaviors.len(), "behaviour"));
    }
    counts.push(plural(e.steps.len(), "step"));
    if !e.concerns.is_empty() {
        counts.push(plural(e.concerns.len(), "concern"));
    }
    counts.push(if e.unexplained.is_empty() {
        "every hunk explained".to_owned()
    } else {
        format!("{} unexplained", plural(e.unexplained.len(), "hunk"))
    });
    out.text(&counts.join(" · "), theme::muted());
}

/// *Guardrails*: what vert's check found, then the agent's judgement
/// against each invariant. Violations and strained invariants are stops,
/// marked like concerns.
fn guardrails(out: &mut Detail, e: &Explanation, marks: ConcernMarks<'_>) {
    let keys: Vec<String> = guard_marks(e).into_iter().map(|m| m.key).collect();
    let mut next = 0;
    match &e.guard {
        Some(g) => {
            guard_facts(out, g, Some((&keys, &mut next)), marks);
        }
        None => out.text(
            "vert didn't check this change: there is no architecture model (write .vert/arch.toml, or open the Arch tab, 5), or the change has no local checkout, as for a pull request.",
            theme::muted(),
        ),
    }
    if e.invariant_checks.is_empty() {
        return;
    }
    out.blank();
    out.heading("Invariants, as the agent judged them");
    for c in &e.invariant_checks {
        let (glyph, style) = match c.status {
            InvariantStatus::Holds => ("✓ ", Style::default().fg(theme::ADDED)),
            InvariantStatus::Tension => ("△ ", Style::default().fg(theme::WARN)),
            InvariantStatus::Violated => ("⊘ ", Style::default().fg(theme::REMOVED)),
            InvariantStatus::NotApplicable => ("– ", theme::muted()),
        };
        let text = if c.detail.is_empty() {
            c.id.clone()
        } else {
            format!("{}: {}", c.id, c.detail)
        };
        if c.status.fixable() {
            let key = keys.get(next).cloned().unwrap_or_default();
            next += 1;
            mark_line(out, &key, glyph, style, &text, marks);
        } else {
            out.prefixed(glyph, style, &text);
        }
    }
}

/// A markable guardrail: `[x]`, its glyph and text, the cursor when on
/// it, and how its fix went.
fn mark_line(
    out: &mut Detail,
    key: &str,
    glyph: &str,
    style: Style,
    text: &str,
    marks: ConcernMarks<'_>,
) {
    let selected = out.target();
    let first = out.lines.len();
    let boxed = if marks.marked.contains(key) {
        format!("[x] {glyph}")
    } else {
        format!("[ ] {glyph}")
    };
    out.prefixed(&boxed, style, text);
    if selected {
        out.mark_at(first);
    }
    if let Some(fix) = marks.fixes.and_then(|f| f.get(key)) {
        let (text, style) = fix_status(fix, marks.now);
        out.indented(4, &text, style);
    }
}

/// What vert's own check of a change found: violations (as stops when
/// `stops` gives their keys and the count so far), new dependencies,
/// drift and public API changes.
fn guard_facts(
    out: &mut Detail,
    g: &Guard,
    stops: Option<(&[String], &mut usize)>,
    marks: ConcernMarks<'_>,
) {
    let r = &g.report;
    let red = Style::default().fg(theme::REMOVED);
    if r.violations.is_empty() {
        out.text("✓ No boundary broken.", Style::default().fg(theme::ADDED));
    } else {
        out.heading("Boundaries broken");
        let mut stops = stops;
        for v in &r.violations {
            let text = format!(
                "{}:{} {}: {} imports {}",
                v.path, v.line, v.rule, v.from, v.import
            );
            match stops.as_mut() {
                Some((keys, next)) => {
                    let key = keys.get(**next).cloned().unwrap_or_default();
                    **next += 1;
                    mark_line(out, &key, "⊘ ", red, &text, marks);
                }
                None => out.prefixed("⊘ ", red, &text),
            }
        }
    }
    if !g.new_edges.is_empty() {
        out.blank();
        out.heading("New dependencies between components");
        for e in &g.new_edges {
            out.prefixed(
                "→ ",
                Style::default().fg(theme::INFO),
                &format!("{} → {} ({})", e.from, e.to, e.samples.join(", ")),
            );
        }
    }
    if !r.drift.is_empty() {
        out.blank();
        out.heading("Drift from the model");
        for d in &r.drift {
            out.prefixed("△ ", Style::default().fg(theme::WARN), &d.detail);
        }
    }
    if !r.api_changes.is_empty() {
        out.blank();
        out.heading("Public API");
        for c in &r.api_changes {
            let (mark, style) = match c.change {
                ApiChangeKind::Added => ("+ ", Style::default().fg(theme::ADDED)),
                ApiChangeKind::Removed => ("− ", Style::default().fg(theme::REMOVED)),
                ApiChangeKind::Changed => ("~ ", Style::default().fg(theme::WARN)),
            };
            out.prefixed(
                mark,
                style,
                &format!("{} {}  {}", c.symbol.kind.name(), c.symbol.name, c.path),
            );
        }
    }
}

/// *Behaviours*: each, before and after, the tests said to check it, and
/// the code that makes it.
fn behaviors(out: &mut Detail, e: &Explanation) {
    for (i, b) in e.behaviors.iter().enumerate() {
        if i > 0 {
            out.blank();
        }
        out.push(vec![
            Span::styled(b.title.clone(), theme::bold()),
            Span::styled(format!("  {}", b.kind.label()), theme::muted()),
        ]);
        if !b.before.is_empty() {
            out.prefixed("before ", theme::muted(), &b.before);
        }
        if !b.after.is_empty() {
            out.prefixed("after  ", theme::muted(), &b.after);
        }
        if b.verified_by_tests.is_empty() {
            out.text("no test checks it", Style::default().fg(theme::WARN));
        } else {
            out.prefixed(
                "✓ ",
                Style::default().fg(theme::ADDED),
                &b.verified_by_tests.join(", "),
            );
        }
        for r in &b.refs {
            out.reference(r);
        }
    }
}

/// What vert found that no claim points at, after the unexplained hunks.
fn unaccounted(out: &mut Detail, e: &Explanation) {
    if !e.unaccounted_symbols.is_empty() {
        out.blank();
        out.heading("Public items nothing explains");
        for (path, s) in &e.unaccounted_symbols {
            out.prefixed(
                "◇ ",
                Style::default().fg(theme::INFO),
                &format!("{} {}  {path}", s.kind.name(), s.name),
            );
        }
    }
    if !e.unaccounted_edges.is_empty() {
        out.blank();
        out.heading("New dependencies nothing explains");
        for edge in &e.unaccounted_edges {
            out.prefixed(
                "→ ",
                Style::default().fg(theme::INFO),
                &format!("{} → {} ({})", edge.from, edge.to, edge.samples.join(", ")),
            );
        }
    }
    if e.untested_behaviors > 0 {
        out.blank();
        out.text(
            &format!(
                "{} no test is said to check.",
                plural(e.untested_behaviors, "behaviour")
            ),
            Style::default().fg(theme::WARN),
        );
    }
}

/// The marker and colour of a node or arrow, by how the change affects it.
pub(super) fn change_style(change: Change) -> (&'static str, Style) {
    match change {
        Change::Added => ("+", Style::default().fg(theme::ADDED)),
        Change::Changed => ("~", Style::default().fg(theme::WARN)),
        Change::Removed => (
            "−",
            Style::default()
                .fg(theme::REMOVED)
                .add_modifier(Modifier::CROSSED_OUT),
        ),
        Change::Same => ("", theme::muted()),
    }
}

fn diagram(out: &mut Detail, d: &Diagram) {
    let heading = if d.kind.is_empty() {
        "Diagram".to_owned()
    } else {
        format!("Diagram · {}", d.kind)
    };
    out.heading(&heading);
    if !d.title.is_empty() {
        out.text(&d.title, theme::muted());
    }
    out.blank();
    diagram_rows(out, d);
    out.blank();
    legend(
        out,
        &[
            (Change::Added, "added"),
            (Change::Changed, "changed"),
            (Change::Removed, "removed"),
        ],
    );
}

/// The legend under a diagram: what each mark means, then `↺`.
pub(super) fn legend(out: &mut Detail, marks: &[(Change, &str)]) {
    let legend: Vec<Span<'static>> = marks
        .iter()
        .flat_map(|(c, word)| {
            let (mark, style) = change_style(*c);
            [
                Span::styled(
                    mark.to_owned(),
                    style.remove_modifier(Modifier::CROSSED_OUT),
                ),
                Span::styled(format!(" {word}   "), theme::muted()),
            ]
        })
        .chain([Span::styled("↺ drawn above", theme::muted())])
        .collect();
    out.push(legend);
}

/// The rows of a diagram, as a tree of arrows (see [`tree::layout`]).
pub(super) fn diagram_rows(out: &mut Detail, d: &Diagram) {
    for row in tree::layout(d) {
        let node = &d.nodes[row.node];
        let arrow = row.edge.map(|i| &d.edges[i]);
        let (_, arrow_style) = change_style(arrow.map_or(Change::Same, |a| a.change));
        let (mark, style) = change_style(node.change);
        if row.chained {
            // The only arrow out of the node above runs straight down.
            let label = arrow.map_or("", |a| a.label.as_str());
            let text = truncate(label, out.width.saturating_sub(width(&row.prefix) + 3));
            out.push(vec![
                Span::styled(row.prefix.clone(), theme::muted()),
                Span::styled("↓", arrow_style),
                Span::styled(format!("  {text}"), arrow_style),
            ]);
        }
        let target = crate::app::row_pointer(d, &row).is_some();
        let selected = target && out.target();
        let mut spans = Vec::new();
        // The tree lines stay muted; the arrow head takes the arrow's colour.
        let (stem, head) = row
            .prefix
            .strip_suffix("▶ ")
            .map_or((row.prefix.as_str(), ""), |s| (s, "▶ "));
        spans.push(Span::styled(stem.to_owned(), theme::muted()));
        spans.push(Span::styled(head.to_owned(), arrow_style));
        let label_style = match (node.change, selected) {
            (_, true) => theme::accent_bold(),
            (Change::Same, false) => theme::text(),
            (_, false) => style.add_modifier(Modifier::BOLD),
        };
        spans.push(Span::styled(node.label.clone(), label_style));
        if !mark.is_empty() {
            spans.push(Span::styled(format!(" {mark}"), style));
        }
        if row.repeat {
            spans.push(Span::styled(" ↺", theme::muted()));
        }
        if let Some(a) = arrow.filter(|a| !a.label.is_empty() && !row.chained) {
            spans.push(Span::styled(format!("  {}", a.label), arrow_style));
        }
        let used: usize = spans.iter().map(|s| width(&s.content)).sum();
        if used > out.width {
            let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
            spans = vec![Span::styled(truncate(&text, out.width), label_style)];
        }
        out.push(spans);
        if selected {
            out.mark_last();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guardrails_get_a_tick_only_when_vert_checked_the_change() {
        let unchecked = Explanation::default();
        let (row, _) = outline_row(&unchecked, Item::Guardrails);
        assert_eq!(row, "○ Guardrails");
        let checked = Explanation {
            guard: Some(Box::default()),
            ..Explanation::default()
        };
        let (row, _) = outline_row(&checked, Item::Guardrails);
        assert_eq!(row, "✓ Guardrails");
    }
}
