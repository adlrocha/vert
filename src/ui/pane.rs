//! The pieces every detail pane is built from: the [`Detail`] line
//! builder with its cursor stops, and diagram drawing. The explanation, its
//! answers and the Arch tab all use them, so none depends on another.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use super::{highlight, marker, truncate, width, wrap};
use crate::app::ListPos;
use crate::arch::check::CheckReport;
use crate::explain::question::Question;
use crate::explain::{Change, Diagram, Ref, tree};
use crate::theme;

/// Where a pane `h` rows high with `rows` rows scrolls to from `scroll`, so
/// the row `cursor`, if any, shows and no space is left below the last row.
pub(super) fn scrolled(scroll: usize, h: usize, rows: usize, cursor: Option<usize>) -> usize {
    let scroll = match cursor {
        Some(row) if row < scroll => row,
        Some(row) if h > 0 && row >= scroll + h => row + 1 - h,
        _ => scroll,
    };
    scroll.min(rows.saturating_sub(h.max(1)))
}

/// Accumulates the right pane's lines. Every line starts with a one-column
/// selection marker.
pub(super) struct Detail {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) targets: Vec<usize>,
    selected: Option<usize>,
    width: usize,
    /// The rows on screen; a place outside them is left blank, so a long
    /// list costs only what shows. `None` draws every row.
    window: Option<std::ops::Range<usize>>,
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
            window: None,
        }
    }

    /// Only the rows in `window` (and the selected place) are drawn in
    /// full by [`Detail::place`].
    pub(super) fn within(mut self, window: std::ops::Range<usize>) -> Self {
        self.window = Some(window);
        self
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

    /// An agent's prose, a blank line between its paragraphs.
    pub(super) fn paragraphs(&mut self, text: &str) {
        for (n, paragraph) in text.split("\n\n").enumerate() {
            if n > 0 {
                self.blank();
            }
            self.text(paragraph, theme::text());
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
        self.paragraphs(&q.answer);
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
        let row = self.lines.len();
        if !selected && self.window.as_ref().is_some_and(|w| !w.contains(&row)) {
            self.lines.push(Line::default());
            return;
        }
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

/// Draws the outline pane of a two-pane view in `block`: `len` rows, each
/// `row`'s text and style, scrolled so `pos`'s selection shows.
pub(super) fn outline(
    frame: &mut Frame<'_>,
    area: Rect,
    block: Block<'_>,
    (pos, len): (&mut ListPos, usize),
    row: impl Fn(usize) -> (String, Style),
) {
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let height = usize::from(inner.height);
    let offset = pos.scrolled(height, len);
    let w = usize::from(inner.width).saturating_sub(1);
    let rows: Vec<Line<'static>> = (offset..len)
        .take(height)
        .map(|i| {
            let selected = i == pos.selected;
            let (text, style) = row(i);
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

/// What a check couldn't look at, if anything.
pub(super) fn not_read(out: &mut Detail, report: &CheckReport) {
    for line in report.left_out() {
        out.prefixed("? ", Style::default().fg(theme::WARN), &line);
    }
}

/// The legend under a diagram: what each mark, in its style, means, then
/// `↺`.
pub(super) fn legend(out: &mut Detail, marks: &[(&'static str, Style, &str)]) {
    let legend: Vec<Span<'static>> = marks
        .iter()
        .flat_map(|(mark, style, word)| {
            [
                Span::styled(*mark, *style),
                Span::styled(format!(" {word}   "), theme::muted()),
            ]
        })
        .chain([Span::styled("↺ drawn above", theme::muted())])
        .collect();
    out.push(legend);
}

/// The rows of a diagram, as a tree of arrows (see [`tree::layout`]), each
/// arrow in the style `edge_style` gives its index in [`Diagram::edges`].
pub(super) fn diagram_rows(out: &mut Detail, d: &Diagram, edge_style: impl Fn(usize) -> Style) {
    for row in tree::layout(d) {
        let node = &d.nodes[row.node];
        let arrow = row.edge.map(|i| &d.edges[i]);
        let arrow_style = row.edge.map_or_else(theme::muted, &edge_style);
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
        let used = super::spans_width(&spans);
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
    use super::scrolled;

    #[test]
    fn a_pane_scrolls_to_its_cursor_and_no_further_than_its_end() {
        assert_eq!(scrolled(5, 10, 100, None), 5);
        assert_eq!(scrolled(5, 10, 100, Some(2)), 2, "up to it");
        assert_eq!(scrolled(5, 10, 100, Some(30)), 21, "down to it");
        assert_eq!(scrolled(99, 10, 12, None), 2, "never past the end");
        // Panes too short for more than a row, or any.
        assert_eq!(scrolled(0, 1, 100, Some(7)), 7);
        assert_eq!(scrolled(3, 0, 100, Some(7)), 3);
        assert_eq!(scrolled(3, 1, 0, None), 0);
    }
}
