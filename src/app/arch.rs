//! The Arch tab (`5`): the repository's architecture as a live map, and the
//! architecture badges of the feed and branch rows.
//!
//! On start vert reads only the model in the background (`.vert/arch.toml`,
//! else the one it cached), and [`GuardState`] checks changes against it.
//! Opening the tab reads the whole repository against it, or against the
//! components the files suggest when there is none; without a model it asks the agent once,
//! read-only, to describe the architecture; its model is cached, so that
//! happens once per repository (`g` asks again). `r` reads the code again,
//! `w` writes the model to `.vert/arch.toml` (never committing it), `a`
//! asks the agent about the architecture, `⏎` moves into the detail and
//! then opens the file under the cursor, and `f` fixes the boundary
//! violation under it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, Effect, ListPos, Loader, Pane, Tab, half_page, max_scroll};
use crate::arch::check::{CheckReport, Violation};
use crate::arch::guard::{Badge, Guard};
use crate::arch::model::{ArchModel, Matcher};
use crate::arch::{Analysis, Source};
use crate::git::Target;
use crate::git::feed::Entry;

/// A question about the architecture, as the agent is asked it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchQuestion {
    /// The model the question is about.
    pub model: ArchModel,
    /// What the last check of the code found.
    pub report: CheckReport,
    /// The question.
    pub question: String,
}

/// One entry of the Arch tab's outline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchItem {
    /// The components and the dependencies between them.
    Map,
    /// A boundary, by index in the model.
    Boundary(usize),
    /// The invariants.
    Invariants,
    /// A component, by index in name order.
    Component(usize),
    /// A flow, by index in the model.
    Flow(usize),
    /// The decisions.
    Decisions,
    /// Where the code has moved away from the model.
    Drift,
    /// A question asked with `a`, and its answer, oldest first.
    Question(usize),
}

/// A place the detail pane's cursor stops at: a file and line, and the
/// violation it shows, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchStop<'a> {
    /// The file.
    pub path: &'a str,
    /// The 1-based line.
    pub line: usize,
    /// The violation it is, on a boundary.
    pub violation: Option<&'a Violation>,
}

/// The Arch tab: the repository read against its model, and what is on
/// screen. The model changes are checked against, and the badges, are
/// [`GuardState`]'s.
#[derive(Debug, Default)]
pub struct ArchState {
    /// The repository read against its model, once loaded.
    pub analysis: Option<Box<Analysis>>,
    /// Each component's files, in name order.
    pub component_files: BTreeMap<String, Vec<String>>,
    /// Each component's lines of work and recent commits, worked out when
    /// the analysis, the branches or the commits change, not per frame.
    pub activity: BTreeMap<String, Activity>,
    /// Why the last read of the model, or of the repository against it,
    /// failed (`.vert/arch.toml` may be there and not parse), while the
    /// analysis on screen is older.
    pub error: Option<String>,
    load: Loader,
    /// Whether the code or the model changed with another tab on screen,
    /// so opening this one reads the repository again.
    pub(super) outdated: bool,
    /// Since when (Unix time) the agent has been describing the
    /// architecture, while it is.
    pub describing: Option<i64>,
    /// Whether the agent was asked to describe it this run, so opening the
    /// tab again doesn't ask again after a failure.
    described: bool,
    /// Outline selection.
    pub pos: ListPos,
    /// Focused pane.
    pub pane: Pane,
    /// The detail pane's cursor, among the selected item's [`ArchState::stops`].
    pub target: usize,
    /// First visible row of the detail pane.
    pub scroll: usize,
    /// Rows of the detail pane in the last frame.
    pub height: usize,
    /// Rows of the detail pane's content in the last frame.
    pub rows: usize,
    /// A question being written.
    pub question: Option<String>,
    /// Since when the agent has been answering a question, while it is.
    pub asking: Option<i64>,
    /// Questions asked, with the model each was about, and their answers,
    /// oldest first.
    pub answers: Vec<(Box<ArchQuestion>, String)>,
    /// Waiting for `y` to replace the committed `.vert/arch.toml`.
    pub confirm_export: bool,
}

/// What is going on in a component.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Activity {
    /// The lines of work whose changes touch its files.
    pub branches: Vec<String>,
    /// Commits within the Hotspots window that touch its files.
    pub recent: usize,
}

/// A badge pass's answer for one change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryBadge {
    /// The change's feed id.
    pub id: String,
    /// What it pointed at when it was checked.
    pub target: Target,
    /// Its counts, or `None` when it couldn't be checked.
    pub badge: Option<Badge>,
}

/// The live guardrails outside the Arch tab: the model changes are
/// checked against, the badges of Feed and Branches rows, and the checks
/// of the diffs explanations are about.
///
/// Every check is asked for with the model it runs against and that
/// model's generation, [`GuardState::generation`], and its answer is kept
/// only while that generation is current; so nothing worked out against an
/// older model is ever shown. The check of a diff is kept here alone, and
/// explanations are grounded from it.
#[derive(Debug, Default)]
pub struct GuardState {
    /// The model and where it came from, once read; `None` without one.
    pub model: Option<(Arc<ArchModel>, Source)>,
    /// Bumped each time the model changes.
    pub generation: u64,
    /// Numbers model reads in the order they were asked for.
    reads: u64,
    /// The read of the model taken last; an older read landing later is
    /// not taken.
    taken: u64,
    /// The read of the model under way, by [`Effect::LoadModel`].
    model_read: u64,
    /// The read under way of the whole repository, by [`Effect::LoadArch`].
    arch_read: u64,
    pub(super) model_load: Loader,
    /// Badges of changes, by [`Entry::id`].
    pub badges: HashMap<String, Badge>,
    /// What each badge was worked out for, so an entry whose target moved
    /// (a branch with new commits) is checked again.
    pub(super) checked: HashMap<String, Target>,
    /// Whether a badge pass is under way.
    badging: bool,
    /// Checks of diffs under way, as (diff, generation).
    pub(super) checking: HashSet<(u64, u64)>,
    /// Most changes checked for badges in one pass.
    pub max_checks: usize,
    /// Architecture checks of diffs against [`GuardState::model`], by
    /// [`crate::explain::diff_key`]; dropped when the model changes.
    pub guards: HashMap<u64, Option<Box<Guard>>>,
}

/// Why a diff has no check to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unchecked {
    /// There is no model to check it against.
    NoModel,
    /// There is none because the last read of it failed.
    Unreadable,
    /// The model or the check hasn't come yet.
    Pending,
    /// It can't be checked: a pull request, or an unreadable checkout.
    Unavailable,
}

impl GuardState {
    /// No model read yet; at most `max_checks` changes a badge pass.
    #[must_use]
    pub fn new(max_checks: usize) -> Self {
        Self {
            max_checks,
            ..Self::default()
        }
    }

    /// Whether there is a model to check changes against (a committed or
    /// cached one, not only what the files suggest).
    #[must_use]
    pub const fn modelled(&self) -> bool {
        self.model.is_some()
    }

    /// The check of the diff `key` against the current model: `None` until
    /// it has been worked out, `Some(None)` when it couldn't be.
    #[must_use]
    pub fn current(&self, key: u64) -> Option<Option<&Guard>> {
        self.guards.get(&key).map(Option::as_deref)
    }

    /// The check of the diff `key` against the current model, or why there
    /// is none to show. `failed` is whether the last read of the model did
    /// ([`ArchState::error`]).
    ///
    /// # Errors
    /// Why not: see [`Unchecked`].
    pub fn check(&self, key: u64, failed: bool) -> Result<&Guard, Unchecked> {
        match self.current(key) {
            Some(Some(guard)) => Ok(guard),
            Some(None) => Err(Unchecked::Unavailable),
            None if self.modelled() || self.model_load.in_flight => Err(Unchecked::Pending),
            None if failed => Err(Unchecked::Unreadable),
            None => Err(Unchecked::NoModel),
        }
    }

    /// The number of a new read of the model.
    fn next_read(&mut self) -> u64 {
        self.reads += 1;
        self.reads
    }

    /// Takes `model`, from read `read`, as the one changes are checked
    /// against, unless a later read was taken already. Whether the model
    /// changed: then everything worked out against the old one is dropped.
    fn adopt(&mut self, read: u64, model: Option<(Arc<ArchModel>, Source)>) -> bool {
        if read < self.taken {
            return false;
        }
        self.taken = read;
        if self.model == model {
            return false;
        }
        self.model = model;
        self.generation += 1;
        self.badges.clear();
        self.checked.clear();
        self.guards.clear();
        true
    }
}

impl ArchState {
    /// The outline.
    #[must_use]
    pub fn items(&self) -> Vec<ArchItem> {
        let Some(a) = &self.analysis else {
            return Vec::new();
        };
        let m = &a.model;
        std::iter::once(ArchItem::Map)
            .chain((0..m.boundaries.len()).map(ArchItem::Boundary))
            .chain((!m.invariants.is_empty()).then_some(ArchItem::Invariants))
            .chain((0..m.components.len()).map(ArchItem::Component))
            .chain((0..m.flows.len()).map(ArchItem::Flow))
            .chain((!m.decisions.is_empty()).then_some(ArchItem::Decisions))
            .chain((!a.report.drift.is_empty()).then_some(ArchItem::Drift))
            .chain((0..self.answers.len()).map(ArchItem::Question))
            .collect()
    }

    /// The selected outline item.
    #[must_use]
    pub fn item(&self) -> Option<ArchItem> {
        self.items().get(self.pos.selected).copied()
    }

    /// Where the detail pane's cursor can stop in the selected item.
    #[must_use]
    pub fn stops(&self) -> Vec<ArchStop<'_>> {
        match (&self.analysis, self.item()) {
            (Some(a), Some(item)) => stops(a, &self.component_files, item),
            _ => Vec::new(),
        }
    }

    /// Why a key that needs the architecture does nothing while none is on
    /// screen: it is being read, or that failed.
    fn unread_notice(&self) -> String {
        if self.loading() {
            "Wait for the architecture to load".to_owned()
        } else {
            "The architecture couldn't be read: r tries again".to_owned()
        }
    }

    /// Whether the repository is being read.
    #[must_use]
    pub const fn loading(&self) -> bool {
        self.load.in_flight
    }

    fn select(&mut self, delta: isize) {
        self.target = super::step(self.target, delta, self.stops().len());
    }
}

/// The uncommitted work in worktrees other than vert's own.
fn linked_changes(branches: &[crate::git::branches::Branch]) -> impl Iterator<Item = &Entry> {
    branches
        .iter()
        .filter_map(|b| b.worktree.as_ref()?.dirty.as_ref())
        .filter(|e| !e.is_own_worktree())
}

/// The stops of `item`: a boundary's violations, a component's files, or
/// the drift seen in a file.
#[must_use]
pub fn stops<'a>(
    a: &'a Analysis,
    component_files: &'a BTreeMap<String, Vec<String>>,
    item: ArchItem,
) -> Vec<ArchStop<'a>> {
    const fn at(path: &str, line: usize) -> ArchStop<'_> {
        ArchStop {
            path,
            line,
            violation: None,
        }
    }
    match item {
        ArchItem::Boundary(i) => a.model.boundaries.get(i).map_or_else(Vec::new, |b| {
            a.report
                .violations_of(&b.id)
                .map(|v| ArchStop {
                    violation: Some(v),
                    ..at(&v.path, v.line)
                })
                .collect()
        }),
        ArchItem::Component(i) => a
            .model
            .components
            .keys()
            .nth(i)
            .and_then(|name| component_files.get(name))
            .map_or_else(Vec::new, |files| files.iter().map(|f| at(f, 1)).collect()),
        ArchItem::Drift => a
            .report
            .drift
            .iter()
            .filter_map(|d| Some(at(d.path.as_deref()?, d.line.unwrap_or(1))))
            .collect(),
        ArchItem::Map
        | ArchItem::Invariants
        | ArchItem::Flow(_)
        | ArchItem::Decisions
        | ArchItem::Question(_) => Vec::new(),
    }
}

/// Each component's files among `a`'s, in name order.
fn files_by_component(a: &Analysis) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = a
        .model
        .components
        .keys()
        .map(|k| (k.clone(), Vec::new()))
        .collect();
    if let Ok(matcher) = Matcher::new(&a.model) {
        for (path, _) in &a.files {
            if let Some(c) = matcher.component_of(path) {
                out.entry(c).or_default().push(path.clone());
            }
        }
    }
    out
}

impl App {
    /// `effects` and, once the architecture has been read, a new read: a
    /// fix may have mended (or broken) a rule.
    pub(super) fn recheck_arch(&mut self, mut effects: Vec<Effect>) -> Vec<Effect> {
        if self.arch.analysis.is_some() || self.guardrails.modelled() {
            effects.extend(self.refresh_arch());
        }
        effects
    }

    /// Asks for the check of every explanation's diff, open or parked,
    /// that has none against the current model.
    fn check_explanations(&mut self) -> Vec<Effect> {
        let wanted: Vec<(u64, Entry, Vec<crate::git::diff::FileDiff>)> = self
            .views
            .iter()
            .filter_map(|v| match v {
                super::View::Explain(x) => Some(&**x),
                _ => None,
            })
            .chain(self.explain.parked.as_deref())
            .map(|x| (x.key, x.entry.clone(), x.files.clone()))
            .collect();
        wanted
            .into_iter()
            .filter_map(|(key, entry, files)| self.request_change_check(key, &entry, &files, false))
            .collect()
    }

    /// The architecture check of the change `key` (`entry`, whose diff is
    /// `files`), when there is a model and the diff has no check against
    /// it, or `fresh` asks for it again: the one place such a check is
    /// requested.
    pub(super) fn request_change_check(
        &mut self,
        key: u64,
        entry: &Entry,
        files: &[crate::git::diff::FileDiff],
        fresh: bool,
    ) -> Option<Effect> {
        let g = &self.guardrails;
        let model = g.model.as_ref().map(|(m, _)| Arc::clone(m))?;
        let generation = g.generation;
        if g.checking.contains(&(key, generation)) || (!fresh && g.current(key).is_some()) {
            return None;
        }
        self.guardrails.checking.insert((key, generation));
        Some(Effect::CheckChange {
            key,
            entry: Box::new(self.rooted(entry)),
            files: files.to_vec(),
            model,
            generation,
        })
    }

    /// Grounds every explanation of the diff `key` (open, parked or kept)
    /// in its check against the current model. Its row's badge is left to the
    /// badge pass, which knows what the row points at now.
    pub(super) fn ground_explanations(&mut self, key: u64) {
        let guard = self.guardrails.current(key).flatten().cloned();
        let mut views = self
            .views
            .iter_mut()
            .filter_map(|v| match v {
                super::View::Explain(x) if x.key == key => Some(&mut **x),
                _ => None,
            })
            .chain(self.explain.parked.as_deref_mut().filter(|x| x.key == key))
            .peekable();
        let files = views.peek().map(|x| x.files.clone());
        for x in views {
            if let super::explain::Status::Ready(e, _) = &mut x.status {
                e.ground(guard.clone(), &x.files);
            }
        }
        if let (Some(files), Some(kept)) = (files, self.explain.answers.get_mut(&key)) {
            kept.0.ground(guard, &files);
        }
    }

    /// Every explanation grounded in the current model's checks.
    fn ground_all_explanations(&mut self) {
        let keys: HashSet<u64> = self
            .views
            .iter()
            .filter_map(|v| match v {
                super::View::Explain(x) => Some(x.key),
                _ => None,
            })
            .chain(self.explain.parked.as_ref().map(|x| x.key))
            .collect();
        for key in keys {
            self.ground_explanations(key);
        }
    }

    /// Takes the model of read `read` (see [`GuardState::adopt`]); when it
    /// is a new one, the explanations and badges are checked against it.
    fn adopt_model(&mut self, read: u64, model: Option<(Arc<ArchModel>, Source)>) -> Vec<Effect> {
        if !self.guardrails.adopt(read, model) {
            return Vec::new();
        }
        self.ground_all_explanations();
        let mut effects = self.check_explanations();
        effects.extend(self.request_badges(true));
        effects
    }

    /// The lines of work (branches and worktrees) whose changes touch the
    /// files of component `name`.
    #[must_use]
    pub fn component_branches(&self, name: &str) -> &[String] {
        self.arch
            .activity
            .get(name)
            .map_or(&[], |a| a.branches.as_slice())
    }

    /// How many commits of the feed within the Hotspots tab's window (`w`
    /// there) touch the files of component `name`.
    #[must_use]
    pub fn component_activity(&self, name: &str) -> usize {
        self.arch.activity.get(name).map_or(0, |a| a.recent)
    }

    /// Works out [`ArchState::activity`] again: each changed file of each
    /// branch and recent commit is looked up once.
    pub(super) fn refresh_activity(&mut self) {
        let owner: HashMap<&str, &str> = self
            .arch
            .component_files
            .iter()
            .flat_map(|(c, files)| files.iter().map(move |f| (f.as_str(), c.as_str())))
            .collect();
        let touched = |files: &[crate::git::FileStat]| -> std::collections::BTreeSet<&str> {
            files
                .iter()
                .filter_map(|f| owner.get(f.path.as_str()).copied())
                .collect()
        };
        let mut activity: BTreeMap<String, Activity> = BTreeMap::new();
        for b in &self.branches.list.branches {
            for c in b
                .changes
                .as_ref()
                .map(|e| touched(&e.files))
                .unwrap_or_default()
            {
                activity
                    .entry(c.to_owned())
                    .or_default()
                    .branches
                    .push(b.name.clone());
            }
        }
        let window = self.hotspots.window.seconds();
        for commit in self
            .feed
            .commits
            .iter()
            .filter(|c| window.is_none_or(|w| self.now - c.time <= w))
        {
            for c in touched(&commit.files) {
                activity.entry(c.to_owned()).or_default().recent += 1;
            }
        }
        self.arch.activity = activity;
    }

    /// Starts reading the repository against its model, unless that is
    /// under way (then it reads again once done).
    pub(super) fn request_arch(&mut self) -> Vec<Effect> {
        // A read under way may have missed the change: it is followed by
        // another, so either way the next answer is up to date.
        self.arch.outdated = false;
        if self.arch.load.request() {
            self.guardrails.arch_read = self.guardrails.next_read();
            vec![Effect::LoadArch]
        } else {
            Vec::new()
        }
    }

    /// Asks for the model alone: cheap, for the badges and checks.
    pub(super) fn request_model(&mut self) -> Vec<Effect> {
        if self.guardrails.model_load.request() {
            self.guardrails.model_read = self.guardrails.next_read();
            vec![Effect::LoadModel]
        } else {
            Vec::new()
        }
    }

    /// Reads what is needed now: the whole repository while the Arch tab
    /// shows it, else only the model.
    pub(super) fn refresh_arch(&mut self) -> Vec<Effect> {
        if self.tab == Tab::Arch {
            self.request_arch()
        } else {
            self.arch.outdated = true;
            self.request_model()
        }
    }

    /// The model was read (without the repository).
    pub(super) fn on_model_loaded(
        &mut self,
        result: Result<Option<(Box<ArchModel>, Source)>, String>,
    ) -> Vec<Effect> {
        let follow_up = self.guardrails.model_load.finish();
        let mut effects = match result {
            Ok(model) => {
                self.arch.error = None;
                let model = model.map(|(m, s)| (Arc::from(m), s));
                let mut effects = self.adopt_model(self.guardrails.model_read, model);
                if self.tab == Tab::Arch && self.arch_stale() && !self.arch.loading() {
                    effects.extend(self.request_arch());
                }
                effects
            }
            Err(e) => {
                self.arch.error = Some(crate::highlight::sanitize(&e));
                Vec::new()
            }
        };
        if follow_up {
            self.guardrails.model_read = self.guardrails.next_read();
            effects.push(Effect::LoadModel);
        }
        effects
    }

    /// Opens the Arch tab, reading the repository if it hasn't been, or
    /// asking the agent to describe it if it has no model.
    pub(super) fn enter_arch(&mut self) -> Vec<Effect> {
        self.tab = Tab::Arch;
        // Code changed on another tab is read even behind a read under way.
        if (self.arch_stale() && !self.arch.loading()) || self.arch.outdated {
            return self.request_arch();
        }
        self.auto_describe()
    }

    /// Whether the repository is unread, or was read against another model
    /// than the one changes are checked against.
    fn arch_stale(&self) -> bool {
        self.arch.analysis.as_ref().is_none_or(|a| {
            let shown = (a.source != Source::Scan).then_some((&a.model, a.source));
            shown != self.guardrails.model.as_ref().map(|(m, s)| (&**m, *s))
        })
    }

    /// Asks the agent to describe the architecture, once a run, when the
    /// Arch tab is open on a repository with neither a committed nor a
    /// cached model and an agent is set up.
    fn auto_describe(&mut self) -> Vec<Effect> {
        let scan_only = self
            .arch
            .analysis
            .as_ref()
            .is_some_and(|a| a.source == Source::Scan);
        let agent = matches!(self.explain.agent, Some(Ok(_)));
        if self.tab == Tab::Arch
            && self.views.is_empty()
            && scan_only
            && agent
            && !self.arch.described
        {
            self.describe()
        } else {
            Vec::new()
        }
    }

    /// `g`: asks the agent to describe the architecture.
    fn describe(&mut self) -> Vec<Effect> {
        if self.arch.describing.is_some() {
            return Vec::new();
        }
        match &self.explain.agent {
            Some(Ok(_)) => {
                self.arch.described = true;
                self.arch.describing = Some(self.now);
                vec![Effect::BootstrapArch]
            }
            Some(Err(why)) => {
                self.notice = Some(format!("Can't describe the architecture: {why}"));
                Vec::new()
            }
            None => {
                self.notice =
                    Some("Can't describe the architecture: no agent is set up".to_owned());
                Vec::new()
            }
        }
    }

    /// The repository was read against its model.
    pub(super) fn on_arch_loaded(&mut self, result: Result<Box<Analysis>, String>) -> Vec<Effect> {
        let follow_up = self.arch.load.finish();
        let mut effects = match result {
            Ok(a) => {
                // What the files alone suggest is no model to check against.
                let model =
                    (a.source != Source::Scan).then(|| (Arc::new(a.model.clone()), a.source));
                let read = self.guardrails.arch_read;
                if read < self.guardrails.taken && model != self.guardrails.model {
                    // The model changed while the repository was read: what
                    // is on screen stays until it is read again.
                    self.arch.outdated = !follow_up;
                    if self.tab == Tab::Arch && !follow_up {
                        self.request_arch()
                    } else {
                        Vec::new()
                    }
                } else {
                    self.set_analysis(a);
                    self.adopt_model(read, model)
                }
            }
            Err(e) => {
                self.arch.error = Some(crate::highlight::sanitize(&e));
                Vec::new()
            }
        };
        effects.extend(self.auto_describe());
        if follow_up {
            self.guardrails.arch_read = self.guardrails.next_read();
            effects.push(Effect::LoadArch);
        }
        effects
    }

    /// The agent described the architecture (its model is cached now).
    pub(super) fn on_arch_described(
        &mut self,
        result: Result<Box<Analysis>, String>,
    ) -> Vec<Effect> {
        self.arch.describing = None;
        match result {
            Ok(a) => {
                self.set_analysis(a);
                self.notice = Some(
                    "The agent described the architecture; vert keeps it in its cache (w writes .vert/arch.toml)"
                        .to_owned(),
                );
                // Checks run against the model as read now, which is the
                // cached one unless `.vert/arch.toml` came meanwhile.
                self.request_model()
            }
            Err(why) => {
                self.notice = Some(format!(
                    "Couldn't describe the architecture: {}",
                    crate::highlight::sanitize(&why)
                ));
                Vec::new()
            }
        }
    }

    fn set_analysis(&mut self, a: Box<Analysis>) {
        self.arch.component_files = files_by_component(&a);
        self.refresh_activity();
        self.arch.analysis = Some(a);
        self.arch.error = None;
        let len = self.arch.items().len();
        self.arch.pos.move_by(0, len);
        self.arch.select(0);
    }

    /// Asks for the badges of the changes on show that have none for their
    /// current target: the uncommitted changes here (again when `worktree`,
    /// as they move) and in linked worktrees, the branches, and the newest [`GuardState::max_checks`]
    /// commits, at most that many in one pass; the next pass follows when
    /// one is done.
    pub(super) fn request_badges(&mut self, worktree: bool) -> Vec<Effect> {
        let Some((model, _)) = &self.guardrails.model else {
            return Vec::new();
        };
        let model = Arc::clone(model);
        if worktree && let Some(w) = &self.feed.worktree {
            self.guardrails.checked.remove(&w.id);
        }
        // Uncommitted work, then every line of work, then only the newest
        // commits: older history is never checked.
        let branches = &self.branches.list.branches;
        let candidates = self
            .feed
            .worktree
            .iter()
            .chain(linked_changes(branches))
            .chain(branches.iter().filter_map(|b| b.changes.as_ref()))
            .chain(self.feed.commits.iter().take(self.guardrails.max_checks));
        let waiting: Vec<&Entry> = candidates
            .filter(|e| self.guardrails.checked.get(&e.id) != Some(&e.target))
            .collect();
        if self.guardrails.badging {
            // The pass under way may be checking what these were before
            // they moved: its answer for them is dropped.
            for e in waiting {
                self.guardrails.checked.remove(&e.id);
            }
            return Vec::new();
        }
        let entries: Vec<Entry> = waiting
            .into_iter()
            .take(self.guardrails.max_checks)
            .map(Entry::without_files)
            .collect();
        if entries.is_empty() {
            return Vec::new();
        }
        self.guardrails.badging = true;
        for e in &entries {
            self.guardrails.checked.insert(e.id.clone(), e.target);
        }
        vec![Effect::CheckEntries {
            entries,
            model,
            generation: self.guardrails.generation,
        }]
    }

    /// The branch list is about to become `new`: uncommitted work in linked
    /// worktrees that differs there is checked again, since its target
    /// stays the same however much it changes.
    pub(super) fn recheck_linked(&mut self, new: &[crate::git::branches::Branch]) {
        let old: HashMap<&str, &Entry> = linked_changes(&self.branches.list.branches)
            .map(|e| (e.id.as_str(), e))
            .collect();
        for e in linked_changes(new) {
            if old.get(e.id.as_str()) != Some(&e) {
                self.guardrails.checked.remove(&e.id);
            }
        }
    }

    /// Badges came for some changes.
    pub(super) fn on_entries_checked(
        &mut self,
        generation: u64,
        badges: Vec<EntryBadge>,
    ) -> Vec<Effect> {
        self.guardrails.badging = false;
        // Answers about an older model are dropped; `checked` was cleared
        // with it, so the next pass asks again.
        let badges = if generation == self.guardrails.generation {
            badges
        } else {
            Vec::new()
        };
        for b in badges {
            // A change that moved since it was sent is checked again; this
            // answer is about what it was.
            if self.guardrails.checked.get(&b.id) != Some(&b.target) {
                continue;
            }
            match b.badge {
                Some(badge) => self.guardrails.badges.insert(b.id, badge),
                None => self.guardrails.badges.remove(&b.id),
            };
        }
        // The next pass, if any change is still without a badge for its
        // target; the candidates are bounded, so this ends.
        self.request_badges(false)
    }

    /// The architecture check of the diff `key`, against the model of
    /// `generation`, came; it is dropped if the model has changed since.
    pub(super) fn on_change_checked(
        &mut self,
        key: u64,
        generation: u64,
        guard: Option<Box<Guard>>,
    ) -> Vec<Effect> {
        self.guardrails.checking.remove(&(key, generation));
        if generation != self.guardrails.generation {
            return Vec::new();
        }
        self.guardrails.guards.insert(key, guard);
        self.ground_explanations(key);
        Vec::new()
    }

    /// The model was written to `.vert/arch.toml`.
    pub(super) fn on_arch_exported(&mut self, result: Result<String, String>) -> Vec<Effect> {
        match result {
            Ok(path) => {
                self.notice = Some(format!("Wrote {path}; review and commit it yourself"));
                self.request_arch()
            }
            Err(why) => {
                self.notice = Some(format!("Couldn't write the model: {why}"));
                Vec::new()
            }
        }
    }

    /// The agent answered a question about the architecture.
    pub(super) fn on_arch_answered(
        &mut self,
        asked: Box<ArchQuestion>,
        result: Result<String, String>,
    ) -> Vec<Effect> {
        self.arch.asking = None;
        match result {
            Ok(answer) => {
                self.arch.answers.push((asked, answer));
                if self.tab == Tab::Arch {
                    let items = self.arch.items();
                    if let Some(i) = items
                        .iter()
                        .rposition(|it| matches!(it, ArchItem::Question(_)))
                    {
                        self.arch.pos.selected = i;
                        self.arch.pane = Pane::Outline;
                        self.arch.target = 0;
                        self.arch.scroll = 0;
                    }
                } else {
                    self.notice = Some(
                        "An answer about the architecture is ready on the Arch tab (5)".to_owned(),
                    );
                }
            }
            Err(why) => {
                self.notice = Some(format!(
                    "Couldn't answer: {}",
                    crate::highlight::sanitize(&why)
                ));
            }
        }
        Vec::new()
    }

    /// Keys of the Arch tab, after the keys every tab shares.
    pub(super) fn on_arch_key(&mut self, key: &KeyEvent) -> Vec<Effect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let committed = self
            .arch
            .analysis
            .as_ref()
            .is_some_and(|a| a.source == Source::Committed);
        let unread = self.arch.analysis.is_none();
        let a = &mut self.arch;
        let half = isize::try_from(half_page(a.height)).unwrap_or(1);
        let bottom = max_scroll(a.rows, a.height);
        let scroll = |a: &mut ArchState, delta: isize| {
            a.scroll = a.scroll.saturating_add_signed(delta).min(bottom);
        };
        match (key.code, a.pane) {
            // Until the read is done, there may be a model already.
            (KeyCode::Char('g'), _) if unread => self.notice = Some(self.arch.unread_notice()),
            // With a committed model there is nothing to describe: `g`
            // goes to the top, as everywhere else.
            (KeyCode::Char('g'), _) if !committed => return self.describe(),
            (KeyCode::Char('g') | KeyCode::Home, Pane::Detail) => a.select(isize::MIN),
            (KeyCode::Char('a'), _) => self.start_arch_question(),
            (KeyCode::Char('w'), _) => return self.export_arch(),
            (KeyCode::Char('f'), _) => self.fix_violation(),
            (KeyCode::Char('h') | KeyCode::Left, _) => a.pane = Pane::Outline,
            (KeyCode::Char('l') | KeyCode::Right, _) => a.pane = Pane::Detail,
            (KeyCode::Char('J'), _) => scroll(a, 1),
            (KeyCode::Char('K'), _) => scroll(a, -1),
            (KeyCode::Char('d'), _) if ctrl => scroll(a, half),
            (KeyCode::Char('u'), _) if ctrl => scroll(a, -half),
            (KeyCode::Enter | KeyCode::Char('o'), Pane::Outline) if !a.stops().is_empty() => {
                a.pane = Pane::Detail;
                a.target = 0;
            }
            (KeyCode::Enter | KeyCode::Char('o'), _) => return self.open_arch_stop(),
            (KeyCode::Char('j') | KeyCode::Down, Pane::Detail) => a.select(1),
            (KeyCode::Char('k') | KeyCode::Up, Pane::Detail) => a.select(-1),
            (KeyCode::Char('G') | KeyCode::End, Pane::Detail) => a.select(isize::MAX),
            (_, Pane::Outline) => {
                let before = a.pos.selected;
                let len = a.items().len();
                if a.pos.navigate(key, len) && a.pos.selected != before {
                    a.target = 0;
                    a.scroll = 0;
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// `⏎` on a stop: opens its file at its line.
    fn open_arch_stop(&mut self) -> Vec<Effect> {
        let stops = self.arch.stops();
        let Some(stop) = stops.get(self.arch.target) else {
            return Vec::new();
        };
        vec![Effect::OpenFile {
            path: stop.path.to_owned(),
            line: u32::try_from(stop.line).unwrap_or(1),
            marks: std::collections::BTreeSet::new(),
            root: None,
        }]
    }

    /// `f` on a boundary violation: drafts a fix of it in vert's checkout.
    fn fix_violation(&mut self) {
        let stops = self.arch.stops();
        let violation = (self.arch.pane == Pane::Detail)
            .then(|| stops.get(self.arch.target)?.violation)
            .flatten()
            .or(match stops.as_slice() {
                // From the outline, a boundary with one violation fixes it.
                [one] => one.violation,
                _ => None,
            })
            .cloned();
        let Some(v) = violation else {
            self.notice = Some("Select a boundary violation to fix (l for its list)".to_owned());
            return;
        };
        let entry = self
            .feed
            .worktree
            .clone()
            .unwrap_or_else(Entry::uncommitted);
        // No diff to quote: the place and the request say it all.
        let place = crate::fix::place(&v.path, u32::try_from(v.line).ok());
        self.start_draft(
            &entry,
            Some(place),
            String::new(),
            crate::fix::violation_request(&v),
            None,
        );
    }

    /// `w`: writes the model to `.vert/arch.toml`, after a `y` when that
    /// would replace the committed one, or might: the last read failed (a
    /// `.vert/arch.toml` that doesn't parse is still the user's file), or
    /// what is on screen is older than a read under way or still to come.
    /// While the agent describes the architecture there is a better model
    /// coming, and a written one would keep it out: it waits for that.
    fn export_arch(&mut self) -> Vec<Effect> {
        let Some(a) = &self.arch.analysis else {
            self.notice = Some(self.arch.unread_notice());
            return Vec::new();
        };
        if self.arch.describing.is_some() {
            self.notice = Some(
                "The agent is still describing the architecture: w writes its model once it is done"
                    .to_owned(),
            );
            return Vec::new();
        }
        let committed = matches!(self.guardrails.model, Some((_, Source::Committed)));
        if a.source == Source::Committed
            || committed
            || self.arch.error.is_some()
            || self.arch.loading()
            || self.arch.outdated
        {
            self.arch.confirm_export = true;
            return Vec::new();
        }
        vec![Effect::ExportArch {
            model: Box::new(a.model.clone()),
            replace: false,
        }]
    }

    /// Keys while asked whether to replace `.vert/arch.toml`.
    pub(super) fn on_export_confirm(&mut self, key: &KeyEvent) -> Vec<Effect> {
        self.arch.confirm_export = false;
        match (key.code, &self.arch.analysis) {
            (KeyCode::Char('y' | 'Y'), Some(a)) => {
                vec![Effect::ExportArch {
                    model: Box::new(a.model.clone()),
                    replace: true,
                }]
            }
            _ => Vec::new(),
        }
    }

    /// `a`: starts writing a question about the architecture.
    fn start_arch_question(&mut self) {
        if self.arch.analysis.is_none() {
            self.notice = Some(self.arch.unread_notice());
        } else if self.arch.asking.is_some() {
            self.notice = Some("The agent is still answering your last question".to_owned());
        } else if let Some(Err(why)) = &self.explain.agent {
            self.notice = Some(format!("Can't ask: {why}"));
        } else if self.explain.agent.is_none() {
            self.notice = Some("Can't ask: no agent is set up".to_owned());
        } else {
            self.arch.question = Some(String::new());
        }
    }

    /// Keys while a question about the architecture is being written.
    pub(super) fn on_arch_question_key(&mut self, key: &KeyEvent) -> Vec<Effect> {
        let Some(text) = self.arch.question.as_mut() else {
            return Vec::new();
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.arch.question = None,
            KeyCode::Enter => {
                let question = text.trim().to_owned();
                if question.is_empty() {
                    self.notice = Some("Write a question first".to_owned());
                    return Vec::new();
                }
                let Some(a) = &self.arch.analysis else {
                    return Vec::new();
                };
                let asked = ArchQuestion {
                    model: a.model.clone(),
                    report: a.report.clone(),
                    question,
                };
                self.arch.question = None;
                self.arch.asking = Some(self.now);
                return vec![Effect::AskArch(Box::new(asked))];
            }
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
}

#[cfg(test)]
mod tests;
