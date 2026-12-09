//! Rust: `use` trees, `mod` and `extern crate` declarations, and inline
//! paths into the crate, the standard library and declared dependencies;
//! `pub` items; and `#[test]` functions.
//!
//! Internal paths (`crate::`, `super::`, `self::`, a module declared next
//! to the file, or a workspace crate by name) resolve against the crate's
//! `src` layout, checking `foo.rs` and `foo/mod.rs`, to the file of the
//! longest module prefix that exists.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use tree_sitter::Node;

use super::{
    FileFacts, Import, Language, Repo, Symbol, SymbolKind, children, join, line, parent, signature,
    text,
};

/// Path roots that always count as imports when written inline.
const ROOTS: [&str; 6] = ["crate", "self", "super", "std", "core", "alloc"];

/// The crates of the repository at `root` (name, with dashes as
/// underscores, to the directory holding its `Cargo.toml`), and every
/// dependency name declared, read from the root `Cargo.toml` and its
/// workspace members'.
pub(super) fn crates(root: &Path) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let mut crates = BTreeMap::new();
    let mut deps = BTreeSet::new();
    let Some(manifest) = read_manifest(root, "") else {
        return (crates, deps);
    };
    let mut dirs = vec![String::new()];
    let members = manifest
        .get("workspace")
        .and_then(|w| w.get("members"))
        .and_then(toml::Value::as_array)
        .cloned()
        .unwrap_or_default();
    for member in members.iter().filter_map(toml::Value::as_str) {
        dirs.extend(expand_member(root, member));
    }
    for dir in dirs {
        let Some(manifest) = read_manifest(root, &dir) else {
            continue;
        };
        if let Some(name) = manifest
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(toml::Value::as_str)
        {
            crates.insert(name.replace('-', "_"), dir.clone());
        }
        for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
            let sections = [
                manifest.get(table),
                manifest.get("workspace").and_then(|w| w.get(table)),
            ];
            for section in sections
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_table)
            {
                deps.extend(section.keys().map(|k| k.replace('-', "_")));
            }
        }
    }
    (crates, deps)
}

/// The `Cargo.toml` in `dir` (repository-relative), parsed.
fn read_manifest(root: &Path, dir: &str) -> Option<toml::Table> {
    let text = std::fs::read_to_string(root.join(dir).join("Cargo.toml")).ok()?;
    text.parse().ok()
}

/// The directories a workspace `members` entry names: itself, or each
/// directory its glob (`crates/*`, `crates/foo-*`, `crates/**`) matches
/// that holds a `Cargo.toml`.
fn expand_member(root: &Path, member: &str) -> Vec<String> {
    const MAX_DEPTH: usize = 4;
    let member = member.trim_end_matches('/');
    let is_glob = |s: &str| s.contains(['*', '?', '[', '{']);
    if !is_glob(member) {
        return vec![member.to_owned()];
    }
    let Ok(glob) = globset::GlobBuilder::new(member)
        .literal_separator(true)
        .build()
        .map(|g| g.compile_matcher())
    else {
        return Vec::new();
    };
    let base: Vec<&str> = member.split('/').take_while(|s| !is_glob(s)).collect();
    let base = base.join("/");
    let mut dirs = Vec::new();
    let mut queue = vec![(base, 0)];
    while let Some((dir, depth)) = queue.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&dir)) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = join(&dir, &name);
            if glob.is_match(&path) && root.join(&path).join("Cargo.toml").is_file() {
                dirs.push(path.clone());
            }
            if depth + 1 < MAX_DEPTH && !name.starts_with('.') && name != "target" {
                queue.push((path, depth + 1));
            }
        }
    }
    dirs.sort();
    dirs
}

/// Where a file sits in its crate: the directory module paths start from,
/// and the file's own module path in it.
struct Place {
    /// The crate's module root directory (`src`), or the file's own
    /// directory for a file outside it (a test, an example).
    base: String,
    /// The file's module path from `base`.
    mods: Vec<String>,
}

impl Place {
    fn of(repo: &Repo, path: &str) -> Self {
        let crate_dir = repo
            .crates
            .values()
            .filter(|dir| dir.is_empty() || path.starts_with(&format!("{dir}/")))
            .max_by_key(|dir| dir.len())
            .cloned()
            .unwrap_or_default();
        let src = join(&crate_dir, "src");
        let Some(rel) = path.strip_prefix(&format!("{src}/")) else {
            return Self {
                base: parent(path).to_owned(),
                mods: Vec::new(),
            };
        };
        let rel = rel.strip_suffix(".rs").unwrap_or(rel);
        let mut mods: Vec<String> = rel.split('/').map(str::to_owned).collect();
        match mods.last().map(String::as_str) {
            Some("mod") => {
                mods.pop();
            }
            Some("lib" | "main") if mods.len() == 1 => mods.clear(),
            _ => {}
        }
        Self { base: src, mods }
    }

    /// The file holding module path `mods` from `base`, by its longest
    /// prefix that exists: the crate root (`lib.rs`, else `main.rs`) for
    /// the empty path.
    fn file(repo: &Repo, base: &str, mods: &[String]) -> Option<String> {
        for k in (1..=mods.len()).rev() {
            let stem = join(base, &mods[..k].join("/"));
            for candidate in [format!("{stem}.rs"), format!("{stem}/mod.rs")] {
                if repo.is_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        ["lib.rs", "main.rs"]
            .into_iter()
            .map(|f| join(base, f))
            .find(|f| repo.is_file(f))
    }

    /// Resolves a `::`-separated path written in this file to the file it
    /// points into, or `None` for one outside the repository.
    fn resolve(&self, repo: &Repo, raw: &str) -> Option<String> {
        let segments: Vec<String> = raw
            .split("::")
            .filter(|s| !s.is_empty() && *s != "*")
            .map(str::to_owned)
            .collect();
        let first = segments.first()?.as_str();
        let (base, mods): (String, Vec<String>) = match first {
            "crate" => (self.base.clone(), segments[1..].to_vec()),
            "self" => (self.base.clone(), [&self.mods[..], &segments[1..]].concat()),
            "super" => {
                let ups = segments.iter().take_while(|s| *s == "super").count();
                let kept = self.mods.len().checked_sub(ups)?;
                (
                    self.base.clone(),
                    [&self.mods[..kept], &segments[ups..]].concat(),
                )
            }
            name if repo.crates.contains_key(name) => {
                let dir = repo.crates.get(name)?;
                (join(dir, "src"), segments[1..].to_vec())
            }
            name if self.is_child(repo, name) => {
                (self.base.clone(), [&self.mods[..], &segments[..]].concat())
            }
            _ => return None,
        };
        Self::file(repo, &base, &mods)
    }

    /// Whether this file's module has a child module file named `name`.
    fn is_child(&self, repo: &Repo, name: &str) -> bool {
        let stem = join(
            &self.base,
            &[&self.mods[..], &[name.to_owned()]].concat().join("/"),
        );
        repo.is_file(&format!("{stem}.rs")) || repo.is_file(&format!("{stem}/mod.rs"))
    }
}

/// Facts about the Rust file `path`, whose text is `source`.
pub(super) fn facts(repo: &Repo, path: &str, source: &str) -> FileFacts {
    let mut facts = FileFacts {
        language: Some(Language::Rust),
        ..FileFacts::default()
    };
    let Some(tree) = super::parse(&tree_sitter_rust::LANGUAGE.into(), source) else {
        return facts;
    };
    let place = Place::of(repo, path);
    let mut walk = Walk {
        repo,
        source,
        place: &place,
        inline: Vec::new(),
        imports: Vec::new(),
        tests: Vec::new(),
    };
    walk.visit(tree.root_node(), false);
    let mut seen = BTreeSet::new();
    facts.imports = walk
        .imports
        .into_iter()
        .filter(|i| seen.insert((i.raw.clone(), i.in_test)))
        .collect();
    facts.tests = walk.tests;
    facts.exports = exports(tree.root_node(), source);
    facts
}

struct Walk<'a> {
    repo: &'a Repo,
    source: &'a str,
    place: &'a Place,
    /// The inline `mod name { … }` blocks the walk is inside, outermost
    /// first: `self::` and `super::` are relative to the innermost.
    inline: Vec<String>,
    imports: Vec<Import>,
    tests: Vec<String>,
}

impl Walk<'_> {
    fn push(&mut self, raw: String, node: Node<'_>, in_test: bool) {
        let resolved = if self.inline.is_empty() {
            self.place.resolve(self.repo, &raw)
        } else {
            Place {
                base: self.place.base.clone(),
                mods: [&self.place.mods[..], &self.inline[..]].concat(),
            }
            .resolve(self.repo, &raw)
        };
        self.imports.push(Import {
            raw,
            resolved,
            line: line(node),
            in_test,
        });
    }

    fn visit(&mut self, node: Node<'_>, in_test: bool) {
        // An item under `#[cfg(test)]` (or `#[cfg(all(test, …))]`) is
        // test code, whatever kind of item it is.
        let item = node.kind().ends_with("_item") || node.kind().ends_with("_declaration");
        let in_test =
            in_test || (item && attributes(node, self.source).iter().any(|a| is_cfg_test(a)));
        match node.kind() {
            "use_declaration" => {
                if let Some(arg) = node.child_by_field_name("argument") {
                    let mut leaves = Vec::new();
                    flatten(arg, "", self.source, &mut leaves);
                    for raw in leaves {
                        self.push(raw, node, in_test);
                    }
                }
                return;
            }
            "extern_crate_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.push(text(name, self.source).to_owned(), node, in_test);
                }
                return;
            }
            "attribute_item" | "inner_attribute_item" | "macro_invocation" => return,
            "mod_item" => {
                let test = in_test;
                match node.child_by_field_name("body") {
                    Some(body) => {
                        let name = node
                            .child_by_field_name("name")
                            .map(|n| text(n, self.source).to_owned())
                            .unwrap_or_default();
                        self.inline.push(name);
                        self.visit(body, test);
                        self.inline.pop();
                    }
                    None => {
                        if let Some(name) = node.child_by_field_name("name") {
                            let raw = format!("self::{}", text(name, self.source));
                            self.push(raw, node, test);
                        }
                    }
                }
                return;
            }
            "function_item" => {
                if is_test(node, self.source)
                    && let Some(name) = node.child_by_field_name("name")
                {
                    self.tests.push(text(name, self.source).to_owned());
                }
            }
            "scoped_identifier" | "scoped_type_identifier" => {
                let raw = compact(text(node, self.source));
                let root = raw.split("::").next().unwrap_or_default();
                if ROOTS.contains(&root)
                    || self.repo.extern_crates.contains(root)
                    || self.repo.crates.contains_key(root)
                {
                    self.push(raw, node, in_test);
                    return;
                }
            }
            _ => {}
        }
        for child in children(node) {
            self.visit(child, in_test);
        }
    }
}

/// A path's text without whitespace, cut before generics, and without a
/// leading `::` (`::std::fs` is `std::fs`).
fn compact(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let cut = s.find('<').map_or(s.as_str(), |i| &s[..i]);
    cut.trim_start_matches("::")
        .trim_end_matches("::")
        .to_owned()
}

/// Whether an attribute (without `#[` and `]`) makes what follows test
/// code: a `cfg` naming `test`, not under `not(…)`.
fn is_cfg_test(attr: &str) -> bool {
    attr.starts_with("cfg(")
        && !attr.contains("not(test")
        && attr
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|token| token == "test")
}

/// `prefix` and `path` joined with `::`.
fn scoped(prefix: &str, path: &str) -> String {
    match (prefix.is_empty(), path.is_empty()) {
        (true, _) => path.to_owned(),
        (_, true) => prefix.to_owned(),
        _ => format!("{prefix}::{path}"),
    }
}

/// Every leaf of a `use` tree, as a full path: `std::{fs, io::Read}`
/// gives `std::fs` and `std::io::Read`.
fn flatten(node: Node<'_>, prefix: &str, source: &str, out: &mut Vec<String>) {
    match node.kind() {
        "scoped_use_list" => {
            let path = node
                .child_by_field_name("path")
                .map(|p| compact(text(p, source)))
                .unwrap_or_default();
            let prefix = scoped(prefix, &path);
            if let Some(list) = node.child_by_field_name("list") {
                flatten(list, &prefix, source, out);
            }
        }
        "use_list" => {
            for child in children(node) {
                flatten(child, prefix, source, out);
            }
        }
        "self" if !prefix.is_empty() => out.push(prefix.to_owned()),
        "use_as_clause" => {
            if let Some(path) = node.child_by_field_name("path") {
                out.push(scoped(prefix, &compact(text(path, source))));
            }
        }
        _ => out.push(scoped(prefix, &compact(text(node, source)))),
    }
}

/// The attributes written just before `node`, without `#[` and `]`.
fn attributes(node: Node<'_>, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut prev = node.prev_named_sibling();
    while let Some(p) = prev {
        match p.kind() {
            "attribute_item" => {
                let t: String = text(p, source)
                    .chars()
                    .filter(|c| !c.is_whitespace())
                    .collect();
                out.push(t.trim_start_matches("#[").trim_end_matches(']').to_owned());
            }
            k if k.contains("comment") => {}
            _ => break,
        }
        prev = p.prev_named_sibling();
    }
    out
}

/// Whether the function `node` is a test: `#[test]` or `#[*::test]`.
fn is_test(node: Node<'_>, source: &str) -> bool {
    attributes(node, source).iter().any(|a| {
        let path = a.split('(').next().unwrap_or_default();
        path == "test" || path.ends_with("::test")
    })
}

/// Whether `node` is declared plain `pub` (not `pub(crate)` and the like).
fn is_pub(node: Node<'_>, source: &str) -> bool {
    children(node)
        .iter()
        .any(|c| c.kind() == "visibility_modifier" && text(*c, source).trim() == "pub")
}

/// Leaves out bodies, attributes and private fields from a signature.
fn skip(source: &str) -> impl Fn(Node<'_>) -> bool + '_ {
    move |n: Node<'_>| {
        matches!(n.kind(), "block" | "attribute_item")
            || (n.kind() == "field_declaration" && !is_pub(n, source))
    }
}

/// The `pub` items of a file: top-level items and the `pub` methods of
/// inherent `impl` blocks.
fn exports(root: Node<'_>, source: &str) -> Vec<Symbol> {
    let mut out = Vec::new();
    for item in children(root) {
        let kind = match item.kind() {
            "function_item" | "function_signature_item" => SymbolKind::Function,
            "struct_item" | "enum_item" | "union_item" | "type_item" => SymbolKind::Type,
            "trait_item" => SymbolKind::Interface,
            "const_item" | "static_item" => SymbolKind::Constant,
            "mod_item" => SymbolKind::Module,
            "impl_item" => {
                methods(item, source, &mut out);
                continue;
            }
            _ => continue,
        };
        if !is_pub(item, source) {
            continue;
        }
        let Some(name) = item.child_by_field_name("name") else {
            continue;
        };
        let signature = if kind == SymbolKind::Module {
            format!("pub mod {}", text(name, source))
        } else {
            signature(item, source, &skip(source))
        };
        out.push(Symbol {
            kind,
            name: text(name, source).to_owned(),
            signature,
            line: line(item),
        });
    }
    out
}

/// The `pub` methods of an inherent `impl` block, as `Type::method`.
fn methods(item: Node<'_>, source: &str, out: &mut Vec<Symbol>) {
    if item.child_by_field_name("trait").is_some() {
        return;
    }
    let (Some(ty), Some(body)) = (
        item.child_by_field_name("type"),
        item.child_by_field_name("body"),
    ) else {
        return;
    };
    let ty = compact(text(ty, source));
    for f in children(body)
        .into_iter()
        .filter(|f| f.kind() == "function_item")
    {
        if !is_pub(f, source) {
            continue;
        }
        if let Some(name) = f.child_by_field_name("name") {
            out.push(Symbol {
                kind: SymbolKind::Function,
                name: format!("{ty}::{}", text(name, source)),
                signature: signature(f, source, &skip(source)),
                line: line(f),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(files: &[(&str, &str)]) -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().expect("tempdir");
        for (path, text) in files {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
            std::fs::write(p, text).expect("write");
        }
        let repo = Repo::new(dir.path());
        (dir, repo)
    }

    const MANIFEST: &str =
        "[package]\nname = \"my-app\"\n[dependencies]\ngit2 = \"1\"\nserde-json = \"1\"\n";

    fn raws(facts: &FileFacts) -> Vec<(&str, Option<&str>)> {
        facts
            .imports
            .iter()
            .map(|i| (i.raw.as_str(), i.resolved.as_deref()))
            .collect()
    }

    #[test]
    fn flattens_grouped_uses_and_resolves_crate_paths() {
        let (_d, repo) = repo(&[
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", ""),
            ("src/jobs.rs", ""),
            ("src/app.rs", ""),
            ("src/app/explain.rs", ""),
            ("src/git/mod.rs", ""),
        ]);
        let source = "use std::{fs, io::{self, Read}};\nuse crate::jobs::{run as go, Context};\nuse super::app::*;\nuse git2::Oid;\nuse crate::git;\nmod explain;\nextern crate alloc;\nuse my_app::app;\n";
        let facts = repo.facts("src/app.rs", source);
        assert_eq!(
            raws(&facts),
            [
                ("std::fs", None),
                ("std::io", None),
                ("std::io::Read", None),
                ("crate::jobs::run", Some("src/jobs.rs")),
                ("crate::jobs::Context", Some("src/jobs.rs")),
                ("super::app::*", Some("src/app.rs")),
                ("git2::Oid", None),
                ("crate::git", Some("src/git/mod.rs")),
                ("self::explain", Some("src/app/explain.rs")),
                ("alloc", None),
                ("my_app::app", Some("src/app.rs")),
            ]
        );
        assert_eq!(facts.imports[0].line, 1);
        assert_eq!(facts.imports[3].line, 2);
        assert_eq!(facts.language, Some(Language::Rust));
    }

    #[test]
    fn leading_colons_inline_modules_and_cfg_test_items() {
        let (_d, repo) = repo(&[
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", ""),
            ("src/jobs.rs", ""),
            ("src/app/mod.rs", ""),
            ("src/app/y.rs", ""),
        ]);
        let source = "use ::std::fs;\nfn f() { ::std::process::exit(1); }\nmod m {\n    use super::super::jobs::run;\n    use super::y;\n}\n#[cfg(test)]\nuse std::net;\n#[cfg(all(test, unix))]\nfn g() { std::env::var(\"x\"); }\n#[cfg(not(test))]\nuse std::thread;\n#[cfg(feature = \"testing\")]\nuse std::time;\n";
        let facts = repo.facts("src/app/mod.rs", source);
        let got: Vec<_> = facts
            .imports
            .iter()
            .map(|i| (i.raw.as_str(), i.resolved.as_deref(), i.in_test))
            .collect();
        assert_eq!(
            got,
            [
                ("std::fs", None, false),
                ("std::process::exit", None, false),
                ("super::super::jobs::run", Some("src/jobs.rs"), false),
                ("super::y", Some("src/app/y.rs"), false),
                ("std::net", None, true),
                ("std::env::var", None, true),
                ("std::thread", None, false),
                ("std::time", None, false),
            ]
        );
        assert!(is_cfg_test("cfg(test)"));
        assert!(!is_cfg_test("cfg(not(test))"));
        assert!(!is_cfg_test("cfg(feature=\"testing\")"));
        assert!(!is_cfg_test("derive(Test)"));
    }

    #[test]
    fn inline_paths_count_and_test_modules_are_marked() {
        let (_d, repo) = repo(&[
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", ""),
            ("src/jobs.rs", ""),
        ]);
        let source = r#"
#[expect(clippy::too_many_lines)]
fn a() -> crate::jobs::Context {
    let _ = std::fs::read("x");
    let _ = std::fs::read("y");
    let _ = Self::new();
    let _ = local::thing();
    println!("{}", std::process::id());
    serde_json::to_string(&1)
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    #[test]
    fn works() {}
    #[tokio::test(flavor = "multi_thread")]
    async fn also() {}
    fn helper() {}
}
"#;
        let facts = repo.facts("src/app.rs", source);
        let found: Vec<(&str, bool)> = facts
            .imports
            .iter()
            .map(|i| (i.raw.as_str(), i.in_test))
            .collect();
        assert_eq!(
            found,
            [
                ("crate::jobs::Context", false),
                ("std::fs::read", false),
                ("serde_json::to_string", false),
                ("std::net::TcpListener", true),
            ],
            "macros, attributes, Self and unknown roots are left out; repeats count once"
        );
        assert_eq!(facts.imports[1].line, 4);
        assert_eq!(facts.tests, ["works", "also"]);
    }

    #[test]
    fn exports_are_plain_pub_items_with_bodiless_signatures() {
        let (_d, repo) = repo(&[]);
        let source = r"
/// Docs.
pub fn run(x: u8) -> u8 {
    // body
    x + 1
}
pub(crate) fn hidden() {}
fn private() {}
pub struct Config {
    pub limit: u32,
    secret: u8,
}
pub enum Mode { A, B }
pub trait Agent { fn go(&self) { } }
pub type Id = u64;
pub const MAX: usize = 3;
pub static NAME: &str = 'x';
pub mod jobs;
impl Config {
    pub fn new() -> Self { Self { limit: 1, secret: 0 } }
    fn inner(&self) {}
}
impl Agent for Config {}
";
        let facts = repo.facts("src/lib.rs", source);
        let names: Vec<(SymbolKind, &str)> = facts
            .exports
            .iter()
            .map(|s| (s.kind, s.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                (SymbolKind::Function, "run"),
                (SymbolKind::Type, "Config"),
                (SymbolKind::Type, "Mode"),
                (SymbolKind::Interface, "Agent"),
                (SymbolKind::Type, "Id"),
                (SymbolKind::Constant, "MAX"),
                (SymbolKind::Constant, "NAME"),
                (SymbolKind::Module, "jobs"),
                (SymbolKind::Function, "Config::new"),
            ]
        );
        assert_eq!(facts.exports[0].signature, "pub fn run ( x : u8 ) -> u8");
        assert_eq!(facts.exports[0].line, 3);
        assert!(
            !facts.exports[1].signature.contains("secret"),
            "private fields are no API"
        );
        assert!(facts.exports[1].signature.contains("limit"));
        assert_eq!(
            facts.exports[3].signature,
            "pub trait Agent { fn go ( & self ) }"
        );
    }

    #[test]
    fn signature_changes_but_not_body_changes_are_visible() {
        let (_d, repo) = repo(&[]);
        let sig = |s: &str| repo.facts("src/lib.rs", s).exports[0].signature.clone();
        assert_eq!(sig("pub fn a() { 1 }"), sig("pub fn a() {\n  // c\n  2\n}"));
        assert_ne!(sig("pub fn a() {}"), sig("pub fn a(x: u8) {}"));
    }

    #[test]
    fn workspace_members_and_test_files_resolve() {
        let (_d, repo) = repo(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/c*\", \"crates/w*\", \"tool\"]\n[workspace.dependencies]\nureq = \"3\"\n",
            ),
            (
                "crates/core-lib/Cargo.toml",
                "[package]\nname = \"core-lib\"\n",
            ),
            ("crates/core-lib/src/lib.rs", ""),
            ("crates/core-lib/src/model.rs", ""),
            (
                "crates/web/Cargo.toml",
                "[package]\nname = \"web\"\n[dev-dependencies]\nax = \"1\"\n",
            ),
            ("crates/web/src/main.rs", ""),
            ("crates/web/src/routes/mod.rs", ""),
            ("crates/web/src/routes/users.rs", ""),
            ("tool/Cargo.toml", "[package]\nname = \"tool\"\n"),
            ("tool/src/lib.rs", ""),
        ]);
        let facts = repo.facts(
            "crates/web/src/routes/users.rs",
            "use core_lib::model::User;\nuse super::super::routes;\nuse ureq::get;\nuse ax::x;\n",
        );
        assert_eq!(
            raws(&facts),
            [
                (
                    "core_lib::model::User",
                    Some("crates/core-lib/src/model.rs")
                ),
                ("super::super::routes", Some("crates/web/src/routes/mod.rs")),
                ("ureq::get", None),
                ("ax::x", None),
            ]
        );
        assert!(repo.extern_crates.contains("ureq"));
        let main = repo.facts(
            "crates/web/src/main.rs",
            "mod routes;\nuse routes::users;\nfn f() { ureq::get(); }\n",
        );
        assert_eq!(
            raws(&main),
            [
                ("self::routes", Some("crates/web/src/routes/mod.rs")),
                ("routes::users", Some("crates/web/src/routes/users.rs")),
                ("ureq::get", None),
            ]
        );
        let too_far = repo.facts("tool/src/lib.rs", "use super::x;\n");
        assert_eq!(raws(&too_far), [("super::x", None)]);
        let outside = repo.facts("tool/tests/it.rs", "use tool::f;\nmod common;\n");
        assert_eq!(raws(&outside)[0], ("tool::f", Some("tool/src/lib.rs")));
        assert_eq!(raws(&outside)[1], ("self::common", None));
    }

    #[test]
    fn broken_manifests_and_sources_are_tolerated() {
        let (_d, repo) = repo(&[("Cargo.toml", "not = [toml")]);
        assert!(repo.crates.is_empty());
        let facts = repo.facts("src/lib.rs", "pub fn (((");
        assert_eq!(facts.language, Some(Language::Rust));
        let (_e, none) = repo_without_manifest();
        assert!(none.crates.is_empty());
    }

    fn repo_without_manifest() -> (tempfile::TempDir, Repo) {
        repo(&[("src/lib.rs", "")])
    }
}
