//! Explanations of a change, written by a coding agent already set up on the
//! machine (Claude Code, Codex, pi or a custom command).
//!
//! vert sends the agent the change's message and its diff, with every hunk
//! numbered, and asks for one JSON object back: the intent, a reading order of
//! steps, an optional diagram, and the concerns worth a human look. Every claim
//! points at hunks. [`Explanation::validate`] keeps only the pointers that name
//! real hunks and lists the hunks no step or diagram node covers, which is
//! where a reviewer should look first.
//!
//! The answer leads with what a reviewer needs for confidence rather than
//! a reading order: the behaviours the change alters (and the tests that
//! check them), how it stands against the repository's invariants, and
//! what it does to the system's shape. vert grounds it in what it worked
//! out without the agent ([`Grounding`]): boundary violations come from
//! [`crate::arch`], and any public item or new dependency between
//! components the answer never mentions is listed as unaccounted for.

pub mod agent;
pub mod cache;
pub mod question;
pub mod tree;

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::arch::check::EdgeFact;
use crate::arch::guard::Guard;
use crate::ast::Symbol;
use crate::git::FileStatus;
use crate::git::diff::{FileDiff, LineKind};
use crate::git::feed::Entry;

/// Bumped whenever the prompt changes, so cached answers to the old one are
/// not reused.
const PROMPT_VERSION: &str = "vert-explain-2";

/// What went wrong turning an agent's answer into an [`Explanation`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ParseError {
    /// The output held no JSON object.
    #[error("the agent's answer contains no JSON object: {0}")]
    NoJson(String),
    /// The JSON did not have the expected shape.
    #[error("the agent's answer is not in the expected shape: {0}")]
    Shape(String),
    /// The answer left out the intent.
    #[error("the agent's answer has no intent")]
    NoIntent,
}

/// How a diagram element relates to the change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Change {
    /// New in this change.
    Added,
    /// Modified by this change.
    Changed,
    /// Removed by this change.
    Removed,
    /// Untouched context, shown so the rest makes sense.
    #[default]
    Same,
}

impl From<String> for Change {
    fn from(s: String) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "added" | "add" | "new" | "created" => Self::Added,
            "changed" | "change" | "modified" | "updated" => Self::Changed,
            "removed" | "remove" | "deleted" | "gone" => Self::Removed,
            _ => Self::Same,
        }
    }
}

/// A pointer from a claim to the code it is about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ref {
    /// Path of the changed file.
    pub path: String,
    /// Hunk index (0-based) within the file, or `None` for the whole file.
    pub hunk: Option<usize>,
    /// What to show for the pointer: the hunk header, or a note for a whole file.
    pub label: String,
}

/// One step of the reading order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    /// Short title.
    pub title: String,
    /// The logic, in a few sentences.
    pub detail: String,
    /// The code the step covers.
    pub refs: Vec<Ref>,
}

/// A box in the diagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Name shown.
    pub label: String,
    /// How the change affects it.
    pub change: Change,
    /// Where it is implemented.
    pub refs: Vec<Ref>,
}

/// An arrow in the diagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    /// Index of the source node.
    pub from: usize,
    /// Index of the target node.
    pub to: usize,
    /// What the arrow means (a call, an event, a transition).
    pub label: String,
    /// How the change affects it.
    pub change: Change,
}

/// A small picture of the change: components, states, a flow or data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagram {
    /// What the picture shows, in the agent's words (`components`, `states`, …).
    pub kind: String,
    /// One-line caption.
    pub title: String,
    /// Boxes.
    pub nodes: Vec<Node>,
    /// Arrows between boxes.
    pub edges: Vec<Edge>,
}

/// Something a reviewer should double-check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    /// What to check and why.
    pub text: String,
    /// The code it is about.
    pub refs: Vec<Ref>,
}

/// What part of the system a behaviour lives in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BehaviorKind {
    /// A public interface: functions, endpoints, commands.
    Api,
    /// State and how it changes.
    State,
    /// Files, network, processes.
    Io,
    /// Failures and how they are reported.
    Error,
    /// What people see.
    Ui,
    /// Anything else.
    #[default]
    Internal,
}

impl BehaviorKind {
    /// Short label for people.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Api => "api",
            Self::State => "state",
            Self::Io => "io",
            Self::Error => "error",
            Self::Ui => "ui",
            Self::Internal => "internal",
        }
    }
}

impl From<&str> for BehaviorKind {
    fn from(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "api" | "interface" => Self::Api,
            "state" | "data" => Self::State,
            "io" | "i/o" => Self::Io,
            "error" | "errors" => Self::Error,
            "ui" | "display" => Self::Ui,
            _ => Self::Internal,
        }
    }
}

/// Something the program does differently after the change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Behavior {
    /// Short title.
    pub title: String,
    /// Where it lives.
    pub kind: BehaviorKind,
    /// What happened before.
    pub before: String,
    /// What happens now.
    pub after: String,
    /// The code that makes it.
    pub refs: Vec<Ref>,
    /// Tests that check it, by name.
    pub verified_by_tests: Vec<String>,
}

/// How a change stands against an invariant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InvariantStatus {
    /// The change keeps it.
    Holds,
    /// The change strains it: worth a look.
    Tension,
    /// The change breaks it.
    Violated,
    /// The change has nothing to do with it.
    #[default]
    NotApplicable,
}

impl From<&str> for InvariantStatus {
    fn from(s: &str) -> Self {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "holds" | "held" | "ok" => Self::Holds,
            "tension" | "strained" | "at_risk" => Self::Tension,
            "violated" | "broken" | "breaks" => Self::Violated,
            _ => Self::NotApplicable,
        }
    }
}

impl InvariantStatus {
    /// Whether a fix may be asked for it: the agent saw it broken or
    /// strained.
    #[must_use]
    pub const fn fixable(self) -> bool {
        matches!(self, Self::Tension | Self::Violated)
    }
}

/// The agent's judgement of the change against one invariant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InvariantCheck {
    /// The invariant's id.
    pub id: String,
    /// The invariant, in a sentence.
    pub rule: String,
    /// How the change stands against it.
    pub status: InvariantStatus,
    /// Why, in a sentence or two.
    pub detail: String,
    /// The code it is about.
    pub refs: Vec<Ref>,
}

/// What vert worked out about a change without the agent, for its prompt
/// and to check the answer against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grounding {
    /// The part of the architecture model the change touches, or the
    /// repository's agent notes when it has no model, with the facts.
    pub context: String,
    /// The deterministic check of the change, when there is a model.
    pub guard: Option<Guard>,
}

/// An agent's explanation of a change, checked against the change's diff.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Explanation {
    /// What the change is for and how it gets there.
    pub intent: String,
    /// Reading order.
    pub steps: Vec<Step>,
    /// A picture, when the agent judged one useful.
    pub diagram: Option<Diagram>,
    /// Things worth a human look.
    pub concerns: Vec<Note>,
    /// Hunks no step or diagram node covers.
    pub unexplained: Vec<Ref>,
    /// Pointers the agent gave that name no hunk of this change.
    pub dropped: usize,
    /// Follow-up questions about the change and their answers, oldest
    /// first (see [`question`]).
    pub questions: Vec<question::Question>,
    /// What the program does differently.
    pub behaviors: Vec<Behavior>,
    /// How the change stands against the repository's invariants.
    pub invariant_checks: Vec<InvariantCheck>,
    /// How it changes the system's shape, coupling or design debt.
    pub arch_impact: Option<String>,
    /// Behaviours no test is said to check, when the change touches code
    /// outside tests.
    pub untested_behaviors: usize,
    /// The deterministic check of the change, shown above the agent's
    /// words (see [`Explanation::ground`]).
    pub guard: Option<Box<Guard>>,
    /// Public items the change added, removed or changed that nothing in
    /// the answer points at.
    pub unaccounted_symbols: Vec<(String, Symbol)>,
    /// New dependencies between components that nothing in the answer
    /// points at.
    pub unaccounted_edges: Vec<EdgeFact>,
}

#[derive(Debug, Deserialize)]
struct RawExplanation {
    #[serde(default)]
    intent: String,
    #[serde(default)]
    steps: Vec<RawStep>,
    #[serde(default)]
    diagram: Option<RawDiagram>,
    #[serde(default)]
    concerns: Vec<RawNote>,
    #[serde(default)]
    behaviors: Vec<RawBehavior>,
    #[serde(default)]
    invariant_checks: Vec<RawInvariantCheck>,
    #[serde(default)]
    arch_impact: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawBehavior {
    #[serde(default)]
    title: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    before: String,
    #[serde(default)]
    after: String,
    #[serde(default)]
    refs: Vec<RawRef>,
    #[serde(default)]
    verified_by_tests: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawInvariantCheck {
    #[serde(default)]
    id: String,
    #[serde(default)]
    rule: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    refs: Vec<RawRef>,
}

#[derive(Debug, Deserialize)]
struct RawStep {
    #[serde(default)]
    title: String,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    refs: Vec<RawRef>,
}

#[derive(Debug, Deserialize, Serialize)]
struct RawRef {
    file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hunk: Option<usize>,
}

impl From<&Ref> for RawRef {
    /// The pointer as the agent writes it: hunks numbered from 1.
    fn from(r: &Ref) -> Self {
        Self {
            file: r.path.clone(),
            hunk: r.hunk.map(|h| h + 1),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawDiagram {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    nodes: Vec<RawNode>,
    #[serde(default)]
    edges: Vec<RawEdge>,
}

#[derive(Debug, Deserialize)]
struct RawNode {
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default = "same")]
    change: String,
    #[serde(default)]
    refs: Vec<RawRef>,
}

#[derive(Debug, Deserialize)]
struct RawEdge {
    from: String,
    to: String,
    #[serde(default)]
    label: String,
    #[serde(default = "same")]
    change: String,
}

fn same() -> String {
    "same".to_owned()
}

#[derive(Debug, Deserialize)]
struct RawNote {
    text: String,
    #[serde(default)]
    refs: Vec<RawRef>,
}

/// Resolves the agent's pointers against the diff, counting the ones that
/// name nothing.
struct Resolver<'a> {
    files: &'a [FileDiff],
    dropped: usize,
}

impl Resolver<'_> {
    fn file(&self, name: &str) -> Option<&FileDiff> {
        let name = name.trim();
        // Agents sometimes copy git's `a/` and `b/` prefixes.
        let stripped = name.strip_prefix("a/").or_else(|| name.strip_prefix("b/"));
        [Some(name), stripped].into_iter().flatten().find_map(|n| {
            self.files
                .iter()
                .find(|f| f.stat.path == n || f.stat.old_path.as_deref() == Some(n))
        })
    }

    fn one(&mut self, raw: &RawRef) -> Option<Ref> {
        let Some(file) = self.file(&raw.file) else {
            self.dropped += 1;
            return None;
        };
        let hunk = match raw.hunk {
            // A file without hunks (binary, rename) can only be named whole.
            _ if file.hunks.is_empty() => None,
            Some(n) if (1..=file.hunks.len()).contains(&n) => Some(n - 1),
            Some(_) => {
                self.dropped += 1;
                return None;
            }
            None => None,
        };
        Some(make_ref(file, hunk))
    }

    fn many(&mut self, raw: &[RawRef]) -> Vec<Ref> {
        let mut seen = BTreeSet::new();
        raw.iter()
            .filter_map(|r| self.one(r))
            .filter(|r| seen.insert((r.path.clone(), r.hunk)))
            .collect()
    }
}

fn make_ref(file: &FileDiff, hunk: Option<usize>) -> Ref {
    let label = match hunk.and_then(|h| file.hunks.get(h)) {
        Some(h) => h.header.clone(),
        None if file.hunks.is_empty() => "whole file".to_owned(),
        None => format!("whole file · {} hunks", file.hunks.len()),
    };
    Ref {
        path: file.stat.path.clone(),
        hunk,
        label,
    }
}

impl Explanation {
    /// Parses an agent's answer and checks it against `files`, the diff the
    /// agent was shown. Text around the JSON object (prose, code fences) is
    /// ignored.
    ///
    /// ```
    /// let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n";
    /// let files = vert::git::diff::parse(diff).unwrap();
    /// let answer = r#"{"intent": "Rename old to new",
    ///   "steps": [{"title": "Rename", "refs": [{"file": "a.rs", "hunk": 1}, {"file": "b.rs"}]}]}"#;
    /// let e = vert::explain::Explanation::validate(answer, &files).unwrap();
    /// assert_eq!(e.steps[0].refs.len(), 1);
    /// assert_eq!(e.dropped, 1, "b.rs is not part of the change");
    /// assert!(e.unexplained.is_empty());
    /// ```
    ///
    /// # Errors
    /// Returns [`ParseError`] when there is no JSON object, it has the wrong
    /// shape, or it has no intent.
    pub fn validate(answer: &str, files: &[FileDiff]) -> Result<Self, ParseError> {
        let json = extract_json(answer).ok_or_else(|| ParseError::NoJson(snippet(answer)))?;
        let raw: RawExplanation =
            serde_json::from_str(json).map_err(|e| ParseError::Shape(e.to_string()))?;
        let intent = clean(&raw.intent);
        if intent.is_empty() {
            return Err(ParseError::NoIntent);
        }
        let mut resolve = Resolver { files, dropped: 0 };
        let steps: Vec<Step> = raw
            .steps
            .iter()
            .filter(|s| !s.title.trim().is_empty() || !s.detail.trim().is_empty())
            .map(|s| Step {
                title: clean(&s.title),
                detail: clean(&s.detail),
                refs: resolve.many(&s.refs),
            })
            .collect();
        let diagram = raw.diagram.and_then(|d| diagram(d, &mut resolve));
        let concerns = raw
            .concerns
            .iter()
            .filter(|n| !n.text.trim().is_empty())
            .map(|n| Note {
                text: clean(&n.text),
                refs: resolve.many(&n.refs),
            })
            .collect();
        let behaviors: Vec<Behavior> = raw
            .behaviors
            .iter()
            .filter(|b| !b.title.trim().is_empty())
            .map(|b| Behavior {
                title: clean(&b.title),
                kind: BehaviorKind::from(b.kind.as_str()),
                before: clean(&b.before),
                after: clean(&b.after),
                refs: resolve.many(&b.refs),
                verified_by_tests: b
                    .verified_by_tests
                    .iter()
                    .map(|t| clean(t))
                    .filter(|t| !t.is_empty())
                    .collect(),
            })
            .collect();
        let invariant_checks = raw
            .invariant_checks
            .iter()
            .filter(|c| !c.id.trim().is_empty())
            .map(|c| InvariantCheck {
                id: clean(&c.id),
                rule: clean(&c.rule),
                status: InvariantStatus::from(c.status.as_str()),
                detail: clean(&c.detail),
                refs: resolve.many(&c.refs),
            })
            .collect();
        let arch_impact = raw
            .arch_impact
            .as_deref()
            .map(clean)
            .filter(|a| !a.is_empty());
        let covered = steps
            .iter()
            .flat_map(|s| &s.refs)
            .chain(behaviors.iter().flat_map(|b| &b.refs))
            .chain(
                diagram
                    .iter()
                    .flat_map(|d| d.nodes.iter().flat_map(|n| &n.refs)),
            );
        let unexplained = unexplained(files, covered);
        let logic = files.iter().any(|f| !is_test_path(&f.stat.path));
        let untested_behaviors = if logic {
            behaviors
                .iter()
                .filter(|b| b.verified_by_tests.is_empty())
                .count()
        } else {
            0
        };
        Ok(Self {
            intent,
            steps,
            diagram,
            concerns,
            unexplained,
            dropped: resolve.dropped,
            questions: Vec::new(),
            behaviors,
            invariant_checks,
            arch_impact,
            untested_behaviors,
            guard: None,
            unaccounted_symbols: Vec::new(),
            unaccounted_edges: Vec::new(),
        })
    }

    /// Every code pointer of the answer: steps, behaviours, diagram nodes,
    /// concerns and invariant checks.
    fn pointers(&self) -> impl Iterator<Item = &Ref> {
        self.steps
            .iter()
            .flat_map(|s| &s.refs)
            .chain(self.behaviors.iter().flat_map(|b| &b.refs))
            .chain(
                self.diagram
                    .iter()
                    .flat_map(|d| d.nodes.iter().flat_map(|n| &n.refs)),
            )
            .chain(self.concerns.iter().flat_map(|n| &n.refs))
            .chain(self.invariant_checks.iter().flat_map(|c| &c.refs))
    }

    /// Attaches `guard`, the deterministic check of the change whose diff
    /// is `files`, and lists what it found that the answer never points
    /// at: public items changed, and new dependencies between components,
    /// in a hunk no claim names (a claim naming a whole file covers all of
    /// it).
    ///
    /// ```
    /// use vert::arch::guard::Guard;
    /// use vert::ast::{Symbol, SymbolKind};
    /// let mut e = vert::explain::Explanation { intent: "x".into(), ..Default::default() };
    /// let mut guard = Guard::default();
    /// let symbol = Symbol { kind: SymbolKind::Function, name: "f".into(), signature: "fn f()".into(), line: 1 };
    /// guard.delta.added_symbols.push(("src/a.rs".into(), symbol));
    /// e.ground(Some(guard), &[]);
    /// assert_eq!(e.unaccounted_symbols.len(), 1);
    /// assert!(e.guard.is_some());
    /// ```
    pub fn ground(&mut self, guard: Option<Guard>, files: &[FileDiff]) {
        let Some(guard) = guard else {
            self.guard = None;
            self.unaccounted_symbols.clear();
            self.unaccounted_edges.clear();
            return;
        };
        let named: BTreeSet<(String, Option<usize>)> =
            self.pointers().map(|r| (r.path.clone(), r.hunk)).collect();
        // Whether a claim names `path` whole, or the hunk holding `line`
        // (of the old file when `old`).
        let covered = |path: &str, line: usize, old: bool| {
            named.contains(&(path.to_owned(), None))
                || hunk_at(files, path, line, old)
                    .is_some_and(|h| named.contains(&(path.to_owned(), Some(h))))
        };
        let d = &guard.delta;
        self.unaccounted_symbols = d
            .added_symbols
            .iter()
            .map(|(p, s)| (p, s, false))
            .chain(d.removed_symbols.iter().map(|(p, s)| (p, s, true)))
            .chain(d.changed_symbols.iter().map(|(p, _, new)| (p, new, false)))
            .filter(|(path, s, old)| !covered(path, s.line, *old))
            .map(|(p, s, _)| (p.clone(), s.clone()))
            .collect();
        self.unaccounted_edges = guard
            .new_edges
            .iter()
            .filter(|e| {
                !e.samples.iter().any(|s| {
                    s.rsplit_once(':').is_some_and(|(path, line)| {
                        line.parse().is_ok_and(|line| covered(path, line, false))
                    })
                })
            })
            .cloned()
            .collect();
        self.guard = Some(Box::new(guard));
    }
}

/// The index of the hunk of `path` in `files` that holds `line` of the
/// new file (of the old one when `old`), if any does.
///
/// ```
/// let files = vert::git::diff::parse(
///     "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1,2 @@\n x\n+y\n@@ -9 +10 @@\n-z\n+w\n",
/// ).expect("diff");
/// assert_eq!(vert::explain::hunk_at(&files, "a.rs", 2, false), Some(0));
/// assert_eq!(vert::explain::hunk_at(&files, "a.rs", 9, true), Some(1));
/// assert_eq!(vert::explain::hunk_at(&files, "a.rs", 5, false), None);
/// ```
#[must_use]
pub fn hunk_at(files: &[FileDiff], path: &str, line: usize, old: bool) -> Option<usize> {
    let line = u32::try_from(line).ok()?;
    let file = files.iter().find(|f| f.stat.path == path)?;
    file.hunks.iter().position(|h| {
        h.lines
            .iter()
            .any(|l| if old { l.old_no } else { l.new_no } == Some(line))
    })
}

/// Whether `path` looks like test code: under a `tests` or `__tests__`
/// directory, or named like a test file in Rust, Go, TypeScript or
/// JavaScript.
fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.split('/')
        .any(|part| matches!(part, "tests" | "__tests__" | "test"))
        || name == "tests.rs"
        || name.ends_with("_test.go")
        || name.contains(".test.")
        || name.contains(".spec.")
}

/// Agent text made safe to draw: trimmed, with tabs expanded and control
/// characters (escape sequences included) replaced, line by line so its
/// paragraphs survive.
fn clean(text: &str) -> String {
    text.trim()
        .lines()
        .map(crate::highlight::sanitize)
        .collect::<Vec<_>>()
        .join("\n")
}

fn diagram(raw: RawDiagram, resolve: &mut Resolver<'_>) -> Option<Diagram> {
    let mut ids: HashMap<String, usize> = HashMap::new();
    let mut nodes = Vec::new();
    for n in &raw.nodes {
        let id = n.id.trim();
        if id.is_empty() || ids.contains_key(id) {
            continue;
        }
        ids.insert(id.to_owned(), nodes.len());
        let label = n.label.trim();
        nodes.push(Node {
            label: clean(if label.is_empty() { id } else { label }),
            change: Change::from(n.change.clone()),
            refs: resolve.many(&n.refs),
        });
    }
    if nodes.is_empty() {
        return None;
    }
    let edges = raw
        .edges
        .into_iter()
        .filter_map(|e| {
            Some(Edge {
                from: *ids.get(e.from.trim())?,
                to: *ids.get(e.to.trim())?,
                label: clean(&e.label),
                change: Change::from(e.change),
            })
        })
        .collect();
    Some(Diagram {
        kind: clean(&raw.kind),
        title: clean(&raw.title),
        nodes,
        edges,
    })
}

/// Every hunk (or hunk-less file) of `files` that no ref in `covered` names.
fn unexplained<'a>(files: &[FileDiff], covered: impl Iterator<Item = &'a Ref>) -> Vec<Ref> {
    let mut whole = BTreeSet::new();
    let mut hunks = BTreeSet::new();
    for r in covered {
        match r.hunk {
            Some(h) => {
                hunks.insert((r.path.as_str(), h));
            }
            None => {
                whole.insert(r.path.as_str());
            }
        }
    }
    files
        .iter()
        .filter(|f| !whole.contains(f.stat.path.as_str()))
        .flat_map(|f| {
            let units: Vec<Option<usize>> = if f.hunks.is_empty() {
                vec![None]
            } else {
                (0..f.hunks.len()).map(Some).collect()
            };
            units
                .into_iter()
                .filter(|u| u.is_none_or(|h| !hunks.contains(&(f.stat.path.as_str(), h))))
                .map(|u| make_ref(f, u))
        })
        .collect()
}

/// The JSON object inside an agent's answer: the whole answer, the inside of
/// a code fence, or the span from the first `{` to the last `}`.
pub(crate) fn extract_json(answer: &str) -> Option<&str> {
    let trimmed = answer.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return Some(trimmed);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (start < end).then(|| &trimmed[start..=end])
}

/// The start of a long text, for error messages.
pub(crate) fn snippet(text: &str) -> String {
    const MAX: usize = 160;
    let text = text.trim();
    if text.is_empty() {
        return "it was empty".to_owned();
    }
    // Agent text, shown in errors: never raw to the terminal.
    let cut = crate::highlight::sanitize(&text.chars().take(MAX).collect::<String>());
    if text.chars().nth(MAX).is_some() {
        format!("{cut}…")
    } else {
        cut
    }
}

/// A stable 64-bit FNV-1a hash of `parts`, used as a cache key. Unlike
/// `std`'s hasher it never changes between Rust releases.
#[must_use]
pub fn fingerprint<'a>(parts: impl IntoIterator<Item = &'a str>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.bytes().chain(std::iter::once(0)) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// Identifies one version of a change: its id plus the exact diff, so a
/// working tree that moved on gets a new key.
#[must_use]
pub fn diff_key(entry: &Entry, files: &[FileDiff]) -> u64 {
    let parts = files.iter().flat_map(|f| {
        std::iter::once(f.stat.path.as_str()).chain(f.hunks.iter().flat_map(|h| {
            std::iter::once(h.header.as_str()).chain(h.lines.iter().flat_map(|l| {
                [
                    match l.kind {
                        LineKind::Added => "+",
                        LineKind::Removed => "-",
                        LineKind::Context => " ",
                    },
                    l.content.as_str(),
                ]
            }))
        }))
    });
    fingerprint(std::iter::once(entry.id.as_str()).chain(parts))
}

const INSTRUCTIONS: &str = r#"You are helping a person review a code change in this repository. They want to understand the high-level intent, architecture and logic of the change, not line-by-line style.

You may read files in the current directory to understand the context. Do not modify anything. The diff below is the source of truth for what changed; the files on disk may be at a different version.

Answer with ONLY one JSON object, no prose and no code fences, in this shape:
{
  "intent": "string",
  "steps": [{"title": "string", "detail": "string", "refs": [REF]}],
  "diagram": null or {
    "kind": "components | states | flow | data",
    "title": "string",
    "nodes": [{"id": "string", "label": "string", "change": "added | changed | removed | same", "refs": [REF]}],
    "edges": [{"from": "node id", "to": "node id", "label": "string", "change": "added | changed | removed | same"}]
  },
  "concerns": [{"text": "string", "refs": [REF]}],
  "behaviors": [{"title": "string", "kind": "api | state | io | error | ui | internal", "before": "string", "after": "string", "refs": [REF], "verified_by_tests": ["test name"]}],
  "invariant_checks": [{"id": "invariant id", "rule": "string", "status": "holds | tension | violated | not_applicable", "detail": "string", "refs": [REF]}],
  "arch_impact": "string" or null
}
REF is {"file": "path exactly as listed below", "hunk": hunk number as listed below}. Leave out "hunk" to mean the whole file.

Rules:
- intent: one or two plain sentences. What the change is for, and how it gets there.
- steps: the order in which a person should read the change, from 1 to 7 steps. Each has a short title, one to three sentences on the logic (why, not a restatement of the code), and refs to the hunks it covers. Between them the steps should cover every hunk that matters.
- diagram: include one only when a picture makes the change easier to understand; otherwise null. Pick the kind that fits: "components" for parts and how they talk, "states" when states or transitions change, "flow" for a sequence of calls or data flow, "data" for data shapes. Use at most 8 nodes. Mark what the change added, changed or removed; use "same" for unchanged context that the picture needs. Node refs point at where the node is implemented in this diff.
- concerns: what a reviewer should double-check, such as behaviour that does not match the stated intent, changes nobody asked for, or risky edge cases. Use an empty list when there are none. Do not invent problems.
- behaviors: what the program does differently after the change, as a person or caller would notice it, most important first. For each, what happened before and what happens now, the hunks that make it, and the names of the tests in the change or the repository that check it (an empty list when none does; do not invent test names).
- invariant_checks: one entry per invariant listed under "Architecture" below, judging the change against it. Say "violated" only with a concrete reason, "tension" when the change strains it, "not_applicable" when it has nothing to do with it. Use an empty list when no invariants are listed.
- arch_impact: one or two sentences on how the change affects the system's shape: new dependencies, coupling, layering or design debt. null when it changes none of that.
- Facts under "What vert found" were worked out from the code and are correct: explain them, do not dispute them. Point a behavior, step or concern at each public item or new dependency listed there.
- Only refer to the files and hunks listed below."#;

/// How to ask for explanations.
#[derive(Debug, Clone)]
pub struct Explainer {
    /// The agent to ask.
    pub agent: agent::Agent,
    /// The model the agent should use, or `None` for its own default.
    pub model: Option<String>,
    /// How long the agent may take.
    pub timeout: Duration,
    /// Diff bytes sent in full; later hunks are listed by header only.
    pub max_diff_bytes: usize,
    /// Where answers are kept, or `None` to always ask.
    pub cache: Option<cache::Cache>,
}

/// An explanation, and whether it came from the cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// The checked explanation.
    pub explanation: Explanation,
    /// Whether it was read from the cache rather than asked for.
    pub cached: bool,
    /// The agent that gave it, as shown to the user ([`Explainer::label`]),
    /// so it stays credited to that agent after another is picked (`M`).
    pub agent: Option<String>,
}

impl Explainer {
    /// The agent, and its model when one was chosen, as shown to the user.
    ///
    /// ```
    /// use std::time::Duration;
    /// use vert::explain::{Explainer, agent::Agent};
    /// let mut ex = Explainer {
    ///     agent: Agent::Pi,
    ///     model: None,
    ///     timeout: Duration::from_secs(1),
    ///     max_diff_bytes: 1,
    ///     cache: None,
    /// };
    /// assert_eq!(ex.label(), "pi");
    /// ex.model = Some("sonnet".into());
    /// assert_eq!(ex.label(), "pi · sonnet");
    /// ```
    #[must_use]
    pub fn label(&self) -> String {
        self.agent
            .label(agent::Access::ReadOnly, self.model.as_deref())
    }

    /// Explains `entry`, whose diff is `files`, running the agent in `dir`
    /// and tracking it in `groups`. A cached answer is used unless `fresh`.
    ///
    /// # Errors
    /// Returns a message for the user when the agent fails or its answer
    /// cannot be used.
    pub fn explain(
        &self,
        (entry, files, grounding): (&Entry, &[FileDiff], Option<&Grounding>),
        dir: &Path,
        fresh: bool,
        groups: &agent::Groups,
    ) -> Result<Answer, String> {
        let context = grounding.map(|g| g.context.as_str());
        let guard = || grounding.and_then(|g| g.guard.clone());
        let prompt = prompt(entry, files, self.max_diff_bytes, context);
        let model = self.model.as_deref().unwrap_or_default();
        // The prompt leaves out hunk bodies past the budget, so the full
        // diff is part of the key too.
        let diff = format!("{:016x}", diff_key(entry, files));
        let key = fingerprint([&self.agent.key(), model, &diff, prompt.as_str()]);
        if !fresh
            && let Some(cache) = &self.cache
            && let Some(saved) = cache.get(key)
            && let Ok(mut explanation) = Explanation::validate(&saved, files)
        {
            explanation.ground(guard(), files);
            explanation.questions = self.questions(entry, files);
            return Ok(Answer {
                explanation,
                cached: true,
                agent: Some(self.label()),
            });
        }
        let how = agent::Run {
            access: agent::Access::ReadOnly,
            model: self.model.as_deref(),
            dir,
            timeout: self.timeout,
            groups,
        };
        let out = agent::run(&self.agent, how, &prompt).map_err(|e| e.to_string())?;
        let mut explanation = Explanation::validate(&out, files)
            .map_err(|e| format!("{}: {e}", self.agent.name()))?;
        if let Some(cache) = &self.cache {
            cache.put(key, extract_json(&out).unwrap_or(&out));
        }
        explanation.ground(guard(), files);
        // Asking again keeps the questions: they belong to the change.
        explanation.questions = self.questions(entry, files);
        Ok(Answer {
            explanation,
            cached: false,
            agent: Some(self.label()),
        })
    }
}

/// Builds the prompt for `entry`, whose diff is `files`. Hunk bodies stop
/// once the diff passes `max_diff_bytes`; their headers are still listed so
/// the agent can refer to them and read the files itself. `context` is the
/// architecture slice and facts of a [`Grounding`], if any.
#[must_use]
pub fn prompt(
    entry: &Entry,
    files: &[FileDiff],
    max_diff_bytes: usize,
    context: Option<&str>,
) -> String {
    let mut out = String::with_capacity(max_diff_bytes.min(1 << 20) + INSTRUCTIONS.len() + 1024);
    out.push_str(PROMPT_VERSION);
    out.push_str("\n\n");
    out.push_str(INSTRUCTIONS);
    if let Some(context) = context.map(str::trim).filter(|c| !c.is_empty()) {
        out.push_str("\n\n# Architecture\n\n");
        out.push_str(context);
        out.push('\n');
    }
    describe_change(&mut out, entry, files, max_diff_bytes);
    out
}

/// Appends the change's message and its diff, hunks numbered per file, to
/// `out`. Hunk bodies stop once the diff passes `max_diff_bytes`.
fn describe_change(out: &mut String, entry: &Entry, files: &[FileDiff], max_diff_bytes: usize) {
    out.push_str("\n\n# The change\n\n");
    let _ = writeln!(out, "{}", entry.headline());
    if !entry.body.trim().is_empty() {
        let _ = writeln!(out, "\n{}", entry.body.trim());
    }
    let _ = writeln!(
        out,
        "\n# Diff: {} files, hunks numbered per file\n",
        files.len()
    );
    let mut budget = max_diff_bytes;
    let mut omitted = false;
    for file in files {
        let s = &file.stat;
        let status = match s.status {
            FileStatus::Added => "added",
            FileStatus::Modified => "modified",
            FileStatus::Deleted => "deleted",
            FileStatus::Renamed => "renamed",
        };
        let _ = write!(out, "=== {} ({status}, +{} -{}", s.path, s.added, s.removed);
        if let Some(old) = &s.old_path {
            let _ = write!(out, ", from {old}");
        }
        if s.binary {
            out.push_str(", binary");
        }
        out.push_str(")\n");
        for (i, hunk) in file.hunks.iter().enumerate() {
            let _ = writeln!(out, "--- hunk {} {}", i + 1, hunk.header);
            let body = hunk.body();
            if body.len() <= budget {
                budget -= body.len();
                out.push_str(&body);
            } else {
                budget = 0;
                omitted = true;
                out.push_str("(content left out to save space: read the file)\n");
            }
        }
    }
    if omitted {
        out.push_str(
            "\nSome hunks were left out to save space. Read those files to understand them.\n",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::diff::{DiffLine, Hunk};
    use crate::git::{FileStat, Target};

    fn hunk(header: &str, lines: &[(LineKind, &str)]) -> Hunk {
        Hunk {
            header: header.to_owned(),
            lines: lines
                .iter()
                .map(|(kind, content)| DiffLine {
                    kind: *kind,
                    old_no: None,
                    new_no: None,
                    content: (*content).to_owned(),
                })
                .collect(),
        }
    }

    fn file(path: &str, hunks: Vec<Hunk>) -> FileDiff {
        FileDiff {
            stat: FileStat {
                path: path.to_owned(),
                old_path: None,
                status: FileStatus::Modified,
                added: 1,
                removed: 1,
                binary: false,
            },
            hunks,
        }
    }

    pub(crate) fn sample() -> Vec<FileDiff> {
        let mut renamed = file("src/new.rs", Vec::new());
        renamed.stat.old_path = Some("src/old.rs".to_owned());
        renamed.stat.status = FileStatus::Renamed;
        vec![
            file(
                "src/a.rs",
                vec![
                    hunk(
                        "@@ -1 +1 @@ fn a",
                        &[(LineKind::Removed, "old"), (LineKind::Added, "new")],
                    ),
                    hunk("@@ -9 +9 @@", &[(LineKind::Added, "more")]),
                ],
            ),
            file(
                "src/b.rs",
                vec![hunk("@@ -3 +3 @@", &[(LineKind::Context, "ctx")])],
            ),
            renamed,
        ]
    }

    pub(crate) fn entry() -> Entry {
        let mut e = Entry::blank(Target::Commit(git2::Oid::ZERO_SHA1));
        "Add retries".clone_into(&mut e.summary);
        "Because GitHub flakes.".clone_into(&mut e.body);
        e
    }

    #[test]
    fn validates_refs_and_finds_unexplained_hunks() {
        let answer = r#"Here you go:
```json
{
  "intent": "  Retry failed calls.  ",
  "steps": [
    {"title": "Policy", "detail": "Adds it.", "refs": [
      {"file": "src/a.rs", "hunk": 1},
      {"file": "b/src/a.rs", "hunk": 1},
      {"file": "src/a.rs", "hunk": 7},
      {"file": "nope.rs"}
    ]},
    {"title": "", "detail": "", "refs": []},
    {"title": "Rename", "refs": [{"file": "src/old.rs", "hunk": 3}]}
  ],
  "diagram": {
    "kind": "components", "title": "Who calls what",
    "nodes": [
      {"id": "a", "label": "Client", "change": "modified", "refs": [{"file": "src/b.rs"}]},
      {"id": "b", "change": "new"},
      {"id": "a", "label": "duplicate"},
      {"id": " "}
    ],
    "edges": [
      {"from": "a", "to": "b", "label": "uses", "change": "added"},
      {"from": "a", "to": "ghost"}
    ]
  },
  "concerns": [{"text": "Unbounded retries?", "refs": [{"file": "src/a.rs", "hunk": 2}]}, {"text": " "}]
}
```"#;
        let files = sample();
        let e = Explanation::validate(answer, &files).expect("valid");
        assert_eq!(e.intent, "Retry failed calls.");
        assert_eq!(e.steps.len(), 2, "the empty step is dropped");
        assert_eq!(
            e.steps[0].refs,
            [Ref {
                path: "src/a.rs".to_owned(),
                hunk: Some(0),
                label: "@@ -1 +1 @@ fn a".to_owned()
            }],
            "duplicates merge, a/ b/ prefixes are tolerated"
        );
        assert_eq!(e.dropped, 2, "hunk 7 and nope.rs name nothing");
        assert_eq!(
            e.steps[1].refs[0].path, "src/new.rs",
            "old paths of renames resolve"
        );
        assert_eq!(e.steps[1].refs[0].hunk, None, "a hunk-less file is whole");
        assert_eq!(e.steps[1].refs[0].label, "whole file");

        let d = e.diagram.as_ref().expect("diagram");
        assert_eq!(d.nodes.len(), 2);
        assert_eq!(d.nodes[0].change, Change::Changed);
        assert_eq!(d.nodes[1].label, "b", "label falls back to the id");
        assert_eq!(d.nodes[1].change, Change::Added);
        assert_eq!(d.edges.len(), 1, "edges to unknown nodes go");
        assert_eq!(d.edges[0].change, Change::Added);
        assert_eq!(e.concerns.len(), 1);

        // a.rs hunk 2 is only named by a concern, which explains nothing.
        assert_eq!(e.unexplained.len(), 1);
        assert_eq!(e.unexplained[0].path, "src/a.rs");
        assert_eq!(e.unexplained[0].hunk, Some(1));
    }

    #[test]
    fn whole_file_refs_cover_every_hunk() {
        let answer =
            r#"{"intent": "x", "steps": [{"title": "all", "refs": [{"file": "src/a.rs"}]}]}"#;
        let e = Explanation::validate(answer, &sample()).expect("valid");
        assert_eq!(e.steps[0].refs[0].label, "whole file · 2 hunks");
        let left: Vec<_> = e.unexplained.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(left, ["src/b.rs", "src/new.rs"]);
        assert!(e.diagram.is_none());
    }

    #[test]
    fn rejects_answers_without_json_shape_or_intent() {
        let files = sample();
        assert!(matches!(
            Explanation::validate("I could not do it", &files),
            Err(ParseError::NoJson(_))
        ));
        assert_eq!(
            Explanation::validate("  ", &files),
            Err(ParseError::NoJson("it was empty".to_owned()))
        );
        assert!(matches!(
            Explanation::validate(r#"{"intent": 3}"#, &files),
            Err(ParseError::Shape(_))
        ));
        assert_eq!(
            Explanation::validate(r#"{"intent": " "}"#, &files),
            Err(ParseError::NoIntent)
        );
        assert!(
            Explanation::validate(r#"{"intent": "x", "diagram": {"nodes": []}}"#, &files)
                .expect("valid")
                .diagram
                .is_none(),
            "an empty diagram is no diagram"
        );
        let long = "x".repeat(500);
        let Err(ParseError::NoJson(why)) = Explanation::validate(&long, &files) else {
            panic!("no json")
        };
        assert!(why.ends_with('…') && why.len() < 200, "{why}");
        assert!(ParseError::NoIntent.to_string().contains("intent"));
    }

    #[test]
    fn change_words_map_loosely() {
        for (word, change) in [
            ("ADDED", Change::Added),
            ("new", Change::Added),
            ("modified", Change::Changed),
            ("deleted", Change::Removed),
            ("unchanged", Change::Same),
            ("whatever", Change::Same),
        ] {
            assert_eq!(Change::from(word.to_owned()), change, "{word}");
        }
    }

    #[test]
    fn reads_behaviours_and_invariant_checks_and_grounds_them() {
        use crate::arch::check::EdgeFact;
        use crate::arch::guard::Guard;
        use crate::ast::{StructuralDelta, Symbol, SymbolKind};

        let files = sample();
        let answer = r#"{
          "intent": "Retry.",
          "arch_impact": "  Couples a to b.  ",
          "behaviors": [
            {"title": "Retries", "kind": "io", "before": "fails", "after": "retries",
             "refs": [{"file": "src/a.rs", "hunk": 1}, {"file": "gone.rs"}], "verified_by_tests": ["retries_twice"]},
            {"title": "Logs", "kind": "weird", "refs": [{"file": "src/a.rs", "hunk": 2}]},
            {"title": "", "kind": "api"}
          ],
          "invariant_checks": [
            {"id": "pure", "rule": "No I/O", "status": "Violated", "detail": "reads a file", "refs": [{"file": "src/a.rs"}]},
            {"id": "x", "status": "tension"},
            {"id": "y", "status": "not_applicable"},
            {"id": "z", "status": "holds"},
            {"id": "", "status": "holds"},
            {"id": "w", "status": "unsure"}
          ]
        }"#;
        let mut e = Explanation::validate(answer, &files).expect("valid");
        assert_eq!(e.arch_impact.as_deref(), Some("Couples a to b."));
        assert_eq!(e.behaviors.len(), 2, "untitled behaviours are dropped");
        assert_eq!(e.behaviors[0].kind, BehaviorKind::Io);
        assert_eq!(
            e.behaviors[1].kind,
            BehaviorKind::Internal,
            "unknown kinds read as internal"
        );
        assert_eq!(e.behaviors[0].refs.len(), 1, "bad pointers are dropped");
        assert_eq!(e.dropped, 1);
        assert_eq!(e.untested_behaviors, 1);
        let statuses: Vec<_> = e.invariant_checks.iter().map(|c| c.status).collect();
        assert_eq!(
            statuses,
            [
                InvariantStatus::Violated,
                InvariantStatus::Tension,
                InvariantStatus::NotApplicable,
                InvariantStatus::Holds,
                InvariantStatus::NotApplicable,
            ]
        );
        assert!(InvariantStatus::Tension.fixable() && !InvariantStatus::Holds.fixable());
        // Behaviours' pointers count: only the renamed file is unexplained.
        assert!(
            e.unexplained.iter().all(|r| r.path != "src/a.rs"),
            "{:?}",
            e.unexplained
        );

        let symbol = |name: &str| Symbol {
            kind: SymbolKind::Function,
            name: name.to_owned(),
            signature: format!("fn {name}()"),
            line: 1,
        };
        let edge = |sample: &str| EdgeFact {
            from: "a".to_owned(),
            to: "b".to_owned(),
            count: 1,
            samples: vec![sample.to_owned()],
            first: None,
        };
        let guard = Guard {
            delta: StructuralDelta {
                added_symbols: vec![
                    ("src/a.rs".to_owned(), symbol("named")),
                    ("src/z.rs".to_owned(), symbol("silent")),
                ],
                removed_symbols: vec![("src/y.rs".to_owned(), symbol("dropped"))],
                changed_symbols: vec![("src/x.rs".to_owned(), symbol("old"), symbol("new"))],
                ..StructuralDelta::default()
            },
            new_edges: vec![edge("src/a.rs:3"), edge("src/z.rs:1")],
            ..Guard::default()
        };
        e.ground(Some(guard), &files);
        let unaccounted: Vec<&str> = e
            .unaccounted_symbols
            .iter()
            .map(|(_, s)| s.name.as_str())
            .collect();
        assert_eq!(unaccounted, ["silent", "dropped", "new"]);
        assert_eq!(e.unaccounted_edges, [edge("src/z.rs:1")]);
        assert!(e.guard.is_some());
        e.ground(None, &files);
        assert!(
            e.guard.is_none() && e.unaccounted_symbols.is_empty() && e.unaccounted_edges.is_empty()
        );
    }

    #[test]
    fn a_pointer_accounts_only_for_the_hunk_it_names() {
        use crate::arch::guard::Guard;
        use crate::ast::{StructuralDelta, Symbol, SymbolKind};

        let files = crate::git::diff::parse(
            "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-old\n+new\n@@ -9 +9 @@\n-x\n+more\n",
        )
        .expect("diff");
        let answer = r#"{"intent": "x", "steps": [{"title": "s", "refs": [{"file": "src/a.rs", "hunk": 1}]}]}"#;
        let mut e = Explanation::validate(answer, &files).expect("valid");
        let at = |line| Symbol {
            kind: SymbolKind::Function,
            name: format!("f{line}"),
            signature: String::new(),
            line,
        };
        let first = files[0].hunks[0]
            .lines
            .iter()
            .find_map(|l| l.new_no)
            .expect("line");
        let second = files[0].hunks[1]
            .lines
            .iter()
            .find_map(|l| l.new_no)
            .expect("line");
        let guard = Guard {
            delta: StructuralDelta {
                added_symbols: vec![
                    ("src/a.rs".to_owned(), at(first as usize)),
                    ("src/a.rs".to_owned(), at(second as usize)),
                ],
                ..StructuralDelta::default()
            },
            ..Guard::default()
        };
        e.ground(Some(guard), &files);
        let left: Vec<usize> = e.unaccounted_symbols.iter().map(|(_, s)| s.line).collect();
        assert_eq!(left, [second as usize], "the second hunk is never named");
    }

    #[test]
    fn test_code_alone_leaves_no_behaviour_untested() {
        // Test code alone has nothing to test.
        let mut test_only = sample();
        "tests/a.rs".clone_into(&mut test_only[0].stat.path);
        test_only.truncate(1);
        let answer =
            r#"{"intent": "t", "behaviors": [{"title": "b", "refs": [{"file": "tests/a.rs"}]}]}"#;
        assert_eq!(
            Explanation::validate(answer, &test_only)
                .expect("valid")
                .untested_behaviors,
            0
        );
        assert!(is_test_path("src/x_test.go") && is_test_path("web/a.spec.ts"));
        assert!(is_test_path("src/app/tests.rs") && !is_test_path("src/app.rs"));
    }

    #[test]
    fn prompts_carry_the_architecture_when_there_is_some() {
        let p = prompt(
            &entry(),
            &sample(),
            1 << 20,
            Some("  Component app: pure.  "),
        );
        assert!(p.starts_with("vert-explain-2"));
        assert!(
            p.contains("# Architecture\n\nComponent app: pure.\n"),
            "{p}"
        );
        let arch = p.find("# Architecture").expect("arch");
        assert!(arch < p.find("# The change").expect("change"));
        assert!(!prompt(&entry(), &sample(), 1 << 20, Some("  ")).contains("# Architecture"));
        assert!(!prompt(&entry(), &sample(), 1 << 20, None).contains("# Architecture"));
    }

    #[test]
    fn prompts_number_hunks_and_respect_the_budget() {
        let files = sample();
        let p = prompt(&entry(), &files, 1 << 20, None);
        assert!(p.starts_with(PROMPT_VERSION));
        assert!(p.contains("0000000 Add retries"), "{p}");
        assert!(p.contains("Because GitHub flakes."));
        assert!(p.contains("=== src/a.rs (modified, +1 -1)"));
        assert!(p.contains("--- hunk 2 @@ -9 +9 @@\n+more\n"));
        assert!(p.contains("=== src/new.rs (renamed, +1 -1, from src/old.rs)"));
        assert!(!p.contains("left out"));

        let tight = prompt(&entry(), &files, 10, None);
        assert!(tight.contains("-old\n+new\n"), "the first hunk fits");
        assert!(tight.contains("--- hunk 2 @@ -9 +9 @@\n(content left out"));
        assert!(tight.contains("Some hunks were left out"));

        let mut wt = Entry::blank(Target::WorkingTree);
        let mut bin = file("logo.png", Vec::new());
        bin.stat.binary = true;
        bin.stat.status = FileStatus::Added;
        wt.body.clear();
        let p = prompt(&wt, &[bin], 100, None);
        assert!(p.contains("Uncommitted changes in the working tree"));
        assert!(p.contains("(added, +1 -1, binary)"));
        let deleted = FileDiff {
            stat: FileStat {
                status: FileStatus::Deleted,
                ..sample()[0].stat.clone()
            },
            hunks: Vec::new(),
        };
        assert!(prompt(&wt, &[deleted], 100, None).contains("(deleted"));
    }

    #[test]
    fn diffs_cut_from_the_prompt_still_get_their_own_answers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ex = Explainer {
            agent: agent::Agent::Custom(
                r#"cat > /dev/null; printf '{"intent": "%s"}' "$(cat intent)""#.to_owned(),
            ),
            model: None,
            timeout: Duration::from_secs(10),
            // Too small for any hunk body: the prompts below are identical.
            max_diff_bytes: 1,
            cache: Some(cache::Cache::new(dir.path().join("cache"))),
        };
        let mut edited = sample();
        edited[0].hunks[0].lines[1].content = "newer".to_owned();
        assert_eq!(
            prompt(&entry(), &sample(), 1, None),
            prompt(&entry(), &edited, 1, None)
        );
        let ask = |files: &[FileDiff], intent: &str| {
            std::fs::write(dir.path().join("intent"), intent).expect("write");
            ex.explain(
                (&entry(), files, None),
                dir.path(),
                false,
                &agent::Groups::default(),
            )
            .expect("explained")
        };
        assert!(!ask(&sample(), "first").cached);
        let second = ask(&edited, "second");
        assert!(!second.cached, "a different diff is asked about afresh");
        assert_eq!(second.explanation.intent, "second");
        assert!(ask(&sample(), "unused").cached);
    }

    #[test]
    fn agent_text_cannot_reach_the_terminal_raw() {
        let answer = r#"{"intent": "\u001b[31mred\u001b[0m\tend\n\nNext.\r\n", "steps": [{"title": " a\u0007b "}]}"#;
        let e = Explanation::validate(answer, &sample()).expect("valid");
        assert_eq!(
            e.intent, "·[31mred·[0m    end\n\nNext.",
            "paragraphs survive"
        );
        assert_eq!(e.steps[0].title, "a·b");
    }

    #[test]
    fn explains_through_the_agent_and_caches_the_answer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = sample();
        let answer = dir.path().join("answer.json");
        std::fs::write(
            &answer,
            r#"{"intent": "Retry", "steps": [{"title": "all", "refs": [{"file": "src/a.rs"}]}]}"#,
        )
        .expect("write");
        let calls =
            || std::fs::read_to_string(dir.path().join("calls")).map_or(0, |s| s.lines().count());
        let mut ex = Explainer {
            agent: agent::Agent::Custom(
                "cat > /dev/null; echo x >> calls; echo Sure:; cat answer.json".to_owned(),
            ),
            model: None,
            timeout: Duration::from_secs(10),
            max_diff_bytes: 1 << 20,
            cache: Some(cache::Cache::new(dir.path().join("cache"))),
        };
        let run = |ex: &Explainer, fresh| {
            ex.explain(
                (&entry(), &files, None),
                dir.path(),
                fresh,
                &agent::Groups::default(),
            )
        };
        let first = run(&ex, false).expect("explained");
        assert!(!first.cached);
        assert_eq!(first.explanation.intent, "Retry");
        let second = run(&ex, false).expect("cached");
        assert!(second.cached);
        assert_eq!(second.explanation, first.explanation);
        assert_eq!(calls(), 1, "the cache answered");
        assert!(!run(&ex, true).expect("fresh").cached);
        assert_eq!(calls(), 2, "fresh asks again");

        std::fs::write(&answer, "I'd rather not").expect("write");
        let bad = run(&ex, true).expect_err("no json");
        assert!(
            bad.starts_with("--explain-cmd: the agent's answer contains no JSON"),
            "{bad}"
        );
        assert!(run(&ex, false).expect("old answer kept").cached);
        ex.model = Some("other".to_owned());
        std::fs::write(&answer, r#"{"intent": "Other"}"#).expect("write");
        let other = run(&ex, false).expect("another model asks again");
        assert!(!other.cached, "each model has its own answers");
        assert_eq!(other.explanation.intent, "Other");

        ex.agent = agent::Agent::Custom("exit 2".to_owned());
        ex.cache = None;
        let failed = run(&ex, false).expect_err("fails");
        assert!(failed.contains("failed (exit status: 2)"), "{failed}");
    }

    #[test]
    fn keys_follow_the_exact_diff() {
        let files = sample();
        let e = entry();
        let key = diff_key(&e, &files);
        assert_eq!(key, diff_key(&e, &files), "stable");
        let mut edited = files.clone();
        edited[0].hunks[0].lines[1].content.push('!');
        assert_ne!(key, diff_key(&e, &edited));
        let mut kinds = files;
        kinds[1].hunks[0].lines[0].kind = LineKind::Added;
        assert_ne!(key, diff_key(&e, &kinds));
        assert_ne!(fingerprint(["ab", "c"]), fingerprint(["a", "bc"]));
        assert_eq!(fingerprint([]), 0xcbf2_9ce4_8422_2325);
    }
}
