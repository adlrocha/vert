//! The Arch tab: a summary of where the model came from and how the code
//! holds to it, the outline of the model on the left, and the selected
//! part on the right, with the system map and flows drawn as trees of
//! arrows.

use std::fmt::Write as _;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::pane::{Detail, diagram_rows, legend, scrolled};
use super::{
    Hints, clock, empty_state, highlight, marker, panel, plural, spinner, truncate, width, wrap,
};
use crate::app::{App, ArchItem, ArchState, Pane};
use crate::arch::check::DriftKind;
use crate::arch::{Analysis, Source};
use crate::explain::{Change, Diagram, Edge, Node};
use crate::theme;

/// Footer hints for the Arch tab.
pub const ARCH_HINTS: Hints = &[
    ("h/l", "pane"),
    ("j/k", "move"),
    ("⏎", "detail / open"),
    ("J/K", "scroll"),
    ("a", "ask"),
    ("r", "rescan"),
    ("g", "top / describe"),
    ("w", "write .vert/arch.toml"),
    ("f", "fix"),
];

/// Draws the Arch tab.
pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, app: &mut App) -> Hints {
    let [summary, body] = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).areas(area);
    draw_summary(frame, summary, app);
    let Some(a) = app.arch.analysis.as_deref() else {
        let block = panel(true);
        let inner = block.inner(body);
        frame.render_widget(block, body);
        match &app.arch.error {
            Some(why) => empty_state(frame, inner, "Couldn't read the architecture", why),
            None => empty_state(
                frame,
                inner,
                &format!("{} Reading the code", spinner(app.tick)),
                "Imports, public items and tests, with tree-sitter",
            ),
        }
        return ARCH_HINTS;
    };
    let outline = app.arch.items();
    let item = outline
        .get(app.arch.pos.selected)
        .copied()
        .unwrap_or(ArchItem::Map);
    let outline_w = (area.width * 3 / 10).clamp(24, 40).min(area.width / 2);
    let [left, right] =
        Layout::horizontal([Constraint::Length(outline_w), Constraint::Min(10)]).areas(body);

    let block = panel(app.arch.pane == Pane::Outline).title(" Architecture ");
    let inner = block.inner(left);
    frame.render_widget(block, left);
    let height = usize::from(inner.height);
    let offset = app.arch.pos.scrolled(height, outline.len());
    let w = usize::from(inner.width).saturating_sub(1);
    let rows: Vec<Line<'static>> = outline
        .iter()
        .enumerate()
        .skip(offset)
        .take(height)
        .map(|(i, it)| {
            let selected = i == app.arch.pos.selected;
            let (text, style) = outline_row(app, a, *it);
            let style = if selected {
                style.add_modifier(Modifier::BOLD)
            } else {
                style
            };
            highlight(
                Line::from(vec![
                    marker(selected),
                    Span::styled(truncate(&text, w), style),
                ]),
                selected,
                w + 1,
            )
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), inner);

    let block = panel(app.arch.pane == Pane::Detail).title(format!(" {} ", title(a, item)));
    let inner = block.inner(right);
    frame.render_widget(block, right);
    let selected = (app.arch.pane == Pane::Detail).then_some(app.arch.target);
    let h = usize::from(inner.height);
    let pane = (usize::from(inner.width), selected);
    let mut scroll = app.arch.scroll;
    let mut drawn = detail_lines(app, a, item, pane, scroll..scroll + h);
    // Built for the rows on screen: when the cursor moves them, again.
    let cursor = selected.and_then(|t| drawn.1.get(t).copied());
    let wanted = scrolled(scroll, h, drawn.0.len(), cursor);
    if wanted != scroll {
        scroll = wanted;
        drawn = detail_lines(app, a, item, pane, scroll..scroll + h);
    }
    let (lines, _) = drawn;
    let state: &mut ArchState = &mut app.arch;
    state.height = h;
    state.rows = lines.len();
    state.scroll = scroll;
    let visible: Vec<Line<'static>> = lines.into_iter().skip(state.scroll).take(h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
    ARCH_HINTS
}

/// A model that no longer reads, while the last good read stays on screen.
fn draw_error(frame: &mut Frame<'_>, area: Rect, app: &App) {
    if let (Some(why), Some(_)) = (&app.arch.error, &app.arch.analysis) {
        let text = format!(" ⊘ can't read the model now, showing the last read: {why}");
        frame.render_widget(
            Line::from(Span::styled(
                truncate(&text, usize::from(area.width)),
                Style::default().fg(theme::REMOVED),
            )),
            area,
        );
    }
}

fn draw_summary(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let [l1, l2, l3] = Layout::vertical([Constraint::Length(1); 3]).areas(area);
    let room = usize::from(area.width).saturating_sub(2);
    draw_error(frame, l3, app);
    let Some(a) = app.arch.analysis.as_deref() else {
        frame.render_widget(
            Line::from(vec![
                Span::raw(" "),
                Span::styled("Architecture", theme::bold()),
            ]),
            l1,
        );
        return;
    };
    let source = match a.source {
        Source::Committed => "from .vert/arch.toml".to_owned(),
        Source::Cached => "described by the agent, kept in vert's cache".to_owned(),
        Source::Scan => "inferred from the files (no model yet)".to_owned(),
    };
    let mut first = vec![
        Span::raw(" "),
        Span::styled(plural(a.model.components.len(), "component"), theme::bold()),
        Span::styled(format!(" · {source}"), theme::muted()),
    ];
    if app.arch.loading() {
        first.push(Span::styled(
            format!(" · {} rescanning", spinner(app.tick)),
            theme::muted(),
        ));
    }
    frame.render_widget(Line::from(first), l1);
    let r = &a.report;
    let mut second = vec![Span::raw(" ")];
    if r.violations.is_empty() {
        second.push(Span::styled(
            "✓ no boundary violations",
            Style::default().fg(theme::ADDED),
        ));
    } else {
        second.push(Span::styled(
            format!("⊘ {}", plural(r.violations.len(), "violation")),
            Style::default().fg(theme::REMOVED),
        ));
    }
    if !r.drift.is_empty() {
        second.push(Span::styled(
            format!("  △ {}", plural(r.drift.len(), "drift item")),
            Style::default().fg(theme::WARN),
        ));
    }
    let languages: Vec<String> = r
        .languages
        .iter()
        .map(|(lang, n)| format!("{lang} {n}"))
        .collect();
    if !languages.is_empty() {
        second.push(Span::styled(
            format!("  · {}", languages.join(", ")),
            theme::muted(),
        ));
    }
    if let Some(since) = app.arch.describing {
        second.push(Span::styled(
            format!(
                "  · {} the agent is describing the architecture {}",
                spinner(app.tick),
                clock(app.now - since)
            ),
            Style::default().fg(theme::INFO),
        ));
    } else if a.source == Source::Scan {
        second.push(Span::styled(
            "  · g asks the agent to describe it",
            theme::muted(),
        ));
    }
    if let Some(since) = app.arch.asking {
        second.push(Span::styled(
            format!(
                "  · {} answering {}",
                spinner(app.tick),
                clock(app.now - since)
            ),
            Style::default().fg(theme::INFO),
        ));
    }
    if super::spans_width(&second) > room {
        let text: String = second.iter().map(|s| s.content.as_ref()).collect();
        second = vec![Span::raw(truncate(&text, room))];
    }
    frame.render_widget(Line::from(second), l2);
}

/// A component's name, by its index in name order.
fn component_name(a: &Analysis, i: usize) -> &str {
    a.model.components.keys().nth(i).map_or("", String::as_str)
}

fn outline_row(app: &App, a: &Analysis, item: ArchItem) -> (String, Style) {
    let r = &a.report;
    match item {
        ArchItem::Map => ("◆ System map".to_owned(), theme::accent()),
        ArchItem::Boundary(i) => {
            let id = a.model.boundaries.get(i).map_or("", |b| b.id.as_str());
            let broken = r.violations_of(id).count();
            if broken == 0 {
                (format!("✓ {id}"), Style::default().fg(theme::ADDED))
            } else {
                (
                    format!("⊘ {id} {broken}"),
                    Style::default().fg(theme::REMOVED),
                )
            }
        }
        ArchItem::Invariants => (
            format!("≡ Invariants {}", a.model.invariants.len()),
            theme::text(),
        ),
        ArchItem::Component(i) => {
            let name = component_name(a, i);
            let broken = r.violations.iter().filter(|v| v.from == name).count();
            let drift = r
                .drift
                .iter()
                .filter(|d| d.from.as_deref() == Some(name))
                .count();
            let mut text = format!("▣ {name}");
            let style = if broken > 0 {
                let _ = write!(text, "  ⊘{broken}");
                Style::default().fg(theme::REMOVED)
            } else if drift > 0 {
                let _ = write!(text, "  △{drift}");
                Style::default().fg(theme::WARN)
            } else {
                theme::text()
            };
            if !app.component_branches(name).is_empty() {
                text.push_str("  ●");
            }
            (text, style)
        }
        ArchItem::Flow(i) => (
            format!("→ {}", a.model.flows.get(i).map_or("", |f| f.id.as_str())),
            Style::default().fg(theme::INFO),
        ),
        ArchItem::Decisions => (
            format!("≡ Decisions {}", a.model.decisions.len()),
            theme::text(),
        ),
        ArchItem::Drift => (
            format!("△ Drift {}", r.drift.len()),
            Style::default().fg(theme::WARN),
        ),
        ArchItem::Question(i) => (
            format!(
                "Q{} {}",
                i + 1,
                app.arch
                    .answers
                    .get(i)
                    .map_or("", |(asked, _)| asked.question.as_str())
            ),
            Style::default().fg(theme::INFO),
        ),
    }
}

fn title(a: &Analysis, item: ArchItem) -> String {
    match item {
        ArchItem::Map => "System map".to_owned(),
        ArchItem::Boundary(i) => format!(
            "Boundary {}",
            a.model.boundaries.get(i).map_or("", |b| b.id.as_str())
        ),
        ArchItem::Invariants => "Invariants".to_owned(),
        ArchItem::Component(i) => format!("Component {}", component_name(a, i)),
        ArchItem::Flow(i) => format!(
            "Flow {}",
            a.model.flows.get(i).map_or("", |f| f.id.as_str())
        ),
        ArchItem::Decisions => "Decisions".to_owned(),
        ArchItem::Drift => "Where the code moved away from the model".to_owned(),
        ArchItem::Question(i) => format!("Question {}", i + 1),
    }
}

/// How a dependency between components stands against the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// Nothing is said against it.
    Fine,
    /// The component's `allow_components` doesn't list it.
    Undeclared,
    /// A boundary forbids it.
    Forbidden,
}

impl Standing {
    fn style(self) -> Style {
        match self {
            Self::Fine => theme::muted(),
            Self::Undeclared => Style::default().fg(theme::WARN),
            Self::Forbidden => Style::default().fg(theme::REMOVED),
        }
    }
}

/// The system map: one box per component and one arrow per dependency, with
/// how each arrow stands against the model.
fn system_map(a: &Analysis) -> (Diagram, Vec<Standing>) {
    let names: Vec<&String> = a.model.components.keys().collect();
    let index = |n: &str| names.iter().position(|c| c.as_str() == n);
    let nodes = names
        .iter()
        .map(|n| Node {
            label: (*n).clone(),
            change: Change::Same,
            refs: Vec::new(),
        })
        .collect();
    let (edges, standings) = a
        .report
        .component_edges
        .iter()
        .filter_map(|e| {
            let forbidden = a
                .report
                .violations
                .iter()
                .any(|v| v.from == e.from && v.target.as_deref() == Some(e.to.as_str()));
            let undeclared = a.report.drift.iter().any(|d| {
                d.kind == DriftKind::UndeclaredEdge
                    && d.from.as_deref() == Some(e.from.as_str())
                    && d.to.as_deref() == Some(e.to.as_str())
            });
            let edge = Edge {
                from: index(&e.from)?,
                to: index(&e.to)?,
                label: plural(e.count, "import"),
                change: Change::Same,
            };
            let standing = if forbidden {
                Standing::Forbidden
            } else if undeclared {
                Standing::Undeclared
            } else {
                Standing::Fine
            };
            Some((edge, standing))
        })
        .unzip();
    let map = Diagram {
        kind: "components".to_owned(),
        title: String::new(),
        nodes,
        edges,
    };
    (map, standings)
}

/// A flow as a chain of its steps.
fn flow_diagram(steps: &[String]) -> Diagram {
    Diagram {
        kind: "flow".to_owned(),
        title: String::new(),
        nodes: steps
            .iter()
            .map(|s| Node {
                label: s.clone(),
                change: Change::Same,
                refs: Vec::new(),
            })
            .collect(),
        edges: (1..steps.len())
            .map(|i| Edge {
                from: i - 1,
                to: i,
                label: String::new(),
                change: Change::Same,
            })
            .collect(),
    }
}

/// The detail pane's lines for `item`, `pane` being its width and selected
/// place, drawn in full in the rows `window`; with the row of each stop, in
/// the order [`crate::app::arch_stops`] lists them.
fn detail_lines(
    app: &App,
    a: &Analysis,
    item: ArchItem,
    (pane_width, selected): (usize, Option<usize>),
    window: std::ops::Range<usize>,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut out = Detail::new(pane_width, selected).within(window);
    match item {
        ArchItem::Map => {
            out.heading("Components and what they depend on");
            out.blank();
            let (map, standings) = system_map(a);
            diagram_rows(&mut out, &map, |i| standings[i].style());
            out.blank();
            legend(
                &mut out,
                &[
                    ("▶", Standing::Undeclared.style(), "not declared"),
                    ("▶", Standing::Forbidden.style(), "forbidden"),
                ],
            );
            if a.source == Source::Scan {
                out.blank();
                out.text(
                    "These components are inferred from the files. g asks the agent to describe the architecture once (it is cached), and w writes the model to .vert/arch.toml for you to edit and commit.",
                    theme::muted(),
                );
            }
        }
        ArchItem::Boundary(i) => boundary(&mut out, a, i),
        ArchItem::Invariants => {
            for (n, i) in a.model.invariants.iter().enumerate() {
                if n > 0 {
                    out.blank();
                }
                out.text(&i.id, theme::bold());
                out.text(&i.rule, theme::text());
                if !i.scope.is_empty() {
                    out.text(&format!("about {}", i.scope.join(", ")), theme::muted());
                }
                if !i.verified_by.is_empty() {
                    out.text(
                        &format!("checked by {}", i.verified_by.join(", ")),
                        theme::muted(),
                    );
                }
            }
        }
        ArchItem::Component(i) => component(&mut out, app, a, component_name(a, i)),
        ArchItem::Flow(i) => {
            if let Some(f) = a.model.flows.get(i) {
                if !f.summary.is_empty() {
                    out.text(&f.summary, theme::text());
                    out.blank();
                }
                diagram_rows(&mut out, &flow_diagram(&f.steps), |_| theme::muted());
            }
        }
        ArchItem::Decisions => {
            for (n, d) in a.model.decisions.iter().enumerate() {
                if n > 0 {
                    out.blank();
                }
                out.text(&d.id, theme::bold());
                out.text(&d.summary, theme::text());
            }
        }
        ArchItem::Drift => drift(&mut out, a),
        ArchItem::Question(i) => {
            if let Some((asked, answer)) = app.arch.answers.get(i) {
                out.asked(&asked.question, None);
                if asked.model != a.model {
                    out.text(
                        "The model has changed since this was answered.",
                        Style::default().fg(theme::WARN),
                    );
                }
                out.blank();
                for (n, paragraph) in answer.split("\n\n").enumerate() {
                    if n > 0 {
                        out.blank();
                    }
                    out.text(paragraph, theme::text());
                }
            }
        }
    }
    (out.lines, out.targets)
}

/// A boundary: what it forbids and why, then each violation as a stop.
fn boundary(out: &mut Detail, a: &Analysis, i: usize) {
    let Some(b) = a.model.boundaries.get(i) else {
        return;
    };
    {
        let mut forbids: Vec<String> = b.forbid_components.clone();
        forbids.extend(b.forbid_imports.iter().cloned());
        out.text(
            &format!("{} must not use {}", b.from, forbids.join(", ")),
            theme::bold(),
        );
        if !b.reason.is_empty() {
            out.blank();
            out.text(&b.reason, theme::text());
        }
        out.blank();
        let broken: Vec<_> = a.report.violations_of(&b.id).collect();
        if broken.is_empty() {
            out.text("✓ The code keeps to it.", Style::default().fg(theme::ADDED));
        } else {
            out.heading(&format!("⊘ {}", plural(broken.len(), "violation")));
            for v in broken {
                out.place(
                    &v.path,
                    v.line,
                    &v.import,
                    Style::default().fg(theme::REMOVED),
                );
            }
            out.blank();
            out.text(
                "⏎ opens the file · f asks the agent to fix the one selected",
                theme::muted(),
            );
        }
    }
}

/// Drift: each place the code moved away from the model, a stop when it
/// has a file.
fn drift(out: &mut Detail, a: &Analysis) {
    out.text(
        "Not against any rule, but the model no longer says what the code does: update the model, or move the code.",
        theme::muted(),
    );
    out.blank();
    for d in &a.report.drift {
        match &d.path {
            Some(path) => out.place(
                path,
                d.line.unwrap_or(1),
                d.kind.label(),
                Style::default().fg(theme::WARN),
            ),
            None => out.prefixed("△ ", Style::default().fg(theme::WARN), &d.detail),
        }
    }
}

fn component(out: &mut Detail, app: &App, a: &Analysis, name: &str) {
    let Some(c) = a.model.components.get(name) else {
        return;
    };
    let r = &a.report;
    if !c.role.is_empty() {
        out.text(&c.role, theme::text());
        out.blank();
    }
    if !c.owns.is_empty() {
        out.heading("Owns");
        for owned in &c.owns {
            let missing = r.drift.iter().any(|d| {
                d.kind == DriftKind::MissingOwned
                    && d.from.as_deref() == Some(name)
                    && d.item.as_ref() == Some(owned)
            });
            if missing {
                out.prefixed(
                    "△ ",
                    Style::default().fg(theme::WARN),
                    &format!("{owned} (no file exports it)"),
                );
            } else {
                out.prefixed("✓ ", Style::default().fg(theme::ADDED), owned);
            }
        }
        out.blank();
    }
    let outgoing: Vec<String> = r
        .component_edges
        .iter()
        .filter(|e| e.from == name)
        .map(|e| format!("{} ({})", e.to, e.count))
        .collect();
    let incoming: Vec<String> = r
        .component_edges
        .iter()
        .filter(|e| e.to == name)
        .map(|e| format!("{} ({})", e.from, e.count))
        .collect();
    out.heading("Depends on");
    out.text(&list_or_none(&outgoing), theme::text());
    out.heading("Used by");
    out.text(&list_or_none(&incoming), theme::text());
    let broken = r.violations.iter().filter(|v| v.from == name).count();
    if broken > 0 {
        out.text(
            &format!("⊘ {} (see Boundaries)", plural(broken, "violation")),
            Style::default().fg(theme::REMOVED),
        );
    }
    let branches = app.component_branches(name);
    if !branches.is_empty() {
        out.blank();
        out.heading("● Lines of work touching it");
        out.text(&branches.join(", "), Style::default().fg(theme::INFO));
    }
    let recent = app.component_activity(name);
    if recent > 0 {
        out.text(
            &format!(
                "{} in the last {} (w on Hotspots changes it)",
                plural(recent, "commit"),
                app.hotspots.window.label()
            ),
            theme::muted(),
        );
    }
    out.blank();
    let files = app
        .arch
        .component_files
        .get(name)
        .map_or(&[][..], Vec::as_slice);
    out.heading(&format!("Files {}", files.len()));
    for f in files {
        out.place(f, 1, "", theme::muted());
    }
}

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "nothing".to_owned()
    } else {
        items.join(", ")
    }
}

/// Draws the question about the architecture being written, and the
/// confirmation before replacing `.vert/arch.toml`, over everything else.
pub(super) fn draw_overlays(frame: &mut Frame<'_>, area: Rect, app: &App) {
    if let Some(typed) = &app.arch.question {
        super::prompt::draw_prompt(
            frame,
            area,
            (" Ask ", super::prompt::SEND),
            typed,
            |inner| {
                vec![
                    Line::from(Span::styled(
                        truncate("Ask the agent about the architecture", inner),
                        theme::bold(),
                    )),
                    Line::from(Span::styled(
                        truncate(
                            "It sees the model and what the check found, and may read the code",
                            inner,
                        ),
                        theme::muted(),
                    )),
                ]
            },
        );
    }
    if app.arch.confirm_export {
        let lines = [
            "Replace .vert/arch.toml with the model on screen?".to_owned(),
            "It is never committed for you. y replaces it, any other key keeps it.".to_owned(),
        ];
        let w = lines.iter().map(|l| width(l)).max().unwrap_or(0) + 4;
        let w = u16::try_from(w).unwrap_or(u16::MAX);
        let rect = super::centered(area, w, 4);
        frame.render_widget(ratatui::widgets::Clear, rect);
        let block = panel(true).title(" Write the model ");
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        let text: Vec<Line<'static>> = lines
            .iter()
            .flat_map(|l| wrap(l, usize::from(inner.width).max(1)))
            .map(|l| Line::from(Span::styled(l, theme::text())))
            .collect();
        frame.render_widget(Paragraph::new(text), inner);
    }
}
