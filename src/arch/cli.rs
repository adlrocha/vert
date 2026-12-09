//! `vert check`, `vert arch init` and `vert arch status`: the architecture
//! check without the terminal UI, for people, coding agents and CI.
//!
//! `vert check` exits 0 when the code holds to the model, 1 when it breaks
//! a boundary (or drifts, with `--strict`), and 2 when the model or the
//! repository can't be read. Nothing here needs the network, except the
//! agent pass of `vert arch init` (skipped with `--scan-only`).

use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use serde::Serialize;

use super::check::{ApiChangeKind, CheckReport, Checker};
use super::{MODEL_PATH, Settings, Source, bootstrap};
use crate::ast;
use crate::config::{ArchCommand, CheckArgs, Config, Open};
use crate::explain::agent::Groups;
use crate::git::{self, Target, versions::Versions};

/// `e` and the errors under it, as one line.
fn describe(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

/// Exit code for a check that found what it fails on.
const FAILED: u8 = 1;
/// Exit code for a model or repository that can't be read.
const BROKEN: u8 = 2;

/// Runs the subcommand `config` names, if it is one of these: `None`
/// leaves the terminal UI to start.
#[must_use]
pub fn run(config: &Config) -> Option<ExitCode> {
    let outcome = execute(config, &mut std::io::stdout())?;
    Some(match outcome {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(FAILED),
        Err(e) => {
            // Model ids are quoted back in errors: never raw to the terminal.
            eprint!("{}", sanitized(&format!("vert: {e}")));
            ExitCode::from(BROKEN)
        }
    })
}

/// Runs the subcommand `config` names, writing to `out`: whether it
/// passed, or why it couldn't run. `None` when `config` names none of
/// these.
pub fn execute(config: &Config, out: &mut dyn Write) -> Option<Result<bool, String>> {
    Some(match &config.open {
        Some(Open::Check(args)) => check(config, args, out),
        Some(Open::Arch {
            command:
                ArchCommand::Init {
                    force,
                    scan_only,
                    cache,
                    ..
                },
        }) => init(
            config,
            &config.arch_settings(),
            InitFlags {
                force: *force,
                scan_only: *scan_only,
                cache: *cache,
            },
            out,
        ),
        Some(Open::Arch {
            command: ArchCommand::Status { json, .. },
        }) => status(config, *json, out),
        _ => return None,
    })
}

/// The repository `config` points at: its working directory and git
/// directory.
fn open(config: &Config) -> Result<(git2::Repository, PathBuf), String> {
    let repo = git::open(config.repo_path()).map_err(|e| describe(&e))?;
    let root = git::workdir(&repo).map_err(|e| describe(&e))?;
    Ok((repo, root))
}

fn emit(out: &mut dyn Write, text: &str) -> Result<(), String> {
    out.write_all(text.as_bytes())
        .map_err(|e| format!("can't write the report: {e}"))
}

/// What `vert check --json` prints.
#[derive(Debug, Serialize)]
struct CheckOutput<'a> {
    ok: bool,
    model: &'a str,
    scope: &'a str,
    report: &'a CheckReport,
}

fn check(config: &Config, args: &CheckArgs, out: &mut dyn Write) -> Result<bool, String> {
    let (repo, root) = open(config)?;
    let settings = config.arch_settings();
    let (model, source) = if args.cached {
        let model = super::cached(&settings, repo.commondir()).ok_or(
            "no cached model for this repository: run `vert arch init --cache` to make one",
        )?;
        (model, Source::Cached)
    } else {
        let model = super::committed(&root)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "no {MODEL_PATH} in {}: run `vert arch init` to write one, or pass --cached",
                    root.display()
                )
            })?;
        (model, Source::Committed)
    };
    let checker = Checker::new(&model).map_err(|e| e.to_string())?;
    let facts = ast::Repo::new(&root);
    let (report, scope) = match (args.diff.as_deref(), args.working) {
        (None, false) => {
            let read = super::read_repo(&facts, &root, checker.matcher(), settings.max_files);
            let report = super::check_repo(&checker, &facts, &read);
            (report, "whole repository".to_owned())
        }
        (Some(""), _) | (None, true) => {
            let files = git::diff::load(&repo, Target::WorkingTree).map_err(|e| describe(&e))?;
            let sides =
                Versions::of(&repo, Target::WorkingTree, Some(&root)).map_err(|e| describe(&e))?;
            (
                checker
                    .check_change(&facts, &checker.walk(&root), &files, &sides)
                    .0,
                "uncommitted changes".to_owned(),
            )
        }
        (Some(base), _) => {
            let since = merge_base(&repo, base)?;
            let files = git::diff::load_since(&repo, since).map_err(|e| describe(&e))?;
            let sides = Versions::since(&repo, since, &root);
            (
                checker
                    .check_change(&facts, &checker.walk(&root), &files, &sides)
                    .0,
                format!("changes since {base}"),
            )
        }
    };
    let ok = report.passes(args.strict);
    if args.json {
        let json = serde_json::to_string_pretty(&CheckOutput {
            ok,
            model: source.label(),
            scope: &scope,
            report: &report,
        })
        .map_err(|e| e.to_string())?;
        emit(out, &format!("{json}\n"))?;
    } else {
        emit(out, &render(&report, source, &scope, args.strict))?;
    }
    Ok(ok)
}

/// Where `base` meets `HEAD`, or `base` itself when they share no history.
fn merge_base(repo: &git2::Repository, base: &str) -> Result<git2::Oid, String> {
    let commit = repo
        .revparse_single(base)
        .and_then(|o| o.peel_to_commit())
        .map_err(|e| format!("can't find {base}: {}", e.message()))?;
    let head = repo
        .head()
        .and_then(|h| h.peel_to_commit())
        .map_err(|e| format!("can't read HEAD: {}", e.message()))?;
    Ok(repo
        .merge_base(commit.id(), head.id())
        .unwrap_or_else(|_| commit.id()))
}

/// The languages counted, as `Rust 40, Go 3`.
fn languages(report: &CheckReport) -> String {
    let mut parts: Vec<String> = report
        .languages
        .iter()
        .map(|(l, n)| format!("{l} {n}"))
        .collect();
    if report.unsupported_files > 0 {
        parts.push(format!("{} other", report.unsupported_files));
    }
    parts.join(", ")
}

/// `n` and `word`, with an `s` unless `n` is 1.
fn plural(n: usize, word: &str) -> String {
    match (n, word.strip_suffix('y')) {
        (1, _) => format!("{n} {word}"),
        (_, Some(stem)) => format!("{n} {stem}ies"),
        _ => format!("{n} {word}s"),
    }
}

/// A report for people.
#[must_use]
pub fn render(report: &CheckReport, source: Source, scope: &str, strict: bool) -> String {
    // Paths, imports and ids come from the checkout: never raw to the
    // terminal.
    sanitized(&render_raw(report, source, scope, strict))
}

/// `text`, line by line, with control characters replaced.
fn sanitized(text: &str) -> String {
    text.lines().fold(String::new(), |mut out, l| {
        out.push_str(&crate::highlight::sanitize(l));
        out.push('\n');
        out
    })
}

/// What a check couldn't look at: files past `--arch-max-files`, and
/// source files it couldn't read (which fail `--strict`).
fn left_out(report: &CheckReport) -> Vec<String> {
    let mut lines = Vec::new();
    if report.skipped_files > 0 {
        lines.push(format!(
            "{} left out past --arch-max-files",
            plural(report.skipped_files, "file")
        ));
    }
    if let Some(first) = report.unread_files.first() {
        lines.push(format!(
            "{} couldn't be read (not UTF-8 text, unreadable, or behind a link), so went unchecked (first: {first})",
            plural(report.unread_files.len(), "path")
        ));
    }
    lines
}

fn render_raw(report: &CheckReport, source: Source, scope: &str, strict: bool) -> String {
    let mut s = format!(
        "vert check · {} · {scope} · {}\n",
        source.label(),
        languages(report)
    );
    for line in left_out(report) {
        let _ = writeln!(s, "  {line}");
    }
    if report.violations.is_empty() {
        s.push_str("✓ no boundary violations\n");
    } else {
        let _ = writeln!(
            s,
            "⊘ {}",
            plural(report.violations.len(), "boundary violation")
        );
        for v in &report.violations {
            let target = v
                .target
                .as_ref()
                .map(|t| format!(" ({t})"))
                .unwrap_or_default();
            let _ = writeln!(
                s,
                "  {}:{}  {}  {} imports {}{target}",
                v.path, v.line, v.rule, v.from, v.import
            );
            if !v.reason.is_empty() {
                let _ = writeln!(s, "      {}", v.reason);
            }
        }
    }
    if !report.drift.is_empty() {
        let _ = writeln!(
            s,
            "△ {}{}",
            report.drift.len(),
            if strict {
                " drift"
            } else {
                " drift (fails with --strict)"
            }
        );
        for d in &report.drift {
            let place = match (&d.path, d.line) {
                (Some(p), Some(l)) => format!("  ({p}:{l})"),
                (Some(p), None) if d.from.is_some() => format!("  ({p})"),
                _ => String::new(),
            };
            let _ = writeln!(s, "  {}: {}{place}", d.kind.label(), d.detail);
        }
    }
    if !report.api_changes.is_empty() {
        let _ = writeln!(
            s,
            "◇ {}",
            plural(report.api_changes.len(), "public API change")
        );
        for c in &report.api_changes {
            let sign = match c.change {
                ApiChangeKind::Added => '+',
                ApiChangeKind::Removed => '-',
                ApiChangeKind::Changed => '~',
            };
            let _ = writeln!(
                s,
                "  {sign} {} {}  {}:{}",
                c.symbol.kind.name(),
                c.symbol.name,
                c.path,
                c.symbol.line
            );
        }
    }
    s
}

/// The flags of `vert arch init`.
#[derive(Debug, Clone, Copy, Default)]
struct InitFlags {
    /// Replace an existing `.vert/arch.toml`.
    force: bool,
    /// Write the inferred components alone, without an agent.
    scan_only: bool,
    /// Keep the model in vert's cache instead of the repository.
    cache: bool,
}

/// Stops the agents in `groups` and exits when vert is interrupted or
/// terminated, until the returned handle is closed: an agent runs in a
/// process group of its own, which the terminal's Ctrl-C doesn't reach.
///
/// # Errors
/// A message when the signal handler can't be installed.
#[cfg(unix)]
fn stop_on_signal(groups: &Groups) -> Result<signal_hook::iterator::Handle, String> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])
        .map_err(|e| format!("can't watch for Ctrl-C: {e}"))?;
    let handle = signals.handle();
    let groups = groups.clone();
    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            groups.stop_all();
            std::process::exit(128 + signal);
        }
    });
    Ok(handle)
}

fn init(
    config: &Config,
    settings: &Settings,
    InitFlags {
        force,
        scan_only,
        cache,
    }: InitFlags,
    out: &mut dyn Write,
) -> Result<bool, String> {
    let (repo, root) = open(config)?;
    let target = root.join(MODEL_PATH);
    if !cache && target.exists() && !force {
        return Err(format!(
            "{MODEL_PATH} already exists; pass --force to replace it"
        ));
    }
    let facts = ast::Repo::new(&root);
    let read = super::read_repo(
        &facts,
        &root,
        &super::default_ignores()?,
        settings.max_files,
    );
    let files = &read.files;
    let skeleton = bootstrap::skeleton(files, settings.depth);
    if skeleton.components.is_empty() {
        return Err("found no Rust, TypeScript or Go files to model".to_owned());
    }
    let model = if scan_only {
        skeleton
    } else {
        let explainer = config
            .explainer(std::env::var_os("PATH").as_deref())
            .map_err(|e| format!("can't ask an agent ({e}); pass --scan-only to write the inferred components alone"))?;
        emit(
            out,
            &format!(
                "Asking {} to describe the architecture…\n",
                explainer.label()
            ),
        )?;
        let groups = Groups::default();
        #[cfg(unix)]
        let watching = stop_on_signal(&groups)?;
        let refined = bootstrap::refine(&explainer, &facts, &skeleton, files, &groups);
        #[cfg(unix)]
        watching.close();
        groups.stop_all();
        refined?
    };
    let place = if cache {
        let store = settings
            .cache
            .as_ref()
            .ok_or("vert has no cache directory to keep the model in")?;
        store
            .put(
                &super::cache::fingerprint(repo.commondir()),
                &model.to_toml(),
            )
            .map_err(|e| format!("can't write the cached model: {e}"))?;
        "Cached the model for this repository (`vert check --cached` uses it)".to_owned()
    } else {
        super::write(&root, &model)?;
        format!("Wrote {MODEL_PATH}")
    };
    let checker = Checker::new(&model).map_err(|e| e.to_string())?;
    let report = super::check_repo(&checker, &facts, &read);
    emit(
        out,
        &format!(
            "{place}: {}, {}, {}, {}, {}.\n{}{}\n",
            plural(model.components.len(), "component"),
            plural(model.flows.len(), "flow"),
            plural(model.boundaries.len(), "boundary"),
            plural(model.invariants.len(), "invariant"),
            plural(model.decisions.len(), "decision"),
            render(
                &report,
                if cache {
                    Source::Cached
                } else {
                    Source::Committed
                },
                "whole repository",
                false
            ),
            if cache {
                "Run `vert check --cached` to check against it."
            } else {
                "Review it, commit it, and run `vert check`."
            },
        ),
    )?;
    Ok(true)
}

/// One component in `vert arch status --json`.
#[derive(Debug, Serialize)]
struct ComponentOutput<'a> {
    name: &'a str,
    role: &'a str,
    files: usize,
}

/// What `vert arch status --json` prints.
#[derive(Debug, Serialize)]
struct StatusOutput<'a> {
    model: &'a str,
    components: Vec<ComponentOutput<'a>>,
    report: &'a CheckReport,
}

fn status(config: &Config, json: bool, out: &mut dyn Write) -> Result<bool, String> {
    let (repo, root) = open(config)?;
    let settings: Settings = config.arch_settings();
    let analysis = super::analyze(&root, repo.commondir(), &settings)?;
    let report = &analysis.report;
    let components: Vec<ComponentOutput<'_>> = analysis
        .model
        .components
        .iter()
        .map(|(name, c)| ComponentOutput {
            name,
            role: &c.role,
            files: report.component_files.get(name).copied().unwrap_or(0),
        })
        .collect();
    if json {
        let text = serde_json::to_string_pretty(&StatusOutput {
            model: analysis.source.label(),
            components,
            report,
        })
        .map_err(|e| e.to_string())?;
        emit(out, &format!("{text}\n"))?;
        return Ok(true);
    }
    let mut s = format!(
        "Architecture of {} · {}\n\nComponents\n",
        root.display(),
        analysis.source.label()
    );
    let width = components
        .iter()
        .map(|c| c.name.chars().count())
        .max()
        .unwrap_or(0);
    for c in &components {
        let _ = writeln!(s, "  {:width$}  {:>4} files  {}", c.name, c.files, c.role);
    }
    s.push_str("\nDependencies\n");
    for e in &report.component_edges {
        let _ = writeln!(
            s,
            "  {} → {}  ({})",
            e.from,
            e.to,
            plural(e.count, "import")
        );
    }
    if report.component_edges.is_empty() {
        s.push_str("  none\n");
    }
    let _ = write!(
        s,
        "\n{} · {} · {} · {}\n",
        plural(analysis.model.boundaries.len(), "boundary"),
        plural(report.violations.len(), "violation"),
        plural(report.drift.len(), "drift item"),
        languages(report),
    );
    for line in left_out(report) {
        let _ = writeln!(s, "{line}");
    }
    if analysis.source == Source::Scan {
        s.push_str("No model yet: run `vert arch init` to write one.\n");
    }
    emit(out, &sanitized(&s))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::git::testutil::TestRepo;

    const MODEL: &str = r#"version = 1
[components.app]
paths = ["src/app.rs"]
[components.jobs]
paths = ["src/jobs.rs"]
[components.root]
paths = ["src/lib.rs"]
[[boundaries]]
id = "no-io-in-app"
from = "app"
forbid_components = ["jobs"]
forbid_imports = ["std::fs"]
reason = "App stays pure"
"#;

    fn rust_repo() -> TestRepo {
        let t = TestRepo::new();
        t.write("Cargo.toml", "[package]\nname = \"demo\"\n");
        t.write("src/lib.rs", "pub mod app;\npub mod jobs;\n");
        t.write("src/app.rs", "pub fn update() {}\n");
        t.write("src/jobs.rs", "pub fn run() {}\n");
        t.write(MODEL_PATH, MODEL);
        t.commit("init");
        t
    }

    /// Runs `vert ARGS` against `t` with its own cache, returning the
    /// outcome and what it printed.
    fn vert(t: &TestRepo, args: &[&str]) -> (Result<bool, String>, String) {
        let mut line = vec!["vert".to_owned()];
        line.extend(
            args.iter()
                .map(|a| (*a).replace("{repo}", &t.path().display().to_string())),
        );
        let config = Config::parse_from(line);
        let mut out = Vec::new();
        let result = execute(&config, &mut out).expect("a check subcommand");
        (result, String::from_utf8(out).expect("utf8"))
    }

    #[test]
    fn errors_and_reports_reach_the_terminal_sanitized() {
        let t = rust_repo();
        t.write(
            MODEL_PATH,
            "version = 1\n[components.\"\\u001b[2Japp\"]\npaths = [\"src/**\"]\n",
        );
        let (ok, _) = vert(&t, &["check", "{repo}"]);
        let e = ok.expect_err("an invalid id");
        assert!(e.contains('\u{1b}'), "the error quotes the id: {e:?}");
        assert!(!sanitized(&format!("vert: {e}")).contains('\u{1b}'));
        assert_eq!(sanitized("a\nb"), "a\nb\n");
    }

    #[test]
    #[cfg(unix)]
    fn a_signal_watch_can_be_closed() {
        let groups = Groups::default();
        let watching = stop_on_signal(&groups).expect("installed");
        watching.close();
        assert!(watching.is_closed());
    }

    #[test]
    fn a_source_file_vert_cannot_read_fails_strict() {
        let t = rust_repo();
        // Latin-1, not UTF-8: vert can't read it, so can't vouch for it.
        std::fs::write(t.path().join("src/latin.rs"), b"// caf\xe9\nuse std::fs;\n")
            .expect("write");
        let (ok, text) = vert(&t, &["check", "{repo}"]);
        assert_eq!(ok, Ok(true), "{text}");
        assert!(
            text.contains("1 path couldn't be read (not UTF-8 text, unreadable, or behind a link), so went unchecked (first: src/latin.rs)"),
            "{text}"
        );
        assert!(
            !text.contains("Rust 4"),
            "an unread file isn't counted: {text}"
        );
        let (ok, _) = vert(&t, &["check", "{repo}", "--strict"]);
        assert_eq!(ok, Ok(false));
        // The same holds for a change.
        let (ok, text) = vert(&t, &["check", "{repo}", "--working", "--strict"]);
        assert_eq!(ok, Ok(false), "{text}");
        assert!(text.contains("src/latin.rs"), "{text}");
    }

    #[test]
    #[cfg(unix)]
    fn links_and_unreadable_directories_fail_strict() {
        use std::os::unix::fs::PermissionsExt;
        let t = rust_repo();
        let outside = tempfile::tempdir().expect("tempdir");
        std::fs::write(outside.path().join("x.rs"), "use crate::jobs;\n").expect("write");
        std::os::unix::fs::symlink(outside.path(), t.path().join("src/shared")).expect("link");
        let (ok, text) = vert(&t, &["check", "{repo}", "--strict"]);
        assert_eq!(ok, Ok(false), "{text}");
        assert!(text.contains("(first: src/shared)"), "{text}");
        std::fs::remove_file(t.path().join("src/shared")).expect("unlink");
        let locked = t.path().join("src/secret");
        std::fs::create_dir(&locked).expect("mkdir");
        std::fs::write(locked.join("x.rs"), "use crate::jobs;\n").expect("write");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let listable = std::fs::read_dir(&locked).is_ok(); // root reads anything
        let (ok, text) = vert(&t, &["check", "{repo}", "--strict"]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        if !listable {
            assert_eq!(ok, Ok(false), "{text}");
            assert!(text.contains("src/secret"), "{text}");
        }
    }

    #[test]
    fn a_deleted_file_vert_cannot_read_fails_strict() {
        let t = rust_repo();
        std::fs::write(
            t.path().join("src/legacy.rs"),
            b"// caf\xe9\npub fn old() {}\n",
        )
        .expect("write");
        t.commit("legacy");
        std::fs::remove_file(t.path().join("src/legacy.rs")).expect("rm");
        let (ok, text) = vert(&t, &["check", "{repo}", "--working", "--strict"]);
        assert_eq!(ok, Ok(false), "{text}");
        assert!(text.contains("(first: src/legacy.rs)"), "{text}");
    }

    #[test]
    fn a_change_reads_only_what_the_whole_repository_check_reads() {
        let t = rust_repo();
        t.write(".gitignore", "generated.rs\n");
        t.write(".storybook/preview.ts", "import fs from 'fs';\n");
        t.write("generated.rs", "pub fn made() {}\n");
        // An `.ignore` file counts too, as in the walk.
        t.write(".ignore", "tools/\n");
        t.write("tools/gen.rs", "pub fn tool() {}\n");
        let (whole, text) = vert(&t, &["check", "{repo}", "--strict"]);
        assert_eq!(whole, Ok(true), "{text}");
        let (change, text) = vert(&t, &["check", "{repo}", "--working", "--strict"]);
        assert_eq!(change, Ok(true), "{text}");
        assert!(
            !text.contains("preview") && !text.contains("made"),
            "{text}"
        );
    }

    #[test]
    fn only_check_and_arch_are_handled_here() {
        let config = Config::parse_from(["vert"]);
        assert!(execute(&config, &mut Vec::new()).is_none());
        assert!(run(&config).is_none());
    }

    #[test]
    fn a_forbidden_import_fails_with_file_line_and_rule() {
        let t = rust_repo();
        let (ok, text) = vert(&t, &["check", "{repo}"]);
        assert_eq!(ok, Ok(true), "{text}");
        assert!(text.contains("✓ no boundary violations"), "{text}");

        t.write(
            "src/app.rs",
            "use std::fs;\nuse crate::jobs::run;\npub fn update() {}\n",
        );
        let (ok, text) = vert(&t, &["check", "{repo}"]);
        assert_eq!(ok, Ok(false));
        assert!(
            text.contains("src/app.rs:1  no-io-in-app  app imports std::fs"),
            "{text}"
        );
        assert!(
            text.contains("src/app.rs:2  no-io-in-app  app imports crate::jobs::run (jobs)"),
            "{text}"
        );
        assert!(text.contains("App stays pure"));

        let (ok, json) = vert(&t, &["check", "{repo}", "--json"]);
        assert_eq!(ok, Ok(false));
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["report"]["violations"][0]["rule"], "no-io-in-app");
        assert_eq!(parsed["report"]["violations"][0]["line"], 1);
        assert_eq!(parsed["scope"], "whole repository");

        let (ok, text) = vert(&t, &["check", "{repo}", "--working"]);
        assert_eq!(ok, Ok(false));
        assert!(text.contains("uncommitted changes"), "{text}");
        assert!(
            text.contains("◇ 0") || !text.contains('◇'),
            "no public item changed: {text}"
        );

        t.write("src/app.rs", "pub fn update(x: u8) {}\npub fn view() {}\n");
        let (ok, text) = vert(&t, &["check", "{repo}", "--diff"]);
        assert_eq!(ok, Ok(true), "{text}");
        assert!(text.contains("◇ 2 public API changes"), "{text}");
        assert!(text.contains("~ fn update  src/app.rs:1"), "{text}");
        assert!(text.contains("+ fn view  src/app.rs:2"), "{text}");
    }

    #[test]
    fn diffs_since_a_base_and_strict_drift() {
        let t = rust_repo();
        t.rename_head_to_main();
        t.write("src/extra.rs", "use std::fs;\n");
        t.commit("extra");
        let (ok, text) = vert(&t, &["check", "{repo}", "--diff", "main~1"]);
        assert_eq!(ok, Ok(true), "drift alone passes: {text}");
        assert!(text.contains("changes since main~1"));
        assert!(
            text.contains("unmapped file: src/extra.rs belongs to no component"),
            "{text}"
        );
        let (ok, _) = vert(&t, &["check", "{repo}", "--diff", "main~1", "--strict"]);
        assert_eq!(ok, Ok(false));
        let (ok, _) = vert(&t, &["check", "{repo}", "--diff", "nope"]);
        assert!(ok.is_err_and(|e| e.contains("can't find nope")));
    }

    #[test]
    fn missing_or_broken_models_are_errors() {
        let t = TestRepo::new();
        t.write("src/lib.rs", "");
        let (ok, _) = vert(&t, &["check", "{repo}"]);
        assert!(ok.is_err_and(|e| e.contains("vert arch init")));
        let (ok, _) = vert(&t, &["check", "{repo}", "--cached"]);
        assert!(ok.is_err_and(|e| e.contains("no cached model")));
        t.write(MODEL_PATH, "version = 9\n");
        let (ok, _) = vert(&t, &["check", "{repo}"]);
        assert!(ok.is_err_and(|e| e.contains("version 9")));
        let outside = tempfile::tempdir().expect("tempdir");
        let config = Config::parse_from(["vert", "check", &outside.path().display().to_string()]);
        assert!(execute(&config, &mut Vec::new()).expect("check").is_err());
    }

    #[test]
    fn init_says_when_it_left_files_out() {
        let t = TestRepo::new();
        t.write("src/lib.rs", "pub fn f() {}\n");
        t.write("src/app.rs", "pub fn g() {}\n");
        let settings = Settings {
            cache: None,
            max_files: 1,
            depth: 1,
        };
        let line = [
            "vert",
            "arch",
            "init",
            &t.path().display().to_string(),
            "--scan-only",
        ];
        let mut out = Vec::new();
        let ok = init(
            &Config::parse_from(line),
            &settings,
            InitFlags {
                scan_only: true,
                ..InitFlags::default()
            },
            &mut out,
        );
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(ok, Ok(true), "{text}");
        assert!(
            text.contains("1 file left out past --arch-max-files"),
            "{text}"
        );
        assert!(t.path().join(MODEL_PATH).exists());
        let dir = t.path().join(".vert");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .expect("dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["arch.toml"], "no temporary file left behind");
    }

    #[test]
    fn init_can_keep_the_model_in_the_cache() {
        let t = TestRepo::new();
        t.write("src/lib.rs", "pub fn f() {}\n");
        t.write("src/app.rs", "pub fn g() {}\n");
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = Settings {
            cache: Some(super::super::cache::ArchCache::new(dir.path().join("arch"))),
            max_files: 100,
            depth: 1,
        };
        let line = [
            "vert",
            "arch",
            "init",
            &t.path().display().to_string(),
            "--scan-only",
            "--cache",
        ];
        let config = Config::parse_from(line);
        let mut out = Vec::new();
        let ok = init(
            &config,
            &settings,
            InitFlags {
                scan_only: true,
                cache: true,
                ..InitFlags::default()
            },
            &mut out,
        );
        let text = String::from_utf8(out).expect("utf8");
        assert_eq!(ok, Ok(true), "{text}");
        assert!(text.contains("Cached the model"), "{text}");
        assert!(text.contains("vert check --cached"), "{text}");
        assert!(text.contains("vert check · cached model"), "{text}");
        assert!(!text.contains(MODEL_PATH), "{text}");
        assert!(
            !t.path().join(MODEL_PATH).exists(),
            "the repository is untouched"
        );
        let repo = crate::git::open(t.path()).expect("repo");
        assert!(super::super::cached(&settings, repo.commondir()).is_some());
        let none = Settings {
            cache: None,
            ..settings
        };
        let refused = init(
            &config,
            &none,
            InitFlags {
                scan_only: true,
                cache: true,
                ..InitFlags::default()
            },
            &mut Vec::new(),
        );
        assert!(refused.is_err_and(|e| e.contains("no cache directory")));
    }

    #[test]
    fn init_writes_a_model_and_refuses_to_overwrite() {
        let t = TestRepo::new();
        t.write("go.mod", "module example.com/shop\n");
        t.write("internal/store/store.go", "package store\nfunc Open() {}\n");
        t.write("internal/store/db.go", "package store\n");
        t.write(
            "cmd/api/main.go",
            "package main\nimport \"example.com/shop/internal/store\"\n",
        );
        t.write("cmd/api/routes.go", "package main\n");
        t.write("web/app.ts", "import { x } from './util';\n");
        t.write("web/util.ts", "export const x = 1;\n");
        let (ok, text) = vert(&t, &["arch", "init", "{repo}", "--scan-only"]);
        assert_eq!(ok, Ok(true), "{text}");
        assert!(
            text.contains("Wrote .vert/arch.toml: 3 components"),
            "{text}"
        );
        let written = std::fs::read_to_string(t.path().join(MODEL_PATH)).expect("model");
        assert!(written.starts_with("# The architecture"));
        assert!(
            written.contains("[components.cmd]") && written.contains("[components.internal]"),
            "{written}"
        );
        let (ok, _) = vert(&t, &["arch", "init", "{repo}", "--scan-only"]);
        assert!(ok.is_err_and(|e| e.contains("--force")));
        let (ok, _) = vert(&t, &["arch", "init", "{repo}", "--scan-only", "--force"]);
        assert_eq!(ok, Ok(true));
        let (ok, text) = vert(&t, &["check", "{repo}"]);
        assert_eq!(ok, Ok(true), "{text}");
        assert!(text.contains("Go 4, TypeScript 2"), "{text}");

        let (ok, _) = vert(&t, &["arch", "init", "{repo}", "--force", "--no-network"]);
        assert!(ok.is_err_and(|e| e.contains("--scan-only")));
        let empty = TestRepo::new();
        empty.write("notes.md", "");
        let (ok, _) = vert(&empty, &["arch", "init", "{repo}", "--scan-only"]);
        assert!(ok.is_err_and(|e| e.contains("no Rust")));
    }

    #[test]
    fn init_asks_the_agent_once() {
        let t = TestRepo::new();
        t.write("src/lib.rs", "pub mod a;\n");
        t.write("src/a.rs", "pub struct A;\n");
        let answer = t.path().join("answer.json");
        std::fs::write(&answer, r#"{"components": [{"name": "core", "paths": ["src/**"], "role": "Everything", "owns": ["A"]}], "decisions": [{"id": "one", "summary": "One crate"}]}"#).expect("answer");
        let cmd = format!("cat {}", answer.display());
        let (ok, text) = vert(&t, &["arch", "init", "{repo}", "--explain-cmd", &cmd]);
        assert_eq!(ok, Ok(true), "{text}");
        assert!(text.contains("Asking "), "{text}");
        let model = crate::arch::committed(t.path())
            .expect("valid")
            .expect("written");
        assert_eq!(model.components["core"].owns, ["A"]);
        assert_eq!(model.decisions[0].summary, "One crate");
        let failing = [
            "arch",
            "init",
            "{repo}",
            "--force",
            "--explain-cmd",
            "echo nonsense",
        ];
        let (ok, _) = vert(&t, &failing);
        assert!(ok.is_err_and(|e| e.contains("no JSON")));
    }

    #[test]
    fn status_says_when_files_were_left_out_and_output_is_sanitized() {
        let t = rust_repo();
        let (ok, text) = vert(&t, &["arch", "status", "{repo}", "--arch-max-files", "1"]);
        assert_eq!(ok, Ok(true));
        assert!(text.contains("left out past --arch-max-files"), "{text}");
        // A file name with an escape byte, in no component.
        t.write("src/\u{1b}[2J.rs", "pub fn x() {}\n");
        // Ignored files in a diff are never read: no API change from them.
        t.write("vendor/dep.rs", "pub fn vendored() {}\n");
        let (_, text) = vert(&t, &["check", "{repo}", "--working"]);
        assert!(!text.contains("vendored"), "{text}");
        assert!(text.contains("belongs to no component"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }

    #[test]
    fn status_summarises_components_and_dependencies() {
        let t = rust_repo();
        t.write("src/app.rs", "use crate::jobs::run;\n");
        let (ok, text) = vert(&t, &["arch", "status", "{repo}"]);
        assert_eq!(ok, Ok(true));
        assert!(text.contains("· .vert/arch.toml"), "{text}");
        assert!(text.contains("app → jobs  (1 import)"), "{text}");
        assert!(
            text.contains("1 boundary · 1 violation · 0 drift items · Rust 3"),
            "{text}"
        );
        let (ok, json) = vert(&t, &["arch", "status", "{repo}", "--json"]);
        assert_eq!(ok, Ok(true));
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(parsed["components"][0]["name"], "app");
        assert_eq!(parsed["components"][0]["files"], 1);

        std::fs::remove_file(t.path().join(MODEL_PATH)).expect("rm");
        let (_, text) = vert(&t, &["arch", "status", "{repo}"]);
        assert!(
            text.contains("scan only") && text.contains("vert arch init"),
            "{text}"
        );
    }

    #[test]
    fn renders_skipped_files_and_strict_drift() {
        let report = CheckReport {
            skipped_files: 2,
            unsupported_files: 1,
            drift: vec![super::super::check::Drift {
                kind: super::super::check::DriftKind::MissingOwned,
                path: None,
                line: None,
                from: Some("a".to_owned()),
                to: None,
                item: Some("X".to_owned()),
                detail: "a owns X".to_owned(),
            }],
            ..CheckReport::default()
        };
        let text = render(&report, Source::Cached, "whole repository", false);
        assert!(text.contains("2 files left out"), "{text}");
        assert!(text.contains("1 other"));
        assert!(text.contains("△ 1 drift (fails with --strict)"));
        let strict = render(&report, Source::Cached, "whole repository", true);
        assert!(strict.contains("△ 1 drift\n"), "{strict}");
        assert!(text.contains("owned item missing: a owns X\n"), "{text}");
    }
}
