//! `vert check` end to end: the real binary on throwaway Rust, TypeScript
//! and Go repositories, failing on a forbidden import with its file, line
//! and rule, and passing again once it is gone.

use std::path::Path;
use std::process::Command;

/// Writes `files` into a new git repository with one commit.
fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, text) in files {
        write(dir.path(), path, text);
    }
    let repo = git2::Repository::init(dir.path()).expect("init");
    let mut index = repo.index().expect("index");
    index
        .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
        .expect("add");
    index.write().expect("write index");
    let tree = repo
        .find_tree(index.write_tree().expect("tree"))
        .expect("find tree");
    let sig = git2::Signature::now("Agent", "agent@example.com").expect("sig");
    repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
        .expect("commit");
    dir
}

fn write(root: &Path, path: &str, text: &str) {
    let p = root.join(path);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, text).expect("write");
}

/// Runs `vert check ARGS` in `root`, with a private cache: its exit code
/// and output.
fn check(root: &Path, args: &[&str]) -> (i32, String) {
    let cache = tempfile::tempdir().expect("cache");
    let out = Command::new(env!("CARGO_BIN_EXE_vert"))
        .arg("check")
        .arg(root)
        .args(args)
        .env("XDG_CACHE_HOME", cache.path())
        .output()
        .expect("run vert");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    (out.status.code().unwrap_or(-1), text)
}

/// Checks that `root` passes, then fails once `bad` is written to `path`
/// with `expected` in the report, and passes again once `good` is back.
fn fails_then_passes(root: &Path, path: &str, good: &str, bad: &str, expected: &str) {
    let (code, text) = check(root, &[]);
    assert_eq!(code, 0, "{text}");
    write(root, path, bad);
    let (code, text) = check(root, &[]);
    assert_eq!(code, 1, "{text}");
    assert!(text.contains(expected), "expected {expected:?} in:\n{text}");
    let (code, json) = check(root, &["--diff", "--json"]);
    assert_eq!(code, 1, "{json}");
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("json");
    assert_eq!(parsed["ok"], false);
    assert_eq!(parsed["report"]["violations"][0]["path"], path);
    write(root, path, good);
    let (code, text) = check(root, &[]);
    assert_eq!(code, 0, "{text}");
}

#[test]
fn rust_repositories() {
    let dir = repo(&[
        ("Cargo.toml", "[package]\nname = \"shop\"\n"),
        ("src/lib.rs", "pub mod core;\npub mod io;\n"),
        ("src/core.rs", "pub fn total() -> u32 { 0 }\n"),
        (
            "src/io.rs",
            "pub fn save() { let _ = std::fs::write(\"x\", \"\"); }\n",
        ),
        (
            ".vert/arch.toml",
            "version = 1\n[components.core]\npaths = [\"src/core.rs\"]\n[components.io]\npaths = [\"src/io.rs\"]\n[components.root]\npaths = [\"src/lib.rs\"]\n[[boundaries]]\nid = \"pure-core\"\nfrom = \"core\"\nforbid_components = [\"io\"]\nforbid_imports = [\"std::fs\"]\nreason = \"core is pure\"\n",
        ),
    ]);
    let good = "pub fn total() -> u32 { 0 }\n";
    let bad = "use std::fs;\npub fn total() -> u32 { 0 }\n";
    fails_then_passes(
        dir.path(),
        "src/core.rs",
        good,
        bad,
        "src/core.rs:1  pure-core  core imports std::fs",
    );
    let via_component = "pub fn total() -> u32 {\n    crate::io::save();\n    0\n}\n";
    fails_then_passes(
        dir.path(),
        "src/core.rs",
        good,
        via_component,
        "src/core.rs:2  pure-core  core imports crate::io::save (io)",
    );
}

#[test]
fn typescript_repositories() {
    let dir = repo(&[
        (
            "tsconfig.json",
            "{ \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@db/*\": [\"src/db/*\"] } } }\n",
        ),
        (
            "src/ui/page.tsx",
            "import { Button } from './button';\nexport const Page = () => <Button/>;\n",
        ),
        ("src/ui/button.tsx", "export const Button = () => null;\n"),
        (
            "src/db/client.ts",
            "import fs from 'node:fs';\nexport const query = () => fs;\n",
        ),
        (
            ".vert/arch.toml",
            "version = 1\n[components.ui]\npaths = [\"src/ui/**\"]\n[components.db]\npaths = [\"src/db/**\"]\n[[boundaries]]\nid = \"ui-not-db\"\nfrom = \"ui\"\nforbid_components = [\"db\"]\nforbid_imports = [\"fs\"]\n",
        ),
    ]);
    let good = "import { Button } from './button';\nexport const Page = () => <Button/>;\n";
    let alias = "import { Button } from './button';\nimport { query } from '@db/client';\nexport const Page = () => <Button/>;\n";
    fails_then_passes(
        dir.path(),
        "src/ui/page.tsx",
        good,
        alias,
        "src/ui/page.tsx:2  ui-not-db  ui imports @db/client (db)",
    );
    let node = "import { readFile } from 'fs/promises';\nexport const Page = () => null;\n";
    fails_then_passes(
        dir.path(),
        "src/ui/page.tsx",
        good,
        node,
        "src/ui/page.tsx:1  ui-not-db  ui imports fs/promises",
    );
}

#[test]
fn go_repositories() {
    let dir = repo(&[
        ("go.mod", "module example.com/shop\n\ngo 1.22\n"),
        (
            "internal/domain/order.go",
            "package domain\n\ntype Order struct{}\n",
        ),
        (
            "internal/store/store.go",
            "package store\n\nimport \"database/sql\"\n\nvar DB *sql.DB\n",
        ),
        (
            "cmd/api/main.go",
            "package main\n\nimport \"example.com/shop/internal/store\"\n\nfunc main() { _ = store.DB }\n",
        ),
        (
            ".vert/arch.toml",
            "version = 1\n[components.domain]\npaths = [\"internal/domain/**\"]\n[components.store]\npaths = [\"internal/store/**\"]\n[components.cmd]\npaths = [\"cmd/**\"]\n[[boundaries]]\nid = \"pure-domain\"\nfrom = \"domain\"\nforbid_components = [\"store\"]\nforbid_imports = [\"database/sql\", \"net/http\"]\nreason = \"the domain knows no storage\"\n",
        ),
    ]);
    let good = "package domain\n\ntype Order struct{}\n";
    let bad = "package domain\n\nimport (\n\t\"fmt\"\n\t\"net/http/httptest\"\n)\n\ntype Order struct{}\n";
    fails_then_passes(
        dir.path(),
        "internal/domain/order.go",
        good,
        bad,
        "internal/domain/order.go:5  pure-domain  domain imports net/http/httptest",
    );
    let store =
        "package domain\n\nimport \"example.com/shop/internal/store\"\n\nvar _ = store.DB\n";
    fails_then_passes(
        dir.path(),
        "internal/domain/order.go",
        good,
        store,
        "pure-domain  domain imports example.com/shop/internal/store (store)",
    );
}

#[test]
fn errors_exit_with_two() {
    let dir = repo(&[("src/lib.rs", "")]);
    let (code, text) = check(dir.path(), &[]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("vert arch init"), "{text}");
}
