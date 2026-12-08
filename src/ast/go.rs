//! Go: `import` specs; exported (capitalised) top-level functions, methods
//! on exported types, types, constants and variables; and `Test*`,
//! `Benchmark*`, `Fuzz*` and `Example*` functions in `_test.go` files.
//!
//! An import under the module path of the nearest `go.mod` resolves to
//! that package's directory in the repository.

use tree_sitter::Node;

use super::{
    FileFacts, Import, Language, Repo, Symbol, SymbolKind, children, join, line, parent, signature,
    text, unquote,
};

/// Test function prefixes `go test` runs.
const TEST_PREFIXES: [&str; 4] = ["Test", "Benchmark", "Fuzz", "Example"];

/// Whether `name` is a Go test function: a test prefix not followed by a
/// lowercase letter (`TestLogin`, `Test`, `Test_x`, but not `Testify`).
fn is_test_name(name: &str) -> bool {
    TEST_PREFIXES.iter().any(|p| {
        name.strip_prefix(p)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_lowercase()))
    })
}

impl Repo {
    /// The nearest `go.mod` at or above `dir`: its directory and module path.
    fn go_mod(&self, dir: &str) -> Option<(String, String)> {
        let known = self.go_mods.borrow().get(dir).cloned();
        let module = if let Some(m) = known {
            m
        } else {
            let m = self
                .read(&join(dir, "go.mod"))
                .and_then(|t| module_path(&t));
            self.go_mods.borrow_mut().insert(dir.to_owned(), m.clone());
            m
        };
        match module {
            Some(m) => Some((dir.to_owned(), m)),
            None if dir.is_empty() => None,
            None => self.go_mod(parent(dir)),
        }
    }
}

/// The `module` line of a `go.mod`.
fn module_path(go_mod: &str) -> Option<String> {
    go_mod.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("module")?;
        rest.starts_with(char::is_whitespace)
            .then(|| unquote(rest.trim()))
            .filter(|m| !m.is_empty())
    })
}

/// Whether `name` is exported: it starts with an upper-case letter.
fn exported(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
}

/// Facts about the Go file `path`, whose text is `source`.
pub(super) fn facts(repo: &Repo, path: &str, source: &str) -> FileFacts {
    let mut facts = FileFacts {
        language: Some(Language::Go),
        ..FileFacts::default()
    };
    let Some(tree) = super::parse(&tree_sitter_go::LANGUAGE.into(), source) else {
        return facts;
    };
    let module = repo.go_mod(parent(path));
    let root = tree.root_node();
    let mut specs = Vec::new();
    collect_imports(root, &mut specs);
    facts.imports = specs
        .into_iter()
        .map(|spec| {
            let raw = spec
                .child_by_field_name("path")
                .map(|p| unquote(text(p, source)))
                .unwrap_or_default();
            let resolved = module.as_ref().and_then(|(dir, m)| {
                let rest = if raw == *m {
                    Some("")
                } else {
                    raw.strip_prefix(&format!("{m}/"))
                };
                rest.map(|r| {
                    if r.is_empty() {
                        dir.clone()
                    } else {
                        join(dir, r)
                    }
                })
                .filter(|p| repo.is_dir(p))
            });
            Import {
                raw,
                resolved,
                line: line(spec),
                in_test: false,
            }
        })
        .collect();
    let test_file = path.ends_with("_test.go");
    for decl in children(root) {
        declarations(decl, source, test_file, &mut facts);
    }
    facts
}

fn collect_imports<'t>(node: Node<'t>, out: &mut Vec<Node<'t>>) {
    for child in children(node) {
        match child.kind() {
            "import_spec" => out.push(child),
            "import_declaration" | "import_spec_list" => collect_imports(child, out),
            _ => {}
        }
    }
}

/// Leaves function bodies out of a signature.
fn skip(n: Node<'_>) -> bool {
    n.kind() == "block"
}

/// Adds the exported symbols and tests one top-level declaration holds.
fn declarations(decl: Node<'_>, source: &str, test_file: bool, facts: &mut FileFacts) {
    let symbol = |kind, name: String, at: Node<'_>| Symbol {
        kind,
        name,
        signature: signature(at, source, &skip),
        line: line(at),
    };
    match decl.kind() {
        "function_declaration" => {
            let Some(name) = decl.child_by_field_name("name").map(|n| text(n, source)) else {
                return;
            };
            if test_file && is_test_name(name) {
                facts.tests.push(name.to_owned());
            }
            if exported(name) {
                facts
                    .exports
                    .push(symbol(SymbolKind::Function, name.to_owned(), decl));
            }
        }
        "method_declaration" => {
            let name = decl.child_by_field_name("name").map(|n| text(n, source));
            let receiver = decl
                .child_by_field_name("receiver")
                .map(|r| receiver_type(r, source))
                .unwrap_or_default();
            if let Some(name) = name
                && exported(name)
                && exported(&receiver)
            {
                facts.exports.push(symbol(
                    SymbolKind::Function,
                    format!("{receiver}.{name}"),
                    decl,
                ));
            }
        }
        "type_declaration" => {
            for spec in children(decl) {
                if let Some(name) = spec.child_by_field_name("name").map(|n| text(n, source))
                    && exported(name)
                {
                    let kind = match spec.child_by_field_name("type").map(|t| t.kind()) {
                        Some("interface_type") => SymbolKind::Interface,
                        _ => SymbolKind::Type,
                    };
                    facts.exports.push(symbol(kind, name.to_owned(), spec));
                }
            }
        }
        "const_declaration" | "var_declaration" => {
            let mut specs = Vec::new();
            for c in children(decl) {
                match c.kind() {
                    "const_spec" | "var_spec" => specs.push(c),
                    "var_spec_list" => {
                        specs.extend(children(c).into_iter().filter(|s| s.kind() == "var_spec"));
                    }
                    _ => {}
                }
            }
            for spec in specs {
                for name in children(spec)
                    .into_iter()
                    .filter(|n| n.kind() == "identifier")
                {
                    let name = text(name, source);
                    if exported(name) {
                        facts
                            .exports
                            .push(symbol(SymbolKind::Constant, name.to_owned(), spec));
                    }
                }
            }
        }
        _ => {}
    }
}

/// The type name of a method receiver, without `*` or type parameters.
fn receiver_type(receiver: Node<'_>, source: &str) -> String {
    let t = text(receiver, source);
    let inner = t.trim().trim_start_matches('(').trim_end_matches(')');
    let ty = inner.split_whitespace().last().unwrap_or_default();
    ty.trim_start_matches('*')
        .split('[')
        .next()
        .unwrap_or_default()
        .to_owned()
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

    #[test]
    fn module_imports_resolve_to_package_directories() {
        let (_d, repo) = repo(&[
            ("go.mod", "// c\nmodule example.com/shop\n\ngo 1.22\n"),
            ("internal/store/store.go", ""),
            ("cmd/api/main.go", ""),
        ]);
        let source = "package main\n\nimport (\n\t\"fmt\"\n\tnethttp \"net/http\"\n\t\"example.com/shop/internal/store\"\n\t\"example.com/shop/internal/gone\"\n)\nimport \"example.com/shop\"\n";
        let facts = repo.facts("cmd/api/main.go", source);
        let found: Vec<(&str, Option<&str>, usize)> = facts
            .imports
            .iter()
            .map(|i| (i.raw.as_str(), i.resolved.as_deref(), i.line))
            .collect();
        assert_eq!(
            found,
            [
                ("fmt", None, 4),
                ("net/http", None, 5),
                ("example.com/shop/internal/store", Some("internal/store"), 6),
                ("example.com/shop/internal/gone", None, 7),
                ("example.com/shop", Some(""), 9),
            ]
        );
        assert_eq!(
            repo.representative("internal/store").as_deref(),
            Some("internal/store/store.go")
        );
        assert_eq!(module_path("module \"x/y\"\n").as_deref(), Some("x/y"));
        assert_eq!(module_path("modules x\n"), None);
    }

    #[test]
    fn nested_modules_and_missing_go_mod() {
        let (_d, repo) = repo(&[("svc/go.mod", "module svc\n"), ("svc/db/db.go", "")]);
        let facts = repo.facts("svc/cmd/main.go", "package main\nimport \"svc/db\"\n");
        assert_eq!(facts.imports[0].resolved.as_deref(), Some("svc/db"));
        let loose = repo.facts("other/x.go", "package x\nimport \"svc/db\"\n");
        assert_eq!(loose.imports[0].resolved, None);
    }

    #[test]
    fn exports_are_capitalised() {
        let (_d, repo) = repo(&[]);
        let source = "package store\n\nfunc Open(dsn string) (*DB, error) { return nil, nil }\nfunc helper() {}\ntype DB struct { conn int }\ntype Reader interface { Read() }\ntype row struct{}\nfunc (d *DB) Close() error { return nil }\nfunc (r row) Scan() {}\nfunc (d *DB) close() {}\nconst Max, min = 3, 1\nvar (\n\tDefault = 1\n\tother = 2\n)\n";
        let facts = repo.facts("store/store.go", source);
        let names: Vec<(SymbolKind, &str)> = facts
            .exports
            .iter()
            .map(|s| (s.kind, s.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                (SymbolKind::Function, "Open"),
                (SymbolKind::Type, "DB"),
                (SymbolKind::Interface, "Reader"),
                (SymbolKind::Function, "DB.Close"),
                (SymbolKind::Constant, "Max"),
                (SymbolKind::Constant, "Default"),
            ]
        );
        assert_eq!(
            facts.exports[0].signature,
            "func Open ( dsn string ) ( * DB , error )"
        );
    }

    #[test]
    fn tests_live_in_test_files() {
        let (_d, repo) = repo(&[]);
        let source = "package store\nfunc TestOpen(t *testing.T) {}\nfunc BenchmarkOpen(b *testing.B) {}\nfunc FuzzX(f *testing.F) {}\nfunc ExampleOpen() {}\nfunc helper() {}\nfunc Testify() {}\nfunc Test_x(t *testing.T) {}\n";
        assert_eq!(
            repo.facts("store/store_test.go", source).tests,
            [
                "TestOpen",
                "BenchmarkOpen",
                "FuzzX",
                "ExampleOpen",
                "Test_x"
            ]
        );
        assert_eq!(
            repo.facts("store/store.go", source).tests,
            Vec::<String>::new()
        );
    }
}
