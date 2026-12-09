//! The deterministic architecture check: every import of every file
//! (or of the files a change touched) mapped to components and held
//! against the model's boundaries and allowed dependencies.
//!
//! Nothing here asks an agent: the same files and model always give the
//! same [`CheckReport`], offline and in milliseconds.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::model::{ArchModel, Matcher, ModelError, is_hidden_path};
use crate::ast::{self, FileFacts, Language, Sides, StructuralDelta, Symbol};
use crate::git::FileStatus;
use crate::git::diff::FileDiff;
use crate::labels::plural;

/// What kind of boundary a violation breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViolationKind {
    /// A dependency on a forbidden component.
    ForbiddenComponent,
    /// A forbidden import.
    ForbiddenImport,
}

/// A broken boundary, with the exact import that breaks it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Violation {
    /// The file.
    pub path: String,
    /// The import's 1-based line.
    pub line: usize,
    /// The boundary's id.
    pub rule: String,
    /// What it forbids that was used.
    pub kind: ViolationKind,
    /// The import as written.
    pub import: String,
    /// The component the file belongs to.
    pub from: String,
    /// The component the import points into, if internal.
    pub target: Option<String>,
    /// Why the boundary exists.
    pub reason: String,
}

/// What kind of drift between the model and the code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftKind {
    /// A dependency the component's `allow_components` doesn't list.
    UndeclaredEdge,
    /// A source file no component claims.
    UnmappedFile,
    /// A file several components claim.
    AmbiguousFile,
    /// An item a component `owns` that none of its files exports.
    MissingOwned,
    /// A file an invariant is `verified_by` that doesn't exist.
    MissingFile,
}

impl DriftKind {
    /// Short label for people.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::UndeclaredEdge => "undeclared dependency",
            Self::UnmappedFile => "unmapped file",
            Self::AmbiguousFile => "file in several components",
            Self::MissingOwned => "owned item missing",
            Self::MissingFile => "verifying file missing",
        }
    }
}

/// Where the code has moved away from the model.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Drift {
    /// What kind of drift.
    pub kind: DriftKind,
    /// The file it was seen in, if any.
    pub path: Option<String>,
    /// The line, if any.
    pub line: Option<usize>,
    /// The component it is about, if any.
    pub from: Option<String>,
    /// The other component, for an edge.
    pub to: Option<String>,
    /// The item it is about, for an owned item no file exports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    /// What it is, in words.
    pub detail: String,
}

/// How a public item changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiChangeKind {
    /// New.
    Added,
    /// Gone.
    Removed,
    /// Its signature changed.
    Changed,
}

/// A public item a change added, removed or changed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ApiChange {
    /// The file.
    pub path: String,
    /// How it changed.
    pub change: ApiChangeKind,
    /// The item (as it is now, or as it was when removed).
    pub symbol: Symbol,
    /// The component the file belongs to.
    pub component: Option<String>,
}

/// A dependency between two components, as the code has it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EdgeFact {
    /// The component that depends.
    pub from: String,
    /// The component depended on.
    pub to: String,
    /// How many imports make it.
    pub count: usize,
    /// Up to three files with such an import, as `path:line`.
    pub samples: Vec<String>,
    /// The first such import's file and line.
    #[serde(skip)]
    pub first: Option<(String, usize)>,
}

/// Most sample files kept per edge.
pub(super) const SAMPLES: usize = 3;

/// What a check found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckReport {
    /// Hard boundary violations (`forbid_components`, `forbid_imports`).
    pub violations: Vec<Violation>,
    /// Undeclared edges, unmapped or ambiguous files, missing owned items.
    pub drift: Vec<Drift>,
    /// Public items added, removed or changed (when checking a change).
    pub api_changes: Vec<ApiChange>,
    /// Actual component dependencies, with counts and samples.
    pub component_edges: Vec<EdgeFact>,
    /// Files checked that vert can't read structurally.
    pub unsupported_files: usize,
    /// Files checked, by language name.
    #[serde(default)]
    pub languages: BTreeMap<String, usize>,
    /// Files left out past `--arch-max-files`.
    #[serde(default)]
    pub skipped_files: usize,
    /// Files checked, by component.
    #[serde(default)]
    pub component_files: BTreeMap<String, usize>,
    /// Source files vert couldn't read or decode, and paths its walk
    /// couldn't list or doesn't follow (unreadable directories, links to
    /// directories or source files), so couldn't check.
    #[serde(default)]
    pub unread_files: Vec<String>,
}

impl CheckReport {
    /// Whether the check passes: no violations and, when `strict`, no
    /// drift and no source file left out past `--arch-max-files` (a check
    /// that didn't read everything can't vouch for it).
    #[must_use]
    pub fn passes(&self, strict: bool) -> bool {
        self.violations.is_empty() && (!strict || (self.drift.is_empty() && self.unchecked() == 0))
    }

    /// How many files and paths the check couldn't look at. With any, a
    /// clean report only speaks for what was read.
    #[must_use]
    pub const fn unchecked(&self) -> usize {
        self.skipped_files + self.unread_files.len()
    }

    /// `claim` (that nothing is wrong) as far as the check can make it:
    /// with a ✓ when it read everything, else with a `?` and saying so.
    #[must_use]
    pub fn clean_claim(&self, claim: &str) -> String {
        format!("{} {claim}{}", self.clean_mark(), self.clean_scope())
    }

    /// The mark of a check that found nothing wrong: ✓ only when it read
    /// everything.
    #[must_use]
    pub const fn clean_mark(&self) -> &'static str {
        if self.unchecked() == 0 { "✓" } else { "?" }
    }

    /// What a claim that nothing is wrong has to add.
    pub(super) const fn clean_scope(&self) -> &'static str {
        if self.unchecked() == 0 {
            ""
        } else {
            " in what was read"
        }
    }

    /// What the check couldn't look at, a sentence each: files past
    /// `--arch-max-files`, and source files it couldn't read.
    #[must_use]
    pub fn left_out(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.skipped_files > 0 {
            lines.push(format!(
                "{} left out past --arch-max-files",
                plural(self.skipped_files, "file")
            ));
        }
        if let Some(first) = self.unread_files.first() {
            lines.push(format!(
                "{} couldn't be read (not UTF-8 text, unreadable, or behind a link), so went unchecked (first: {first})",
                plural(self.unread_files.len(), "path")
            ));
        }
        lines
    }

    /// Records the source files that couldn't be read. An owned item may
    /// be in one of them, so missing owned items are not reported then.
    pub fn unread(&mut self, paths: Vec<String>) {
        if !paths.is_empty() {
            self.drift.retain(|d| d.kind != DriftKind::MissingOwned);
        }
        self.unread_files = paths;
    }

    /// Records that `skipped` files were left out past `--arch-max-files`.
    /// An owned item may be in one of them, so missing owned items are not
    /// reported then.
    pub fn truncated(&mut self, skipped: usize) {
        self.skipped_files = skipped;
        if skipped > 0 {
            self.drift.retain(|d| d.kind != DriftKind::MissingOwned);
        }
    }

    /// The violations of boundary `id`.
    pub fn violations_of<'a>(&'a self, id: &'a str) -> impl Iterator<Item = &'a Violation> + 'a {
        self.violations.iter().filter(move |v| v.rule == id)
    }
}

/// Whether `import` is what `pattern` forbids: the same, or something
/// inside it. A pattern matches the import itself and any import that
/// continues it after a `::` or `/`, so `std::fs` matches `std::fs` and
/// `std::fs::File` (not `std::fsx`), `net/http` matches `net/http/httptest`,
/// and `fs` matches `fs/promises`. Node's `node:` prefix and Rust's
/// leading `::` are ignored on both sides, so `node:fs` and `fs` are the
/// same, as are `::std::fs` and `std::fs`.
///
/// ```
/// use vert::arch::check::import_matches;
/// assert!(import_matches("std::fs", "std::fs::File"));
/// assert!(!import_matches("std::fs", "std::fsx"));
/// assert!(import_matches("node:fs", "fs/promises"));
/// assert!(import_matches("fs", "node:fs"));
/// assert!(!import_matches("net/http", "net"));
/// ```
#[must_use]
pub fn import_matches(pattern: &str, import: &str) -> bool {
    let strip = |s: &str| {
        let s = s.trim();
        let s = s.strip_prefix("node:").unwrap_or(s);
        s.strip_prefix("::").unwrap_or(s).to_owned()
    };
    let (pattern, import) = (strip(pattern), strip(import));
    if pattern.is_empty() {
        return false;
    }
    import == pattern
        || import
            .strip_prefix(&pattern)
            .is_some_and(|rest| rest.starts_with("::") || rest.starts_with('/'))
}

/// What a check has gathered so far.
#[derive(Debug, Default)]
struct Pass {
    report: CheckReport,
    edges: BTreeMap<(String, String), EdgeFact>,
    exported: BTreeMap<String, BTreeSet<String>>,
}

/// A model ready to check files with.
#[derive(Debug, Clone)]
pub struct Checker<'m> {
    model: &'m ArchModel,
    matcher: Matcher,
}

impl<'m> Checker<'m> {
    /// Compiles `model`'s globs.
    ///
    /// # Errors
    /// [`ModelError`] when a glob doesn't compile.
    pub fn new(model: &'m ArchModel) -> Result<Self, ModelError> {
        Ok(Self {
            model,
            matcher: Matcher::new(model)?,
        })
    }

    /// The model.
    #[must_use]
    pub const fn model(&self) -> &ArchModel {
        self.model
    }

    /// The compiled globs.
    #[must_use]
    pub const fn matcher(&self) -> &Matcher {
        &self.matcher
    }

    /// What each component's files export, by every name an `owns` entry
    /// can use, the way a check counts it: ignored files and files in no
    /// component left out.
    #[must_use]
    pub fn exported(&self, files: &[(String, FileFacts)]) -> BTreeMap<String, BTreeSet<String>> {
        let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (path, facts) in files {
            if self.matcher.is_ignored(path) {
                continue;
            }
            if let Some(place) = self.matcher.place(path) {
                out.entry(place.component)
                    .or_default()
                    .extend(exported_names(facts));
            }
        }
        out
    }

    /// The component a resolved import `target` (a file or directory)
    /// points into.
    #[must_use]
    pub fn target_component(&self, repo: &ast::Repo, target: &str) -> Option<String> {
        self.matcher.component_of(target).or_else(|| {
            repo.is_dir(target)
                .then(|| repo.representative(target))
                .flatten()
                .and_then(|file| self.matcher.component_of(&file))
        })
    }

    /// Checks `files` (each with its facts). With `whole`, they are the
    /// whole repository, so owned items and verifying files are looked
    /// for too.
    #[must_use]
    pub fn check(
        &self,
        repo: &ast::Repo,
        files: &[(String, FileFacts)],
        whole: bool,
    ) -> CheckReport {
        let mut pass = Pass::default();
        for (path, facts) in files {
            self.check_file(repo, path, facts, &mut pass);
        }
        let Pass {
            mut report,
            edges,
            exported,
        } = pass;
        report.drift.extend(self.undeclared(&edges));
        if whole {
            self.check_whole(repo, &exported, &mut report);
        }
        report.component_edges = edges.into_values().collect();
        report.violations.sort();
        report.drift.sort();
        report
    }

    /// Adds what one file holds to `pass`.
    fn check_file(&self, repo: &ast::Repo, path: &str, facts: &FileFacts, pass: &mut Pass) {
        let report = &mut pass.report;
        if self.matcher.is_ignored(path) {
            return;
        }
        let Some(language) = facts.language else {
            report.unsupported_files += 1;
            return;
        };
        *report
            .languages
            .entry(language.name().to_owned())
            .or_default() += 1;
        let Some(place) = self.matcher.place(path) else {
            // Tests outside every component are expected.
            if !self.matcher.is_test(path) {
                report.drift.push(Drift {
                    kind: DriftKind::UnmappedFile,
                    path: Some(path.to_owned()),
                    line: None,
                    from: None,
                    to: None,
                    item: None,
                    detail: format!("{path} belongs to no component"),
                });
            }
            return;
        };
        let from = place.component.clone();
        *report.component_files.entry(from.clone()).or_default() += 1;
        if !place.also.is_empty() {
            report.drift.push(Drift {
                kind: DriftKind::AmbiguousFile,
                path: Some(path.to_owned()),
                line: None,
                from: Some(from.clone()),
                to: None,
                item: None,
                detail: format!(
                    "{path} is in {from}, and also matches {}",
                    place.also.join(", ")
                ),
            });
        }
        pass.exported
            .entry(from.clone())
            .or_default()
            .extend(exported_names(facts));
        let test_file = self.matcher.is_test(path);
        for import in &facts.imports {
            let test = test_file || import.in_test;
            let to = import
                .resolved
                .as_deref()
                .and_then(|t| self.target_component(repo, t));
            if let Some(to) = to.as_ref().filter(|to| **to != from && !test) {
                let edge = pass
                    .edges
                    .entry((from.clone(), to.clone()))
                    .or_insert_with(|| EdgeFact {
                        from: from.clone(),
                        to: to.clone(),
                        count: 0,
                        samples: Vec::new(),
                        first: Some((path.to_owned(), import.line)),
                    });
                edge.count += 1;
                if edge.samples.len() < SAMPLES {
                    edge.samples.push(format!("{path}:{}", import.line));
                }
            }
            for b in self
                .model
                .boundaries
                .iter()
                .filter(|b| b.from == from && (b.include_tests || !test))
            {
                let violation = |kind| Violation {
                    path: path.to_owned(),
                    line: import.line,
                    rule: b.id.clone(),
                    kind,
                    import: import.raw.clone(),
                    from: from.clone(),
                    target: to.clone(),
                    reason: b.reason.clone(),
                };
                if to.as_ref().is_some_and(|t| b.forbid_components.contains(t)) {
                    pass.report
                        .violations
                        .push(violation(ViolationKind::ForbiddenComponent));
                }
                if b.forbid_imports
                    .iter()
                    .any(|p| import_matches(p, &import.raw))
                {
                    pass.report
                        .violations
                        .push(violation(ViolationKind::ForbiddenImport));
                }
            }
        }
    }

    /// Drift for each dependency a component's `allow_components` doesn't
    /// list.
    fn undeclared(&self, edges: &BTreeMap<(String, String), EdgeFact>) -> Vec<Drift> {
        edges
            .values()
            .filter(|edge| {
                self.model
                    .components
                    .get(&edge.from)
                    .and_then(|c| c.allow_components.as_ref())
                    .is_some_and(|allowed| !allowed.contains(&edge.to))
            })
            .map(|edge| {
                let (path, line) = edge.first.clone().unzip();
                Drift {
                    kind: DriftKind::UndeclaredEdge,
                    path,
                    line,
                    from: Some(edge.from.clone()),
                    to: Some(edge.to.clone()),
                    item: None,
                    detail: format!(
                        "{} depends on {}, which its allow_components doesn't list ({} imports)",
                        edge.from, edge.to, edge.count
                    ),
                }
            })
            .collect()
    }

    /// Owned items and verifying files, which only a whole-repository
    /// check can judge.
    fn check_whole(
        &self,
        repo: &ast::Repo,
        exported: &BTreeMap<String, BTreeSet<String>>,
        report: &mut CheckReport,
    ) {
        for (name, c) in &self.model.components {
            for owned in &c.owns {
                if !exported
                    .get(name)
                    .is_some_and(|names| names.contains(owned))
                {
                    report.drift.push(Drift {
                        kind: DriftKind::MissingOwned,
                        path: None,
                        line: None,
                        from: Some(name.clone()),
                        to: None,
                        item: Some(owned.clone()),
                        detail: format!("{name} owns {owned}, but none of its files exports it"),
                    });
                }
            }
        }
        for i in &self.model.invariants {
            for file in i.verified_by.iter().filter(|f| !repo.is_file(f)) {
                report.drift.push(Drift {
                    kind: DriftKind::MissingFile,
                    path: Some(file.clone()),
                    line: None,
                    from: None,
                    to: None,
                    item: None,
                    detail: format!(
                        "invariant {} is verified by {file}, which doesn't exist",
                        i.id
                    ),
                });
            }
        }
    }

    /// What [`walk`] finds at `root` with this model: listed once for all
    /// the changes checked there.
    #[must_use]
    pub fn walk(&self, root: &Path) -> Walk {
        walk(root, &self.matcher)
    }

    /// Checks only the files a change touched, as they are after it, and
    /// lists the public items it added, removed or changed. `walk` is
    /// [`Checker::walk`] of `repo`'s root.
    #[must_use]
    pub fn check_change(
        &self,
        repo: &ast::Repo,
        walk: &Walk,
        files: &[FileDiff],
        sides: &dyn Sides,
    ) -> (CheckReport, StructuralDelta) {
        // The files the whole-repository walk reads, nothing else. A file
        // the checkout doesn't hold (deleted, or added by a branch or
        // commit that isn't checked out) can't be asked about, so its path
        // decides: not hidden, and not in `ignore_paths`.
        // A changed file behind a link or an unreadable directory goes
        // unchecked, and says so.
        let hidden = |path: &str| {
            walk.unlisted
                .iter()
                .any(|u| path == u || path.starts_with(&format!("{u}/")))
        };
        let mut unread: Vec<String> = files
            .iter()
            .filter(|f| f.stat.status != FileStatus::Deleted && hidden(&f.stat.path))
            .map(|f| f.stat.path.clone())
            .collect();
        let files: Vec<FileDiff> = files
            .iter()
            .filter(|f| {
                let path = &f.stat.path;
                if walk.files.binary_search(path).is_ok() {
                    true
                } else if f.stat.status == FileStatus::Deleted
                    || std::fs::symlink_metadata(repo.root().join(path)).is_err()
                {
                    !is_hidden_path(path) && !self.matcher.is_ignored(path)
                } else {
                    false
                }
            })
            .cloned()
            .collect();
        let mut touched: Vec<(String, FileFacts)> = Vec::new();
        for f in files
            .iter()
            .filter(|f| f.stat.status != FileStatus::Deleted)
        {
            let path = f.stat.path.clone();
            if Language::of(&path).is_none() {
                touched.push((path, FileFacts::default()));
            } else if let Some(text) = sides.after(&path) {
                let facts = repo.facts(&path, &text);
                touched.push((path, facts));
            } else {
                unread.push(path);
            }
        }
        // An old side that isn't text (a deleted Latin-1 file, say) hides
        // the items the change removed: unread too.
        for f in files.iter().filter(|f| f.stat.status != FileStatus::Added) {
            let old = f.stat.old_path.as_deref().unwrap_or(&f.stat.path);
            if Language::of(old).is_some()
                && sides.knows_old()
                && !unread.iter().any(|u| u == old)
                && sides.before(old).is_none()
            {
                unread.push(old.to_owned());
            }
        }
        let mut report = self.check(repo, &touched, false);
        report.unread(unread.clone());
        // Each new side is parsed once, here; an unread side has no delta.
        let read: Vec<FileDiff> = files
            .into_iter()
            .filter(|f| {
                let old = f.stat.old_path.as_ref().unwrap_or(&f.stat.path);
                !unread.contains(&f.stat.path) && !unread.contains(old)
            })
            .collect();
        let after = |path: &str| {
            touched
                .iter()
                .find(|(p, _)| p == path)
                .map(|(_, facts)| facts.clone())
        };
        let delta = ast::delta_with(repo, &read, sides, &after);
        let component = |path: &str| self.matcher.component_of(path);
        let change = |path: &String, change, symbol: &Symbol| ApiChange {
            path: path.clone(),
            change,
            symbol: symbol.clone(),
            component: component(path),
        };
        report.api_changes = delta
            .added_symbols
            .iter()
            .map(|(p, s)| change(p, ApiChangeKind::Added, s))
            .chain(
                delta
                    .removed_symbols
                    .iter()
                    .map(|(p, s)| change(p, ApiChangeKind::Removed, s)),
            )
            .chain(
                delta
                    .changed_symbols
                    .iter()
                    .map(|(p, _, s)| change(p, ApiChangeKind::Changed, s)),
            )
            .filter(|c| !self.matcher.is_ignored(&c.path))
            .collect();
        report.api_changes.sort();
        (report, delta)
    }
}

/// The names an `owns` entry can use for what `facts` exports: each
/// item's full name, and the part after its last `::` or `.`.
pub fn exported_names(facts: &FileFacts) -> impl Iterator<Item = String> + '_ {
    facts.exports.iter().flat_map(|s| {
        let last = s.name.rsplit(['.', ':']).next().unwrap_or_default();
        [s.name.clone(), last.to_owned()]
    })
}

/// `files` with at most `max` of those vert reads, and how many of those
/// were left out.
#[must_use]
pub fn cap(mut files: Vec<String>, max: usize) -> (Vec<String>, usize) {
    let mut read = 0;
    let mut skipped = 0;
    files.retain(|f| {
        if ast::Language::of(f).is_none() {
            return true;
        }
        read += 1;
        let keep = read <= max;
        skipped += usize::from(!keep);
        keep
    });
    (files, skipped)
}

/// Every file a check may read in the repository at `root`, in name
/// order: what `ignore::WalkBuilder` walks by default (no hidden files,
/// nothing `.gitignore`d or in an `.ignore` file) and `matcher` doesn't
/// ignore. The answer to which files a check reads, for the whole
/// repository and for a change alike; only for a file the checkout doesn't
/// hold does [`Checker::check_change`] go by its path.
#[must_use]
pub fn walk(root: &Path, matcher: &Matcher) -> Walk {
    let relative = |p: &Path| {
        p.strip_prefix(root)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
    };
    let mut out = Walk::default();
    // The rule for hidden files is vert's own, as a file that isn't checked
    // out has to be judged by it too.
    let files = ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|e| e.depth() == 0 || !e.file_name().to_str().is_some_and(is_hidden_path))
        .build();
    for entry in files {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                // A directory or file it couldn't open: a check can't vouch
                // for what it never listed.
                let path = error_path(&e)
                    .and_then(relative)
                    .unwrap_or_else(|| e.to_string());
                if !matcher.is_ignored(&path) {
                    out.unlisted.push(path);
                }
                continue;
            }
        };
        let Some(path) = relative(entry.path()).filter(|p| !matcher.is_ignored(p)) else {
            continue;
        };
        match entry.file_type() {
            Some(t) if t.is_file() => out.files.push(path),
            // Links aren't followed: one to a directory or a source file
            // hides code from the check.
            Some(t)
                if t.is_symlink()
                    && (entry.path().is_dir() || ast::Language::of(&path).is_some()) =>
            {
                out.unlisted.push(path);
            }
            _ => {}
        }
    }
    out.files.sort();
    out.unlisted.sort();
    out
}

/// What [`walk`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Walk {
    /// The files a check reads, in name order.
    pub files: Vec<String>,
    /// Paths it couldn't list or doesn't follow: unreadable directories,
    /// and links to directories or source files.
    pub unlisted: Vec<String>,
}

/// The path an `ignore` walk error is about, if it names one.
fn error_path(e: &ignore::Error) -> Option<&Path> {
    match e {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            error_path(err)
        }
        _ => None,
    }
}

/// Reads every file of `files` (paths in `repo`) that vert understands.
#[must_use]
pub fn scan(repo: &ast::Repo, files: &[String]) -> (Vec<(String, FileFacts)>, Vec<String>) {
    let mut read = Vec::with_capacity(files.len());
    let mut unread = Vec::new();
    for p in files {
        match repo.read_facts(p) {
            Some(facts) => read.push((p.clone(), facts)),
            None => unread.push(p.clone()),
        }
    }
    (read, unread)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_matcher() -> Matcher {
        Matcher::new(&ArchModel::default()).expect("matcher")
    }

    #[test]
    fn ignored_files_are_neither_read_nor_counted() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("vendor")).expect("mkdir");
        for f in ["vendor/a.go", "vendor/b.go", "x.d.ts", "main.go"] {
            std::fs::write(dir.path().join(f), "x").expect("write");
        }
        let (files, skipped) = cap(walk(dir.path(), &default_matcher()).files, 1);
        assert_eq!((files, skipped), (vec!["main.go".to_owned()], 0));
    }

    #[test]
    fn only_files_vert_reads_count_toward_the_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        for f in ["a.json", "b.rs", "c.json", "d.go", "e.ts", "f.md"] {
            std::fs::write(dir.path().join(f), "x").expect("write");
        }
        let (files, skipped) = cap(walk(dir.path(), &default_matcher()).files, 2);
        assert_eq!(files, ["a.json", "b.rs", "c.json", "d.go", "f.md"]);
        assert_eq!(skipped, 1);
        let mut report = CheckReport::default();
        assert!(report.passes(true));
        report.truncated(skipped);
        assert!(report.passes(false), "a truncated scan fails only --strict");
        assert!(!report.passes(true));
    }

    #[test]
    fn a_truncated_scan_reports_no_missing_owned_items() {
        let drift = |kind| Drift {
            kind,
            path: None,
            line: None,
            from: None,
            to: None,
            item: None,
            detail: String::new(),
        };
        let mut report = CheckReport {
            drift: vec![
                drift(DriftKind::MissingOwned),
                drift(DriftKind::UnmappedFile),
            ],
            ..CheckReport::default()
        };
        report.truncated(0);
        assert_eq!(report.drift.len(), 2);
        report.truncated(3);
        assert_eq!(report.skipped_files, 3);
        assert_eq!(report.drift, [drift(DriftKind::UnmappedFile)]);
    }
    use crate::ast::{Import, SymbolKind};

    const MODEL: &str = r#"
version = 1
[components.app]
paths = ["src/app.rs", "src/app/**"]
owns = ["App", "Ghost"]
allow_components = ["ui"]
[components.ui]
paths = ["src/ui/**"]
[components.jobs]
paths = ["src/job?.rs"]
[components.lib]
paths = ["src/lib.rs", "src/jo?s.rs"]
[[boundaries]]
id = "no-io-in-app"
from = "app"
forbid_components = ["jobs"]
forbid_imports = ["std::fs", "git2"]
reason = "pure"
[[boundaries]]
id = "tests-too"
from = "ui"
forbid_imports = ["std::net"]
include_tests = true
[[invariants]]
id = "i"
rule = "r"
verified_by = ["src/app.rs", "src/missing.rs"]
"#;

    fn import(raw: &str, resolved: Option<&str>, line: usize, in_test: bool) -> Import {
        Import {
            raw: raw.to_owned(),
            resolved: resolved.map(str::to_owned),
            line,
            in_test,
        }
    }

    fn rust(imports: Vec<Import>, exports: &[&str]) -> FileFacts {
        FileFacts {
            language: Some(Language::Rust),
            imports,
            exports: exports
                .iter()
                .map(|n| Symbol {
                    kind: SymbolKind::Type,
                    name: (*n).to_owned(),
                    signature: String::new(),
                    line: 1,
                })
                .collect(),
            tests: Vec::new(),
        }
    }

    fn repo_dir() -> (tempfile::TempDir, ast::Repo) {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("src")).expect("mkdir");
        std::fs::write(dir.path().join("src/app.rs"), "").expect("write");
        let repo = ast::Repo::new(dir.path());
        (dir, repo)
    }

    #[test]
    fn imports_match_by_prefix_on_separators() {
        assert!(import_matches("std::fs", "std::fs"));
        assert!(import_matches("std::fs", "std::fs::File"));
        assert!(!import_matches("std::fs", "std::fsx"));
        assert!(!import_matches("std::fs::File", "std::fs"));
        assert!(import_matches("net/http", "net/http/httptest"));
        assert!(!import_matches("net/http", "net/https"));
        assert!(import_matches("node:fs", "fs"));
        assert!(import_matches("fs", "node:fs/promises"));
        assert!(import_matches("git2", "git2::Oid"));
        assert!(!import_matches("", "x"));
        assert!(!import_matches("react", "react-dom"));
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one fixture, checked field by field")]
    fn finds_violations_edges_and_drift() {
        let model = ArchModel::from_toml(MODEL).expect("model");
        let checker = Checker::new(&model).expect("checker");
        let (_d, repo) = repo_dir();
        let files = vec![
            (
                "src/app.rs".to_owned(),
                rust(
                    vec![
                        import("std::fs::read", None, 3, false),
                        import("crate::jobs::run", Some("src/jobs.rs"), 4, false),
                        import("crate::ui::draw", Some("src/ui/mod.rs"), 5, false),
                        import("crate::ui::x", Some("src/ui/mod.rs"), 6, false),
                        import("crate::lib", Some("src/lib.rs"), 7, false),
                        import("git2::Oid", None, 8, true),
                    ],
                    &["App"],
                ),
            ),
            (
                "src/app/tests.rs".to_owned(),
                rust(vec![import("std::fs", None, 1, false)], &[]),
            ),
            (
                "src/ui/mod.rs".to_owned(),
                rust(vec![import("std::net::TcpStream", None, 2, true)], &[]),
            ),
            ("src/jobs.rs".to_owned(), rust(Vec::new(), &[])),
            (
                "web/x.ts".to_owned(),
                FileFacts {
                    language: Some(Language::TypeScript),
                    ..FileFacts::default()
                },
            ),
            ("README.md".to_owned(), FileFacts::default()),
            ("Cargo.lock".to_owned(), FileFacts::default()),
        ];
        let report = checker.check(&repo, &files, true);
        let found: Vec<(&str, usize, &str, ViolationKind)> = report
            .violations
            .iter()
            .map(|v| (v.path.as_str(), v.line, v.rule.as_str(), v.kind))
            .collect();
        assert_eq!(
            found,
            [
                (
                    "src/app.rs",
                    3,
                    "no-io-in-app",
                    ViolationKind::ForbiddenImport
                ),
                (
                    "src/app.rs",
                    4,
                    "no-io-in-app",
                    ViolationKind::ForbiddenComponent
                ),
                (
                    "src/ui/mod.rs",
                    2,
                    "tests-too",
                    ViolationKind::ForbiddenImport
                ),
            ],
            "test code is skipped unless the boundary includes it"
        );
        assert_eq!(report.violations[1].target.as_deref(), Some("jobs"));
        assert_eq!(report.violations[0].reason, "pure");
        let edges: Vec<(&str, &str, usize)> = report
            .component_edges
            .iter()
            .map(|e| (e.from.as_str(), e.to.as_str(), e.count))
            .collect();
        assert_eq!(
            edges,
            [("app", "jobs", 1), ("app", "lib", 1), ("app", "ui", 2)]
        );
        assert_eq!(
            report.component_edges[2].samples,
            ["src/app.rs:5", "src/app.rs:6"]
        );
        let drift: Vec<(DriftKind, Option<&str>)> = report
            .drift
            .iter()
            .map(|d| (d.kind, d.path.as_deref()))
            .collect();
        assert_eq!(
            drift,
            [
                (DriftKind::UndeclaredEdge, Some("src/app.rs")),
                (DriftKind::UndeclaredEdge, Some("src/app.rs")),
                (DriftKind::UnmappedFile, Some("web/x.ts")),
                (DriftKind::AmbiguousFile, Some("src/jobs.rs")),
                (DriftKind::MissingOwned, None),
                (DriftKind::MissingFile, Some("src/missing.rs")),
            ]
        );
        assert!(report.drift[4].detail.contains("Ghost"));
        assert_eq!(report.drift[0].line, Some(4));
        assert_eq!(report.unsupported_files, 1, "ignored files don't count");
        assert_eq!(report.languages["Rust"], 4);
        assert_eq!(report.component_files["app"], 2);
        assert!(!report.passes(false));
        assert_eq!(report.violations_of("tests-too").count(), 1);
        for kind in [
            DriftKind::UndeclaredEdge,
            DriftKind::UnmappedFile,
            DriftKind::AmbiguousFile,
            DriftKind::MissingOwned,
            DriftKind::MissingFile,
        ] {
            assert_ne!(kind.label(), "");
        }

        let clean = checker.check(&repo, &files[5..], false);
        assert!(clean.passes(true), "{clean:?}");
        let partial = checker.check(&repo, &files[..1], false);
        assert!(
            partial
                .drift
                .iter()
                .all(|d| d.kind == DriftKind::UndeclaredEdge),
            "owned items need the whole repo"
        );
        assert!(
            CheckReport {
                drift: partial.drift.clone(),
                ..CheckReport::default()
            }
            .passes(false)
        );
        assert!(
            !CheckReport {
                drift: partial.drift,
                ..CheckReport::default()
            }
            .passes(true)
        );
        assert!(checker.model().components.contains_key("app"));
        assert!(checker.matcher().is_test("tests/x.rs"));
    }

    #[test]
    fn package_directories_map_through_their_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join("internal/store")).expect("mkdir");
        std::fs::write(dir.path().join("internal/store/store.go"), "package store").expect("write");
        let model = ArchModel::from_toml(
            "version = 1\n[components.store]\npaths = [\"internal/store/**\"]\n[components.cmd]\npaths = [\"cmd/**\"]\n[[boundaries]]\nid = \"b\"\nfrom = \"cmd\"\nforbid_components = [\"store\"]\n",
        )
        .expect("model");
        let checker = Checker::new(&model).expect("checker");
        let repo = ast::Repo::new(dir.path());
        let files = vec![(
            "cmd/main.go".to_owned(),
            FileFacts {
                language: Some(Language::Go),
                imports: vec![import("x/internal/store", Some("internal/store"), 4, false)],
                ..FileFacts::default()
            },
        )];
        let report = checker.check(&repo, &files, false);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(report.violations[0].target.as_deref(), Some("store"));
    }

    #[test]
    fn lists_repository_files_without_ignored_ones() {
        let t = crate::git::testutil::TestRepo::new();
        // Hidden files stay out even when .gitignore asks for one back.
        t.write(".gitignore", "target/\n!.storybook\n");
        t.write(".storybook/preview.ts", "");
        t.write("src/.hidden.rs", "");
        t.write("src/a.rs", "");
        t.write("src/b.rs", "");
        t.write("target/x.rs", "");
        let (files, skipped) = cap(walk(t.path(), &default_matcher()).files, 10);
        assert_eq!(files, ["src/a.rs", "src/b.rs"]);
        assert_eq!(skipped, 0);
        let (one, skipped) = cap(walk(t.path(), &default_matcher()).files, 1);
        assert_eq!((one.len(), skipped), (1, 1));
    }
}
