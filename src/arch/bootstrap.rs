//! Making an architecture model for a repository that has none.
//!
//! [`skeleton`] infers one offline from the files alone: components from
//! the top-level modules (split further while one of them holds most of
//! the code), with no rules. [`Survey::refine`] then asks the explaining agent,
//! read-only, once: it gets the skeleton, the real dependency graph, the
//! main public items of each component and the README and agent notes, and
//! answers with roles, flows, boundaries, invariants and decisions.
//! [`from_agent`] checks that answer against the repository before
//! anything is kept: globs that match no file, unknown components and
//! items, missing files and boundaries the code already breaks are dropped,
//! and files the answer leaves out keep their skeleton component.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use serde::Deserialize;

use super::check::{CheckReport, Checker};
use super::model::{ArchModel, Boundary, Component, Decision, Flow, Invariant, Matcher, literal};
use super::{RepoFiles, Settings};
use crate::ast::{self, FileFacts};
use crate::explain::agent::{self, Access, Groups};
use crate::explain::{Explainer, extract_json, snippet};
use crate::labels::module_of;

/// Bumped whenever the prompt changes.
const PROMPT_VERSION: &str = "vert-arch-1";
/// Stop splitting the largest module once it holds at most this share of
/// the code, in percent.
const SPLIT_SHARE: usize = 40;
/// A module with fewer files than this is never split.
const SPLIT_MIN_FILES: usize = 4;
/// Most components a skeleton has.
const MAX_COMPONENTS: usize = 40;
/// Public items listed per component in the prompt.
const ITEMS_PER_COMPONENT: usize = 15;
/// File stems that stand for the directory they are in.
const ROOT_STEMS: [&str; 5] = ["mod", "index", "lib", "main", "__init__"];
/// Documents the agent reads first, in order.
const DOCS: [&str; 4] = ["README.md", "AGENTS.md", "CLAUDE.md", "ARCHITECTURE.md"];

/// Files that are code: understood, not ignored and not tests.
fn code<'f>(files: &'f [(String, FileFacts)], matcher: &Matcher) -> Vec<&'f str> {
    files
        .iter()
        .filter(|(p, f)| f.language.is_some() && !matcher.is_ignored(p) && !matcher.is_test(p))
        .map(|(p, _)| p.as_str())
        .collect()
}

/// The group a file under `key` moves to when `key` is split: the next
/// directory or file stem below it, or `key` itself for the file named
/// after it (`src/app.rs` for `src/app`) or a root file (`mod.rs`).
fn sub_key(key: &str, path: &str) -> String {
    let rel = if key == "." {
        Some(path)
    } else {
        path.strip_prefix(&format!("{key}/"))
    };
    let Some(rel) = rel else {
        return key.to_owned();
    };
    let mut parts = rel.split('/');
    let first = parts.next().unwrap_or_default();
    let base = if key == "." {
        String::new()
    } else {
        format!("{key}/")
    };
    if parts.next().is_some() {
        return format!("{base}{first}");
    }
    let stem = first.split('.').next().unwrap_or(first);
    if ROOT_STEMS.contains(&stem) {
        key.to_owned()
    } else {
        format!("{base}{stem}")
    }
}

/// A model inferred from the files alone: components from the modules at
/// `depth` (see [`module_of`]), the largest split while it holds most of
/// the code. It has no rules; [`Survey::refine`] adds
/// them.
#[must_use]
pub fn skeleton(files: &[(String, FileFacts)], depth: usize) -> ArchModel {
    let base = ArchModel::default();
    let Ok(matcher) = Matcher::new(&base) else {
        return base;
    };
    let code = code(files, &matcher);
    let mut groups: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for path in &code {
        groups.entry(module_of(path, depth)).or_default().push(path);
    }
    while groups.len() < MAX_COMPONENTS {
        let Some((key, members)) = groups.iter().max_by_key(|(_, m)| m.len()) else {
            break;
        };
        if members.len() < SPLIT_MIN_FILES || members.len() * 100 <= code.len() * SPLIT_SHARE {
            break;
        }
        let mut split: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for path in members {
            split.entry(sub_key(key, path)).or_default().push(path);
        }
        if split.len() < 2 {
            break;
        }
        let key = key.clone();
        groups.remove(&key);
        groups.extend(split);
    }
    let mut model = base;
    for (key, members) in groups {
        let mut paths: BTreeSet<String> = BTreeSet::new();
        for path in members {
            // A root file of the group (`src/lib.rs` for `src`) or the
            // file named after it (`src/app.rs`) is listed on its own;
            // anything else under it by the directory.
            if key == "." || sub_key(&key, path) == key {
                paths.insert(literal(path));
            } else {
                paths.insert(format!("{}/**", literal(&key)));
            }
        }
        // A file under the directory glob needs no entry of its own.
        let tree = format!("{}/**", literal(&key));
        if paths.contains(&tree) {
            let under = format!("{}/", literal(&key));
            paths.retain(|p| !p.starts_with(&under) || *p == tree);
        }
        let short = key
            .rsplit('/')
            .next()
            .filter(|s| *s != ".")
            .unwrap_or("root");
        let mut taken: BTreeSet<String> = model.components.keys().cloned().collect();
        let name = if taken.contains(&slug(short)) {
            unique(&key, &mut taken)
        } else {
            slug(short)
        };
        model.components.insert(
            name,
            Component {
                paths: paths.into_iter().collect(),
                ..Component::default()
            },
        );
    }
    model
}

/// `text` as an identifier: lower case, with anything but letters,
/// digits, `_` and `.` turned into `-`.
fn slug(text: &str) -> String {
    let s: String = text
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '.' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s.trim_matches('-').to_owned();
    if s.is_empty() {
        "component".to_owned()
    } else {
        s
    }
}

const INSTRUCTIONS: &str = r#"You are helping a person understand the architecture of the repository in the current directory, so they can keep agent-written changes from eroding its design. You may read files to understand it. Do not modify anything.

Below is a skeleton of its components inferred from the file layout, the dependencies between them as the code has them, and the main public items of each. Refine it into an architecture model.

Answer with ONLY one JSON object, no prose and no code fences, in this shape:
{
  "components": [{"name": "string", "paths": ["glob"], "role": "string", "owns": ["item name"], "allow_components": ["component name"]}],
  "flows": [{"id": "string", "steps": ["component name"], "summary": "string"}],
  "boundaries": [{"id": "string", "from": "component name", "forbid_components": ["component name"], "forbid_imports": ["import prefix"], "reason": "string"}],
  "invariants": [{"id": "string", "scope": ["component name"], "rule": "string", "verified_by": ["file path"]}],
  "decisions": [{"id": "string", "summary": "string"}]
}

Rules:
- components: 3 to 15, covering the code. Paths are globs over repository paths: `*` stays in one directory, `**` crosses them. Keep the skeleton's grouping unless a different one is clearly truer; regroup by responsibility, not by file type. role is one plain sentence. owns lists up to 5 central items from the public items listed. allow_components lists every component it depends on now, so new dependencies stand out later; leave it out for components that may depend on anything.
- flows: up to 5 paths a typical request or event takes through the components, in order.
- boundaries: up to 8 dependency rules the code follows today and should keep, e.g. a pure core that must not import I/O, or a UI that must not reach storage. Only propose rules the dependencies below already satisfy. forbid_imports are import prefixes as written in the code (`std::fs`, `net/http`, `fs`).
- invariants: up to 8 properties changes must keep, each with the test files that check it when there are some.
- decisions: up to 8 design decisions worth knowing before changing the code, each one sentence with its reason.
- Ids are short kebab-case. Use only component names you define. Do not invent files."#;

/// The prompt asking to refine `skeleton`, given the repository's
/// `files`, what a check of the skeleton found, and `docs`
/// (name, text), all within `budget` bytes of documents.
#[must_use]
pub fn prompt(
    skeleton: &ArchModel,
    files: &[(String, FileFacts)],
    report: &CheckReport,
    docs: &[(String, String)],
    budget: usize,
) -> String {
    let mut out = format!(
        "{PROMPT_VERSION}\n\n{INSTRUCTIONS}\n\n# Skeleton\n\n{}",
        skeleton.to_toml()
    );
    out.push_str("\n# Dependencies between components (from -> to: imports)\n\n");
    for e in &report.component_edges {
        let _ = writeln!(
            out,
            "{} -> {}: {} (e.g. {})",
            e.from,
            e.to,
            e.count,
            e.samples.join(", ")
        );
    }
    if report.component_edges.is_empty() {
        out.push_str("(none found)\n");
    }
    out.push_str("\n# Main public items per component\n\n");
    if let Ok(matcher) = Matcher::new(skeleton) {
        let mut items: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (path, facts) in files {
            if matcher.is_ignored(path) {
                continue;
            }
            let Some(c) = matcher.component_of(path) else {
                continue;
            };
            let list = items.entry(c).or_default();
            for s in &facts.exports {
                if list.len() < ITEMS_PER_COMPONENT {
                    list.push(format!("{} {} ({path})", s.kind.name(), s.name));
                }
            }
        }
        for (c, list) in items {
            let _ = writeln!(out, "{c}: {}", list.join("; "));
        }
    }
    let mut left = budget;
    for (name, text) in docs {
        if left == 0 {
            break;
        }
        let cut = super::cut_at(text, left);
        left -= cut.len();
        let _ = write!(out, "\n# {name}\n\n{cut}\n");
    }
    out
}

/// The documents an agent reads first, from the repository: README and
/// agent notes, as (name, text).
#[must_use]
pub fn docs(repo: &ast::Repo) -> Vec<(String, String)> {
    DOCS.iter()
        .filter_map(|name| repo.read(name).map(|t| ((*name).to_owned(), t)))
        .collect()
}

#[derive(Debug, Default, Deserialize)]
struct RawAnswer {
    #[serde(default)]
    components: Vec<RawComponent>,
    #[serde(default)]
    flows: Vec<RawFlow>,
    #[serde(default)]
    boundaries: Vec<RawBoundary>,
    #[serde(default)]
    invariants: Vec<RawInvariant>,
    #[serde(default)]
    decisions: Vec<RawDecision>,
}

#[derive(Debug, Deserialize)]
struct RawComponent {
    name: String,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    role: String,
    #[serde(default)]
    owns: Vec<String>,
    #[serde(default)]
    allow_components: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct RawFlow {
    #[serde(default)]
    id: String,
    #[serde(default)]
    steps: Vec<String>,
    #[serde(default)]
    summary: String,
}

#[derive(Debug, Deserialize)]
struct RawBoundary {
    #[serde(default)]
    id: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    forbid_components: Vec<String>,
    #[serde(default)]
    forbid_imports: Vec<String>,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
struct RawInvariant {
    #[serde(default)]
    id: String,
    #[serde(default)]
    scope: Vec<String>,
    #[serde(default)]
    rule: String,
    #[serde(default)]
    verified_by: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RawDecision {
    #[serde(default)]
    id: String,
    #[serde(default)]
    summary: String,
}

/// A unique id from `text`: slugged, numbered when taken.
fn unique(text: &str, taken: &mut BTreeSet<String>) -> String {
    let base = slug(text);
    let mut id = base.clone();
    let mut n = 2;
    while !taken.insert(id.clone()) {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

/// The component names an answer used, mapped to the ones kept.
#[derive(Debug, Default)]
struct Names {
    renamed: BTreeMap<String, String>,
    taken: BTreeSet<String>,
}

impl Names {
    /// Takes a unique name for the component the answer called `name`;
    /// the first component of a name keeps it for references.
    fn take(&mut self, name: &str) -> String {
        let kept = unique(name, &mut self.taken);
        self.renamed
            .entry(name.trim().to_owned())
            .or_insert_with(|| kept.clone());
        self.renamed
            .entry(slug(name))
            .or_insert_with(|| kept.clone());
        kept
    }

    /// The kept name of the component the answer calls `name`.
    fn known(&self, name: &str) -> Option<String> {
        self.renamed
            .get(name.trim())
            .or_else(|| self.renamed.get(&slug(name)))
            .cloned()
    }

    /// The kept names of `list`, unknown ones dropped, each once.
    fn known_all(&self, list: &[String]) -> Vec<String> {
        let mut seen = BTreeSet::new();
        list.iter()
            .filter_map(|n| self.known(n))
            .filter(|n| seen.insert(n.clone()))
            .collect()
    }
}

/// The answer's components, with globs that match no file `skeleton`
/// checks (ignored files don't count) dropped, and components left with
/// none.
fn components(
    raw: Vec<RawComponent>,
    (files, skeleton): (&[(String, FileFacts)], &ArchModel),
    names: &mut Names,
) -> BTreeMap<String, Component> {
    let Ok(matcher) = Matcher::new(skeleton) else {
        return BTreeMap::new();
    };
    let paths: Vec<&str> = files
        .iter()
        .map(|(p, _)| p.as_str())
        .filter(|p| !matcher.is_ignored(p))
        .collect();
    let mut out = BTreeMap::new();
    for c in raw {
        let globs: Vec<String> = c
            .paths
            .iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| super::model::matches_any(p, &paths))
            .collect();
        if globs.is_empty() {
            continue;
        }
        out.insert(
            names.take(&c.name),
            Component {
                paths: globs,
                role: super::model::clean(&c.role),
                owns: c
                    .owns
                    .iter()
                    .map(|o| o.trim().to_owned())
                    .filter(|o| !o.is_empty())
                    .collect(),
                allow_components: c.allow_components,
            },
        );
    }
    out
}

/// Gives the code files no component of `model` claims back their
/// skeleton component.
fn cover(
    model: &mut ArchModel,
    skeleton: &ArchModel,
    files: &[(String, FileFacts)],
    names: &mut Names,
) {
    let (Ok(refined), Ok(rough)) = (Matcher::new(model), Matcher::new(skeleton)) else {
        return;
    };
    let mut missing: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in code(files, &rough)
        .into_iter()
        .filter(|p| refined.component_of(p).is_none())
    {
        if let Some(c) = rough.component_of(path) {
            missing.entry(c).or_default().push(path.to_owned());
        }
    }
    // Only the files left out: the skeleton's globs would claim files the
    // answer already placed.
    for (c, files) in missing {
        let paths = files.iter().map(|f| literal(f)).collect();
        model.components.insert(
            names.take(&c),
            Component {
                paths,
                ..Component::default()
            },
        );
    }
}

/// Whether `path` is a plain repository-relative path: not absolute and
/// never climbing out with `..`.
fn inside(path: &str) -> bool {
    !path.starts_with('/')
        && !path.contains('\\')
        && !std::path::Path::new(path).has_root()
        && path.split('/').all(|part| part != "..")
}

/// The answer's flows, boundaries, invariants and decisions, with
/// references to unknown components and files dropped.
fn rules(raw: &RawAnswer, names: &Names, repo: &ast::Repo, model: &mut ArchModel) {
    let mut ids = BTreeSet::new();
    model.flows = raw
        .flows
        .iter()
        .map(|f| (f, names.known_all(&f.steps)))
        .filter(|(_, steps)| steps.len() >= 2)
        .map(|(f, steps)| Flow {
            id: unique(&f.id, &mut ids),
            steps,
            summary: super::model::clean(&f.summary),
        })
        .collect();
    let mut ids = BTreeSet::new();
    model.boundaries = raw
        .boundaries
        .iter()
        .filter_map(|b| {
            let from = names.known(&b.from)?;
            let forbid_imports: Vec<String> = b
                .forbid_imports
                .iter()
                .map(|i| i.trim().to_owned())
                .filter(|i| !i.is_empty())
                .collect();
            let forbid_components = names.known_all(&b.forbid_components);
            (!forbid_components.is_empty() || !forbid_imports.is_empty()).then(|| Boundary {
                id: unique(&b.id, &mut ids),
                from,
                forbid_components,
                forbid_imports,
                reason: super::model::clean(&b.reason),
                include_tests: false,
            })
        })
        .collect();
    let mut ids = BTreeSet::new();
    model.invariants = raw
        .invariants
        .iter()
        .filter(|i| !i.rule.trim().is_empty())
        .map(|i| Invariant {
            id: unique(&i.id, &mut ids),
            scope: names.known_all(&i.scope),
            rule: super::model::clean(&i.rule),
            verified_by: i
                .verified_by
                .iter()
                .map(|f| f.trim().to_owned())
                .filter(|f| inside(f) && repo.is_file(f))
                .collect(),
        })
        .collect();
    let mut ids = BTreeSet::new();
    model.decisions = raw
        .decisions
        .iter()
        .filter(|d| !d.summary.trim().is_empty())
        .map(|d| Decision {
            id: unique(&d.id, &mut ids),
            summary: super::model::clean(&d.summary),
        })
        .collect();
}

/// Checks an agent's answer to [`prompt`] against the repository and
/// turns it into a model (see the module docs for what is dropped).
///
/// # Errors
/// A message when the answer has no JSON object or the wrong shape.
pub fn from_agent(
    answer: &str,
    skeleton: &ArchModel,
    repo: &ast::Repo,
    files: &[(String, FileFacts)],
) -> Result<ArchModel, String> {
    let json = extract_json(answer)
        .ok_or_else(|| format!("the answer has no JSON object: {}", snippet(answer)))?;
    let mut raw: RawAnswer = serde_json::from_str(json)
        .map_err(|e| format!("the answer is not in the expected shape: {e}"))?;
    let mut names = Names::default();
    let mut model = ArchModel {
        components: components(
            std::mem::take(&mut raw.components),
            (files, skeleton),
            &mut names,
        ),
        ignore_paths: skeleton.ignore_paths.clone(),
        ..ArchModel::default()
    };
    cover(&mut model, skeleton, files, &mut names);
    for c in model.components.values_mut() {
        c.allow_components = c.allow_components.as_deref().map(|a| names.known_all(a));
    }
    rules(&raw, &names, repo, &mut model);
    settle(&mut model, repo, files);
    let model = model.cleaned();
    model.validate().map_err(|e| e.to_string())?;
    Ok(model)
}

/// Makes a fresh model agree with the code as it is: owned items that no
/// file of the component exports go, allowed dependencies grow to cover
/// the ones the code has, and boundaries the code already breaks go, so a
/// new model starts clean and only later changes stand out.
fn settle(model: &mut ArchModel, repo: &ast::Repo, files: &[(String, FileFacts)]) {
    let Ok(checker) = Checker::new(model) else {
        return;
    };
    let report = checker.check(repo, files, false);
    let exported = checker.exported(files);
    let broken: BTreeSet<String> = report.violations.iter().map(|v| v.rule.clone()).collect();
    let edges = report.component_edges;
    for (name, c) in &mut model.components {
        let have = exported.get(name);
        c.owns.retain(|o| have.is_some_and(|h| h.contains(o)));
        if let Some(allowed) = c.allow_components.as_mut() {
            for e in edges.iter().filter(|e| &e.from == name) {
                if !allowed.contains(&e.to) {
                    allowed.push(e.to.clone());
                }
            }
            allowed.sort();
        }
    }
    model.boundaries.retain(|b| !broken.contains(&b.id));
}

/// A repository read to make a model for it: the one path `vert arch init`
/// and the Arch tab share.
#[derive(Debug)]
pub struct Survey {
    /// The repository's syntax reader.
    pub repo: ast::Repo,
    /// What was read of it, with the default ignore list.
    pub read: RepoFiles,
    /// The model the files alone suggest.
    pub skeleton: ArchModel,
}

impl Survey {
    /// Reads the repository at `root` and infers its [`skeleton`].
    ///
    /// # Errors
    /// A message when it holds no code vert understands.
    pub fn of(root: &Path, settings: &Settings) -> Result<Self, String> {
        let repo = ast::Repo::new(root);
        let read = super::read_repo(&repo, root, &super::default_ignores()?, settings.max_files);
        let skeleton = skeleton(&read.files, settings.depth);
        if skeleton.components.is_empty() {
            return Err("found no Rust, TypeScript or Go files to model".to_owned());
        }
        Ok(Self {
            repo,
            read,
            skeleton,
        })
    }

    /// The model `explainer`'s agent makes of it, asked once and
    /// read-only; [`from_agent`] checks its answer.
    ///
    /// # Errors
    /// A message for the user when the agent fails or its answer can't be
    /// used.
    pub fn refine(&self, explainer: &Explainer, groups: &Groups) -> Result<ArchModel, String> {
        refine(
            explainer,
            &self.repo,
            &self.skeleton,
            &self.read.files,
            groups,
        )
    }
}

/// Asks `explainer`'s agent, read-only and in the repository, to refine
/// `skeleton` (see [`prompt`]), and checks its answer ([`from_agent`]).
/// Documents are budgeted by `--explain-max-diff-kb`.
///
/// # Errors
/// A message for the user when the agent fails or its answer can't be used.
fn refine(
    explainer: &Explainer,
    repo: &ast::Repo,
    skeleton: &ArchModel,
    files: &[(String, FileFacts)],
    groups: &Groups,
) -> Result<ArchModel, String> {
    let report = Checker::new(skeleton)
        .map(|c| c.check(repo, files, false))
        .map_err(|e| e.to_string())?;
    let text = prompt(
        skeleton,
        files,
        &report,
        &docs(repo),
        explainer.max_diff_bytes,
    );
    let how = agent::Run {
        access: Access::ReadOnly,
        model: explainer.model.as_deref(),
        dir: repo.root(),
        timeout: explainer.timeout,
        groups,
    };
    let out = agent::run(&explainer.agent, how, &text).map_err(|e| e.to_string())?;
    from_agent(&out, skeleton, repo, files).map_err(|e| format!("{}: {e}", explainer.agent.name()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Import, Language, Symbol, SymbolKind};

    fn facts(imports: &[(&str, &str)], exports: &[&str]) -> FileFacts {
        FileFacts {
            language: Some(Language::Rust),
            imports: imports
                .iter()
                .map(|(raw, to)| Import {
                    raw: (*raw).to_owned(),
                    resolved: Some((*to).to_owned()),
                    line: 1,
                    in_test: false,
                })
                .collect(),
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

    fn files() -> Vec<(String, FileFacts)> {
        vec![
            ("src/lib.rs".to_owned(), facts(&[], &[])),
            (
                "src/main.rs".to_owned(),
                facts(&[("crate::app", "src/app.rs")], &[]),
            ),
            (
                "src/app.rs".to_owned(),
                facts(&[("crate::ui", "src/ui/mod.rs")], &["App", "Msg"]),
            ),
            ("src/app/explain.rs".to_owned(), facts(&[], &[])),
            ("src/ui/mod.rs".to_owned(), facts(&[], &["draw"])),
            ("src/ui/feed.rs".to_owned(), facts(&[], &[])),
            ("src/jobs.rs".to_owned(), facts(&[], &["run"])),
            ("src/app/tests.rs".to_owned(), facts(&[], &[])),
            ("README.md".to_owned(), FileFacts::default()),
            ("Cargo.lock".to_owned(), FileFacts::default()),
        ]
    }

    fn repo() -> (tempfile::TempDir, ast::Repo) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, _) in files() {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, "").expect("write");
        }
        std::fs::write(dir.path().join("README.md"), "# Demo\nA demo app.").expect("readme");
        let repo = ast::Repo::new(dir.path());
        (dir, repo)
    }

    #[test]
    fn skeletons_split_the_module_holding_most_code() {
        let model = skeleton(&files(), 1);
        let got: Vec<(&str, Vec<&str>)> = model
            .components
            .iter()
            .map(|(n, c)| (n.as_str(), c.paths.iter().map(String::as_str).collect()))
            .collect();
        assert_eq!(
            got,
            [
                ("app", vec!["src/app.rs", "src/app/**"]),
                ("jobs", vec!["src/jobs.rs"]),
                ("src", vec!["src/lib.rs", "src/main.rs"]),
                ("ui", vec!["src/ui/**"]),
            ]
        );
        assert!(model.validate().is_ok());
        assert_eq!(skeleton(&[], 1).components.len(), 0);
        assert_eq!(sub_key(".", "main.go"), ".");
        assert_eq!(sub_key(".", "cmd/x.go"), "cmd");
        assert_eq!(sub_key(".", "util.go"), "util");
        assert_eq!(slug(" Core API! "), "core-api");
        assert_eq!(slug("--"), "component");
    }

    #[test]
    fn same_named_modules_keep_distinct_names() {
        let files: Vec<(String, FileFacts)> = [
            "a/util/x.rs",
            "b/util/y.rs",
            "a/z.rs",
            "b/w.rs",
            "a/q.rs",
            "b/r.rs",
        ]
        .iter()
        .map(|p| ((*p).to_owned(), facts(&[], &[])))
        .collect();
        let model = skeleton(&files, 2);
        assert!(model.components.contains_key("util"));
        assert!(
            model.components.contains_key("b-util"),
            "{:?}",
            model.components.keys()
        );
    }

    #[test]
    fn colliding_module_names_each_get_a_free_name() {
        let model = |paths: &[&str]| {
            let files: Vec<(String, FileFacts)> = paths
                .iter()
                .map(|p| ((*p).to_owned(), facts(&[], &[])))
                .collect();
            skeleton(&files, 1)
        };
        // The root's files are named `root`, like a `root/` directory.
        let m = model(&["main.go", "root/thing.go"]);
        let got: Vec<(&str, &[String])> = m
            .components
            .iter()
            .map(|(n, c)| (n.as_str(), c.paths.as_slice()))
            .collect();
        assert_eq!(
            got,
            [
                ("root", &["main.go".to_owned()][..]),
                ("root-2", &["root/**".to_owned()][..]),
            ]
        );
        let m = model(&["My App/x.go", "my-app/y.go"]);
        assert_eq!(m.components.len(), 2, "{:?}", m.components.keys());
    }

    #[test]
    fn ignored_files_neither_own_items_nor_make_components() {
        let (_d, repo) = repo();
        let mut files = files();
        files.push(("src/app/types.d.ts".to_owned(), facts(&[], &["Ghost"])));
        files.push(("vendor/lib.rs".to_owned(), facts(&[], &["Vendored"])));
        let skel = skeleton(&files, 1);
        let p = prompt(&skel, &files, &CheckReport::default(), &[], 0);
        assert!(!p.contains("Ghost") && !p.contains("Vendored"), "{p}");
        let answer = r#"{"components": [
          {"name": "app", "paths": ["src/app.rs", "src/app/**"], "owns": ["App", "Ghost"]},
          {"name": "third-party", "paths": ["vendor/**"]}
        ]}"#;
        let model = from_agent(answer, &skel, &repo, &files).expect("model");
        assert_eq!(model.components["app"].owns, ["App"]);
        assert!(!model.components.contains_key("third-party"));
        let checker = Checker::new(&model).expect("checker");
        let exported = checker.exported(&files);
        assert!(exported["app"].contains("Msg") && !exported["app"].contains("Ghost"));
    }

    #[test]
    fn files_an_answer_left_out_get_only_themselves_back() {
        let (_d, repo) = repo();
        let files = files();
        let skel = skeleton(&files, 1);
        // `src/app.rs` goes to `state`; the rest of `app` is left out.
        let answer = r#"{"components": [
          {"name": "state", "paths": ["src/app.rs"]},
          {"name": "ui", "paths": ["src/ui/**"]},
          {"name": "jobs", "paths": ["src/jobs.rs"]},
          {"name": "src", "paths": ["src/lib.rs", "src/main.rs"]}
        ]}"#;
        let model = from_agent(answer, &skel, &repo, &files).expect("model");
        assert_eq!(model.components["app"].paths, ["src/app/explain.rs"]);
        let report = Checker::new(&model)
            .expect("checker")
            .check(&repo, &files, false);
        assert!(report.drift.is_empty(), "{:?}", report.drift);
        let e = from_agent("\u{1b}[2Jnot json", &skel, &repo, &files).expect_err("no json");
        assert!(!e.contains('\u{1b}'), "{e}");
    }

    #[test]
    fn paths_with_glob_characters_are_kept_literally() {
        let files: Vec<(String, FileFacts)> = [
            "app/layout.tsx",
            "app/page.tsx",
            "app/api/route.ts",
            "app/[slug]/page.tsx",
            "app/[slug]/view.tsx",
            "lib/{x}.ts",
        ]
        .iter()
        .map(|p| ((*p).to_owned(), facts(&[], &[])))
        .collect();
        let model = skeleton(&files, 1);
        assert!(model.validate().is_ok());
        let (_d, repo) = repo();
        let report = Checker::new(&model)
            .expect("checker")
            .check(&repo, &files, false);
        let unmapped: Vec<_> = report
            .drift
            .iter()
            .filter(|d| d.kind == super::super::check::DriftKind::UnmappedFile)
            .collect();
        assert!(unmapped.is_empty(), "{unmapped:?}");
    }

    #[test]
    fn prompts_carry_the_skeleton_graph_items_and_docs() {
        let (_d, repo) = repo();
        let files = files();
        let skel = skeleton(&files, 1);
        let report = Checker::new(&skel)
            .expect("checker")
            .check(&repo, &files, false);
        let docs = docs(&repo);
        assert_eq!(docs[0].0, "README.md");
        let p = prompt(&skel, &files, &report, &docs, 10);
        assert!(p.starts_with(PROMPT_VERSION));
        assert!(p.contains("[components.app]"));
        assert!(p.contains("app -> ui: 1 (e.g. src/app.rs:1)"), "{p}");
        assert!(p.contains("app: type App (src/app.rs); type Msg (src/app.rs)"));
        assert!(
            p.contains("# README.md\n\n# Demo\nA "),
            "documents are cut at the budget"
        );
        let none = prompt(&ArchModel::default(), &[], &CheckReport::default(), &[], 0);
        assert!(none.contains("(none found)"));
        assert_eq!(crate::arch::cut_at("héllo", 2), "h");
    }

    #[test]
    fn agent_answers_are_checked_against_the_repository() {
        let (_d, repo) = repo();
        let files = files();
        let skel = skeleton(&files, 1);
        let answer = r#"Sure:
{
  "components": [
    {"name": "App Core", "paths": ["src/app.rs", "src/app/**", "src/ghost/**"], "role": "State\nmachine \u001b[31m", "owns": ["App", "Nope"], "allow_components": ["ui-layer", "unknown"]},
    {"name": "ui-layer", "paths": ["src/ui/**"], "role": "Draws"},
    {"name": "nothing", "paths": ["nowhere/**", "[bad"]},
    {"name": "App Core", "paths": ["src/jobs.rs"]}
  ],
  "flows": [{"id": "Render Path", "steps": ["App Core", "ui-layer", "ghost"], "summary": "drawn"}, {"id": "short", "steps": ["ui-layer"]}],
  "boundaries": [
    {"id": "pure", "from": "App Core", "forbid_imports": ["std::fs"], "reason": "pure"},
    {"id": "broken", "from": "app-core", "forbid_components": ["ui-layer"]},
    {"id": "empty", "from": "ui-layer"},
    {"id": "orphan", "from": "ghost", "forbid_imports": ["x"]}
  ],
  "invariants": [{"id": "i", "scope": ["ui-layer", "ghost"], "rule": "draws only", "verified_by": ["src/ui/feed.rs", "src/missing.rs", "/etc/passwd", "../outside/x.rs", "src/../src/ui/feed.rs"]}, {"id": "blank", "rule": " "}],
  "decisions": [{"id": "d", "summary": "ANSI"}, {"id": "d", "summary": "again"}, {"id": "x", "summary": ""}]
}"#;
        let model = from_agent(answer, &skel, &repo, &files).expect("model");
        let names: Vec<&str> = model.components.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["app-core", "app-core-2", "src", "ui-layer"],
            "files left out keep their skeleton component"
        );
        let app = &model.components["app-core"];
        assert_eq!(app.paths, ["src/app.rs", "src/app/**"]);
        assert_eq!(app.role, "State machine ·[31m");
        assert_eq!(app.owns, ["App"]);
        assert_eq!(
            app.allow_components.as_deref(),
            Some(&["ui-layer".to_owned()][..])
        );
        assert_eq!(model.flows.len(), 1);
        assert_eq!(model.flows[0].id, "render-path");
        assert_eq!(model.flows[0].steps, ["app-core", "ui-layer"]);
        let boundaries: Vec<&str> = model.boundaries.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(boundaries, ["pure"], "broken, empty and orphan rules go");
        assert_eq!(model.invariants.len(), 1);
        assert_eq!(model.invariants[0].scope, ["ui-layer"]);
        assert_eq!(model.invariants[0].verified_by, ["src/ui/feed.rs"]);
        let decisions: Vec<&str> = model.decisions.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(decisions, ["d", "d-2"]);

        assert!(from_agent("no json", &skel, &repo, &files).is_err_and(|e| e.contains("no JSON")));
        assert!(
            from_agent("{\"components\": 3}", &skel, &repo, &files)
                .is_err_and(|e| e.contains("shape"))
        );
        let empty = from_agent("{}", &skel, &repo, &files).expect("skeleton components kept");
        assert_eq!(empty.components.len(), skel.components.len());
        let nothing = from_agent("{}", &ArchModel::default(), &repo, &[]);
        assert!(nothing.is_err(), "a model needs components");
    }

    #[test]
    fn refining_runs_the_agent_read_only_in_the_repository() {
        let (dir, repo) = repo();
        let files = files();
        let skel = skeleton(&files, 1);
        let script = dir.path().join("answer.json");
        std::fs::write(
            &script,
            r#"{"components": [{"name": "ui", "paths": ["src/ui/**"], "role": "draws"}]}"#,
        )
        .expect("write");
        let explainer = Explainer {
            agent: agent::Agent::Custom(format!("cat {}", script.display())),
            model: None,
            timeout: std::time::Duration::from_secs(10),
            max_diff_bytes: 1024,
            cache: None,
        };
        let model = refine(&explainer, &repo, &skel, &files, &Groups::default()).expect("refined");
        assert_eq!(model.components["ui"].role, "draws");
        let failing = Explainer {
            agent: agent::Agent::Custom("exit 3".to_owned()),
            ..explainer
        };
        assert!(refine(&failing, &repo, &skel, &files, &Groups::default()).is_err());
    }
}
