//! The explain view: an agent's walkthrough of the open change, stacked over
//! its diff. `x` opens it, `⏎` jumps from a claim to the hunk it is about,
//! `a` asks the agent a follow-up question, `space` marks concerns and
//! broken or strained guardrails for `f` to fix together, and `r` explains the change again as it is now.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::fix::{ConcernFix, Finished, concern_key};
use super::{App, Effect, Focus, ListPos, View, half_page, max_scroll};
use crate::explain::question::{Ask, Question};
use crate::explain::{Answer, Diagram, Explainer, Explanation, Note, Ref, diff_key, tree};
use crate::git::diff::FileDiff;
use crate::git::feed::Entry;
use crate::highlight::sanitize;
use crate::ui::detail::build_diff;

/// One entry of the outline on the left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    /// The intent and the diagram.
    Overview,
    /// What vert's architecture check found, and the agent's judgement
    /// against the invariants.
    Guardrails,
    /// What the program does differently.
    Behaviors,
    /// A step of the reading order.
    Step(usize),
    /// Everything the agent asks a reviewer to double-check.
    Concerns,
    /// Blind spots: hunks nothing explains, and public items and new
    /// dependencies between components nothing accounts for.
    Unexplained,
    /// A follow-up question and its answer.
    Question(usize),
}

/// Where an explanation is at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// The agent is working on it, since this Unix time.
    Asking(i64),
    /// The answer, and whether it came from the cache.
    Ready(Box<Explanation>, bool),
    /// Why there is no answer.
    Failed(String),
}

/// Which side of the explain view (or the Arch tab) has focus.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pane {
    /// The outline of items.
    #[default]
    Outline,
    /// The selected item's text and code pointers.
    Detail,
}

/// The explain view.
#[derive(Debug)]
pub struct ExplainView {
    /// Identifies the exact diff explained.
    pub key: u64,
    /// The change explained.
    pub entry: Entry,
    /// Its diff, kept to ask again.
    pub files: Vec<FileDiff>,
    /// The agent's name.
    pub agent: String,
    /// The answer, or progress towards it.
    pub status: Status,
    /// Outline selection.
    pub pos: ListPos,
    /// Focused pane.
    pub pane: Pane,
    /// Where the detail pane's cursor is, among the item's [`stops`] (on
    /// *Concerns*, a concern without code is a stop too): see
    /// [`ExplainView::stop`].
    pub target: usize,
    /// First visible row of the detail pane.
    pub scroll: usize,
    /// Rows of the detail pane in the last frame.
    pub height: usize,
    /// Rows of the detail pane's content in the last frame.
    pub rows: usize,
    /// A follow-up question being written.
    pub question: Option<String>,
    /// Concerns and guardrails marked to fix together, by their keys in
    /// [`super::fix::Concerns`], so a mark stays with its own when an explanation asked again reorders them.
    pub marked: BTreeSet<String>,
    /// The explanation being asked again (`r`), while the change as it is
    /// now loads.
    pub reload: Option<Reload>,
}

/// An explanation being asked again (`r`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reload {
    /// Tells this reload's diff from other loads of the same change.
    pub id: u64,
    /// What the view showed before: back if the change can't be reloaded.
    pub previous: Status,
    /// Waiting for a fresh branch list first, to take the branch at the tip
    /// it has now (a fix may just have committed to it).
    pub awaiting_branches: bool,
    /// Questions answered while it loads: they join the new explanation.
    pub answered: Vec<Question>,
}

/// A place the cursor of the detail pane can stop at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop<'a> {
    /// The code it points at, if any.
    pub pointer: Option<&'a Ref>,
    /// The concern it belongs to, on *Concerns*.
    pub concern: Option<usize>,
    /// The guardrail it is, on *Guardrails*: an index into [`guard_marks`].
    pub guard: Option<usize>,
}

/// A boundary violation or a strained invariant, on *Guardrails*: what can
/// be marked and fixed like a concern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardMark {
    /// What its mark and fix status are kept by.
    pub key: String,
    /// The file it is in, if known.
    pub path: Option<String>,
    /// The line, if known.
    pub line: Option<usize>,
    /// The hunk (0-based, of `path`) it points at, if it names one.
    pub hunk: Option<usize>,
    /// What a fix of it asks the agent.
    pub request: String,
}

/// The mark key of the boundary violation `v`, the same wherever it is
/// drawn or fixed.
#[must_use]
pub fn violation_key(v: &crate::arch::check::Violation) -> String {
    format!("rule:{}@{}:{}:{}", v.rule, v.path, v.line, v.import)
}

/// The mark key of the invariant judgement `c`.
#[must_use]
pub fn invariant_key(c: &crate::explain::InvariantCheck) -> String {
    format!("invariant:{}", c.id)
}

/// A guardrail that can be marked and fixed.
enum Markable<'a> {
    Violation(&'a crate::arch::check::Violation),
    Invariant(&'a crate::explain::InvariantCheck),
}

/// The guardrails of `e` that can be marked and fixed, in display order:
/// each boundary violation vert found, then each invariant the agent saw
/// violated or strained. [`guard_marks`] and [`stops`] both follow it, so
/// an index means the same guardrail in either.
fn markable(e: &Explanation) -> impl Iterator<Item = Markable<'_>> {
    let violations = e.guard.iter().flat_map(|g| &g.report.violations);
    let invariants = e.invariant_checks.iter().filter(|c| c.status.fixable());
    violations
        .map(Markable::Violation)
        .chain(invariants.map(Markable::Invariant))
}

/// What marking and fixing needs of each guardrail of `e` that allows it:
/// the boundary violations vert found, then the invariants the agent saw
/// violated or strained.
#[must_use]
pub fn guard_marks(e: &Explanation) -> Vec<GuardMark> {
    markable(e)
        .map(|m| match m {
            Markable::Violation(v) => GuardMark {
                key: violation_key(v),
                path: Some(v.path.clone()),
                line: Some(v.line),
                hunk: None,
                request: crate::fix::violation_request(v),
            },
            Markable::Invariant(c) => GuardMark {
                key: invariant_key(c),
                path: c.refs.first().map(|r| r.path.clone()),
                line: None,
                hunk: c.refs.first().and_then(|r| r.hunk),
                request: crate::fix::invariant_request(c),
            },
        })
        .collect()
}

impl ExplainView {
    /// The explanation, once it has arrived.
    #[must_use]
    pub fn explanation(&self) -> Option<&Explanation> {
        match &self.status {
            Status::Ready(e, _) => Some(e),
            Status::Asking(_) | Status::Failed(_) => None,
        }
    }

    /// The outline.
    #[must_use]
    pub fn items(&self) -> Vec<Item> {
        self.explanation().map_or_else(Vec::new, items)
    }

    /// The selected outline item.
    #[must_use]
    pub fn item(&self) -> Option<Item> {
        self.items().get(self.pos.selected).copied()
    }

    /// The code pointers of the selected item, in display order.
    #[must_use]
    pub fn targets(&self) -> Vec<&Ref> {
        match (self.explanation(), self.item()) {
            (Some(e), Some(item)) => targets(e, item),
            _ => Vec::new(),
        }
    }

    /// Where the detail pane's cursor can stop in the selected item.
    #[must_use]
    pub fn stops(&self) -> Vec<Stop<'_>> {
        match (self.explanation(), self.item()) {
            (Some(e), Some(item)) => stops(e, item),
            _ => Vec::new(),
        }
    }

    /// Where the detail pane's cursor is.
    #[must_use]
    pub fn stop(&self) -> Option<Stop<'_>> {
        self.stops().get(self.target).copied()
    }

    fn select(&mut self, delta: isize) {
        self.target = super::step(self.target, delta, self.stops().len());
    }
}

/// The outline of `e`: the overview, the guardrails (which say so when
/// nothing was checked), the behaviours when there are any, each step, then concerns and the blind spots (hunks,
/// public items and new dependencies nothing accounts for) when there are
/// any, then the follow-up questions.
#[must_use]
pub fn items(e: &Explanation) -> Vec<Item> {
    [Item::Overview, Item::Guardrails]
        .into_iter()
        .chain((!e.behaviors.is_empty()).then_some(Item::Behaviors))
        .chain((0..e.steps.len()).map(Item::Step))
        .chain((!e.concerns.is_empty()).then_some(Item::Concerns))
        .chain((e.uncovered() > 0).then_some(Item::Unexplained))
        .chain((0..e.questions.len()).map(Item::Question))
        .collect()
}

/// The code pointers `item` shows, in display order: those of its
/// [`stops`]. The overview offers one per diagram row that draws a node
/// with code, in [`tree::layout`] order.
#[must_use]
pub fn targets(e: &Explanation, item: Item) -> Vec<&Ref> {
    stops(e, item)
        .into_iter()
        .filter_map(|s| s.pointer)
        .collect()
}

/// Where the cursor can stop in `item`: each of its code pointers, in
/// display order. On *Concerns*, each pointer also names its concern, and
/// a concern that points at no code gets a stop of its own, so every
/// concern can be marked.
#[must_use]
pub fn stops(e: &Explanation, item: Item) -> Vec<Stop<'_>> {
    match item {
        Item::Overview => at(e.diagram.as_ref().map_or_else(Vec::new, |d| {
            tree::layout(d)
                .iter()
                .filter_map(|row| row_pointer(d, row))
                .collect()
        })),
        Item::Step(i) => at(e
            .steps
            .get(i)
            .map_or_else(Vec::new, |s| s.refs.iter().collect())),
        Item::Unexplained => at(e.unexplained.iter().collect()),
        Item::Behaviors => at(e.behaviors.iter().flat_map(|b| &b.refs).collect()),
        Item::Guardrails => markable(e)
            .enumerate()
            .map(|(i, m)| Stop {
                pointer: match m {
                    Markable::Violation(_) => None,
                    Markable::Invariant(c) => c.refs.first(),
                },
                concern: None,
                guard: Some(i),
            })
            .collect(),
        Item::Question(i) => at(e
            .questions
            .get(i)
            .map_or_else(Vec::new, |q| q.refs.iter().collect())),
        Item::Concerns => e
            .concerns
            .iter()
            .enumerate()
            .flat_map(|(i, n)| {
                let pointers: Vec<Option<&Ref>> = if n.refs.is_empty() {
                    vec![None]
                } else {
                    n.refs.iter().map(Some).collect()
                };
                pointers.into_iter().map(move |pointer| Stop {
                    pointer,
                    concern: Some(i),
                    guard: None,
                })
            })
            .collect(),
    }
}

/// A stop at each of `refs`, belonging to no concern.
fn at(refs: Vec<&Ref>) -> Vec<Stop<'_>> {
    refs.into_iter()
        .map(|r| Stop {
            pointer: Some(r),
            concern: None,
            guard: None,
        })
        .collect()
}

/// The concern the [`stops`]`(e, Item::Concerns)[target]` belongs to, by
/// index.
#[must_use]
pub fn concern_at(e: &Explanation, target: usize) -> Option<(usize, &Note)> {
    let i = stops(e, Item::Concerns).get(target)?.concern?;
    e.concerns.get(i).map(|n| (i, n))
}

/// The code pointer a diagram row offers: the first ref of a node drawn for
/// the first time. The overview's targets and the drawn highlight both use
/// it, so they stay in step.
#[must_use]
pub fn row_pointer<'a>(d: &'a Diagram, row: &tree::Row) -> Option<&'a Ref> {
    if row.repeat {
        return None;
    }
    d.nodes[row.node].refs.first()
}

/// An explanation kept while vert runs: the answer, whether it came from
/// the cache, and the agent that gave it, when known.
type Kept = (Explanation, bool, Option<String>);

/// Explanations: which agent answers, and the answers so far.
#[derive(Debug, Default)]
pub struct ExplainState {
    /// The agent's name, or why explanations are unavailable.
    pub agent: Option<Result<String, String>>,
    /// Answers by [`diff_key`], kept while vert runs.
    pub(super) answers: HashMap<u64, Kept>,
    /// Diffs an agent is working on.
    asking: HashSet<u64>,
    /// Since when an agent has been answering a question about a diff; one
    /// at a time per diff.
    questioning: HashMap<u64, i64>,
    /// Answers that came while their diff had no explanation to join,
    /// added to the next one.
    unshown: HashMap<u64, Vec<Question>>,
    /// Diffs explained again under a new key, to the key they moved to:
    /// where an answer still on its way for the old one goes.
    moved: HashMap<u64, u64>,
    /// The last reload (`r`) started, numbering them.
    reloads: u64,
    /// The last explain view left, to come back to where it was.
    pub(super) parked: Option<Box<ExplainView>>,
    /// Fixes asked for concerns and guardrails, by [`diff_key`] and their
    /// keys in [`super::fix::Concerns`].
    fixes: HashMap<u64, BTreeMap<String, ConcernFix>>,
}

impl ExplainState {
    /// Since when (Unix time) an agent has been answering a question about
    /// the diff `key`, if it is.
    #[must_use]
    pub fn question_asked(&self, key: u64) -> Option<i64> {
        self.questioning.get(&key).copied()
    }

    /// How many questions agents are answering, whichever view asked them,
    /// and since when (Unix time) the oldest has been waiting; `None` when
    /// none is.
    #[must_use]
    pub fn questions_running(&self) -> Option<(usize, i64)> {
        let oldest = self.questioning.values().min().copied()?;
        Some((self.questioning.len(), oldest))
    }

    /// The explanation of the diff `key`, if one has arrived while vert
    /// runs, with every question answered about it since.
    #[must_use]
    pub fn explanation(&self, key: u64) -> Option<Explanation> {
        self.answers.get(&key).map(|(e, ..)| e.clone())
    }

    /// Forgets the explanations kept while vert runs, so the next `x`
    /// asks the agent in use now (or reads its own cached answer) instead
    /// of showing another agent's. Their questions stay in the answer
    /// cache, and an explain view still open keeps what it shows, under
    /// the name of the agent that explained it.
    pub(super) fn forget_answers(&mut self) {
        self.answers.clear();
        // A view left with `esc` would be reopened by `x` as it was.
        self.parked = None;
    }

    /// Records that the agent is answering a question about the diff
    /// `key`, since `now`.
    pub(super) fn start_question(&mut self, key: u64, now: i64) {
        self.questioning.insert(key, now);
    }

    /// [`ExplainState::start_question`], for the rendering tests.
    #[cfg(test)]
    pub(crate) fn question_for_tests(&mut self, key: u64, now: i64) {
        self.start_question(key, now);
    }

    /// The fixes asked for concerns and guardrails of the diff `key`, by
    /// their keys in [`super::fix::Concerns`].
    #[must_use]
    pub fn concern_fixes(&self, key: u64) -> Option<&BTreeMap<String, ConcernFix>> {
        self.fixes.get(&key)
    }

    /// The fix asked for the concern or guardrail of the diff `key` whose key
    /// in [`super::fix::Concerns`] is `concern`, if any.
    #[must_use]
    pub fn concern_fix(&self, key: u64, concern: &str) -> Option<&ConcernFix> {
        self.fixes.get(&key)?.get(concern)
    }

    /// The diff `old` was explained again as `new`: work still on its way
    /// for `old`, or for a diff that had moved to `old`, goes to `new`.
    fn moved_to(&mut self, old: u64, new: u64) {
        for to in self.moved.values_mut().filter(|to| **to == old) {
            *to = new;
        }
        // Back to a diff it once was: that one is current again.
        self.moved.remove(&new);
        self.moved.retain(|from, to| from != to);
        self.moved.insert(old, new);
        // Concerns keep their fix's status, by `concern_key`, on the new
        // diff (one the new answer no longer raises just shows none).
        if let Some(fixes) = self.fixes.get(&old).cloned() {
            let carried = self.fixes.entry(new).or_default();
            for (concern, fix) in fixes {
                carried.entry(concern).or_insert(fix);
            }
        }
    }

    /// Records how the fix asked for `concerns` of the diff `key` stands.
    /// For a diff explained again since, the status goes where its view is.
    pub(super) fn set_concern_fixes(&mut self, key: u64, concerns: &[String], fix: &ConcernFix) {
        let key = self.moved.get(&key).copied().unwrap_or(key);
        let fixes = self.fixes.entry(key).or_default();
        for concern in concerns {
            fixes.insert(concern.clone(), fix.clone());
        }
    }
}

/// Adds `q` to `e`'s questions unless it is there already (a new
/// explanation may have read it from the cache).
fn add_question(e: &mut Explanation, q: &Question) {
    if !e.questions.contains(q) {
        e.questions.push(q.clone());
    }
}

impl App {
    /// Sets the agent explanations come from, or why there is none.
    pub fn set_explainer(&mut self, explainer: &Result<Explainer, String>) {
        self.explain.agent = Some(
            explainer
                .as_ref()
                .map(Explainer::label)
                .map_err(Clone::clone),
        );
    }

    /// Opens the explain view for the change in the open detail view.
    pub(super) fn open_explain(&mut self) -> Vec<Effect> {
        let Some(View::Detail(d)) = self.views.last() else {
            return Vec::new();
        };
        let (entry, files) = (d.entry.clone(), d.files.clone());
        let agent = match &self.explain.agent {
            Some(Ok(agent)) => agent.clone(),
            Some(Err(why)) => {
                self.notice = Some(format!("Can't explain: {why}"));
                return Vec::new();
            }
            None => {
                self.notice = Some("Can't explain: no agent is set up".to_owned());
                return Vec::new();
            }
        };
        if files.is_empty() {
            self.notice = Some("Nothing to explain: the change is empty".to_owned());
            return Vec::new();
        }
        let key = diff_key(&entry, &files);
        if let Some(view) = self.explain.parked.take_if(|v| v.key == key) {
            self.views.push(View::Explain(view));
            // The check it shows is the current model's, once there is one.
            self.ground_explanations(key);
            return self
                .request_change_check(key, &entry, &files, false)
                .into_iter()
                .collect();
        }
        let (status, agent) = match self.explain.answers.get(&key) {
            Some((e, cached, by)) => (
                Status::Ready(Box::new(e.clone()), *cached),
                by.clone().unwrap_or(agent),
            ),
            None => (Status::Asking(self.now), agent),
        };
        let effects = match &status {
            Status::Asking(_) => self.ask(key, &entry, &files, false),
            Status::Ready(..) | Status::Failed(_) => self
                .request_change_check(key, &entry, &files, false)
                .into_iter()
                .collect(),
        };
        self.views.push(View::Explain(Box::new(ExplainView {
            key,
            entry,
            files,
            agent,
            status,
            pos: ListPos::default(),
            pane: Pane::Outline,
            target: 0,
            scroll: 0,
            height: 0,
            rows: 0,
            question: None,
            marked: BTreeSet::new(),
            reload: None,
        })));
        self.ground_explanations(key);
        effects
    }

    /// Asks the agent about a diff, unless it is already working on it.
    fn ask(&mut self, key: u64, entry: &Entry, files: &[FileDiff], fresh: bool) -> Vec<Effect> {
        if !self.explain.asking.insert(key) {
            return Vec::new();
        }
        let entry = Box::new(self.rooted(entry));
        let mut effects = vec![Effect::Explain {
            key,
            entry: entry.clone(),
            files: files.to_vec(),
            fresh,
            model: self
                .guardrails
                .model
                .as_ref()
                .map(|(m, _)| std::sync::Arc::clone(m)),
        }];
        // Shown while the agent works; the check is instant and offline,
        // and needs a model.
        effects.extend(self.request_change_check(key, &entry, files, fresh));
        effects
    }

    /// An agent answered about the diff `key`.
    pub(super) fn on_explained(&mut self, key: u64, result: Result<Answer, String>) {
        self.explain.asking.remove(&key);
        let result = result.map(|mut answer| {
            for q in self.explain.unshown.remove(&key).unwrap_or_default() {
                add_question(&mut answer.explanation, &q);
            }
            answer
        });
        if let Ok(answer) = &result {
            self.explain.answers.insert(
                key,
                (
                    answer.explanation.clone(),
                    answer.cached,
                    answer.agent.clone(),
                ),
            );
        }
        let status = match &result {
            Ok(a) => Status::Ready(Box::new(a.explanation.clone()), a.cached),
            Err(why) => Status::Failed(why.clone()),
        };
        let mut shown = false;
        let open = self.views.iter_mut().filter_map(|v| match v {
            View::Explain(x) if x.key == key => Some(x.as_mut()),
            _ => None,
        });
        let by = result.as_ref().ok().and_then(|a| a.agent.clone());
        for view in open.chain(self.explain.parked.as_deref_mut().filter(|v| v.key == key)) {
            view.status = status.clone();
            // Credited to the agent that gave it, which may no longer be
            // the one in use.
            if let Some(by) = &by {
                view.agent.clone_from(by);
            }
            view.pos = ListPos::default();
            view.target = 0;
            view.scroll = 0;
            shown = true;
        }
        // The answer is grounded in the current model's check of the
        // diff, not in whatever held when it was asked for.
        self.ground_explanations(key);
        // One for a diff since explained again is superseded: kept, unsaid.
        if !shown && !self.explain.moved.contains_key(&key) {
            self.notice = Some(match result {
                Ok(_) => "An explanation is ready: open the change and press x".to_owned(),
                Err(why) => format!("Couldn't explain a change: {why}"),
            });
        }
    }

    /// Keys of the explain view. `esc` and `?` are handled before this.
    pub(super) fn on_explain_key(&mut self, key: &KeyEvent) -> Vec<Effect> {
        let Some(View::Explain(v)) = self.views.last_mut() else {
            return Vec::new();
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let half = isize::try_from(half_page(v.height)).unwrap_or(1);
        let bottom = max_scroll(v.rows, v.height);
        let scroll = |v: &mut ExplainView, delta: isize| {
            v.scroll = v.scroll.saturating_add_signed(delta).min(bottom);
        };
        match (key.code, v.pane) {
            (KeyCode::Char('a'), _) => return self.start_question(),
            (KeyCode::Char('r'), _) => return self.explain_again(),
            (KeyCode::Char('c'), _) => return self.open_last_fix(),
            (KeyCode::Char(' '), _) => self.toggle_mark(),
            (KeyCode::Tab | KeyCode::BackTab, _) => {
                v.pane = match v.pane {
                    Pane::Outline => Pane::Detail,
                    Pane::Detail => Pane::Outline,
                };
            }
            (KeyCode::Char('h') | KeyCode::Left, _) => v.pane = Pane::Outline,
            (KeyCode::Char('l') | KeyCode::Right, _) => v.pane = Pane::Detail,
            (KeyCode::Char('J'), _) => scroll(v, 1),
            (KeyCode::Char('K'), _) => scroll(v, -1),
            (KeyCode::Char('d'), _) if ctrl => scroll(v, half),
            (KeyCode::Char('u'), _) if ctrl => scroll(v, -half),
            (KeyCode::PageDown, _) => scroll(v, half * 2),
            (KeyCode::PageUp, _) => scroll(v, -half * 2),
            (KeyCode::Enter | KeyCode::Char('o'), _) => {
                let stop = v.stop();
                let place = stop.and_then(|s| s.pointer).cloned().or_else(|| {
                    let i = stop?.guard?;
                    let mark = guard_marks(v.explanation()?).into_iter().nth(i)?;
                    let path = mark.path?;
                    let hunk = mark
                        .hunk
                        .or_else(|| crate::explain::hunk_at(&v.files, &path, mark.line?, false));
                    Some(Ref {
                        path,
                        hunk,
                        label: String::new(),
                    })
                });
                if let Some(r) = place {
                    self.jump(&r);
                }
            }
            (KeyCode::Char('j') | KeyCode::Down, Pane::Detail) => v.select(1),
            (KeyCode::Char('k') | KeyCode::Up, Pane::Detail) => v.select(-1),
            (KeyCode::Char('g') | KeyCode::Home, Pane::Detail) => v.target = 0,
            (KeyCode::Char('G') | KeyCode::End, Pane::Detail) => v.select(isize::MAX),
            (_, Pane::Outline) => {
                let before = v.pos.selected;
                if v.pos.navigate(key, v.items().len()) && v.pos.selected != before {
                    v.target = 0;
                    v.scroll = 0;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// `r`: explains the change again as it is now. Its diff is loaded
    /// afresh first, since a fix may have changed it (see [`App::on_reloaded`]);
    /// for a branch, after a fresh branch list says where its tip is now.
    fn explain_again(&mut self) -> Vec<Effect> {
        let Some(View::Explain(v)) = self.views.last_mut() else {
            return Vec::new();
        };
        if v.reload.is_some() {
            return Vec::new();
        }
        let entry = v.entry.clone();
        let branch = entry.branch().is_some();
        let previous = std::mem::replace(&mut v.status, Status::Asking(self.now));
        self.explain.reloads += 1;
        let id = self.explain.reloads;
        v.reload = Some(Reload {
            id,
            previous,
            awaiting_branches: branch,
            answered: Vec::new(),
        });
        if branch {
            // Started, or already loading and queued to load again, so the
            // list that answers was read after this key.
            return self.request_branches();
        }
        let entry = self.current_entry(&entry);
        vec![Effect::ReloadDiff {
            reload: id,
            entry: Box::new(entry),
        }]
    }

    /// A fresh branch list came: explain views waiting for it (`r` on a
    /// branch) load their branch's diff at its tip now, or as they had it
    /// if the branch is gone or the list couldn't be read.
    pub(super) fn reload_branch_explanations(&mut self) -> Vec<Effect> {
        let list = &self.branches.list.branches;
        let open = self.views.iter_mut().filter_map(|v| match v {
            View::Explain(x) => Some(x.as_mut()),
            _ => None,
        });
        open.chain(self.explain.parked.as_deref_mut())
            .filter_map(|v| {
                let reload = v.reload.as_mut().filter(|r| r.awaiting_branches)?;
                reload.awaiting_branches = false;
                let name = v.entry.branch()?;
                let entry = list
                    .iter()
                    .find(|b| b.name == name)
                    .and_then(|b| b.changes.clone())
                    .unwrap_or_else(|| v.entry.clone());
                Some(Effect::ReloadDiff {
                    reload: reload.id,
                    entry: Box::new(entry),
                })
            })
            .collect()
    }

    /// `entry` as vert last saw it: uncommitted work as it is now. A
    /// commit or pull request stays as it is; loading its diff again
    /// fetches what it holds now.
    fn current_entry(&self, entry: &Entry) -> Entry {
        entry
            .is_own_worktree()
            .then(|| self.feed.worktree.clone())
            .flatten()
            .unwrap_or_else(|| entry.clone())
    }

    /// The diff of `entry` for reload `reload` came: the explain view that
    /// asked for it (`r`) explains it, under the key of the diff as it is
    /// now. The answered questions stay with it when it is unchanged; when a
    /// fix changed it, they stay with the old diff, as they are about that
    /// code, while one still being answered joins the new explanation (see
    /// [`App::on_answered`]). When the change is empty now or can't be read,
    /// the view keeps what it showed and says why.
    pub(super) fn on_reloaded(
        &mut self,
        reload: u64,
        entry: &Entry,
        result: &Result<Vec<FileDiff>, String>,
    ) -> Vec<Effect> {
        let open = self.views.iter_mut().filter_map(|v| match v {
            View::Explain(x) => Some(x.as_mut()),
            _ => None,
        });
        let Some((
            v,
            Reload {
                previous, answered, ..
            },
        )) = open
            .chain(self.explain.parked.as_deref_mut())
            .find_map(|v| v.reload.take_if(|r| r.id == reload).map(|r| (v, r)))
        else {
            return Vec::new();
        };
        let files = match result {
            Ok(files) if !files.is_empty() => files.clone(),
            _ => {
                // Unless the explanation the view was waiting for came
                // meanwhile.
                if matches!(v.status, Status::Asking(_)) {
                    v.status = previous;
                }
                // With what was answered meanwhile.
                if let Status::Ready(e, _) = &mut v.status {
                    for q in &answered {
                        add_question(e, q);
                    }
                }
                // A failed load says so itself.
                if result.is_ok() {
                    // `c` only has something to open after a fix that
                    // changed something.
                    let fixed = self.fix.last.as_ref().is_some_and(Finished::changed);
                    self.notice = Some(if fixed {
                        "Nothing to explain again: the change is empty now (c shows the last fix)"
                            .to_owned()
                    } else {
                        "Nothing to explain again: the change is empty now".to_owned()
                    });
                }
                return Vec::new();
            }
        };
        // The questions join the new explanation even when the cache that
        // would hand them over can't be written.
        let old = v.key;
        let questions = self
            .explain
            .answers
            .remove(&old)
            .map(|(e, ..)| e.questions)
            .or(match previous {
                Status::Ready(e, _) => Some(e.questions),
                Status::Asking(_) | Status::Failed(_) => None,
            })
            .unwrap_or_default();
        let key = diff_key(entry, &files);
        v.key = key;
        v.entry = entry.clone();
        v.files.clone_from(&files);
        // Waiting for the answer about the diff it now holds, even if the
        // old one came meanwhile.
        v.status = Status::Asking(self.now);
        v.pos = ListPos::default();
        v.target = 0;
        v.scroll = 0;
        self.explain
            .unshown
            .entry(old)
            .or_default()
            .extend(questions);
        if key != old {
            self.explain.moved_to(old, key);
            // Answered while it loaded: asked of the code the view was
            // moving to, they join its explanation.
            self.explain
                .unshown
                .entry(key)
                .or_default()
                .extend(answered);
        }
        self.ask(key, entry, &files, true)
    }

    /// `space` on *Concerns* or *Guardrails*: marks the concern or guardrail
    /// under the cursor to fix, or unmarks it.
    fn toggle_mark(&mut self) {
        let Some(View::Explain(v)) = self.views.last_mut() else {
            return;
        };
        let stop = v.stop();
        let concern = match (stop.and_then(|s| s.concern), stop.and_then(|s| s.guard)) {
            (Some(i), _) => v
                .explanation()
                .and_then(|e| e.concerns.get(i))
                .map(concern_key)
                .unwrap_or_default(),
            (None, Some(i)) => v
                .explanation()
                .and_then(|e| guard_marks(e).into_iter().nth(i))
                .map(|m| m.key)
                .unwrap_or_default(),
            (None, None) => {
                if v.explanation().is_some() {
                    self.notice =
                        Some("Marking is for concerns and guardrails: select one first".to_owned());
                }
                return;
            }
        };
        if matches!(
            self.explain.concern_fix(v.key, &concern),
            Some(ConcernFix::Fixing { .. })
        ) {
            self.notice = Some("The agent is already fixing that concern".to_owned());
        } else if !v.marked.remove(&concern) {
            v.marked.insert(concern);
        }
    }

    /// `a`: starts writing a follow-up question, once the explanation is
    /// in and no other question about it is being answered.
    fn start_question(&mut self) -> Vec<Effect> {
        let Some(View::Explain(v)) = self.views.last_mut() else {
            return Vec::new();
        };
        if v.explanation().is_none() {
            self.notice = Some("Wait for the explanation before asking about it".to_owned());
        } else if self.explain.questioning.contains_key(&v.key) {
            self.notice = Some(format!("{} is still answering your last question", v.agent));
        } else {
            v.question = Some(String::new());
        }
        Vec::new()
    }

    /// Keys while a question is being written: text edits it, `⏎` sends
    /// it, `esc` drops it.
    pub(super) fn on_question_key(&mut self, key: &KeyEvent) -> Vec<Effect> {
        let Some(View::Explain(v)) = self.views.last_mut() else {
            return Vec::new();
        };
        let Some(text) = v.question.as_mut() else {
            return Vec::new();
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => v.question = None,
            KeyCode::Enter => return self.send_question(),
            KeyCode::Backspace => {
                text.pop();
            }
            KeyCode::Char('u') if ctrl => text.clear(),
            KeyCode::Char('w') if ctrl => super::delete_word(text, char::is_whitespace),
            KeyCode::Char(c) if !ctrl => text.push(c),
            _ => {}
        }
        Vec::new()
    }

    /// Sends the question being written, unless it is empty.
    fn send_question(&mut self) -> Vec<Effect> {
        let now = self.now;
        let Some(View::Explain(v)) = self.views.last_mut() else {
            return Vec::new();
        };
        let question = v.question.as_deref().map(str::trim).unwrap_or_default();
        if question.is_empty() {
            self.notice = Some("Write a question first".to_owned());
            return Vec::new();
        }
        let Some(explanation) = v.explanation() else {
            return Vec::new();
        };
        let question = question.to_owned();
        let mut ask = Ask {
            key: v.key,
            entry: v.entry.clone(),
            files: v.files.clone(),
            explanation: Some(explanation.clone()),
            earlier: explanation.questions.clone(),
            about: None,
            question: question.clone(),
        };
        v.question = None;
        self.explain.questioning.insert(v.key, now);
        ask.entry = self.rooted(&ask.entry);
        vec![Effect::Ask(Box::new(ask))]
    }

    /// The agent answered a question about the diff `key`: the answer joins
    /// the explanation wherever it is kept, and is selected when its view
    /// is on top.
    pub(super) fn on_answered(&mut self, key: u64, result: Result<Question, String>) {
        self.explain.questioning.remove(&key);
        // Asked from the diff: its answer panel shows it, on screen or not.
        let panel = self.on_panel_answer(key, &result);
        // Asked before its explanation was asked again about the change as
        // it is now: the answer joins the view there.
        let moved = self.explain.moved.get(&key).copied();
        let key = match moved {
            Some(new) if self.explain_views(key).next().is_none() => new,
            _ => key,
        };
        let answered = match result {
            Ok(q) => q,
            Err(why) => {
                // The agent's own error output: untrusted, like all it prints.
                if panel != Some(true) {
                    self.notice = Some(format!("Couldn't answer: {}", sanitize(&why)));
                }
                return;
            }
        };
        // Unless its explanation on screen shows it (below).
        let explained_on_top = matches!(self.views.last(), Some(View::Explain(v)) if v.key == key);
        if panel == Some(false) && !explained_on_top {
            self.notice =
                Some("An answer is ready: open the change and press A to read it".to_owned());
        }
        for view in self.explain_views(key) {
            if let Some(reload) = view.reload.as_mut() {
                reload.answered.push(answered.clone());
            }
        }
        let mut kept = false;
        if let Some((e, ..)) = self.explain.answers.get_mut(&key) {
            add_question(e, &answered);
            kept = true;
        }
        let on_top = matches!(self.views.last(), Some(View::Explain(v)) if v.key == key);
        let mut shown = false;
        for view in self.explain_views(key) {
            if let Status::Ready(e, _) = &mut view.status {
                add_question(e, &answered);
                shown = true;
            }
        }
        if !shown && !kept {
            // Being explained again: the answer joins the new explanation.
            self.explain.unshown.entry(key).or_default().push(answered);
            return;
        }
        if on_top && let Some(View::Explain(v)) = self.views.last_mut() {
            let items = v.items();
            if let Some(i) = items.iter().rposition(|it| matches!(it, Item::Question(_))) {
                v.pos.selected = i;
                v.pane = Pane::Outline;
                v.target = 0;
                v.scroll = 0;
            }
        } else if panel.is_none() {
            self.notice = Some("An answer is ready: open the change and press x".to_owned());
        }
    }

    /// The explain views of the diff `key`, open or parked.
    pub(super) fn explain_views(&mut self, key: u64) -> impl Iterator<Item = &mut ExplainView> {
        let open = self.views.iter_mut().filter_map(move |v| match v {
            View::Explain(x) if x.key == key => Some(x.as_mut()),
            _ => None,
        });
        open.chain(
            self.explain
                .parked
                .as_deref_mut()
                .filter(move |v| v.key == key),
        )
    }

    /// Leaves the explain view on top, keeping it to come back to.
    pub(super) fn close_explain(&mut self) {
        if let Some(View::Explain(v)) = self.views.pop() {
            self.explain.parked = Some(v);
        }
    }

    /// Leaves the explain view and shows the code `r` points at in the diff.
    fn jump(&mut self, r: &Ref) {
        self.close_explain();
        self.show_in_diff(r);
    }

    /// Shows the code `r` points at in the diff on top.
    pub(super) fn show_in_diff(&mut self, r: &Ref) {
        let max = self.max_highlight;
        let Some(View::Detail(d)) = self.views.last_mut() else {
            return;
        };
        let Some(index) = d.files.iter().position(|f| f.stat.path == r.path) else {
            self.notice = Some(format!("{} is no longer part of this change", r.path));
            return;
        };
        if d.pos.selected != index {
            d.selection = None;
        }
        d.pos.selected = index;
        d.rendered = build_diff(&d.files[index], max);
        d.hscroll = 0;
        d.focus = Focus::Diff;
        let start = r
            .hunk
            .and_then(|h| d.rendered.hunk_starts.get(h))
            .copied()
            .unwrap_or(0);
        d.reveal();
        d.scroll = start.min(max_scroll(d.rendered.len(), d.height));
        // Through the pane, so an open selection follows the cursor.
        d.pane().move_to(start);
    }
}

/// An explainer that asks pi, for tests.
#[cfg(test)]
pub(crate) fn pi_for_tests() -> Explainer {
    Explainer {
        agent: crate::explain::agent::Agent::Pi,
        model: None,
        timeout: std::time::Duration::from_secs(1),
        max_diff_bytes: 1,
        cache: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explain::{Change, Diagram, Edge, Node, Note, Step};

    fn r(path: &str, hunk: Option<usize>) -> Ref {
        Ref {
            path: path.to_owned(),
            hunk,
            label: String::new(),
        }
    }

    pub(crate) fn explanation() -> Explanation {
        let node = |label: &str, refs| Node {
            label: label.to_owned(),
            change: Change::Added,
            refs,
        };
        Explanation {
            intent: "Do the thing".to_owned(),
            steps: vec![
                Step {
                    title: "First".to_owned(),
                    detail: "Why".to_owned(),
                    refs: vec![r("src/a.rs", Some(1)), r("docs/x.md", None)],
                },
                Step {
                    title: "Second".to_owned(),
                    detail: String::new(),
                    refs: Vec::new(),
                },
            ],
            diagram: Some(Diagram {
                kind: "flow".to_owned(),
                title: String::new(),
                nodes: vec![
                    node("a", vec![r("src/a.rs", Some(0))]),
                    node("b", Vec::new()),
                    node("c", vec![r("docs/x.md", Some(1)), r("src/a.rs", None)]),
                ],
                edges: vec![
                    Edge {
                        from: 0,
                        to: 2,
                        label: String::new(),
                        change: Change::Same,
                    },
                    Edge {
                        from: 2,
                        to: 0,
                        label: String::new(),
                        change: Change::Same,
                    },
                ],
            }),
            concerns: vec![Note {
                text: "Check".to_owned(),
                refs: vec![r("gone.rs", None)],
            }],
            unexplained: vec![r("docs/x.md", Some(0))],
            dropped: 0,
            questions: Vec::new(),
            ..Explanation::default()
        }
    }

    #[test]
    fn outline_and_targets() {
        let e = explanation();
        assert_eq!(
            items(&e),
            [
                Item::Overview,
                Item::Guardrails,
                Item::Step(0),
                Item::Step(1),
                Item::Concerns,
                Item::Unexplained
            ]
        );
        let paths = |item| {
            targets(&e, item)
                .iter()
                .map(|r| (r.path.clone(), r.hunk))
                .collect::<Vec<_>>()
        };
        // Rows a, c, a↺, then b: the repeat and b (no code) offer nothing.
        assert_eq!(
            paths(Item::Overview),
            [
                ("src/a.rs".to_owned(), Some(0)),
                ("docs/x.md".to_owned(), Some(1))
            ]
        );
        assert_eq!(paths(Item::Step(0)).len(), 2);
        assert_eq!(paths(Item::Step(1)), []);
        assert_eq!(paths(Item::Step(9)), []);
        assert_eq!(paths(Item::Concerns), [("gone.rs".to_owned(), None)]);
        assert_eq!(
            paths(Item::Unexplained),
            [("docs/x.md".to_owned(), Some(0))]
        );

        let bare = Explanation {
            diagram: None,
            concerns: Vec::new(),
            unexplained: Vec::new(),
            ..e
        };
        // The guardrails stay, to say why there are none.
        assert_eq!(
            items(&bare),
            [
                Item::Overview,
                Item::Guardrails,
                Item::Step(0),
                Item::Step(1)
            ]
        );
        assert_eq!(targets(&bare, Item::Overview), [] as [&Ref; 0]);
    }
    use crossterm::event::{KeyEventKind, KeyEventState};

    use crate::app::Msg;
    use crate::git::diff::{DiffLine, Hunk, LineKind};
    use crate::git::{FileStat, FileStatus, RepoInfo, Target};

    fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
        app.update(Msg::Key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }))
    }

    fn ctrl(app: &mut App, c: char) {
        app.update(Msg::Key(KeyEvent::new(
            KeyCode::Char(c),
            KeyModifiers::CONTROL,
        )));
    }

    /// A file with two one-line hunks.
    fn file(path: &str) -> FileDiff {
        let hunk = |n: u32| Hunk {
            header: format!("@@ -{n} +{n} @@"),
            lines: vec![DiffLine {
                kind: LineKind::Added,
                old_no: None,
                new_no: Some(n),
                content: "x".to_owned(),
            }],
        };
        FileDiff {
            stat: FileStat {
                path: path.to_owned(),
                old_path: None,
                status: FileStatus::Modified,
                added: 2,
                removed: 0,
                binary: false,
            },
            hunks: vec![hunk(1), hunk(40)],
        }
    }

    fn change(id: &str) -> Entry {
        let mut e = Entry::blank(Target::Commit(git2::Oid::ZERO_SHA1));
        e.id = id.to_owned();
        e
    }

    /// An app showing the diff of `c1`: `src/a.rs` and `docs/x.md`.
    fn app() -> App {
        let (mut app, _) = App::new(
            RepoInfo {
                name: "r".to_owned(),
                branch: None,
            },
            1,
            1000,
            100,
            false,
        );
        app.update(Msg::Diff {
            entry: Box::new(change("c1")),
            result: Ok(vec![file("src/a.rs"), file("docs/x.md")]),
            refresh: false,
            file: None,
        });
        app
    }

    fn view(app: &App) -> &ExplainView {
        match app.views.last() {
            Some(View::Explain(v)) => v,
            _ => panic!("not explaining"),
        }
    }

    fn view_mut(app: &mut App) -> &mut ExplainView {
        match app.views.last_mut() {
            Some(View::Explain(v)) => v,
            _ => panic!("not explaining"),
        }
    }

    fn detail(app: &App) -> &crate::app::DetailView {
        match app.views.last() {
            Some(View::Detail(d)) => d,
            _ => panic!("not in the diff"),
        }
    }

    fn answer(cached: bool) -> Answer {
        Answer {
            explanation: explanation(),
            cached,
            agent: None,
        }
    }

    /// Presses `r`, checks it reloads the change's diff, and hands that diff
    /// back unchanged: what follows.
    fn explain_again(a: &mut App) -> Vec<Effect> {
        let effects = press(a, KeyCode::Char('r'));
        let [Effect::ReloadDiff { reload, entry }] = effects.as_slice() else {
            panic!("expected the diff to reload, got {effects:?}");
        };
        let files = view(a).files.clone();
        a.update(Msg::Reloaded {
            reload: *reload,
            entry: entry.clone(),
            result: Ok(files),
        })
    }

    /// The key of the only explain request in `effects`.
    fn asked(effects: &[Effect], fresh_wanted: bool) -> u64 {
        match effects {
            [Effect::Explain { key, fresh, .. }] if *fresh == fresh_wanted => *key,
            other => panic!("expected one explain request, got {other:?}"),
        }
    }

    #[test]
    fn explaining_needs_an_agent_and_a_change() {
        let mut a = app();
        assert_eq!(press(&mut a, KeyCode::Char('x')), []);
        assert!(a.notice.as_deref().is_some_and(|n| n.contains("no agent")));
        a.set_explainer(&Err("network access is off".to_owned()));
        press(&mut a, KeyCode::Char('x'));
        assert_eq!(
            a.notice.as_deref(),
            Some("Can't explain: network access is off")
        );
        assert_eq!(a.views.len(), 1, "still on the diff");

        a.set_explainer(&Ok(pi_for_tests()));
        a.update(Msg::Diff {
            entry: Box::new(change("empty")),
            result: Ok(Vec::new()),
            refresh: false,
            file: None,
        });
        press(&mut a, KeyCode::Char('x'));
        assert!(a.notice.as_deref().is_some_and(|n| n.contains("Nothing")));
        // Only a diff can be explained.
        a.views.clear();
        assert_eq!(press(&mut a, KeyCode::Char('x')), []);
    }

    #[test]
    fn vert_checks_the_change_against_a_model_while_the_agent_works() {
        let modelled = || {
            Box::new(crate::arch::Analysis {
                model: crate::arch::model::ArchModel::default(),
                source: crate::arch::Source::Committed,
                report: crate::arch::check::CheckReport::default(),
                files: Vec::new(),
            })
        };
        // The model came first: both go out together, with it, even when
        // the file has stopped parsing since.
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        a.update(Msg::ArchLoaded(Ok(modelled())));
        a.update(Msg::ModelLoaded(Err("bad toml".to_owned())));
        let effects = press(&mut a, KeyCode::Char('x'));
        assert!(
            matches!(
                effects.as_slice(),
                [
                    Effect::Explain { model: Some(_), .. },
                    Effect::CheckChange { .. }
                ]
            ),
            "{effects:?}"
        );
        // The model came after `x`: the open explanation is checked then.
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        let effects = a.update(Msg::ArchLoaded(Ok(modelled())));
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckChange { key: k, .. } if *k == key)),
            "{effects:?}"
        );
        // Once only.
        let effects = a.update(Msg::ArchLoaded(Ok(modelled())));
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, Effect::CheckChange { .. }))
        );
    }

    /// The model `ignore`ing those paths, as the model read last.
    fn model_loaded(a: &mut App, ignore: &[&str]) -> Vec<Effect> {
        let model = crate::arch::model::ArchModel {
            ignore_paths: ignore.iter().map(|p| (*p).to_owned()).collect(),
            ..crate::arch::model::ArchModel::default()
        };
        a.request_model();
        a.update(Msg::ModelLoaded(Ok(Some((
            Box::new(model),
            crate::arch::Source::Committed,
        )))))
    }

    /// The check of `key` against the current model came, with `edges`
    /// new dependencies.
    fn checked(a: &mut App, key: u64, edges: usize) {
        let edge = crate::arch::check::EdgeFact {
            from: "a".to_owned(),
            to: "b".to_owned(),
            count: 1,
            samples: Vec::new(),
            first: None,
        };
        a.update(Msg::ChangeChecked {
            key,
            generation: a.guardrails.generation,
            guard: Some(Box::new(crate::arch::guard::Guard {
                new_edges: vec![edge; edges],
                ..crate::arch::guard::Guard::default()
            })),
        });
    }

    fn shown_edges(a: &App) -> Option<usize> {
        view(a)
            .explanation()
            .and_then(|e| e.guard.as_ref())
            .map(|g| g.new_edges.len())
    }

    #[test]
    fn an_answer_from_before_the_model_is_checked_when_it_comes() {
        let (mut a, key) = explained();
        assert_eq!(shown_edges(&a), None);
        press(&mut a, KeyCode::Esc);
        // Parked, it is checked as soon as the model comes; opening it
        // again asks nothing more.
        let effects = model_loaded(&mut a, &[]);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckChange { key: k, .. } if *k == key)),
            "{effects:?}"
        );
        assert_eq!(press(&mut a, KeyCode::Char('x')), []);
        checked(&mut a, key, 0);
        assert_eq!(shown_edges(&a), Some(0));
        // A description that lands has the model read again; a new model
        // has the open explanation checked against it.
        let effects = a.update(Msg::ArchBootstrapped(Ok(Box::new(crate::arch::Analysis {
            model: crate::arch::model::ArchModel::default(),
            source: crate::arch::Source::Cached,
            report: crate::arch::check::CheckReport::default(),
            files: Vec::new(),
        }))));
        assert!(effects.contains(&Effect::LoadModel), "{effects:?}");
        let effects = model_loaded(&mut a, &["gen/**"]);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckChange { key: k, .. } if *k == key)),
            "{effects:?}"
        );
        assert_eq!(shown_edges(&a), None, "the old model's check is gone");
        checked(&mut a, key, 1);
        assert_eq!(shown_edges(&a), Some(1));
    }

    #[test]
    fn a_kept_answer_is_checked_again_after_the_model_changes() {
        let (mut a, key) = explained();
        model_loaded(&mut a, &[]);
        checked(&mut a, key, 1);
        // Left, and forgotten as a view: only the kept answer remains.
        press(&mut a, KeyCode::Esc);
        a.explain.parked = None;
        model_loaded(&mut a, &["gen/**"]);
        let effects = press(&mut a, KeyCode::Char('x'));
        assert!(
            matches!(effects.as_slice(), [Effect::CheckChange { key: k, .. }] if *k == key),
            "{effects:?}"
        );
        assert_eq!(shown_edges(&a), None, "no rule of the old model is shown");
    }

    #[test]
    fn a_diff_s_check_leaves_its_row_s_badge_to_the_badge_pass() {
        let (mut a, key) = explained();
        model_loaded(&mut a, &[]);
        let id = view(&a).entry.id.clone();
        let fresh = crate::arch::guard::Badge {
            violations: 1,
            drift: 0,
            api: 0,
            unread: 0,
        };
        a.guardrails.badges.insert(id.clone(), fresh);
        // The diff may be older than what the row points at now.
        checked(&mut a, key, 0);
        assert_eq!(a.guardrails.badges[&id], fresh);
    }

    #[test]
    fn an_answer_arriving_after_the_check_shows_it() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        // The model and the check come while the agent works.
        model_loaded(&mut a, &[]);
        checked(&mut a, key, 2);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        assert_eq!(shown_edges(&a), Some(2));
    }

    #[test]
    fn an_explanation_under_its_diff_is_checked_when_the_model_comes() {
        let (mut a, key) = explained();
        // Another view is on top of the explanation.
        a.views.swap(0, 1);
        assert!(matches!(a.views.last(), Some(View::Detail(_))));
        let effects = model_loaded(&mut a, &[]);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CheckChange { key: k, .. } if *k == key)),
            "{effects:?}"
        );
    }

    #[test]
    fn asks_once_shows_the_answer_and_jumps_to_code() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        assert_eq!(view(&a).status, Status::Asking(100));
        assert_eq!(view(&a).agent, "pi");
        assert!(view(&a).items().is_empty(), "nothing to list yet");
        assert_eq!(view(&a).targets(), [] as [&Ref; 0]);

        // Leaving and coming back while it works asks nothing new.
        press(&mut a, KeyCode::Esc);
        assert!(matches!(a.views.last(), Some(View::Detail(_))));
        assert_eq!(press(&mut a, KeyCode::Char('x')), []);
        assert_eq!(view(&a).key, key);

        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        assert!(matches!(view(&a).status, Status::Ready(_, false)));
        assert_eq!(view(&a).item(), Some(Item::Overview));
        assert_eq!(view(&a).targets().len(), 2, "diagram nodes with code");

        // Step 1 points at src/a.rs hunk 2, then the whole of docs/x.md.
        press(&mut a, KeyCode::Char('j'));
        assert_eq!(view(&a).item(), Some(Item::Guardrails));
        press(&mut a, KeyCode::Char('j'));
        assert_eq!(view(&a).item(), Some(Item::Step(0)));
        press(&mut a, KeyCode::Tab);
        assert_eq!(view(&a).pane, Pane::Detail);
        press(&mut a, KeyCode::Char('j'));
        press(&mut a, KeyCode::Char('j'));
        assert_eq!(view(&a).target, 1, "stops at the last pointer");
        press(&mut a, KeyCode::Char('g'));
        assert_eq!(view(&a).target, 0);
        press(&mut a, KeyCode::Enter);
        let d = detail(&a);
        assert_eq!(d.pos.selected, 0);
        assert_eq!(d.focus, Focus::Diff);
        assert_eq!(d.scroll, d.rendered.hunk_starts[1], "at the second hunk");

        // Back in the explanation, where it was left.
        assert_eq!(press(&mut a, KeyCode::Char('x')), []);
        assert_eq!(view(&a).item(), Some(Item::Step(0)));
        press(&mut a, KeyCode::Char('G'));
        press(&mut a, KeyCode::Char('o'));
        let d = detail(&a);
        assert_eq!(
            (d.pos.selected, d.scroll),
            (1, 0),
            "a whole file opens at the top"
        );
    }

    #[test]
    fn an_answer_stays_credited_to_the_agent_that_gave_it() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        press(&mut a, KeyCode::Esc);
        // Another agent is picked while pi is still explaining.
        a.explain.agent = Some(Ok("claude · opus".to_owned()));
        a.update(Msg::Explained {
            key,
            result: Ok(Answer {
                agent: Some("pi".to_owned()),
                ..answer(false)
            }),
        });
        press(&mut a, KeyCode::Char('x'));
        assert_eq!(view(&a).agent, "pi", "the view that waited for it");
        press(&mut a, KeyCode::Esc);
        // Opened afresh from what is kept in memory: still pi's.
        a.explain.parked = None;
        press(&mut a, KeyCode::Char('x'));
        assert_eq!(view(&a).agent, "pi");
        // Switching agents drops a view left with `esc`, so `x` asks anew.
        press(&mut a, KeyCode::Esc);
        assert!(a.explain.parked.is_some());
        a.explain.forget_answers();
        assert!(a.explain.parked.is_none());
        // An answer that doesn't say keeps the name the view has.
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        assert_eq!(view(&a).agent, "claude · opus");
    }

    #[test]
    fn answers_are_reused_and_can_be_asked_again() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        press(&mut a, KeyCode::Esc);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(true)),
        });
        assert_eq!(a.notice, None, "the parked view took the answer");
        a.explain.parked = None;
        assert_eq!(press(&mut a, KeyCode::Char('x')), [], "kept in memory");
        assert!(matches!(view(&a).status, Status::Ready(_, true)));

        let again = asked(&explain_again(&mut a), true);
        assert_eq!(again, key);
        assert_eq!(view(&a).status, Status::Asking(100));
        assert!(view(&a).reload.is_none());
        // Asked again while the agent works: the diff reloads, but the
        // agent isn't asked twice.
        assert_eq!(explain_again(&mut a), [], "already asking");
        a.update(Msg::Explained {
            key,
            result: Err("pi failed".to_owned()),
        });
        assert_eq!(view(&a).status, Status::Failed("pi failed".to_owned()));
        assert!(view(&a).explanation().is_none());

        // Answers for changes no longer on screen become notices.
        a.views.clear();
        a.explain.parked = None;
        a.update(Msg::Explained {
            key: 1,
            result: Ok(answer(false)),
        });
        assert!(a.notice.as_deref().is_some_and(|n| n.contains("ready")));
        a.update(Msg::Explained {
            key: 2,
            result: Err("boom".to_owned()),
        });
        assert_eq!(a.notice.as_deref(), Some("Couldn't explain a change: boom"));
    }

    #[test]
    fn keys_move_scroll_and_switch_panes() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        {
            let v = view_mut(&mut a);
            v.rows = 50;
            v.height = 10;
        }
        press(&mut a, KeyCode::Char('J'));
        assert_eq!(view(&a).scroll, 1);
        press(&mut a, KeyCode::Char('K'));
        ctrl(&mut a, 'd');
        assert_eq!(view(&a).scroll, 5);
        ctrl(&mut a, 'u');
        press(&mut a, KeyCode::PageDown);
        assert_eq!(view(&a).scroll, 10);
        press(&mut a, KeyCode::PageDown);
        press(&mut a, KeyCode::PageDown);
        press(&mut a, KeyCode::PageDown);
        assert_eq!(view(&a).scroll, 40, "stops at the end");
        press(&mut a, KeyCode::PageUp);
        assert_eq!(view(&a).scroll, 30);

        press(&mut a, KeyCode::Char('l'));
        assert_eq!(view(&a).pane, Pane::Detail);
        press(&mut a, KeyCode::Char('h'));
        assert_eq!(view(&a).pane, Pane::Outline);
        press(&mut a, KeyCode::BackTab);
        assert_eq!(view(&a).pane, Pane::Detail);
        press(&mut a, KeyCode::Right);
        press(&mut a, KeyCode::Left);
        // Moving in the outline resets the pointer and the scroll.
        press(&mut a, KeyCode::Char('G'));
        assert_eq!(view(&a).item(), Some(Item::Unexplained));
        assert_eq!((view(&a).target, view(&a).scroll), (0, 0));
        press(&mut a, KeyCode::Char('G'));
        press(&mut a, KeyCode::Char('?'));
        assert!(a.help, "help works here too");
        press(&mut a, KeyCode::Char('z'));
        press(&mut a, KeyCode::Char('z'));
        assert_eq!(
            view(&a).item(),
            Some(Item::Unexplained),
            "unbound keys do nothing"
        );

        // An item without code has nothing to select or open.
        press(&mut a, KeyCode::Char('g'));
        press(&mut a, KeyCode::Char('j'));
        press(&mut a, KeyCode::Char('j'));
        press(&mut a, KeyCode::Char('j'));
        assert_eq!(view(&a).item(), Some(Item::Step(1)));
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('j'));
        assert_eq!(view(&a).target, 0);
        press(&mut a, KeyCode::Char('z'));
        press(&mut a, KeyCode::Enter);
        assert!(matches!(a.views.last(), Some(View::Explain(_))));

        // A pointer to a file the diff no longer has says so.
        press(&mut a, KeyCode::Tab);
        press(&mut a, KeyCode::Char('j'));
        assert_eq!(view(&a).item(), Some(Item::Concerns));
        press(&mut a, KeyCode::Enter);
        assert!(matches!(a.views.last(), Some(View::Detail(_))));
        assert_eq!(
            a.notice.as_deref(),
            Some("gone.rs is no longer part of this change")
        );
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    fn reply(refs: Vec<Ref>) -> Question {
        Question {
            question: "Why retry?".to_owned(),
            answer: "GitHub flakes.".to_owned(),
            refs,
            about: None,
        }
    }

    /// An app with the explanation of `c1` on screen, and its key.
    fn explained() -> (App, u64) {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        (a, key)
    }

    /// Presses `r` and returns the reload it starts.
    fn reload_of(a: &mut App) -> (u64, Box<Entry>) {
        let effects = press(a, KeyCode::Char('r'));
        let [Effect::ReloadDiff { reload, entry }] = effects.as_slice() else {
            panic!("expected the diff to reload, got {effects:?}");
        };
        (*reload, entry.clone())
    }

    #[test]
    fn a_failed_reload_keeps_an_explanation_that_came_meanwhile() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        let (reload, entry) = reload_of(&mut a);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        a.update(Msg::Reloaded {
            reload,
            entry,
            result: Err("gone".to_owned()),
        });
        assert!(
            matches!(view(&a).status, Status::Ready(..)),
            "not back to waiting for nothing"
        );
    }

    #[test]
    fn work_on_its_way_for_a_moved_diff_follows_the_view() {
        let (mut a, old) = explained();
        a.explain.questioning.insert(old, 0);
        let (reload, entry) = reload_of(&mut a);
        // The old diff's explanation lands while the reload is in flight.
        a.update(Msg::Explained {
            key: old,
            result: Ok(answer(false)),
        });
        assert!(matches!(view(&a).status, Status::Ready(..)));
        let effects = a.update(Msg::Reloaded {
            reload,
            entry,
            result: Ok(vec![file("src/a.rs"), file("src/new.rs")]),
        });
        let new = asked(&effects, true);
        assert_ne!(new, old);
        assert!(
            matches!(view(&a).status, Status::Asking(_)),
            "waiting for the answer about the diff it now holds"
        );
        // An explanation of the old diff landing late is superseded.
        a.notice = None;
        a.update(Msg::Explained {
            key: old,
            result: Ok(answer(false)),
        });
        assert_eq!(a.notice, None);
        a.update(Msg::Explained {
            key: new,
            result: Ok(answer(false)),
        });
        // The question asked before `r` is answered in the view.
        a.update(Msg::Answered {
            key: old,
            result: Ok(reply(Vec::new())),
        });
        assert_eq!(view(&a).explanation().map(|e| e.questions.len()), Some(1));
    }

    #[test]
    fn an_answer_landing_mid_reload_joins_what_the_view_shows_next() {
        // The reload lands on a changed diff: the answer joins its
        // explanation.
        let (mut a, old) = explained();
        a.explain.questioning.insert(old, 0);
        let (reload, entry) = reload_of(&mut a);
        a.update(Msg::Answered {
            key: old,
            result: Ok(reply(Vec::new())),
        });
        let effects = a.update(Msg::Reloaded {
            reload,
            entry,
            result: Ok(vec![file("src/a.rs"), file("src/new.rs")]),
        });
        let new = asked(&effects, true);
        a.update(Msg::Explained {
            key: new,
            result: Ok(answer(false)),
        });
        assert_eq!(view(&a).explanation().map(|e| e.questions.len()), Some(1));

        // The reload fails: the explanation shown again has it.
        let (mut a, old) = explained();
        a.explain.questioning.insert(old, 0);
        let (reload, entry) = reload_of(&mut a);
        a.update(Msg::Answered {
            key: old,
            result: Ok(reply(Vec::new())),
        });
        a.update(Msg::Reloaded {
            reload,
            entry,
            result: Err("gone".to_owned()),
        });
        assert_eq!(view(&a).explanation().map(|e| e.questions.len()), Some(1));
    }

    #[test]
    fn moves_chain_and_undo() {
        let mut s = ExplainState::default();
        s.moved_to(1, 2);
        s.moved_to(2, 3);
        assert_eq!(s.moved, [(1, 3), (2, 3)].into());
        // Back to diff 1: it is current again, the others lead to it.
        s.moved_to(3, 1);
        assert_eq!(s.moved, [(2, 1), (3, 1)].into());
    }

    #[test]
    fn a_concern_s_fix_status_follows_its_view_to_a_new_diff() {
        let mut s = ExplainState::default();
        let concern = ["Off by one".to_owned()];
        s.set_concern_fixes(1, &concern, &ConcernFix::Fixing { since: 5 });
        s.moved_to(1, 2);
        assert_eq!(
            s.concern_fix(2, "Off by one"),
            Some(&ConcernFix::Fixing { since: 5 }),
            "still being fixed, so still can't be marked"
        );
        // The fix, sent for the old diff, finishes on the new one.
        s.set_concern_fixes(1, &concern, &ConcernFix::Failed("boom".to_owned()));
        assert_eq!(
            s.concern_fix(2, "Off by one"),
            Some(&ConcernFix::Failed("boom".to_owned()))
        );
    }

    #[test]
    fn explaining_again_explains_a_branch_at_its_current_tip() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let tip = feat_at;
        a.update(Msg::Diff {
            entry: Box::new(tip(1)),
            result: Ok(vec![file("src/a.rs")]),
            refresh: false,
            file: None,
        });
        let old = asked(&press(&mut a, KeyCode::Char('x')), false);
        a.update(Msg::Explained {
            key: old,
            result: Ok(answer(false)),
        });
        a.update(Msg::Answered {
            key: old,
            result: Ok(reply(Vec::new())),
        });
        let mark = view(&a)
            .explanation()
            .map(|e| concern_key(&e.concerns[0]))
            .expect("a concern");
        view_mut(&mut a).marked.insert(mark.clone());

        let list = |n: u8| {
            Msg::Branches(Ok(crate::git::branches::Branches {
                base: None,
                branches: vec![crate::git::branches::Branch {
                    name: "feat".to_owned(),
                    branch: Some("feat".to_owned()),
                    remote: false,
                    ahead_behind: None,
                    changes: Some(tip(n)),
                    worktree: None,
                }],
            }))
        };
        let reloads = |effects: Vec<Effect>| -> Vec<Effect> {
            effects
                .into_iter()
                .filter(|e| matches!(e, Effect::ReloadDiff { .. }))
                .collect()
        };
        // A branch list is being read when `r` is pressed, right after a fix
        // committed to the branch: it may predate the commit, so `r` waits
        // for the one read after it.
        assert_eq!(a.request_branches(), [Effect::LoadBranches]);
        assert_eq!(press(&mut a, KeyCode::Char('r')), [], "queued");
        assert!(view(&a).reload.is_some());
        let first = a.update(list(1));
        assert!(first.contains(&Effect::LoadBranches), "{first:?}");
        assert_eq!(reloads(first), [], "read before `r`");
        let effects = reloads(a.update(list(2)));
        let [Effect::ReloadDiff { reload, entry }] = effects.as_slice() else {
            panic!("expected the diff to reload, got {effects:?}");
        };
        assert_eq!(**entry, tip(2), "the branch as it is now");
        assert!(view(&a).reload.is_some());
        assert_eq!(
            view(&a).marked,
            [mark.clone()].into(),
            "kept while it reloads"
        );
        assert_eq!(press(&mut a, KeyCode::Char('r')), [], "already reloading");

        // A refresh of the same change asked before `r` (the diff under
        // the explanation, say) may land first: it isn't this reload.
        let earlier = a.update(Msg::Diff {
            entry: Box::new(tip(1)),
            result: Ok(vec![file("src/a.rs")]),
            refresh: true,
            file: None,
        });
        assert_eq!(earlier, []);
        assert!(view(&a).reload.is_some(), "still waiting for its own");
        let effects = a.update(Msg::Reloaded {
            reload: *reload,
            entry: entry.clone(),
            result: Ok(vec![file("src/a.rs"), file("src/fixed.rs")]),
        });
        let new = asked(&effects, true);
        assert_ne!(new, old, "a new diff, under its own key");
        assert_eq!(view(&a).key, new);
        assert_eq!(
            view(&a).marked,
            [mark].into(),
            "a mark names its concern, wherever it now is"
        );
        assert_eq!(view(&a).files.len(), 2);
        assert_eq!(view(&a).entry, tip(2));
        a.update(Msg::Explained {
            key: new,
            result: Ok(answer(false)),
        });
        assert_eq!(
            view(&a).explanation().map(|e| e.questions.len()),
            Some(0),
            "questions stay with the code they were about"
        );
        assert_eq!(a.explain.unshown.get(&old).map(Vec::len), Some(1));
    }

    /// An entry for branch `feat` with its tip at `n`.
    fn feat_at(n: u8) -> Entry {
        let mut e = Entry::blank(Target::Range {
            base: None,
            head: git2::Oid::from_bytes(&[n; 20]).expect("oid"),
        });
        e.id = Entry::branch_id("feat");
        e
    }

    #[test]
    fn explaining_a_branch_again_without_a_fresh_tip_reloads_it_as_it_was() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        a.update(Msg::Diff {
            entry: Box::new(feat_at(1)),
            result: Ok(vec![file("src/a.rs")]),
            refresh: false,
            file: None,
        });
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        // A list that can't be read, or no longer has the branch.
        for result in [
            Err("unreadable".to_owned()),
            Ok(crate::git::branches::Branches::default()),
        ] {
            assert_eq!(press(&mut a, KeyCode::Char('r')), [Effect::LoadBranches]);
            let effects: Vec<Effect> = a
                .update(Msg::Branches(result))
                .into_iter()
                .filter(|e| matches!(e, Effect::ReloadDiff { .. }))
                .collect();
            let [Effect::ReloadDiff { reload, entry }] = effects.as_slice() else {
                panic!("expected the diff to reload, got {effects:?}");
            };
            assert_eq!(**entry, feat_at(1));
            a.update(Msg::Reloaded {
                reload: *reload,
                entry: entry.clone(),
                result: Ok(vec![file("src/a.rs")]),
            });
            assert!(view(&a).reload.is_none());
        }
    }

    #[test]
    fn explaining_again_says_when_the_change_can_t_be_reloaded() {
        let (mut a, _) = explained();
        let reload = |a: &mut App, result: Result<Vec<FileDiff>, String>| {
            let effects = press(a, KeyCode::Char('r'));
            let [Effect::ReloadDiff { reload, entry }] = effects.as_slice() else {
                panic!("expected the diff to reload, got {effects:?}");
            };
            let effects = a.update(Msg::Reloaded {
                reload: *reload,
                entry: entry.clone(),
                result,
            });
            assert_eq!(effects, []);
            assert!(view(a).reload.is_none());
        };
        // What the view showed stays, with why it wasn't explained again.
        let shown = view(&a).status.clone();
        reload(&mut a, Err("gone".to_owned()));
        assert_eq!(view(&a).status, shown);
        assert_eq!(a.notice.as_deref(), Some("Could not load diff: gone"));
        reload(&mut a, Ok(Vec::new()));
        assert_eq!(view(&a).status, shown);
        assert_eq!(
            a.notice.as_deref(),
            Some("Nothing to explain again: the change is empty now")
        );
        // After a fix that changed nothing, `c` has nothing to show.
        a.fix.last = Some(crate::app::Finished {
            root: None,
            checkout: "this checkout".to_owned(),
            outcome: Ok(crate::git::commit::Outcome::Unchanged),
        });
        reload(&mut a, Ok(Vec::new()));
        assert_eq!(
            a.notice.as_deref(),
            Some("Nothing to explain again: the change is empty now")
        );
        // After one that committed all of it, say, `c` shows it.
        a.fix.last = Some(crate::app::Finished {
            root: None,
            checkout: "this checkout".to_owned(),
            outcome: Ok(crate::git::commit::Outcome::Committed {
                id: git2::Oid::ZERO_SHA1,
                branch: "main".to_owned(),
                stale_index: false,
            }),
        });
        reload(&mut a, Ok(Vec::new()));
        assert_eq!(
            a.notice.as_deref(),
            Some("Nothing to explain again: the change is empty now (c shows the last fix)")
        );

        // A reload no view is waiting for is left alone.
        let other = a.update(Msg::Reloaded {
            reload: 99,
            entry: Box::new(change("other")),
            result: Ok(vec![file("x.rs")]),
        });
        assert_eq!(other, []);
    }

    #[test]
    fn marks_survive_explaining_again_an_unchanged_change() {
        let (mut a, key) = explained();
        let mark = view(&a)
            .explanation()
            .map(|e| concern_key(&e.concerns[0]))
            .expect("a concern");
        view_mut(&mut a).marked.insert(mark.clone());
        explain_again(&mut a);
        assert_eq!(view(&a).key, key);
        assert_eq!(view(&a).marked, [mark].into());
    }

    #[test]
    fn explaining_again_finds_its_parked_view() {
        let (mut a, key) = explained();
        let effects = press(&mut a, KeyCode::Char('r'));
        let [Effect::ReloadDiff { reload, entry }] = effects.as_slice() else {
            panic!("expected the diff to reload, got {effects:?}");
        };
        let (reload, entry) = (*reload, entry.clone());
        press(&mut a, KeyCode::Esc);
        let effects = a.update(Msg::Reloaded {
            reload,
            entry,
            result: Ok(vec![file("src/a.rs"), file("docs/x.md")]),
        });
        assert_eq!(asked(&effects, true), key, "the same diff");
        let parked = a.explain.parked.as_ref().expect("parked");
        assert!(parked.reload.is_none());
    }

    #[test]
    fn own_uncommitted_work_reloads_as_it_is_now() {
        let (mut a, _) = explained();
        let mut wt = Entry::blank(Target::WorkingTree);
        view_mut(&mut a).entry = wt.clone();
        "Uncommitted changes".clone_into(&mut wt.summary);
        a.update(Msg::Worktree(Ok(Some(wt.clone()))));
        let effects = press(&mut a, KeyCode::Char('r'));
        let [Effect::ReloadDiff { entry, .. }] = effects.as_slice() else {
            panic!("expected the diff to reload, got {effects:?}");
        };
        assert_eq!(**entry, wt);
    }

    #[test]
    fn questions_wait_for_the_explanation() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        press(&mut a, KeyCode::Char('x'));
        assert_eq!(press(&mut a, KeyCode::Char('a')), []);
        assert_eq!(view(&a).question, None);
        assert!(a.notice.as_deref().is_some_and(|n| n.contains("Wait")));
    }

    #[test]
    fn a_question_is_written_sent_answered_and_selected() {
        let (mut a, key) = explained();
        press(&mut a, KeyCode::Char('a'));
        assert_eq!(view(&a).question.as_deref(), Some(""));
        // Keys type instead of acting, esc included.
        type_text(&mut a, "jrxaf q");
        assert_eq!(view(&a).question.as_deref(), Some("jrxaf q"));
        press(&mut a, KeyCode::Backspace);
        ctrl(&mut a, 'w');
        assert_eq!(view(&a).question.as_deref(), Some(""));
        type_text(&mut a, "gone");
        ctrl(&mut a, 'u');
        assert_eq!(view(&a).question.as_deref(), Some(""));
        ctrl(&mut a, 'x');
        assert_eq!(
            view(&a).question.as_deref(),
            Some(""),
            "other ctrl keys do nothing"
        );
        press(&mut a, KeyCode::Esc);
        assert_eq!(view(&a).question, None, "esc drops the question");
        assert!(
            matches!(a.views.last(), Some(View::Explain(_))),
            "and stays"
        );

        press(&mut a, KeyCode::Char('a'));
        type_text(&mut a, "  ");
        assert_eq!(press(&mut a, KeyCode::Enter), []);
        assert_eq!(a.notice.as_deref(), Some("Write a question first"));
        assert!(view(&a).question.is_some(), "still writing");
        type_text(&mut a, "Why retry? ");
        let effects = press(&mut a, KeyCode::Enter);
        let [Effect::Ask(asking)] = &effects[..] else {
            panic!("{effects:?}")
        };
        assert_eq!(asking.key, key);
        assert_eq!(asking.question, "Why retry?");
        assert_eq!(asking.explanation, Some(explanation()));
        assert_eq!(asking.earlier, explanation().questions);
        assert_eq!(asking.about, None, "about the change as a whole");
        assert_eq!(asking.files.len(), 2);
        assert_eq!(view(&a).question, None);
        let asked_now = |a: &App| a.explain.question_asked(key);
        assert_eq!(asked_now(&a), Some(100));
        assert_eq!(press(&mut a, KeyCode::Char('a')), []);
        assert!(
            a.notice
                .as_deref()
                .is_some_and(|n| n.contains("still answering"))
        );
        assert_eq!(view(&a).question, None);

        a.update(Msg::Answered {
            key,
            result: Ok(reply(vec![r("src/a.rs", Some(1))])),
        });
        assert_eq!(asked_now(&a), None);
        assert_eq!(
            view(&a).item(),
            Some(Item::Question(0)),
            "the answer is selected"
        );
        assert_eq!(view(&a).targets(), [&r("src/a.rs", Some(1))]);
        // The same answer read back by a new explanation isn't added twice.
        a.update(Msg::Answered {
            key,
            result: Ok(reply(vec![r("src/a.rs", Some(1))])),
        });
        assert_eq!(view(&a).explanation().map(|e| e.questions.len()), Some(1));
        press(&mut a, KeyCode::Enter);
        let d = detail(&a);
        assert_eq!(d.scroll, d.rendered.hunk_starts[1], "the answer's code");

        // Kept with the change: back from the parked view, and from memory.
        press(&mut a, KeyCode::Char('x'));
        assert_eq!(view(&a).item(), Some(Item::Question(0)));
        press(&mut a, KeyCode::Esc);
        a.explain.parked = None;
        press(&mut a, KeyCode::Char('x'));
        assert_eq!(view(&a).items().last(), Some(&Item::Question(0)));
    }

    #[test]
    fn explaining_again_keeps_questions_without_a_cache() {
        let (mut a, key) = explained();
        a.update(Msg::Answered {
            key,
            result: Ok(reply(Vec::new())),
        });
        // The new explanation comes back without them, as when the cache
        // could not be written.
        explain_again(&mut a);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        let count = |a: &App| view(a).explanation().map(|e| e.questions.len());
        assert_eq!(count(&a), Some(1));
        // Twice over, through a failure, and without duplicates.
        explain_again(&mut a);
        a.update(Msg::Explained {
            key,
            result: Err("x".to_owned()),
        });
        explain_again(&mut a);
        a.update(Msg::Explained {
            key,
            result: Ok(Answer {
                explanation: Explanation {
                    questions: vec![reply(Vec::new())],
                    ..explanation()
                },
                cached: false,
                agent: None,
            }),
        });
        assert_eq!(count(&a), Some(1));
    }

    #[test]
    fn answers_elsewhere_and_failures_are_told() {
        let (mut a, key) = explained();
        let asked_now = |a: &App| a.explain.question_asked(key);
        press(&mut a, KeyCode::Char('a'));
        type_text(&mut a, "Why?");
        press(&mut a, KeyCode::Enter);
        a.update(Msg::Answered {
            key,
            result: Err("pi: \u{1b}[31mboom".to_owned()),
        });
        assert_eq!(asked_now(&a), None);
        assert_eq!(a.notice.as_deref(), Some("Couldn't answer: pi: ·[31mboom"));

        // Asked, then left: the question keeps going, and blocks another
        // from a view built afresh.
        press(&mut a, KeyCode::Char('a'));
        type_text(&mut a, "Why?");
        press(&mut a, KeyCode::Enter);
        press(&mut a, KeyCode::Esc);
        a.explain.parked = None;
        press(&mut a, KeyCode::Char('x'));
        press(&mut a, KeyCode::Char('a'));
        assert_eq!(view(&a).question, None);
        assert!(
            a.notice
                .as_deref()
                .is_some_and(|n| n.contains("still answering"))
        );
        press(&mut a, KeyCode::Esc);
        a.update(Msg::Answered {
            key,
            result: Ok(reply(Vec::new())),
        });
        assert!(
            a.notice
                .as_deref()
                .is_some_and(|n| n.contains("An answer is ready"))
        );
        let parked = a.explain.parked.as_ref().expect("parked");
        assert!(parked.items().contains(&Item::Question(0)));

        // An answer that comes while the change is explained again, even
        // when that fails, joins the next explanation.
        press(&mut a, KeyCode::Char('x'));
        press(&mut a, KeyCode::Char('a'));
        type_text(&mut a, "More?");
        press(&mut a, KeyCode::Enter);
        explain_again(&mut a);
        a.update(Msg::Explained {
            key,
            result: Err("gone".to_owned()),
        });
        assert_eq!(asked_now(&a), Some(100), "More? is still being answered");
        press(&mut a, KeyCode::Char('a'));
        assert_eq!(view(&a).question, None, "the explanation is gone");
        let more = Question {
            question: "More?".to_owned(),
            ..reply(Vec::new())
        };
        a.notice = None;
        a.update(Msg::Answered {
            key,
            result: Ok(more.clone()),
        });
        assert_eq!(a.notice, None, "nothing to show it in yet");
        explain_again(&mut a);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        let questions = view(&a).explanation().map(|e| e.questions.clone());
        assert_eq!(questions, Some(vec![reply(Vec::new()), more]), "both kept");
    }

    #[test]
    fn jumping_without_a_diff_underneath_just_closes() {
        let mut a = app();
        a.set_explainer(&Ok(pi_for_tests()));
        let key = asked(&press(&mut a, KeyCode::Char('x')), false);
        a.update(Msg::Explained {
            key,
            result: Ok(answer(false)),
        });
        a.views.remove(0);
        press(&mut a, KeyCode::Enter);
        assert!(a.views.is_empty());
        assert_eq!(a.on_explain_key(&KeyEvent::from(KeyCode::Enter)), []);
    }
}
