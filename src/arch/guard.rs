//! What a change does to the architecture, worked out without an agent:
//! the diff-scoped [`CheckReport`], the structural delta, and the new
//! dependencies between components it adds. The TUI shows it as badges
//! (see [`Badge`]) and at the top of an explanation, and the explanation
//! prompt gets the part of the model the change touches ([`slice()`]) with
//! these facts ([`facts`]), so the agent doesn't spend tokens finding them.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use super::check::{CheckReport, Checker, EdgeFact, SAMPLES, Walk};
use super::model::ArchModel;
use crate::ast::{self, Sides, StructuralDelta};
use crate::git::diff::FileDiff;

/// What a change does to the architecture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Guard {
    /// The check of the files it touched, with the public items it changed.
    pub report: CheckReport,
    /// What it did to imports, public items and tests.
    pub delta: StructuralDelta,
    /// Dependencies between components it adds that the files it touched
    /// didn't have before.
    pub new_edges: Vec<EdgeFact>,
}

/// The counts the feed and branch rows show for a change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Badge {
    /// Boundary violations (`⊘`).
    pub violations: usize,
    /// Drift (`△`).
    pub drift: usize,
    /// Public API changes (`◇`).
    pub api: usize,
    /// Changed files the check couldn't read (`?`).
    pub unread: usize,
}

/// What one number of a [`Badge`] counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Count {
    /// Boundary violations.
    Violations,
    /// Drift.
    Drift,
    /// Public API changes.
    Api,
    /// Files the check couldn't read.
    Unread,
}

impl Badge {
    /// Whether there is nothing to show.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.violations == 0 && self.drift == 0 && self.api == 0 && self.unread == 0
    }

    /// The larger of each count: what a row shows for a line of work with
    /// both uncommitted and committed changes, so that neither hides the
    /// other and a file in both isn't counted twice.
    ///
    /// ```
    /// use vert::arch::guard::Badge;
    /// let dirty = Badge { violations: 1, api: 1, ..Badge::default() };
    /// let committed = Badge { drift: 2, api: 3, ..Badge::default() };
    /// assert_eq!(dirty.worst(committed), Badge { violations: 1, drift: 2, api: 3, unread: 0 });
    /// ```
    #[must_use]
    pub fn worst(self, other: Self) -> Self {
        Self {
            violations: self.violations.max(other.violations),
            drift: self.drift.max(other.drift),
            api: self.api.max(other.api),
            unread: self.unread.max(other.unread),
        }
    }

    /// Its non-zero counts, each with what it counts, in display order;
    /// how each looks is the UI's to decide.
    ///
    /// ```
    /// use vert::arch::guard::{Badge, Count};
    /// let b = Badge { violations: 1, api: 3, ..Badge::default() };
    /// assert_eq!(b.parts(), vec![(Count::Violations, 1), (Count::Api, 3)]);
    /// ```
    #[must_use]
    pub fn parts(self) -> Vec<(Count, usize)> {
        [
            (Count::Violations, self.violations),
            (Count::Drift, self.drift),
            (Count::Api, self.api),
            (Count::Unread, self.unread),
        ]
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .collect()
    }
}

impl Guard {
    /// The counts to show for it.
    #[must_use]
    pub fn badge(&self) -> Badge {
        Badge {
            violations: self.report.violations.len(),
            drift: self.report.drift.len(),
            api: self.report.api_changes.len(),
            unread: self.report.unchecked(),
        }
    }
}

/// Checks a change with `checker`. `files` is its diff, `sides` reads both
/// sides of it, `root` is the checkout it is checked from and `walk` is
/// [`Checker::walk`] of it. Imports resolve against the files there are
/// after the change, checked out or not.
#[must_use]
pub fn check(
    checker: &Checker<'_>,
    (root, walk): (&Path, &Walk),
    files: &[FileDiff],
    sides: &dyn Sides,
) -> Guard {
    let repo = sides
        .files()
        .map_or_else(|| ast::Repo::new(root), |f| ast::Repo::over(root, f));
    let (report, delta) = checker.check_change(&repo, walk, files, sides);
    let new_edges = new_edges(checker, &repo, &delta, (files, sides));
    Guard {
        report,
        delta,
        new_edges,
    }
}

/// The edges between components that `delta`'s added imports make and
/// the touched files didn't have before the change (anywhere in them, not
/// only in the lines it removed): new dependencies, outside test code.
fn new_edges(
    checker: &Checker<'_>,
    repo: &ast::Repo,
    delta: &StructuralDelta,
    (files, sides): (&[FileDiff], &dyn Sides),
) -> Vec<EdgeFact> {
    let matcher = checker.matcher();
    let edge = |path: &str, import: &ast::Import| {
        if import.in_test || matcher.is_test(path) {
            return None;
        }
        let from = matcher.component_of(path)?;
        let to = checker.target_component(repo, import.resolved.as_deref()?)?;
        (from != to).then_some((from, to))
    };
    let mut before: BTreeSet<(String, String)> = delta
        .removed_imports
        .iter()
        .filter_map(|(p, i)| edge(p, i))
        .collect();
    if sides.knows_old() {
        for f in files {
            let old = f.stat.old_path.as_deref().unwrap_or(&f.stat.path);
            let Some(text) = ast::Language::of(old).and(sides.before(old)) else {
                continue;
            };
            let facts = repo.facts(old, &text);
            before.extend(facts.imports.iter().filter_map(|i| edge(old, i)));
        }
    }
    let mut edges: BTreeMap<(String, String), EdgeFact> = BTreeMap::new();
    for (path, import) in &delta.added_imports {
        let Some(pair) = edge(path, import).filter(|e| !before.contains(e)) else {
            continue;
        };
        let fact = edges.entry(pair.clone()).or_insert_with(|| EdgeFact {
            from: pair.0,
            to: pair.1,
            count: 0,
            samples: Vec::new(),
            first: Some((path.clone(), import.line)),
        });
        fact.count += 1;
        if fact.samples.len() < SAMPLES {
            fact.samples.push(format!("{path}:{}", import.line));
        }
    }
    edges.into_values().collect()
}

/// The components of `model` the changed `files` belong to.
#[must_use]
pub fn touched(model: &ArchModel, files: &[FileDiff]) -> BTreeSet<String> {
    let Ok(matcher) = super::model::Matcher::new(model) else {
        return BTreeSet::new();
    };
    files
        .iter()
        .filter_map(|f| matcher.component_of(&f.stat.path))
        .collect()
}

/// The part of `model` a change touching `touched` components needs: those
/// components and their neighbours, and the flows, boundaries and
/// invariants about them, with every decision. Untouched parts are left
/// out to save tokens.
#[must_use]
pub fn slice(model: &ArchModel, touched: &BTreeSet<String>) -> String {
    let mut out = String::new();
    let near = |c: &str| touched.contains(c);
    let neighbours: BTreeSet<&str> = model
        .components
        .iter()
        .filter(|(name, _)| !near(name))
        .filter(|(name, c)| {
            c.allow_components.iter().flatten().any(|a| near(a))
                || touched.iter().any(|t| {
                    model.components.get(t).is_some_and(|tc| {
                        tc.allow_components
                            .iter()
                            .flatten()
                            .any(|a| a == name.as_str())
                    })
                })
        })
        .map(|(name, _)| name.as_str())
        .collect();
    out.push_str("Components the change touches:\n");
    for name in touched {
        if let Some(c) = model.components.get(name) {
            let _ = write!(out, "- {name}: {}", one_line(&c.role));
            if !c.owns.is_empty() {
                let _ = write!(out, " (owns {})", c.owns.join(", "));
            }
            if let Some(allow) = &c.allow_components {
                let _ = write!(out, " (may depend on {})", allow.join(", "));
            }
            out.push('\n');
        }
    }
    if !neighbours.is_empty() {
        out.push_str("Their neighbours:\n");
        for name in &neighbours {
            if let Some(c) = model.components.get(*name) {
                let _ = writeln!(out, "- {name}: {}", one_line(&c.role));
            }
        }
    }
    let flows: Vec<_> = model
        .flows
        .iter()
        .filter(|f| f.steps.iter().any(|s| near(s)))
        .collect();
    if !flows.is_empty() {
        out.push_str("Flows through them:\n");
        for f in flows {
            let _ = writeln!(
                out,
                "- {}: {} ({})",
                f.id,
                f.steps.join(" -> "),
                one_line(&f.summary)
            );
        }
    }
    let boundaries: Vec<_> = model
        .boundaries
        .iter()
        .filter(|b| near(&b.from) || b.forbid_components.iter().any(|c| near(c)))
        .collect();
    if !boundaries.is_empty() {
        out.push_str("Boundaries (checked mechanically):\n");
        for b in boundaries {
            let mut forbids: Vec<String> = b.forbid_components.clone();
            forbids.extend(b.forbid_imports.iter().cloned());
            let _ = writeln!(
                out,
                "- {}: {} must not use {} ({})",
                b.id,
                b.from,
                forbids.join(", "),
                one_line(&b.reason)
            );
        }
    }
    let invariants: Vec<_> = model
        .invariants
        .iter()
        .filter(|i| i.scope.is_empty() || i.scope.iter().any(|s| near(s)))
        .collect();
    if !invariants.is_empty() {
        out.push_str("Invariants to judge (id: rule):\n");
        for i in invariants {
            let _ = writeln!(out, "- {}: {}", i.id, one_line(&i.rule));
        }
    }
    if !model.decisions.is_empty() {
        out.push_str("Decisions:\n");
        for d in &model.decisions {
            let _ = writeln!(out, "- {}: {}", d.id, one_line(&d.summary));
        }
    }
    out
}

/// The repository's agent notes (`AGENTS.md`, else `CLAUDE.md`), cut to
/// `max` bytes, for a repository without a model.
#[must_use]
pub fn notes(root: &Path, max: usize) -> Option<(String, String)> {
    ["AGENTS.md", "CLAUDE.md"].into_iter().find_map(|name| {
        let text = std::fs::read_to_string(root.join(name)).ok()?;
        let text = text.trim();
        (!text.is_empty()).then(|| (name.to_owned(), super::cut_at(text, max).to_owned()))
    })
}

/// What an explanation's prompt says of the architecture without a model:
/// the agent notes, if any, cut to `max` bytes.
#[must_use]
pub fn notes_context(root: &Path, max: usize) -> Option<String> {
    let (name, text) = notes(root, max)?;
    Some(format!(
        "vert has no architecture model of this repository to go by. Its agent notes ({name}) say:\n\n{text}"
    ))
}

/// What an explanation's prompt says of the architecture: the part of
/// `model` the diff `files` touches, and what the check `found` in it.
#[must_use]
pub fn context(model: &ArchModel, files: &[FileDiff], found: Option<&Guard>) -> String {
    let mut out = slice(model, &touched(model, files));
    if let Some(found) = found {
        out.push_str("\nWhat vert found in the change:\n");
        out.push_str(&facts(found));
    }
    out
}

/// `text` on one line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What vert worked out about a change on its own, for the prompt.
#[must_use]
pub fn facts(guard: &Guard) -> String {
    let mut out = String::new();
    let r = &guard.report;
    for line in r.left_out() {
        let _ = writeln!(out, "Not checked: {line}.");
    }
    if r.violations.is_empty() {
        let _ = writeln!(out, "Boundary violations: none{}.", r.clean_scope());
    } else {
        out.push_str("Boundary violations:\n");
        for v in &r.violations {
            let _ = writeln!(
                out,
                "- {}:{} breaks {} ({} imports {})",
                v.path, v.line, v.rule, v.from, v.import
            );
        }
    }
    if !r.drift.is_empty() {
        out.push_str("Drift from the model:\n");
        for d in &r.drift {
            let place = d
                .path
                .as_ref()
                .map(|p| format!("{p}: "))
                .unwrap_or_default();
            let _ = writeln!(out, "- {place}{}", d.detail);
        }
    }
    if !guard.new_edges.is_empty() {
        out.push_str("New dependencies between components:\n");
        for e in &guard.new_edges {
            let _ = writeln!(out, "- {} -> {} ({})", e.from, e.to, e.samples.join(", "));
        }
    }
    if !r.api_changes.is_empty() {
        out.push_str("Public API changes:\n");
        for c in &r.api_changes {
            let mark = match c.change {
                super::check::ApiChangeKind::Added => "+",
                super::check::ApiChangeKind::Removed => "-",
                super::check::ApiChangeKind::Changed => "~",
            };
            let _ = writeln!(
                out,
                "- {mark} {} {} in {}",
                c.symbol.kind.name(),
                c.symbol.name,
                c.path
            );
        }
    }
    if !guard.delta.added_tests.is_empty() {
        out.push_str("Tests added:\n");
        for (path, name) in &guard.delta.added_tests {
            let _ = writeln!(out, "- {name} in {path}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arch::model::{Boundary, Component, Decision, Flow, Invariant};
    use crate::git::testutil::TestRepo;

    struct Fixed(BTreeMap<String, (Option<String>, Option<String>)>);

    impl Sides for Fixed {
        fn before(&self, path: &str) -> Option<String> {
            self.0.get(path).and_then(|(b, _)| b.clone())
        }
        fn after(&self, path: &str) -> Option<String> {
            self.0.get(path).and_then(|(_, a)| a.clone())
        }
    }

    fn component(path: &str, allow: Option<&[&str]>) -> Component {
        Component {
            paths: vec![path.to_owned()],
            role: format!("role of {path}\nsecond line"),
            owns: Vec::new(),
            allow_components: allow.map(|a| a.iter().map(|s| (*s).to_owned()).collect()),
        }
    }

    fn model() -> ArchModel {
        ArchModel {
            components: BTreeMap::from([
                ("app".to_owned(), component("src/app.rs", Some(&["ui"]))),
                ("ui".to_owned(), component("src/ui.rs", None)),
                ("jobs".to_owned(), component("src/jobs.rs", None)),
                ("other".to_owned(), component("src/other.rs", None)),
            ]),
            flows: vec![
                Flow {
                    id: "draw".to_owned(),
                    steps: vec!["app".to_owned(), "ui".to_owned()],
                    summary: "draws".to_owned(),
                },
                Flow {
                    id: "elsewhere".to_owned(),
                    steps: vec!["jobs".to_owned(), "other".to_owned()],
                    summary: "elsewhere".to_owned(),
                },
            ],
            boundaries: vec![Boundary {
                id: "pure".to_owned(),
                from: "app".to_owned(),
                forbid_components: vec!["jobs".to_owned()],
                forbid_imports: vec!["std::fs".to_owned()],
                reason: "stay pure".to_owned(),
                include_tests: false,
            }],
            invariants: vec![
                Invariant {
                    id: "app-inv".to_owned(),
                    scope: vec!["app".to_owned()],
                    rule: "holds".to_owned(),
                    verified_by: Vec::new(),
                },
                Invariant {
                    id: "other-inv".to_owned(),
                    scope: vec!["other".to_owned()],
                    rule: "far away".to_owned(),
                    verified_by: Vec::new(),
                },
            ],
            decisions: vec![Decision {
                id: "d".to_owned(),
                summary: "decided".to_owned(),
            }],
            ..ArchModel::default()
        }
    }

    #[test]
    fn slices_the_touched_part_of_the_model() {
        let text = slice(&model(), &BTreeSet::from(["app".to_owned()]));
        assert!(text.contains("- app: role of src/app.rs second line (may depend on ui)"));
        assert!(text.contains("Their neighbours:\n- ui:"), "{text}");
        assert!(text.contains("- draw: app -> ui"));
        assert!(!text.contains("elsewhere"), "untouched flows are left out");
        assert!(text.contains("- pure: app must not use jobs, std::fs (stay pure)"));
        assert!(text.contains("app-inv") && !text.contains("other-inv"));
        assert!(text.contains("- d: decided"));
        assert!(
            !text.contains("- other"),
            "untouched components are left out"
        );
    }

    #[test]
    fn checks_a_change_and_finds_new_edges() {
        let t = TestRepo::new();
        t.write("Cargo.toml", "[package]\nname = \"demo\"\n");
        t.write("src/lib.rs", "mod app;\nmod ui;\nmod jobs;\n");
        t.write("src/ui.rs", "pub fn draw() {}\n");
        t.write("src/jobs.rs", "pub fn run() {}\n");
        let before = "use crate::ui::draw;\npub fn update() {}\n";
        // `app -> ui` was there before: a second import of ui isn't new.
        let after = "use crate::ui::draw;\nuse crate::jobs::run;\nuse std::fs;\nuse crate::ui::draw as twice;\npub fn update(x: u8) {}\npub fn view() {}\n";
        t.write("src/app.rs", after);
        let diff = format!(
            "diff --git a/src/app.rs b/src/app.rs\n--- a/src/app.rs\n+++ b/src/app.rs\n@@ -1,2 +1,6 @@\n {}\n+use crate::jobs::run;\n+use std::fs;\n+use crate::ui::draw as twice;\n-pub fn update() {{}}\n+pub fn update(x: u8) {{}}\n+pub fn view() {{}}\n",
            "use crate::ui::draw;"
        );
        let files = crate::git::diff::parse(&diff).expect("diff");
        let sides = Fixed(BTreeMap::from([(
            "src/app.rs".to_owned(),
            (Some(before.to_owned()), Some(after.to_owned())),
        )]));
        let model = model();
        let checker = Checker::new(&model).expect("checker");
        let walk = checker.walk(t.path());
        let guard = check(&checker, (t.path(), &walk), &files, &sides);
        let rules: Vec<_> = guard
            .report
            .violations
            .iter()
            .map(|v| (v.rule.as_str(), v.import.as_str(), v.line))
            .collect();
        assert_eq!(
            rules,
            [("pure", "crate::jobs::run", 2), ("pure", "std::fs", 3)]
        );
        assert_eq!(guard.new_edges.len(), 1);
        assert_eq!(guard.new_edges[0].from, "app");
        assert_eq!(guard.new_edges[0].to, "jobs");
        assert_eq!(guard.new_edges[0].samples, ["src/app.rs:2"]);
        let badge = guard.badge();
        assert_eq!(badge.violations, 2);
        assert_eq!(badge.api, 2, "update changed, view added");
        assert!(!badge.is_empty());
        assert!(Badge::default().is_empty());
        let facts = facts(&guard);
        assert!(facts.contains("- src/app.rs:3 breaks pure (app imports std::fs)"));
        assert!(facts.contains("- app -> jobs (src/app.rs:2)"));
        assert!(facts.contains("- + fn view in src/app.rs"));
        assert!(facts.contains("- ~ fn update in src/app.rs"));
        assert_eq!(touched(&model, &files), BTreeSet::from(["app".to_owned()]));
    }

    #[test]
    fn reads_agent_notes_cut_on_a_char_boundary() {
        let t = TestRepo::new();
        assert_eq!(notes(t.path(), 10), None);
        t.write("CLAUDE.md", "claude rules\n");
        assert_eq!(
            notes(t.path(), 100),
            Some(("CLAUDE.md".to_owned(), "claude rules".to_owned()))
        );
        t.write("AGENTS.md", "ééé rules");
        let (name, text) = notes(t.path(), 3).expect("notes");
        assert_eq!(name, "AGENTS.md");
        assert_eq!(text, "é", "a cut never splits a character");
    }

    #[test]
    fn facts_say_when_nothing_is_broken() {
        let mut guard = Guard::default();
        guard
            .delta
            .added_tests
            .push(("src/a.rs".to_owned(), "works".to_owned()));
        let text = facts(&guard);
        assert!(text.starts_with("Boundary violations: none."));
        assert!(text.contains("- works in src/a.rs"));
    }
}
