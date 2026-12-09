//! Structural facts about source files, read with compiled-in tree-sitter
//! grammars: what a file imports, what it exports, and which tests it
//! holds.
//!
//! Rust, TypeScript (with TSX and JavaScript) and Go are understood; any
//! other file yields empty [`FileFacts`] with no language, never an error.
//! Imports are resolved to repository files where they point inside the
//! repository (see [`Repo`]), so [`crate::arch`] can map them to
//! components. Nothing here runs a compiler, a language server or any other
//! program: only the grammars and a few small reads (`Cargo.toml`,
//! `tsconfig.json`, `go.mod`).

pub mod go;
pub mod rust;
pub mod typescript;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser, Tree};

/// A language vert understands structurally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Language {
    /// Rust.
    Rust,
    /// TypeScript, TSX, and JavaScript.
    TypeScript,
    /// Go.
    Go,
}

impl Language {
    /// The language of `path`, by extension, if vert understands it.
    ///
    /// ```
    /// use vert::ast::Language;
    /// assert_eq!(Language::of("src/app.rs"), Some(Language::Rust));
    /// assert_eq!(Language::of("web/App.tsx"), Some(Language::TypeScript));
    /// assert_eq!(Language::of("cmd/main.go"), Some(Language::Go));
    /// assert_eq!(Language::of("README.md"), None);
    /// ```
    #[must_use]
    pub fn of(path: &str) -> Option<Self> {
        match extension(path)? {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => Some(Self::TypeScript),
            "go" => Some(Self::Go),
            _ => None,
        }
    }

    /// Display name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::TypeScript => "TypeScript",
            Self::Go => "Go",
        }
    }
}

/// The extension of `path`'s file name, if it has one.
fn extension(path: &str) -> Option<&str> {
    let name = path.rsplit('/').next()?;
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty()).then_some(ext)
}

/// One import, `use`, `require` or module declaration.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Import {
    /// Raw import/use specifier as written in source (e.g. `std::fs`,
    /// `net/http`, `../app`, `crate::jobs`); grouped Rust `use` trees are
    /// flattened into one import per leaf.
    pub raw: String,
    /// Repo-relative target path (file or directory) when resolved
    /// internally; `None` for stdlib/external deps.
    pub resolved: Option<String>,
    /// 1-based line number in the file.
    pub line: usize,
    /// Whether the import sits in test-only code (a Rust `#[cfg(test)]`
    /// module), which boundaries skip unless they include tests.
    #[serde(default)]
    pub in_test: bool,
}

/// What kind of item a [`Symbol`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SymbolKind {
    /// A function or method.
    Function,
    /// A struct, enum, class, union or type alias.
    Type,
    /// A trait or interface.
    Interface,
    /// A constant, static or exported variable.
    Constant,
    /// A module.
    Module,
}

impl SymbolKind {
    /// Lower-case name, as shown to people.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Function => "fn",
            Self::Type => "type",
            Self::Interface => "interface",
            Self::Constant => "const",
            Self::Module => "mod",
        }
    }
}

/// A public (exported) item.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Symbol {
    /// What kind of item it is.
    pub kind: SymbolKind,
    /// Its name; a method is `Type::method` (Rust) or `Type.Method` (Go).
    pub name: String,
    /// Compact normalized signature (whitespace-collapsed, no body) for
    /// detecting public API changes.
    pub signature: String,
    /// 1-based line number.
    pub line: usize,
}

/// Everything vert reads out of one file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFacts {
    /// The file's language, or `None` when vert doesn't understand it.
    pub language: Option<Language>,
    /// Imports, in source order.
    pub imports: Vec<Import>,
    /// Public items, in source order.
    pub exports: Vec<Symbol>,
    /// Names of the tests it defines.
    pub tests: Vec<String>,
}

/// The files imports are resolved against, by repository-relative path: a
/// checkout's, or a commit's ([`Sides::files`]).
pub trait Files: std::fmt::Debug {
    /// Whether `path` is a file.
    fn is_file(&self, path: &str) -> bool;
    /// Whether `path` is a directory.
    fn is_dir(&self, path: &str) -> bool;
    /// The text of `path`, if it is a text file.
    fn read(&self, path: &str) -> Option<String>;
    /// The names of the files and directories in `dir`, each with whether
    /// it is a directory; links are left out.
    fn list(&self, dir: &str) -> Vec<(String, bool)>;
}

/// The files on disk in a checkout.
#[derive(Debug)]
struct Disk(PathBuf);

impl Files for Disk {
    fn is_file(&self, path: &str) -> bool {
        self.0.join(path).is_file()
    }

    fn is_dir(&self, path: &str) -> bool {
        self.0.join(path).is_dir()
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.0.join(path)).ok()
    }

    fn list(&self, dir: &str) -> Vec<(String, bool)> {
        let Ok(entries) = std::fs::read_dir(self.0.join(dir)) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let kind = e.file_type().ok()?;
                let name = e.file_name().into_string().ok()?;
                (kind.is_file() || kind.is_dir()).then(|| (name, kind.is_dir()))
            })
            .collect()
    }
}

/// How the files of a repository refer to each other: where its Rust
/// crates, TypeScript configs and Go modules are, so imports resolve to
/// repository paths.
#[derive(Debug)]
pub struct Repo {
    root: PathBuf,
    files: Box<dyn Files>,
    /// Rust crates by name (dashes as underscores): the directory whose
    /// `src` holds the crate's modules.
    crates: BTreeMap<String, String>,
    /// External crate names declared in any `Cargo.toml`, so inline paths
    /// to them count as imports.
    extern_crates: BTreeSet<String>,
    /// `tsconfig.json`s read so far, by the directory they are in.
    tsconfigs: RefCell<HashMap<String, Option<typescript::TsConfig>>>,
    /// `go.mod` modules read so far, by directory: its module path.
    go_mods: RefCell<HashMap<String, Option<String>>>,
}

impl Repo {
    /// A repository whose working directory is `root`. Reads the root
    /// `Cargo.toml` (and its workspace members') up front; the other
    /// configurations are read as files need them.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self::over(root, Box::new(Disk(root.to_path_buf())))
    }

    /// Like [`Repo::new`], but imports resolve against `files` rather than
    /// those in `root`: for a commit that isn't the one checked out.
    #[must_use]
    pub fn over(root: &Path, files: Box<dyn Files>) -> Self {
        let (crates, extern_crates) = rust::crates(files.as_ref());
        Self {
            root: root.to_path_buf(),
            files,
            crates,
            extern_crates,
            tsconfigs: RefCell::default(),
            go_mods: RefCell::default(),
        }
    }

    /// The working directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether the repository-relative `path` is a file.
    #[must_use]
    pub fn is_file(&self, path: &str) -> bool {
        !path.is_empty() && self.files.is_file(path)
    }

    /// Whether the repository-relative `path` is a directory.
    #[must_use]
    pub fn is_dir(&self, path: &str) -> bool {
        self.files.is_dir(path)
    }

    /// Reads the repository-relative `path`, if it is a text file.
    #[must_use]
    pub fn read(&self, path: &str) -> Option<String> {
        self.files.read(path)
    }

    /// A file standing for the directory `dir` (a Go package): its first
    /// source file in name order, tests last, so a component can be found
    /// for it.
    #[must_use]
    pub fn representative(&self, dir: &str) -> Option<String> {
        let mut names: Vec<String> = self
            .files
            .list(dir)
            .into_iter()
            .filter(|(n, is_dir)| !is_dir && Language::of(n).is_some())
            .map(|(n, _)| n)
            .collect();
        names.sort_by_key(|n| (n.ends_with("_test.go"), n.clone()));
        names.first().map(|n| join(dir, n))
    }

    /// Facts about `path`, whose text is `source`.
    #[must_use]
    pub fn facts(&self, path: &str, source: &str) -> FileFacts {
        match Language::of(path) {
            Some(Language::Rust) => rust::facts(self, path, source),
            Some(Language::TypeScript) => typescript::facts(self, path, source),
            Some(Language::Go) => go::facts(self, path, source),
            None => FileFacts::default(),
        }
    }

    /// Reads and studies the repository-relative `path`: empty facts when
    /// it can't be read or isn't a language vert understands.
    #[must_use]
    pub fn facts_of(&self, path: &str) -> FileFacts {
        self.read_facts(path).unwrap_or_else(|| FileFacts {
            language: Language::of(path),
            ..FileFacts::default()
        })
    }

    /// Like [`Repo::facts_of`], but `None` when `path` is in a language
    /// vert understands and couldn't be read as UTF-8 text, so a caller
    /// can tell an unread file from one without imports.
    #[must_use]
    pub fn read_facts(&self, path: &str) -> Option<FileFacts> {
        if Language::of(path).is_none() {
            return Some(FileFacts::default());
        }
        self.read(path).map(|text| self.facts(path, &text))
    }
}

/// `dir` joined with `name`, `/`-separated, for repository paths.
fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() || dir == "." {
        name.to_owned()
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

/// The directory part of a repository path (`""` at the root).
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Resolves `.` and `..` in a `/`-separated repository path; `None` when
/// it climbs out of the repository.
fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    Some(parts.join("/"))
}

/// Parses `source` with `language`.
fn parse(language: &tree_sitter::Language, source: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(language).ok()?;
    parser.parse(source, None)
}

/// The text of `node`.
fn text<'s>(node: Node<'_>, source: &'s str) -> &'s str {
    source.get(node.byte_range()).unwrap_or_default()
}

/// The 1-based line `node` starts on.
fn line(node: Node<'_>) -> usize {
    node.start_position().row + 1
}

/// The named children of `node`.
fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// A compact signature of `node`: its tokens joined by single spaces,
/// leaving out comments and any subtree `skip` says to (bodies).
fn signature(node: Node<'_>, source: &str, skip: &dyn Fn(Node<'_>) -> bool) -> String {
    fn walk(node: Node<'_>, source: &str, skip: &dyn Fn(Node<'_>) -> bool, out: &mut Vec<String>) {
        if node.kind().contains("comment") || skip(node) {
            return;
        }
        if node.child_count() == 0 {
            let t = text(node, source).trim();
            if !t.is_empty() {
                out.push(t.to_owned());
            }
            return;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            walk(child, source, skip, out);
        }
    }
    let mut tokens = Vec::new();
    walk(node, source, skip, &mut tokens);
    tokens.join(" ")
}

/// Unquotes a string literal's text: `"x"`, `'x'` or `` `x` ``.
fn unquote(s: &str) -> String {
    s.trim()
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .to_owned()
}

/// What changed in the structure of a change: public items, imports and
/// tests, file by file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuralDelta {
    /// Public items that are new: (path, item).
    pub added_symbols: Vec<(String, Symbol)>,
    /// Public items that are gone: (path, item as it was).
    pub removed_symbols: Vec<(String, Symbol)>,
    /// Public items whose signature changed: (path, old, new).
    pub changed_symbols: Vec<(String, Symbol, Symbol)>,
    /// Imports that are new: (path, import).
    pub added_imports: Vec<(String, Import)>,
    /// Imports that are gone: (path, import as it was).
    pub removed_imports: Vec<(String, Import)>,
    /// Tests that are new: (path, test name).
    pub added_tests: Vec<(String, String)>,
    /// Touched files in a language vert doesn't understand.
    pub unsupported_files: Vec<String>,
}

impl StructuralDelta {
    /// Whether nothing structural changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added_symbols.is_empty()
            && self.removed_symbols.is_empty()
            && self.changed_symbols.is_empty()
            && self.added_imports.is_empty()
            && self.removed_imports.is_empty()
            && self.added_tests.is_empty()
    }

    /// Adds what changed in `path` between `old` and `new` (either `None`
    /// when the file didn't exist on that side).
    pub fn add_file(&mut self, path: &str, old: Option<&FileFacts>, new: Option<&FileFacts>) {
        let empty = FileFacts::default();
        let (old, new) = (old.unwrap_or(&empty), new.unwrap_or(&empty));
        let owned = |s: &Symbol| (path.to_owned(), s.clone());
        let before: BTreeMap<(SymbolKind, &str), &Symbol> = old
            .exports
            .iter()
            .map(|s| ((s.kind, s.name.as_str()), s))
            .collect();
        let after: BTreeMap<(SymbolKind, &str), &Symbol> = new
            .exports
            .iter()
            .map(|s| ((s.kind, s.name.as_str()), s))
            .collect();
        for (key, s) in &after {
            match before.get(key) {
                None => self.added_symbols.push(owned(s)),
                Some(o) if o.signature != s.signature => {
                    self.changed_symbols
                        .push((path.to_owned(), (*o).clone(), (*s).clone()));
                }
                Some(_) => {}
            }
        }
        for (key, s) in &before {
            if !after.contains_key(key) {
                self.removed_symbols.push(owned(s));
            }
        }
        let raw = |f: &FileFacts| -> BTreeSet<String> {
            f.imports.iter().map(|i| i.raw.clone()).collect()
        };
        let (was, is) = (raw(old), raw(new));
        let mut seen = BTreeSet::new();
        for i in &new.imports {
            if !was.contains(&i.raw) && seen.insert(i.raw.clone()) {
                self.added_imports.push((path.to_owned(), i.clone()));
            }
        }
        let mut seen = BTreeSet::new();
        for i in &old.imports {
            if !is.contains(&i.raw) && seen.insert(i.raw.clone()) {
                self.removed_imports.push((path.to_owned(), i.clone()));
            }
        }
        let tests: BTreeSet<&String> = old.tests.iter().collect();
        for t in &new.tests {
            if !tests.contains(t) {
                self.added_tests.push((path.to_owned(), t.clone()));
            }
        }
    }
}

/// Where the two sides of a change are read from, file by file.
pub trait Sides {
    /// The file's text before the change, if it existed.
    fn before(&self, path: &str) -> Option<String>;
    /// The file's text after the change, if it exists.
    fn after(&self, path: &str) -> Option<String>;
    /// Whether the old side can be read at all: when it can't (a pull
    /// request's base), a file the change didn't add can't be compared.
    fn knows_old(&self) -> bool {
        true
    }
    /// All the files there are after the change, when those aren't the
    /// ones in the checkout: a branch or commit that isn't checked out.
    fn files(&self) -> Option<Box<dyn Files>> {
        None
    }
}

/// The structural delta of the change whose diff is `files`, reading each
/// touched file's two sides from `sides`. A renamed file is compared with
/// its old path's text. Without an old side, only added files count.
#[must_use]
pub fn delta(
    repo: &Repo,
    files: &[crate::git::diff::FileDiff],
    sides: &dyn Sides,
) -> StructuralDelta {
    delta_with(repo, files, sides, &|path| {
        sides.after(path).map(|t| repo.facts(path, &t))
    })
}

/// [`delta`], taking each touched file's new facts from `after` instead
/// of reading and parsing it again, for a caller that already has them.
#[must_use]
pub fn delta_with(
    repo: &Repo,
    files: &[crate::git::diff::FileDiff],
    sides: &dyn Sides,
    after: &dyn Fn(&str) -> Option<FileFacts>,
) -> StructuralDelta {
    let mut out = StructuralDelta::default();
    for f in files {
        let path = f.stat.path.as_str();
        let old_path = f.stat.old_path.as_deref().unwrap_or(path);
        if Language::of(path).is_none() {
            out.unsupported_files.push(path.to_owned());
            continue;
        }
        if !sides.knows_old() && f.stat.status != crate::git::FileStatus::Added {
            continue;
        }
        let old = sides
            .knows_old()
            .then(|| sides.before(old_path))
            .flatten()
            .map(|t| repo.facts(old_path, &t));
        let new = after(path);
        out.add_file(path, old.as_ref(), new.as_ref());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_come_from_extensions() {
        for (path, lang) in [
            ("a.ts", Some(Language::TypeScript)),
            ("a.mjs", Some(Language::TypeScript)),
            ("x/y.jsx", Some(Language::TypeScript)),
            ("main.go", Some(Language::Go)),
            ("lib.rs", Some(Language::Rust)),
            (".rs", None),
            ("Makefile", None),
            ("a.py", None),
        ] {
            assert_eq!(Language::of(path), lang, "{path}");
        }
        assert_eq!(Language::Go.name(), "Go");
        assert_eq!(SymbolKind::Interface.name(), "interface");
    }

    #[test]
    fn paths_normalize_inside_the_repository() {
        assert_eq!(normalize("a/./b/../c").as_deref(), Some("a/c"));
        assert_eq!(normalize("../x"), None);
        assert_eq!(join("", "a.rs"), "a.rs");
        assert_eq!(join("src/", "a.rs"), "src/a.rs");
        assert_eq!(parent("src/a.rs"), "src");
        assert_eq!(parent("a.rs"), "");
        assert_eq!(unquote(" \"net/http\" "), "net/http");
    }

    #[test]
    fn unsupported_files_have_no_facts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Repo::new(dir.path());
        assert_eq!(repo.facts("notes.md", "# hi"), FileFacts::default());
        assert_eq!(repo.facts_of("missing.py"), FileFacts::default());
        let missing = repo.facts_of("missing.rs");
        assert_eq!(missing.language, Some(Language::Rust));
        assert_eq!(missing.imports, []);
        assert_eq!(repo.representative("nope"), None);
    }

    fn sym(name: &str, sig: &str) -> Symbol {
        Symbol {
            kind: SymbolKind::Function,
            name: name.to_owned(),
            signature: sig.to_owned(),
            line: 1,
        }
    }

    fn import(raw: &str) -> Import {
        Import {
            raw: raw.to_owned(),
            resolved: None,
            line: 1,
            in_test: false,
        }
    }

    #[test]
    fn deltas_compare_exports_imports_and_tests() {
        let old = FileFacts {
            language: Some(Language::Rust),
            imports: vec![import("std::fs"), import("std::io")],
            exports: vec![sym("a", "fn a()"), sym("b", "fn b()")],
            tests: vec!["t1".to_owned()],
        };
        let new = FileFacts {
            language: Some(Language::Rust),
            imports: vec![import("std::io"), import("std::net"), import("std::net")],
            exports: vec![sym("a", "fn a(x: u8)"), sym("c", "fn c()")],
            tests: vec!["t1".to_owned(), "t2".to_owned()],
        };
        let mut d = StructuralDelta::default();
        assert!(d.is_empty());
        d.add_file("src/x.rs", Some(&old), Some(&new));
        assert!(!d.is_empty());
        assert_eq!(
            d.added_symbols,
            [("src/x.rs".to_owned(), sym("c", "fn c()"))]
        );
        assert_eq!(d.removed_symbols[0].1.name, "b");
        assert_eq!(d.changed_symbols[0].2.signature, "fn a(x: u8)");
        assert_eq!(d.added_imports.len(), 1, "duplicates count once");
        assert_eq!(d.added_imports[0].1.raw, "std::net");
        assert_eq!(d.removed_imports[0].1.raw, "std::fs");
        assert_eq!(d.added_tests, [("src/x.rs".to_owned(), "t2".to_owned())]);

        let mut gone = StructuralDelta::default();
        assert!(gone.is_empty());
        gone.add_file("src/x.rs", Some(&old), None);
        assert_eq!(gone.removed_symbols.len(), 2);
        assert_eq!(gone.removed_imports.len(), 2);
    }

    struct Fixed {
        old: Option<&'static str>,
        new: Option<&'static str>,
        knows: bool,
    }

    impl Sides for Fixed {
        fn before(&self, _: &str) -> Option<String> {
            self.old.map(str::to_owned)
        }
        fn after(&self, _: &str) -> Option<String> {
            self.new.map(str::to_owned)
        }
        fn knows_old(&self) -> bool {
            self.knows
        }
    }

    fn diff(path: &str, status: crate::git::FileStatus) -> crate::git::diff::FileDiff {
        crate::git::diff::FileDiff {
            stat: crate::git::FileStat {
                path: path.to_owned(),
                old_path: None,
                status,
                added: 1,
                removed: 0,
                binary: false,
            },
            hunks: Vec::new(),
        }
    }

    #[test]
    fn deltas_read_both_sides_of_each_touched_file() {
        use crate::git::FileStatus;
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = Repo::new(dir.path());
        let files = [
            diff("src/a.rs", FileStatus::Modified),
            diff("notes.md", FileStatus::Added),
        ];
        let sides = Fixed {
            old: Some("pub fn a() {}"),
            new: Some("pub fn a(x: u8) {}\npub fn b() {}"),
            knows: true,
        };
        let d = delta(&repo, &files, &sides);
        assert_eq!(d.unsupported_files, ["notes.md"]);
        assert_eq!(d.changed_symbols.len(), 1);
        assert_eq!(d.added_symbols[0].1.name, "b");
        let unknown = Fixed {
            knows: false,
            ..sides
        };
        assert!(
            delta(&repo, &files, &unknown).is_empty(),
            "a modified file needs its old side"
        );
        let added = [diff("src/new.rs", FileStatus::Added)];
        assert_eq!(delta(&repo, &added, &unknown).added_symbols.len(), 2);
    }
}
