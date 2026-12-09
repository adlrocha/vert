//! TypeScript, TSX and JavaScript: static `import`s, `export … from`,
//! `require()` and dynamic `import()`; exported declarations; and
//! `test`/`it`/`describe` calls in test files.
//!
//! Relative specifiers resolve against the file's directory, trying the
//! path itself, then each source extension, then an `index` file inside it.
//! Bare specifiers resolve through the nearest `tsconfig.json`'s
//! `compilerOptions.paths` and `baseUrl` (comments and trailing commas
//! allowed), and are external otherwise.

use std::collections::BTreeSet;
use std::path::Path;

use tree_sitter::Node;

use super::{
    FileFacts, Import, Language, Repo, Symbol, SymbolKind, children, join, line, normalize, parent,
    signature, text, unquote,
};

/// Extensions tried after a specifier, in order.
const EXTENSIONS: [&str; 8] = [
    ".ts", ".tsx", ".d.ts", ".js", ".jsx", ".mjs", ".cjs", ".mts",
];
/// Calls that declare tests.
const TEST_CALLS: [&str; 3] = ["test", "it", "describe"];

/// What vert reads from a `tsconfig.json`, with what it `extends`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsConfig {
    /// `compilerOptions.baseUrl`, repository-relative.
    base_url: Option<String>,
    /// `compilerOptions.paths`: each pattern with its targets, already
    /// repository-relative (against the `baseUrl` in effect, else the
    /// directory of the file that defines them).
    paths: Vec<(String, Vec<String>)>,
}

/// Most `extends` links followed from one `tsconfig.json`.
const MAX_EXTENDS: usize = 8;

impl TsConfig {
    /// Reads the config file `file`, following relative `extends` (a
    /// string or a list, later entries winning) at most `depth` deep.
    fn load(repo: &Repo, file: &str, depth: usize) -> Option<Self> {
        let json: serde_json::Value = serde_json::from_str(&strip_jsonc(&repo.read(file)?)).ok()?;
        let dir = parent(file);
        let mut inherited = Self {
            base_url: None,
            paths: Vec::new(),
        };
        let extends: Vec<&str> = match json.get("extends") {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(list)) => {
                list.iter().filter_map(serde_json::Value::as_str).collect()
            }
            _ => Vec::new(),
        };
        for base in extends.into_iter().filter(|b| b.starts_with('.')) {
            let Some(target) = normalize(&join(dir, base)) else {
                continue;
            };
            let json = std::path::Path::new(&target)
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            let target = if json || repo.is_file(&target) {
                target
            } else {
                format!("{target}.json")
            };
            if let Some(parent) = depth
                .checked_sub(1)
                .and_then(|d| Self::load(repo, &target, d))
            {
                inherited.base_url = parent.base_url.or(inherited.base_url);
                if !parent.paths.is_empty() {
                    inherited.paths = parent.paths;
                }
            }
        }
        let options = json.get("compilerOptions");
        let base_url = options
            .and_then(|o| o.get("baseUrl"))
            .and_then(serde_json::Value::as_str)
            .and_then(|b| normalize(&join(dir, b)))
            .or(inherited.base_url);
        let anchor = base_url.clone().unwrap_or_else(|| dir.to_owned());
        let paths = options
            .and_then(|o| o.get("paths"))
            .and_then(serde_json::Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(pattern, targets)| {
                        let targets = targets
                            .as_array()
                            .map(|t| {
                                t.iter()
                                    .filter_map(serde_json::Value::as_str)
                                    .map(|t| join(&anchor, t))
                                    .collect()
                            })
                            .unwrap_or_default();
                        (pattern.clone(), targets)
                    })
                    .collect()
            })
            .unwrap_or(inherited.paths);
        Some(Self { base_url, paths })
    }

    /// The paths a bare specifier maps to, most specific pattern first.
    fn candidates(&self, spec: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut patterns: Vec<&(String, Vec<String>)> = self.paths.iter().collect();
        patterns.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        for (pattern, targets) in patterns {
            let captured = match pattern.split_once('*') {
                Some((pre, post)) => spec
                    .strip_prefix(pre)
                    .and_then(|rest| rest.strip_suffix(post))
                    .map(str::to_owned),
                None => (pattern == spec).then(String::new),
            };
            if let Some(star) = captured {
                out.extend(
                    targets
                        .iter()
                        .filter_map(|t| normalize(&t.replace('*', &star))),
                );
            }
        }
        if let Some(base_url) = &self.base_url {
            out.extend(normalize(&join(base_url, spec)));
        }
        out
    }
}

/// JSON with comments and trailing commas made plain JSON.
fn strip_jsonc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                out.extend(chars.next());
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            ('/', Some('/')) => {
                for n in chars.by_ref() {
                    if n == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut prev = ' ';
                for n in chars.by_ref() {
                    if prev == '*' && n == '/' {
                        break;
                    }
                    prev = n;
                }
            }
            (',', _) => {
                let rest: String = chars.clone().collect();
                let next = rest.trim_start().chars().next();
                if !matches!(next, Some('}' | ']')) {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    out
}

impl Repo {
    /// The nearest `tsconfig.json` at or above `dir`.
    fn tsconfig(&self, dir: &str) -> Option<TsConfig> {
        if let Some(known) = self.tsconfigs.borrow().get(dir) {
            return known.clone();
        }
        let here = TsConfig::load(self, &join(dir, "tsconfig.json"), MAX_EXTENDS);
        let found = match here {
            Some(config) => Some(config),
            None if dir.is_empty() => None,
            None => self.tsconfig(parent(dir)),
        };
        self.tsconfigs
            .borrow_mut()
            .insert(dir.to_owned(), found.clone());
        found
    }

    /// The file `base` names: itself, with an extension, or its `index`.
    fn ts_file(&self, base: &str) -> Option<String> {
        let mut tries = vec![base.to_owned()];
        // ESM style: `./x.js` written for `x.ts`.
        if let Some(stem) = base.strip_suffix(".js") {
            tries.extend([format!("{stem}.ts"), format!("{stem}.tsx")]);
        }
        tries.extend(EXTENSIONS.iter().map(|e| format!("{base}{e}")));
        tries.extend(EXTENSIONS.iter().map(|e| format!("{base}/index{e}")));
        tries.into_iter().find(|t| self.is_file(t))
    }

    /// Resolves `spec`, imported by `path`, to a repository file.
    fn resolve_ts(&self, path: &str, spec: &str) -> Option<String> {
        let dir = parent(path);
        if spec.starts_with("./") || spec.starts_with("../") || spec == "." || spec == ".." {
            return self.ts_file(&normalize(&join(dir, spec))?);
        }
        self.tsconfig(dir)?
            .candidates(spec)
            .iter()
            .find_map(|c| self.ts_file(c))
    }
}

/// Whether `path` holds tests by name: `*.test.*`, `*.spec.*` or under
/// `__tests__/`.
fn is_test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.contains(".test.") || name.contains(".spec.") || path.split('/').any(|p| p == "__tests__")
}

/// Facts about the TypeScript or JavaScript file `path`, whose text is
/// `source`.
pub(super) fn facts(repo: &Repo, path: &str, source: &str) -> FileFacts {
    let mut facts = FileFacts {
        language: Some(Language::TypeScript),
        ..FileFacts::default()
    };
    // TSX reads plain JavaScript and JSX alike; only `.ts` files, where
    // `<T>x` is a cast, need the TypeScript grammar.
    let jsx = !Path::new(path).extension().is_some_and(|e| {
        e.eq_ignore_ascii_case("ts")
            || e.eq_ignore_ascii_case("mts")
            || e.eq_ignore_ascii_case("cts")
    });
    let grammar = if jsx {
        tree_sitter_typescript::LANGUAGE_TSX
    } else {
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT
    };
    let Some(tree) = super::parse(&grammar.into(), source) else {
        return facts;
    };
    let root = tree.root_node();
    let mut specs = Vec::new();
    let mut tests = Vec::new();
    walk(root, source, is_test_file(path), &mut specs, &mut tests);
    let mut seen = BTreeSet::new();
    facts.imports = specs
        .into_iter()
        .filter(|(raw, _)| seen.insert(raw.clone()))
        .map(|(raw, line)| Import {
            resolved: repo.resolve_ts(path, &raw),
            raw,
            line,
            in_test: false,
        })
        .collect();
    facts.tests = tests;
    facts.exports = children(root)
        .into_iter()
        .filter(|n| n.kind() == "export_statement")
        .flat_map(|n| exports(n, source))
        .collect();
    facts
}

/// The string a call's first argument is, if it is one.
fn first_string(call: Node<'_>, source: &str) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let first = children(args).into_iter().next()?;
    matches!(first.kind(), "string" | "template_string").then(|| unquote(text(first, source)))
}

fn walk(
    node: Node<'_>,
    source: &str,
    test_file: bool,
    specs: &mut Vec<(String, usize)>,
    tests: &mut Vec<String>,
) {
    match node.kind() {
        "import_statement" | "export_statement" => {
            if let Some(s) = node.child_by_field_name("source") {
                specs.push((unquote(text(s, source)), line(node)));
            }
        }
        "call_expression" => {
            if let Some(f) = node.child_by_field_name("function") {
                let name = text(f, source);
                if (name == "require" || f.kind() == "import")
                    && let Some(spec) = first_string(node, source)
                {
                    specs.push((spec, line(node)));
                }
                let callee = match f.kind() {
                    "member_expression" => f
                        .child_by_field_name("object")
                        .map_or("", |o| text(o, source)),
                    _ => name,
                };
                if test_file
                    && TEST_CALLS.contains(&callee)
                    && let Some(title) = first_string(node, source)
                {
                    tests.push(title);
                }
            }
        }
        _ => {}
    }
    for child in children(node) {
        walk(child, source, test_file, specs, tests);
    }
}

/// Leaves function bodies out of a signature.
fn skip(n: Node<'_>) -> bool {
    n.kind() == "statement_block"
}

/// The symbols one `export` statement declares.
fn exports(node: Node<'_>, source: &str) -> Vec<Symbol> {
    let symbol = |kind, name: &str, at: Node<'_>| Symbol {
        kind,
        name: name.to_owned(),
        signature: signature(at, source, &skip),
        line: line(node),
    };
    let declaration = node
        .child_by_field_name("declaration")
        .or_else(|| node.child_by_field_name("value"));
    if let Some(decl) = declaration {
        let kind = match decl.kind() {
            "function_declaration" | "generator_function_declaration" | "function_signature" => {
                Some(SymbolKind::Function)
            }
            "class_declaration"
            | "abstract_class_declaration"
            | "type_alias_declaration"
            | "enum_declaration" => Some(SymbolKind::Type),
            "interface_declaration" => Some(SymbolKind::Interface),
            "internal_module" | "module" => Some(SymbolKind::Module),
            "lexical_declaration" | "variable_declaration" => {
                return children(decl)
                    .into_iter()
                    .filter(|d| d.kind() == "variable_declarator")
                    .filter_map(|d| {
                        let name = d.child_by_field_name("name")?;
                        let kind = match d.child_by_field_name("value").map(|v| v.kind()) {
                            Some("arrow_function" | "function_expression" | "function") => {
                                SymbolKind::Function
                            }
                            _ => SymbolKind::Constant,
                        };
                        Some(symbol(kind, text(name, source), d))
                    })
                    .collect();
            }
            _ => None,
        };
        let name = decl
            .child_by_field_name("name")
            .map_or("default", |n| text(n, source));
        return vec![symbol(kind.unwrap_or(SymbolKind::Constant), name, node)];
    }
    if node.child_by_field_name("source").is_some() {
        // Re-exports belong to the module they come from.
        return Vec::new();
    }
    children(node)
        .into_iter()
        .filter(|c| c.kind() == "export_clause")
        .flat_map(children)
        .filter(|s| s.kind() == "export_specifier")
        .filter_map(|s| {
            let name = s
                .child_by_field_name("alias")
                .or_else(|| s.child_by_field_name("name"))?;
            Some(symbol(SymbolKind::Constant, text(name, source), s))
        })
        .collect()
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

    fn raws(facts: &FileFacts) -> Vec<(&str, Option<&str>)> {
        facts
            .imports
            .iter()
            .map(|i| (i.raw.as_str(), i.resolved.as_deref()))
            .collect()
    }

    #[test]
    fn resolves_relative_alias_and_base_url_imports() {
        let (_d, repo) = repo(&[
            (
                "tsconfig.json",
                "{\n // comment\n \"compilerOptions\": {\n  \"baseUrl\": \"src\", /* why */\n  \"paths\": {\"@/*\": [\"*\"], \"@ui\": [\"ui/index.ts\"],},\n },\n \"url\": \"http://x//y\"\n}\n",
            ),
            ("src/app.ts", ""),
            ("src/ui/index.ts", ""),
            ("src/ui/button.tsx", ""),
            ("src/lib/util.ts", ""),
            ("src/esm.ts", ""),
        ]);
        let source = "import { a } from './app';\nimport B from \"./ui/button\";\nimport * as ui from '@ui';\nimport u from '@/lib/util';\nimport l from 'lib/util';\nexport { x } from './ui';\nconst fs = require('fs');\nconst lazy = await import('./esm.js');\nimport react from 'react';\nimport up from '../../outside';\n";
        let facts = repo.facts("src/main.ts", source);
        assert_eq!(
            raws(&facts),
            [
                ("./app", Some("src/app.ts")),
                ("./ui/button", Some("src/ui/button.tsx")),
                ("@ui", Some("src/ui/index.ts")),
                ("@/lib/util", Some("src/lib/util.ts")),
                ("lib/util", Some("src/lib/util.ts")),
                ("./ui", Some("src/ui/index.ts")),
                ("fs", None),
                ("./esm.js", Some("src/esm.ts")),
                ("react", None),
                ("../../outside", None),
            ]
        );
        assert_eq!(facts.imports[6].line, 7);
    }

    #[test]
    fn without_tsconfig_bare_imports_are_external() {
        let (_d, repo) = repo(&[("lib/a.js", "")]);
        let facts = repo.facts(
            "web/x.jsx",
            "import a from '../lib/a';\nimport b from 'lib/a';\nconst C = () => <div/>;\n",
        );
        assert_eq!(
            raws(&facts),
            [("../lib/a", Some("lib/a.js")), ("lib/a", None)]
        );
        assert_eq!(TsConfig::load(&repo, "tsconfig.json", MAX_EXTENDS), None);
    }

    #[test]
    fn follows_extends_and_reads_jsx_in_js_files() {
        let (_d, repo) = repo(&[
            (
                "tsconfig.base.json",
                "{\"compilerOptions\": {\"baseUrl\": \"packages\", \"paths\": {\"@db/*\": [\"db/*\"]}}}",
            ),
            ("web/tsconfig.json", "{\"extends\": \"../tsconfig.base\"}"),
            (
                "loop/tsconfig.json",
                "{\"extends\": [\"./tsconfig.json\", \"lib-config\"]}",
            ),
            ("packages/db/query.ts", ""),
        ]);
        let facts = repo.facts(
            "web/ui/app.js",
            "const C = () => <div>{x}</div>;\nimport { q } from '@db/query';\n",
        );
        assert_eq!(raws(&facts), [("@db/query", Some("packages/db/query.ts"))]);
        // A config that extends itself stops after a few links.
        let looping = repo.facts("loop/a.ts", "import a from '@db/query';\n");
        assert_eq!(raws(&looping), [("@db/query", None)]);
    }

    #[test]
    fn exports_and_their_signatures() {
        let (_d, repo) = repo(&[]);
        let source = "export function run(a: number): number { return a; }\nexport class Box { open(): void { go(); } }\nexport interface Props { id: string }\nexport type Id = string;\nexport enum Mode { A }\nexport const LIMIT = 3, handler = (x: number) => { return x; };\nexport default function main() {}\nconst hidden = 1;\nexport { hidden as visible };\nexport * from './other';\nfunction internal() {}\n";
        let facts = repo.facts("src/a.ts", source);
        let names: Vec<(SymbolKind, &str)> = facts
            .exports
            .iter()
            .map(|s| (s.kind, s.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                (SymbolKind::Function, "run"),
                (SymbolKind::Type, "Box"),
                (SymbolKind::Interface, "Props"),
                (SymbolKind::Type, "Id"),
                (SymbolKind::Type, "Mode"),
                (SymbolKind::Constant, "LIMIT"),
                (SymbolKind::Function, "handler"),
                (SymbolKind::Function, "main"),
                (SymbolKind::Constant, "visible"),
            ]
        );
        assert_eq!(
            facts.exports[0].signature,
            "export function run ( a : number ) : number"
        );
        assert!(
            !facts.exports[1].signature.contains("go"),
            "{}",
            facts.exports[1].signature
        );
        let anonymous = repo.facts("src/b.ts", "export default 42;\n");
        assert_eq!(anonymous.exports[0].name, "default");
    }

    #[test]
    fn tests_come_from_test_files_only() {
        let (_d, repo) = repo(&[]);
        let source = "describe('login', () => {\n  it('works', () => {});\n  test.skip('each', () => {});\n});\n";
        let facts = repo.facts("src/login.test.ts", source);
        assert_eq!(facts.tests, ["login", "works", "each"]);
        assert_eq!(repo.facts("src/__tests__/a.tsx", source).tests.len(), 3);
        assert_eq!(
            repo.facts("src/login.ts", source).tests,
            Vec::<String>::new()
        );
    }

    #[test]
    fn jsonc_is_made_plain() {
        assert_eq!(
            strip_jsonc("{\"a\": \"// no\", /* x */ \"b\": [1,],}"),
            "{\"a\": \"// no\",  \"b\": [1]}"
        );
        assert_eq!(strip_jsonc("{\"q\": \"\\\"\"}"), "{\"q\": \"\\\"\"}");
    }
}
