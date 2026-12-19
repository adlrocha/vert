//! The architecture model: components and the rules between them.
//!
//! [`ArchModel`] is plain data, independent of any file format. The
//! committed form is TOML (`.vert/arch.toml`), read by
//! [`ArchModel::from_toml`] and written by [`ArchModel::to_toml`]:
//!
//! ```toml
//! version = 1
//!
//! [components.app]
//! paths = ["src/app.rs", "src/app/**"]
//! role = "Pure state machine (Msg -> Vec<Effect>)"
//! owns = ["App", "Msg", "Effect"]
//! # Optional: any other internal dependency of app is drift.
//! allow_components = ["ui"]
//!
//! [components.ui]
//! paths = ["src/ui/**"]
//!
//! [[flows]]
//! id = "render"
//! steps = ["app", "ui"]
//! summary = "App state is drawn by ui"
//!
//! [[boundaries]]
//! id = "no-io-in-app"
//! from = "app"
//! forbid_imports = ["std::fs"]
//! reason = "App::update stays pure"
//!
//! [[invariants]]
//! id = "pure-update"
//! scope = ["app"]
//! rule = "update never blocks"
//!
//! [[decisions]]
//! id = "ansi-16-only"
//! summary = "The UI uses the 16 ANSI colours"
//! ```
//!
//! Paths are globs over repository paths (`*` stays inside one directory,
//! `**` crosses them). A file belongs to the component whose matching glob
//! is most specific (has the most literal characters); a file several
//! components match is reported as drift.

use std::collections::{BTreeMap, BTreeSet};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The only schema version so far.
pub const VERSION: u32 = 1;

/// Paths no check looks at unless `ignore_paths` says otherwise: lock files
/// and generated or vendored trees.
pub const DEFAULT_IGNORE: [&str; 13] = [
    "**/Cargo.lock",
    "**/package-lock.json",
    "**/pnpm-lock.yaml",
    "**/yarn.lock",
    "**/go.sum",
    "**/target/**",
    "**/node_modules/**",
    "**/vendor/**",
    "**/dist/**",
    "**/build/**",
    "**/*.generated.*",
    "**/*.min.js",
    "**/*.d.ts",
];

/// Whether `path` is test code by [`TEST_PATHS`], the one rule for it.
///
/// ```
/// assert!(vert::arch::model::is_test_path("src/app/tests.rs"));
/// assert!(!vert::arch::model::is_test_path("src/app.rs"));
/// ```
#[must_use]
pub fn is_test_path(path: &str) -> bool {
    static TESTS: std::sync::LazyLock<Option<GlobSet>> = std::sync::LazyLock::new(|| {
        let mut b = GlobSetBuilder::new();
        for p in TEST_PATHS {
            b.add(glob(p).ok()?);
        }
        b.build().ok()
    });
    TESTS.as_ref().is_some_and(|set| set.is_match(path))
}

/// Whether `path` is hidden: it, or a directory on it, starts with a dot.
/// No check reads such a file.
///
/// ```
/// assert!(vert::arch::model::is_hidden_path(".storybook/preview.ts"));
/// assert!(!vert::arch::model::is_hidden_path("src/app.rs"));
/// ```
#[must_use]
pub fn is_hidden_path(path: &str) -> bool {
    path.split('/').any(|part| part.starts_with('.'))
}

/// Test code, which boundaries skip unless they set `include_tests`.
pub const TEST_PATHS: [&str; 7] = [
    "tests/**",
    "**/tests/**",
    "**/tests.rs",
    "**/*_test.go",
    "**/*.test.*",
    "**/*.spec.*",
    "**/__tests__/**",
];

/// Why a model can't be used.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ModelError {
    /// The text is not valid TOML of the expected shape.
    #[error("invalid architecture model: {0}")]
    Parse(String),
    /// The model is well-formed but refers to things that don't exist.
    #[error("invalid architecture model: {}", .0.join("; "))]
    Invalid(Vec<String>),
}

/// A part of the system: the files it is made of and what it is for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Component {
    /// Globs of the repository paths it is made of.
    pub paths: Vec<String>,
    /// What it is for, in a sentence.
    pub role: String,
    /// Names of the items it is the home of.
    pub owns: Vec<String>,
    /// The only components it may depend on, when set; any other
    /// dependency is drift.
    pub allow_components: Option<Vec<String>>,
}

/// A path through components that a feature takes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flow {
    /// Identifier.
    pub id: String,
    /// The components it passes, in order.
    pub steps: Vec<String>,
    /// What happens along it.
    pub summary: String,
}

/// A dependency rule that must never be broken.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Boundary {
    /// Identifier, reported with each violation.
    pub id: String,
    /// The component the rule applies to.
    pub from: String,
    /// Components it must not depend on.
    pub forbid_components: Vec<String>,
    /// Imports it must not use, matched by prefix (see
    /// [`super::check::import_matches`]).
    pub forbid_imports: Vec<String>,
    /// Why the rule exists.
    pub reason: String,
    /// Whether test code counts too (it doesn't by default).
    pub include_tests: bool,
}

/// A property of the system that changes must keep, judged by people and
/// agents rather than checked mechanically.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Invariant {
    /// Identifier.
    pub id: String,
    /// The components it is about.
    pub scope: Vec<String>,
    /// The property, in a sentence.
    pub rule: String,
    /// Files whose tests check it.
    pub verified_by: Vec<String>,
}

/// A design decision worth knowing before changing the system.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    /// Identifier.
    pub id: String,
    /// The decision and why, in a sentence.
    pub summary: String,
}

/// The architecture of a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchModel {
    /// Components by name.
    pub components: BTreeMap<String, Component>,
    /// Flows.
    pub flows: Vec<Flow>,
    /// Boundaries.
    pub boundaries: Vec<Boundary>,
    /// Invariants.
    pub invariants: Vec<Invariant>,
    /// Decisions.
    pub decisions: Vec<Decision>,
    /// Paths no check looks at.
    pub ignore_paths: Vec<String>,
}

impl Default for ArchModel {
    fn default() -> Self {
        Self {
            components: BTreeMap::new(),
            flows: Vec::new(),
            boundaries: Vec::new(),
            invariants: Vec::new(),
            decisions: Vec::new(),
            ignore_paths: DEFAULT_IGNORE.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModel {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ignore_paths: Option<Vec<String>>,
    #[serde(default)]
    components: BTreeMap<String, RawComponent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    flows: Vec<RawFlow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    boundaries: Vec<RawBoundary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    invariants: Vec<RawInvariant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    decisions: Vec<RawDecision>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawComponent {
    paths: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    role: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    owns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow_components: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFlow {
    id: String,
    steps: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    summary: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBoundary {
    id: String,
    from: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    forbid_components: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    forbid_imports: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    reason: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    include_tests: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawInvariant {
    id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    scope: Vec<String>,
    rule: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verified_by: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDecision {
    id: String,
    summary: String,
}

/// Text from the model or an agent made safe to draw, on one line:
/// whitespace runs collapse to one space, control characters are replaced.
pub(super) fn clean(text: &str) -> String {
    text.split_whitespace()
        .map(crate::highlight::sanitize)
        .collect::<Vec<_>>()
        .join(" ")
}

/// `path` as a glob that matches exactly it: each glob character (`*`,
/// `?`, `[`, `]`, `{`, `}`) is put in a class of its own.
///
/// ```
/// use vert::arch::model::{literal, matches_any};
/// assert_eq!(literal("app/[slug]/page.tsx"), "app/[[]slug[]]/page.tsx");
/// assert!(matches_any(&literal("app/[slug]/page.tsx"), &["app/[slug]/page.tsx"]));
/// assert!(!matches_any(&literal("a/*.rs"), &["a/b.rs"]));
/// ```
#[must_use]
pub fn literal(path: &str) -> String {
    path.chars()
        .map(|c| {
            if "*?[]{}".contains(c) {
                format!("[{c}]")
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Whether glob `pattern` compiles and matches one of `paths`, the way a
/// component's `paths` match.
#[must_use]
pub fn matches_any(pattern: &str, paths: &[&str]) -> bool {
    glob(pattern).is_ok_and(|g| {
        let m = g.compile_matcher();
        paths.iter().any(|p| m.is_match(p))
    })
}

impl ArchModel {
    /// Parses and validates a model in its TOML form.
    ///
    /// # Errors
    /// [`ModelError::Parse`] for text that isn't the expected TOML, and
    /// [`ModelError::Invalid`] for one that refers to unknown components,
    /// repeats an identifier or has a broken glob.
    pub fn from_toml(text: &str) -> Result<Self, ModelError> {
        let raw: RawModel =
            toml::from_str(text).map_err(|e| ModelError::Parse(e.message().to_owned()))?;
        if raw.version != VERSION {
            return Err(ModelError::Invalid(vec![format!(
                "version {} is not supported (expected {VERSION})",
                raw.version
            )]));
        }
        let model = Self {
            components: raw
                .components
                .into_iter()
                .map(|(name, c)| {
                    (
                        name,
                        Component {
                            paths: c.paths,
                            role: c.role,
                            owns: c.owns,
                            allow_components: c.allow_components,
                        },
                    )
                })
                .collect(),
            flows: raw
                .flows
                .into_iter()
                .map(|f| Flow {
                    id: f.id,
                    steps: f.steps,
                    summary: f.summary,
                })
                .collect(),
            boundaries: raw
                .boundaries
                .into_iter()
                .map(|b| Boundary {
                    id: b.id,
                    from: b.from,
                    forbid_components: b.forbid_components,
                    forbid_imports: b.forbid_imports,
                    reason: b.reason,
                    include_tests: b.include_tests,
                })
                .collect(),
            invariants: raw
                .invariants
                .into_iter()
                .map(|i| Invariant {
                    id: i.id,
                    scope: i.scope,
                    rule: i.rule,
                    verified_by: i.verified_by,
                })
                .collect(),
            decisions: raw
                .decisions
                .into_iter()
                .map(|d| Decision {
                    id: d.id,
                    summary: d.summary,
                })
                .collect(),
            ignore_paths: raw
                .ignore_paths
                .unwrap_or_else(|| Self::default().ignore_paths),
        }
        .cleaned();
        model.validate()?;
        Ok(model)
    }

    /// The model with every text in it safe to draw (see [`clean`] for the
    /// sentences; names, globs and imports are trimmed and lose their
    /// control characters), whoever wrote it: a repository someone else
    /// made, or an agent.
    pub(super) fn cleaned(self) -> Self {
        let line = |s: String| crate::highlight::sanitize(s.trim());
        let lines = |v: Vec<String>| -> Vec<String> { v.into_iter().map(line).collect() };
        Self {
            components: self
                .components
                .into_iter()
                .map(|(name, c)| {
                    let c = Component {
                        paths: lines(c.paths),
                        role: clean(&c.role),
                        owns: lines(c.owns),
                        allow_components: c.allow_components.map(lines),
                    };
                    (line(name), c)
                })
                .collect(),
            flows: self
                .flows
                .into_iter()
                .map(|f| Flow {
                    id: line(f.id),
                    steps: lines(f.steps),
                    summary: clean(&f.summary),
                })
                .collect(),
            boundaries: self
                .boundaries
                .into_iter()
                .map(|b| Boundary {
                    id: line(b.id),
                    from: line(b.from),
                    forbid_components: lines(b.forbid_components),
                    forbid_imports: lines(b.forbid_imports),
                    reason: clean(&b.reason),
                    include_tests: b.include_tests,
                })
                .collect(),
            invariants: self
                .invariants
                .into_iter()
                .map(|i| Invariant {
                    id: line(i.id),
                    scope: lines(i.scope),
                    rule: clean(&i.rule),
                    verified_by: lines(i.verified_by),
                })
                .collect(),
            decisions: self
                .decisions
                .into_iter()
                .map(|d| Decision {
                    id: line(d.id),
                    summary: clean(&d.summary),
                })
                .collect(),
            ignore_paths: lines(self.ignore_paths),
        }
    }

    /// The model in its TOML form. `ignore_paths` is written only when it
    /// differs from the default.
    #[must_use]
    pub fn to_toml(&self) -> String {
        let raw = RawModel {
            version: VERSION,
            ignore_paths: (self.ignore_paths != Self::default().ignore_paths)
                .then(|| self.ignore_paths.clone()),
            components: self
                .components
                .iter()
                .map(|(name, c)| {
                    (
                        name.clone(),
                        RawComponent {
                            paths: c.paths.clone(),
                            role: c.role.clone(),
                            owns: c.owns.clone(),
                            allow_components: c.allow_components.clone(),
                        },
                    )
                })
                .collect(),
            flows: self
                .flows
                .iter()
                .map(|f| RawFlow {
                    id: f.id.clone(),
                    steps: f.steps.clone(),
                    summary: f.summary.clone(),
                })
                .collect(),
            boundaries: self
                .boundaries
                .iter()
                .map(|b| RawBoundary {
                    id: b.id.clone(),
                    from: b.from.clone(),
                    forbid_components: b.forbid_components.clone(),
                    forbid_imports: b.forbid_imports.clone(),
                    reason: b.reason.clone(),
                    include_tests: b.include_tests,
                })
                .collect(),
            invariants: self
                .invariants
                .iter()
                .map(|i| RawInvariant {
                    id: i.id.clone(),
                    scope: i.scope.clone(),
                    rule: i.rule.clone(),
                    verified_by: i.verified_by.clone(),
                })
                .collect(),
            decisions: self
                .decisions
                .iter()
                .map(|d| RawDecision {
                    id: d.id.clone(),
                    summary: d.summary.clone(),
                })
                .collect(),
        };
        // Serializing plain strings, lists and tables can't fail.
        toml::to_string_pretty(&raw).unwrap_or_default()
    }

    /// Checks that every reference names a component, identifiers are
    /// unique and globs compile.
    ///
    /// # Errors
    /// [`ModelError::Invalid`] listing every problem found.
    pub fn validate(&self) -> Result<(), ModelError> {
        let mut problems = Vec::new();
        if self.components.is_empty() {
            problems.push("it has no components".to_owned());
        }
        let known = |name: &String, what: &str, problems: &mut Vec<String>| {
            if !self.components.contains_key(name) {
                problems.push(format!("{what} names unknown component `{name}`"));
            }
        };
        for (name, c) in &self.components {
            if name.is_empty()
                || !name
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || "_-.".contains(ch))
            {
                problems.push(format!(
                    "component name `{name}` must be letters, digits, `_`, `-` or `.`"
                ));
            }
            if c.paths.is_empty() {
                problems.push(format!("component `{name}` has no paths"));
            }
            for p in &c.paths {
                if let Err(e) = glob(p) {
                    problems.push(format!("component `{name}` path `{p}`: {e}"));
                }
            }
            for other in c.allow_components.iter().flatten() {
                known(
                    other,
                    &format!("component `{name}` allow_components"),
                    &mut problems,
                );
            }
        }
        let ids =
            |section: &str, id: &str, problems: &mut Vec<String>, seen: &mut BTreeSet<String>| {
                if id.is_empty() {
                    problems.push(format!("a {section} has no id"));
                } else if !seen.insert(id.to_owned()) {
                    problems.push(format!("{section} id `{id}` is used twice"));
                }
            };
        let mut seen = BTreeSet::new();
        for f in &self.flows {
            ids("flow", &f.id, &mut problems, &mut seen);
            if f.steps.is_empty() {
                problems.push(format!("flow `{}` has no steps", f.id));
            }
            for s in &f.steps {
                known(s, &format!("flow `{}`", f.id), &mut problems);
            }
        }
        let mut seen = BTreeSet::new();
        for b in &self.boundaries {
            ids("boundary", &b.id, &mut problems, &mut seen);
            known(&b.from, &format!("boundary `{}` from", b.id), &mut problems);
            for c in &b.forbid_components {
                known(
                    c,
                    &format!("boundary `{}` forbid_components", b.id),
                    &mut problems,
                );
            }
            if b.forbid_components.is_empty() && b.forbid_imports.is_empty() {
                problems.push(format!("boundary `{}` forbids nothing", b.id));
            }
        }
        let mut seen = BTreeSet::new();
        for i in &self.invariants {
            ids("invariant", &i.id, &mut problems, &mut seen);
            if i.rule.is_empty() {
                problems.push(format!("invariant `{}` has no rule", i.id));
            }
            for s in &i.scope {
                known(s, &format!("invariant `{}` scope", i.id), &mut problems);
            }
        }
        let mut seen = BTreeSet::new();
        for d in &self.decisions {
            ids("decision", &d.id, &mut problems, &mut seen);
        }
        for p in &self.ignore_paths {
            if let Err(e) = glob(p) {
                problems.push(format!("ignore path `{p}`: {e}"));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ModelError::Invalid(problems))
        }
    }
}

/// A glob over repository paths: `*` stays within a directory.
fn glob(pattern: &str) -> Result<Glob, globset::Error> {
    GlobBuilder::new(pattern).literal_separator(true).build()
}

/// The literal characters of a glob, a measure of how specific it is.
fn specificity(pattern: &str) -> usize {
    pattern.chars().filter(|c| !"*?[]{}!".contains(*c)).count()
}

/// Which component a path belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// The component chosen: the one whose matching glob is most specific.
    pub component: String,
    /// Other components whose globs match it just as specifically: a
    /// tie the model should resolve.
    pub also: Vec<String>,
}

/// A model's globs, compiled.
#[derive(Debug, Clone)]
pub struct Matcher {
    components: Vec<(String, GlobSet, Vec<usize>)>,
    ignore: GlobSet,
    tests: GlobSet,
}

impl Matcher {
    /// Compiles `model`'s globs.
    ///
    /// # Errors
    /// [`ModelError::Invalid`] when a glob doesn't compile.
    pub fn new(model: &ArchModel) -> Result<Self, ModelError> {
        let set = |patterns: &[String]| -> Result<GlobSet, ModelError> {
            let mut b = GlobSetBuilder::new();
            for p in patterns {
                b.add(glob(p).map_err(|e| ModelError::Invalid(vec![format!("`{p}`: {e}")]))?);
            }
            b.build()
                .map_err(|e| ModelError::Invalid(vec![e.to_string()]))
        };
        let components = model
            .components
            .iter()
            .map(|(name, c)| {
                Ok((
                    name.clone(),
                    set(&c.paths)?,
                    c.paths.iter().map(|p| specificity(p)).collect(),
                ))
            })
            .collect::<Result<_, ModelError>>()?;
        let tests: Vec<String> = TEST_PATHS.iter().map(|s| (*s).to_owned()).collect();
        Ok(Self {
            components,
            ignore: set(&model.ignore_paths)?,
            tests: set(&tests)?,
        })
    }

    /// The component `path` belongs to, if any.
    #[must_use]
    pub fn place(&self, path: &str) -> Option<Placement> {
        let mut matched: Vec<(usize, &str)> = self
            .components
            .iter()
            .filter_map(|(name, set, spec)| {
                let best = set
                    .matches(path)
                    .into_iter()
                    .filter_map(|i| spec.get(i))
                    .max()?;
                Some((*best, name.as_str()))
            })
            .collect();
        // Most specific first; names break ties.
        matched.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        let (top, first) = *matched.first()?;
        // Only a tie at the top is ambiguous: a more specific glob wins.
        Some(Placement {
            component: first.to_owned(),
            also: matched[1..]
                .iter()
                .filter(|(spec, _)| *spec == top)
                .map(|(_, n)| (*n).to_owned())
                .collect(),
        })
    }

    /// The component `path` belongs to, by name.
    #[must_use]
    pub fn component_of(&self, path: &str) -> Option<String> {
        self.place(path).map(|p| p.component)
    }

    /// Whether checks skip `path`.
    #[must_use]
    pub fn is_ignored(&self, path: &str) -> bool {
        self.ignore.is_match(path)
    }

    /// Whether `path` holds test code.
    #[must_use]
    pub fn is_test(&self, path: &str) -> bool {
        self.tests.is_match(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_field_keeps_a_control_character() {
        // No `[`: it would open a class in a glob.
        let esc = "\\u001bc";
        let model = ArchModel::from_toml(&format!(
            r#"
version = 1
ignore_paths = ["gen{esc}/**"]
[components.app]
paths = ["src/{esc}.rs"]
role = "r{esc}"
owns = ["App{esc}"]
[[flows]]
id = "f{esc}"
steps = ["app"]
summary = "s{esc}"
[[boundaries]]
id = "b{esc}"
from = "app"
forbid_imports = ["std{esc}"]
reason = "r{esc}"
[[invariants]]
id = "i{esc}"
rule = "r{esc}"
verified_by = ["t{esc}"]
[[decisions]]
id = "d{esc}"
summary = "s{esc}"
"#
        ))
        .expect("model");
        assert_eq!(model.boundaries[0].forbid_imports, ["std·c"]);
        assert!(!format!("{model:?}").contains("\\u{1b}"), "{model:?}");
        let refused = ArchModel::from_toml(&format!(
            "version = 1\n[components.\"a{esc}\"]\npaths = [\"a\"]\n"
        ))
        .expect_err("bad name");
        assert!(!refused.to_string().contains('\u{1b}'), "{refused}");
    }

    pub(crate) const SAMPLE: &str = r#"
version = 1

[components.app]
paths = ["src/app.rs", "src/app/**"]
role = "State machine"
owns = ["App"]
allow_components = ["ui"]

[components.ui]
paths = ["src/ui/**", "src/**/*.ui.rs"]

[components.jobs]
paths = ["src/jobs.rs"]

[[flows]]
id = "render"
steps = ["app", "ui"]
summary = "drawn"

[[boundaries]]
id = "no-io-in-app"
from = "app"
forbid_components = ["jobs"]
forbid_imports = ["std::fs"]
reason = "pure"

[[invariants]]
id = "pure"
scope = ["app"]
rule = "update never blocks"
verified_by = ["src/app/tests.rs"]

[[decisions]]
id = "ansi"
summary = "16 colours"
"#;

    #[test]
    fn parses_round_trips_and_defaults() {
        let model = ArchModel::from_toml(SAMPLE).expect("valid");
        assert_eq!(model.components.len(), 3);
        assert_eq!(
            model.components["app"].allow_components.as_deref(),
            Some(&["ui".to_owned()][..])
        );
        assert_eq!(model.boundaries[0].forbid_imports, ["std::fs"]);
        assert!(!model.boundaries[0].include_tests);
        assert_eq!(model.ignore_paths, ArchModel::default().ignore_paths);
        let again = ArchModel::from_toml(&model.to_toml()).expect("round trip");
        assert_eq!(again, model);
        assert!(!model.to_toml().contains("ignore_paths"));

        let mut custom = model.clone();
        custom.ignore_paths = vec!["gen/**".to_owned()];
        custom.boundaries[0].include_tests = true;
        let text = custom.to_toml();
        assert!(
            text.contains("ignore_paths") && text.contains("include_tests = true"),
            "{text}"
        );
        assert_eq!(ArchModel::from_toml(&text).expect("valid"), custom);
    }

    #[test]
    fn rejects_bad_toml_and_references() {
        assert!(matches!(
            ArchModel::from_toml("version = "),
            Err(ModelError::Parse(_))
        ));
        assert!(matches!(
            ArchModel::from_toml("version = 1\n[components.a]\npaths = [\"a\"]\nbogus = 1\n"),
            Err(ModelError::Parse(_))
        ));
        let Err(ModelError::Invalid(why)) = ArchModel::from_toml("version = 2\n") else {
            panic!("version")
        };
        assert!(why[0].contains("version 2"));
        let Err(ModelError::Invalid(why)) = ArchModel::from_toml("version = 1\n") else {
            panic!("empty")
        };
        assert_eq!(why, ["it has no components"]);

        let broken = r#"
version = 1
[components."bad name"]
paths = []
[components.a]
paths = ["src/[x"]
allow_components = ["ghost"]
[[flows]]
id = "f"
steps = []
[[flows]]
id = "f"
steps = ["nope"]
[[boundaries]]
id = ""
from = "nope"
forbid_components = ["ghost2"]
[[boundaries]]
id = "empty"
from = "a"
[[invariants]]
id = "i"
rule = ""
scope = ["x"]
[[decisions]]
id = "d"
summary = "s"
[[decisions]]
id = "d"
summary = "s"
"#;
        let Err(err @ ModelError::Invalid(_)) = ArchModel::from_toml(broken) else {
            panic!("invalid")
        };
        let text = err.to_string();
        for expected in [
            "component name `bad name`",
            "component `bad name` has no paths",
            "path `src/[x`",
            "unknown component `ghost`",
            "flow `f` has no steps",
            "flow id `f` is used twice",
            "flow `f` names unknown component `nope`",
            "a boundary has no id",
            "unknown component `ghost2`",
            "boundary `empty` forbids nothing",
            "invariant `i` has no rule",
            "invariant `i` scope names unknown component `x`",
            "decision id `d` is used twice",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }
        let mut model = ArchModel::from_toml(SAMPLE).expect("valid");
        model.ignore_paths = vec!["[".to_owned()];
        assert!(model.validate().is_err());
        assert!(Matcher::new(&model).is_err());
    }

    #[test]
    fn places_paths_by_the_most_specific_glob() {
        let model = ArchModel::from_toml(SAMPLE).expect("valid");
        let m = Matcher::new(&model).expect("globs");
        assert_eq!(m.component_of("src/app.rs").as_deref(), Some("app"));
        assert_eq!(m.component_of("src/app/explain.rs").as_deref(), Some("app"));
        assert_eq!(m.component_of("src/ui/mod.rs").as_deref(), Some("ui"));
        assert_eq!(m.component_of("src/jobs.rs").as_deref(), Some("jobs"));
        assert_eq!(m.component_of("src/other.rs"), None);
        assert_eq!(
            m.component_of("src/app.rs.bak"),
            None,
            "globs match whole paths"
        );
        let both = m.place("src/app/view.ui.rs").expect("placed");
        assert_eq!(
            both.component, "ui",
            "src/**/*.ui.rs has more literal characters"
        );
        assert!(both.also.is_empty(), "a more specific glob is no tie");
        let tie = ArchModel::from_toml(
            "version = 1\n[components.a]\npaths = [\"src/t/*.rs\"]\n[components.b]\npaths = [\"src/*/a.rs\"]\n",
        )
        .expect("valid");
        let tied = Matcher::new(&tie)
            .expect("globs")
            .place("src/t/a.rs")
            .expect("placed");
        assert_eq!(
            (tied.component.as_str(), tied.also),
            ("a", vec!["b".to_owned()])
        );
        assert!(m.is_ignored("Cargo.lock") && m.is_ignored("web/node_modules/x/y.js"));
        assert!(!m.is_ignored("src/app.rs"));
        for test in [
            "tests/it.rs",
            "src/app/tests.rs",
            "pkg/a_test.go",
            "web/a.test.ts",
            "web/__tests__/x.ts",
        ] {
            assert!(m.is_test(test), "{test}");
        }
        assert!(!m.is_test("src/testing.rs"));
    }
}
