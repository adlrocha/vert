use std::time::Duration;

use crossterm::event::{KeyEvent, KeyEventKind, KeyEventState};

use super::*;
use crate::app::Msg;
use crate::arch::Settings;
use crate::explain::Explainer;
use crate::explain::agent::Agent;
use crate::fix::Fixer;
use crate::git::RepoInfo;
use crate::git::testutil::TestRepo;
use crate::watch::Change;

const MODEL: &str = r#"version = 1

[components.app]
paths = ["src/app.rs"]
role = "State"
owns = ["App"]

[components.jobs]
paths = ["src/jobs.rs"]
role = "I/O"

[components.lib]
paths = ["src/lib.rs"]

[[flows]]
id = "loop"
steps = ["app", "jobs"]
summary = "Effects run"

[[boundaries]]
id = "pure"
from = "app"
forbid_imports = ["std::fs"]
reason = "stay pure"

[[invariants]]
id = "inv"
scope = ["app"]
rule = "holds"

[[decisions]]
id = "d"
summary = "decided"
"#;

/// A repository with `model` committed (or none), read against it, with
/// one violation of `pure` and an unmapped file.
fn analysis(model: Option<&str>) -> (TestRepo, Box<Analysis>) {
    let t = TestRepo::new();
    t.write("Cargo.toml", "[package]\nname = \"demo\"\n");
    t.write("src/lib.rs", "mod app;\nmod jobs;\n");
    t.write("src/app.rs", "use std::fs;\npub struct App;\n");
    t.write("src/jobs.rs", "pub fn run() {}\n");
    t.write("src/extra.rs", "pub fn x() {}\n");
    if let Some(m) = model {
        t.write(crate::arch::MODEL_PATH, m);
    }
    let settings = Settings {
        cache: None,
        max_files: 100,
        depth: 1,
    };
    let repo = crate::git::open(t.path()).expect("repo");
    let a = crate::arch::analyze(t.path(), repo.commondir(), &settings).expect("analysis");
    (t, Box::new(a))
}

fn app(agent: bool) -> App {
    let (mut app, _) = App::new(
        RepoInfo {
            name: "x".to_owned(),
            branch: None,
        },
        1,
        100,
        1_000_000,
        false,
    );
    if agent {
        app.set_explainer(&Ok(Explainer {
            agent: Agent::Pi,
            model: None,
            timeout: Duration::from_secs(1),
            max_diff_bytes: 1,
            cache: None,
        }));
        app.set_fixer(&Ok(Fixer {
            commit: true,
            agent: Agent::Claude,
            model: None,
            timeout: Duration::from_secs(1),
            max_excerpt_bytes: 1 << 10,
        }));
    } else {
        app.set_explainer(&Err("no agent found".to_owned()));
    }
    app
}

fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
    app.update(Msg::Key(KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }))
}

fn select(app: &mut App, item: ArchItem) {
    let i = app
        .arch
        .items()
        .iter()
        .position(|it| *it == item)
        .expect("item shown");
    app.arch.pos.selected = i;
}

#[test]
fn the_tab_loads_the_architecture_once() {
    let mut app = app(false);
    assert_eq!(press(&mut app, KeyCode::Char('5')), [Effect::LoadArch]);
    assert_eq!(app.tab, Tab::Arch);
    assert!(app.arch.loading());
    assert_eq!(press(&mut app, KeyCode::Char('r')), []);
    // A load is under way: `r` queues one more, run when it is done.
    let (_t, a) = analysis(Some(MODEL));
    let effects = app.update(Msg::ArchLoaded(Ok(a)));
    assert!(effects.contains(&Effect::LoadArch), "{effects:?}");
    app.update(Msg::ArchLoaded(Err("broken model".to_owned())));
    assert_eq!(app.arch.error.as_deref(), Some("broken model"));
    assert!(app.arch.analysis.is_some(), "the last good read stays");
    // Switching tabs keeps it; coming back doesn't read again.
    press(&mut app, KeyCode::Char('2'));
    assert_eq!(press(&mut app, KeyCode::Char('5')), []);
    assert_eq!(Tab::Arch.title(), "Arch");
}

#[test]
fn the_outline_and_its_stops_follow_the_model() {
    let mut app = app(false);
    press(&mut app, KeyCode::Char('5'));
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    assert_eq!(
        app.arch.items(),
        [
            ArchItem::Map,
            ArchItem::Boundary(0),
            ArchItem::Invariants,
            ArchItem::Component(0),
            ArchItem::Component(1),
            ArchItem::Component(2),
            ArchItem::Flow(0),
            ArchItem::Decisions,
            ArchItem::Drift,
        ]
    );
    assert_eq!(app.arch.component_files["app"], ["src/app.rs"]);
    select(&mut app, ArchItem::Boundary(0));
    let stops = app.arch.stops();
    assert_eq!(stops.len(), 1);
    assert_eq!((stops[0].path, stops[0].line), ("src/app.rs", 1));
    assert!(stops[0].violation.is_some());
    select(&mut app, ArchItem::Drift);
    assert!(
        app.arch.stops().iter().any(|s| s.path == "src/extra.rs"),
        "the unmapped file is a stop"
    );
    select(&mut app, ArchItem::Map);
    assert_eq!(app.arch.stops(), []);
    // ⏎ on the outline moves to the stops; ⏎ there opens the file.
    select(&mut app, ArchItem::Component(0));
    assert_eq!(press(&mut app, KeyCode::Enter), []);
    assert_eq!(app.arch.pane, Pane::Detail);
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        [Effect::OpenFile {
            path: "src/app.rs".to_owned(),
            line: 1,
            marks: std::collections::BTreeSet::new(),
            root: None,
        }]
    );
    // j/k move between stops, h goes back, j moves the outline.
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.arch.target, 0, "one file: nowhere to go");
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Char('h'));
    assert_eq!(app.arch.pane, Pane::Outline);
    let before = app.arch.pos.selected;
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.arch.pos.selected, before + 1);
    press(&mut app, KeyCode::Char('l'));
    assert_eq!(app.arch.pane, Pane::Detail);
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Char('k'));
}

#[test]
fn without_a_model_the_agent_describes_it_once() {
    let mut app = app(true);
    press(&mut app, KeyCode::Char('5'));
    let (_t, scan) = analysis(None);
    assert_eq!(scan.source, Source::Scan);
    let effects = app.update(Msg::ArchLoaded(Ok(scan.clone())));
    assert_eq!(effects, [Effect::BootstrapArch]);
    assert_eq!(app.arch.describing, Some(1_000_000));
    // While it works, `g` doesn't ask twice.
    assert_eq!(press(&mut app, KeyCode::Char('g')), []);
    app.update(Msg::ArchBootstrapped(Err("timed out\u{1b}[2J".to_owned())));
    assert_eq!(app.arch.describing, None);
    let notice = app.notice.clone().unwrap_or_default();
    assert!(notice.contains("timed out") && !notice.contains('\u{1b}'));
    // Failed once: reading again or reopening the tab doesn't ask again…
    app.update(Msg::ArchLoaded(Ok(scan.clone())));
    press(&mut app, KeyCode::Char('2'));
    assert_eq!(press(&mut app, KeyCode::Char('5')), []);
    // …but `g` does.
    assert_eq!(press(&mut app, KeyCode::Char('g')), [Effect::BootstrapArch]);
    let (_t, cached) = analysis(Some(MODEL));
    let cached = Box::new(Analysis {
        source: Source::Cached,
        ..*cached
    });
    app.update(Msg::ArchBootstrapped(Ok(cached)));
    assert!(app.notice.as_deref().is_some_and(|n| n.contains("cache")));
    assert_eq!(
        app.arch.analysis.as_ref().map(|a| a.source),
        Some(Source::Cached)
    );
}

#[test]
fn a_cached_or_committed_model_or_no_agent_asks_nothing() {
    for (agent, source) in [
        (true, Source::Cached),
        (true, Source::Committed),
        (false, Source::Scan),
    ] {
        let mut app = app(agent);
        press(&mut app, KeyCode::Char('5'));
        let (_t, a) = analysis(Some(MODEL));
        let effects = app.update(Msg::ArchLoaded(Ok(Box::new(Analysis { source, ..*a }))));
        assert!(!effects.contains(&Effect::BootstrapArch), "{source:?}");
    }
    let mut app = app(false);
    press(&mut app, KeyCode::Char('g'));
    let (_t, a) = analysis(None);
    app.update(Msg::ArchLoaded(Ok(a)));
    app.tab = Tab::Arch;
    assert_eq!(press(&mut app, KeyCode::Char('g')), []);
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("no agent found"))
    );
}

#[test]
fn writing_the_model_asks_before_replacing_the_committed_one() {
    let mut app = app(false);
    press(&mut app, KeyCode::Char('5'));
    assert_eq!(
        press(&mut app, KeyCode::Char('w')),
        [],
        "nothing loaded yet"
    );
    let (_t, a) = analysis(Some(MODEL));
    let model = a.model.clone();
    app.update(Msg::ArchLoaded(Ok(a)));
    assert_eq!(press(&mut app, KeyCode::Char('w')), []);
    assert!(app.arch.confirm_export);
    assert_eq!(press(&mut app, KeyCode::Char('n')), []);
    assert!(!app.arch.confirm_export);
    press(&mut app, KeyCode::Char('w'));
    assert_eq!(press(&mut app, KeyCode::Char('y')), [export(&model, true)]);
    // A cached model is written at once.
    if let Some(a) = app.arch.analysis.as_mut() {
        a.source = Source::Cached;
    }
    app.guardrails.model = Some((Arc::new(model.clone()), Source::Cached));
    assert_eq!(press(&mut app, KeyCode::Char('w')), [export(&model, false)]);
    // Unless the file may have come since: something changed unread, or
    // the model alone was read and is the committed one now.
    app.arch.outdated = true;
    assert_eq!(press(&mut app, KeyCode::Char('w')), []);
    assert!(app.arch.confirm_export);
    press(&mut app, KeyCode::Char('n'));
    app.arch.outdated = false;
    app.guardrails.model = Some((Arc::new(model.clone()), Source::Committed));
    assert_eq!(press(&mut app, KeyCode::Char('w')), []);
    assert!(app.arch.confirm_export);
    press(&mut app, KeyCode::Char('n'));
    // A model file that stopped parsing is still asked about.
    app.update(Msg::ArchLoaded(Err("invalid .vert/arch.toml".to_owned())));
    assert_eq!(press(&mut app, KeyCode::Char('w')), []);
    assert!(app.arch.confirm_export);
    press(&mut app, KeyCode::Char('n'));
    assert!(app.arch.error.is_some());
    let effects = app.update(Msg::ArchExported(Ok(".vert/arch.toml".to_owned())));
    assert_eq!(effects, [Effect::LoadArch]);
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("commit it yourself"))
    );
    app.update(Msg::ArchLoaded(Err("x".to_owned())));
    assert_eq!(
        app.update(Msg::ArchExported(Err("read-only".to_owned()))),
        []
    );
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("read-only"))
    );
}

#[test]
fn questions_are_written_sent_and_answered() {
    let mut app = app(true);
    press(&mut app, KeyCode::Char('5'));
    press(&mut app, KeyCode::Char('a'));
    assert!(app.arch.question.is_none(), "nothing loaded yet");
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    press(&mut app, KeyCode::Char('a'));
    assert_eq!(app.arch.question.as_deref(), Some(""));
    assert_eq!(press(&mut app, KeyCode::Enter), []);
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("Write a question"))
    );
    for c in "Why?x".chars() {
        press(&mut app, KeyCode::Char(c));
    }
    press(&mut app, KeyCode::Backspace);
    let effects = press(&mut app, KeyCode::Enter);
    let [Effect::AskArch(asked)] = effects.as_slice() else {
        panic!("{effects:?}");
    };
    assert_eq!(asked.question, "Why?");
    assert!(app.arch.asking.is_some());
    press(&mut app, KeyCode::Char('a'));
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("still answering"))
    );
    app.update(Msg::ArchAnswered {
        asked: about("Why?"),
        result: Ok("Because.".to_owned()),
    });
    assert_eq!(app.arch.item(), Some(ArchItem::Question(0)));
    // An answer on another tab is announced; a failure says why.
    press(&mut app, KeyCode::Char('2'));
    app.update(Msg::ArchAnswered {
        asked: about("And?"),
        result: Ok("So.".to_owned()),
    });
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("Arch tab"))
    );
    app.update(Msg::ArchAnswered {
        asked: about("Hm?"),
        result: Err("agent died".to_owned()),
    });
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("agent died"))
    );
    assert_eq!(app.arch.answers.len(), 2);
    // esc drops a question being written.
    press(&mut app, KeyCode::Char('5'));
    press(&mut app, KeyCode::Char('a'));
    press(&mut app, KeyCode::Esc);
    assert!(app.arch.question.is_none());
    let no_agent = &mut self::app(false);
    let (_t, a) = analysis(Some(MODEL));
    no_agent.update(Msg::ArchLoaded(Ok(a)));
    no_agent.tab = Tab::Arch;
    press(no_agent, KeyCode::Char('a'));
    assert!(no_agent.arch.question.is_none());
}

#[test]
fn f_drafts_a_fix_of_the_violation_selected() {
    let mut app = app(true);
    press(&mut app, KeyCode::Char('5'));
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    select(&mut app, ArchItem::Map);
    press(&mut app, KeyCode::Char('f'));
    assert!(app.fix.draft.is_none());
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("Select a boundary violation"))
    );
    // From the outline, a boundary with one violation is enough.
    select(&mut app, ArchItem::Boundary(0));
    press(&mut app, KeyCode::Char('f'));
    let draft = app.fix.draft.as_ref().expect("draft");
    assert_eq!(draft.request.place.as_deref(), Some("src/app.rs:1"));
    assert!(
        draft.request.feedback.contains("`pure`"),
        "{}",
        draft.request.feedback
    );
    assert!(draft.request.feedback.contains("std::fs"));
    assert_eq!(draft.request.excerpt, "", "there is no diff to quote");
    assert!(draft.request.feedback.contains("must not use std::fs"));
    // Once it is fixed, the architecture is read again.
    app.fix.draft = None;
    let effects = app.update(Msg::Fixed {
        id: 99,
        result: Err("x".to_owned()),
    });
    assert!(effects.contains(&Effect::LoadArch), "{effects:?}");
}

#[test]
fn badges_are_checked_for_changes_against_a_model() {
    let mut app = app(false);
    app.guardrails.max_checks = 2;
    let wt = Entry::uncommitted();
    // No model yet: nothing to check against.
    assert_eq!(app.update(Msg::Worktree(Ok(Some(wt.clone())))), []);
    let (_t, scan) = analysis(None);
    assert_eq!(app.update(Msg::ArchLoaded(Ok(scan))), []);
    let (_t, a) = analysis(Some(MODEL));
    let effects = app.update(Msg::ArchLoaded(Ok(a)));
    let [Effect::CheckEntries { entries, .. }] = effects.as_slice() else {
        panic!("{effects:?}");
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, wt.id);
    let mut c = Entry::blank(Target::Commit(git2::Oid::ZERO_SHA1));
    c.id = "c1".to_owned();
    // A pass is under way: the commits wait for it.
    assert_eq!(app.update(Msg::Commits(Ok(vec![c.clone()]))), []);
    let badge = Badge {
        violations: 1,
        drift: 0,
        api: 2,
        unread: 0,
    };
    let effects = app.update(checked(
        &app,
        vec![EntryBadge {
            id: wt.id.clone(),
            target: wt.target,
            badge: Some(badge),
        }],
    ));
    let [Effect::CheckEntries { entries, .. }] = effects.as_slice() else {
        panic!("{effects:?}");
    };
    assert_eq!(entries[0].id, "c1");
    assert_eq!(app.guardrails.badges[&wt.id], badge);
    app.update(checked(&app, Vec::new()));
    // A branch's changes are checked when the branch list comes.
    let mut tip = Entry::blank(Target::Commit(git2::Oid::ZERO_SHA1));
    tip.id = "branch:feat".to_owned();
    let list = crate::git::branches::Branches {
        base: None,
        branches: vec![crate::git::branches::Branch {
            name: "feat".to_owned(),
            branch: Some("feat".to_owned()),
            remote: false,
            ahead_behind: Some((1, 0)),
            changes: Some(tip),
            worktree: None,
        }],
    };
    let effects = app.update(Msg::Branches(Ok(list)));
    assert!(
        effects.iter().any(
            |e| matches!(e, Effect::CheckEntries { entries: v, .. } if v[0].id == "branch:feat")
        ),
        "{effects:?}"
    );
    app.update(checked(&app, Vec::new()));
    // A commit is checked once; uncommitted work again as it changes.
    let effects = app.update(Msg::Worktree(Ok(Some(wt))));
    assert!(
        matches!(effects.as_slice(), [Effect::CheckEntries { entries: e, .. }] if e.len() == 1)
    );
}

#[test]
fn only_the_newest_commits_get_badges_a_pass_at_a_time() {
    let mut app = app(false);
    app.guardrails.max_checks = 2;
    let commits: Vec<Entry> = (0..5)
        .map(|i| {
            let mut c = Entry::blank(Target::Commit(git2::Oid::ZERO_SHA1));
            c.id = format!("c{i}");
            c
        })
        .collect();
    app.update(Msg::Commits(Ok(commits)));
    let (_t, a) = analysis(Some(MODEL));
    let effects = app.update(Msg::ArchLoaded(Ok(a)));
    let [Effect::CheckEntries { entries: first, .. }] = effects.as_slice() else {
        panic!("{effects:?}");
    };
    let ids: Vec<&str> = first.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, ["c0", "c1"]);
    // Both newest commits are done: older history is never checked.
    assert_eq!(app.update(checked(&app, Vec::new())), []);
}

#[test]
fn an_answer_for_what_a_change_was_is_dropped() {
    let mut app = app(false);
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    let old = Target::Commit(git2::Oid::ZERO_SHA1);
    app.guardrails
        .checked
        .insert("wt".to_owned(), Target::WorkingTree);
    app.guardrails
        .badges
        .insert("wt".to_owned(), Badge::default());
    let badge = Badge {
        violations: 3,
        drift: 0,
        api: 0,
        unread: 0,
    };
    app.update(checked(
        &app,
        vec![EntryBadge {
            id: "wt".to_owned(),
            target: old,
            badge: Some(badge),
        }],
    ));
    assert_eq!(app.guardrails.badges["wt"], Badge::default(), "moved since");
    // A change that can't be checked any more loses its badge.
    app.update(checked(
        &app,
        vec![EntryBadge {
            id: "wt".to_owned(),
            target: Target::WorkingTree,
            badge: None,
        }],
    ));
    assert!(!app.guardrails.badges.contains_key("wt"));
}

#[test]
fn badges_go_when_the_model_they_were_worked_out_against_does() {
    let mut app = app(false);
    let (_t, a) = analysis(Some(MODEL));
    // The same model, read from the files alone once the file is gone.
    let mut same = a.clone();
    same.source = Source::Scan;
    app.update(Msg::ArchLoaded(Ok(a)));
    app.guardrails
        .badges
        .insert("c0".to_owned(), Badge::default());
    app.update(Msg::ArchLoaded(Ok(same)));
    assert!(app.guardrails.badges.is_empty(), "no model, no badges");
    assert!(!app.guardrails.modelled());
}

#[test]
fn outside_the_arch_tab_only_the_model_is_read() {
    let mut app = app(false);
    assert!(app.open_tab().contains(&Effect::LoadModel));
    let (_t, a) = analysis(Some(MODEL));
    let model = Box::new(a.model.clone());
    app.update(Msg::ModelLoaded(Ok(Some((model, Source::Committed)))));
    assert!(app.guardrails.modelled(), "badges and checks can run");
    assert!(app.arch.analysis.is_none(), "the repository wasn't read");
    // The tab reads the repository when it opens.
    assert!(press(&mut app, KeyCode::Char('5')).contains(&Effect::LoadArch));
    app.update(Msg::ArchLoaded(Ok(a)));
    // Same model: going back to the tab reads nothing again.
    press(&mut app, KeyCode::Char('1'));
    assert!(!press(&mut app, KeyCode::Char('5')).contains(&Effect::LoadArch));
    // A model file that stopped parsing is reported.
    press(&mut app, KeyCode::Char('1'));
    app.update(Msg::ModelLoaded(Err("bad toml".to_owned())));
    assert!(app.arch.error.is_some());
    // Mended, nothing is reported any more.
    app.update(Msg::ModelLoaded(Ok(None)));
    assert_eq!(app.arch.error, None);
}

#[test]
fn the_model_file_changing_reads_the_architecture_again() {
    let mut app = app(false);
    let effects = app.update(Msg::Changed([Change::Arch].into()));
    assert!(effects.contains(&Effect::LoadModel), "{effects:?}");
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    // Code changing matters to the Arch tab only while it is on screen.
    let effects = app.update(Msg::Changed([Change::Workdir].into()));
    assert!(!effects.contains(&Effect::LoadArch));
    app.tab = Tab::Arch;
    let effects = app.update(Msg::Changed([Change::Workdir].into()));
    assert!(effects.contains(&Effect::LoadArch), "{effects:?}");
}

#[test]
fn a_change_check_is_kept_only_for_the_model_it_was_worked_out_against() {
    let mut app = app(false);
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a.clone())));
    let generation = app.guardrails.generation;
    app.update(Msg::ChangeChecked {
        key: 7,
        generation,
        guard: Some(Box::new(Guard::default())),
    });
    assert!(app.guardrails.current(7).is_some_and(|g| g.is_some()));
    app.update(Msg::ChangeChecked {
        key: 8,
        generation,
        guard: None,
    });
    assert_eq!(app.guardrails.current(8), Some(None));
    // A check against an older model is dropped.
    app.update(Msg::ChangeChecked {
        key: 9,
        generation: generation - 1,
        guard: Some(Box::new(Guard::default())),
    });
    assert_eq!(app.guardrails.current(9), None);
    // The model changes: every check of the old one goes.
    let mut other = a;
    other.model.ignore_paths.push("gen/**".to_owned());
    app.update(Msg::ArchLoaded(Ok(other)));
    assert_eq!(app.guardrails.generation, generation + 1);
    assert_eq!(app.guardrails.current(7), None);
    app.update(Msg::ChangeChecked {
        key: 10,
        generation,
        guard: None,
    });
    assert_eq!(
        app.guardrails.current(10),
        None,
        "the model changed meanwhile"
    );
}

#[test]
fn an_older_read_of_the_model_landing_late_is_not_taken() {
    let mut app = app(false);
    app.tab = Tab::Arch;
    let (_t, a) = analysis(Some(MODEL));
    // The whole repository is read, then the model file changes and the
    // model alone is read; the newer read lands first.
    assert!(app.request_arch().contains(&Effect::LoadArch));
    assert!(app.request_model().contains(&Effect::LoadModel));
    let mut newer = a.model.clone();
    newer.ignore_paths.push("gen/**".to_owned());
    app.update(Msg::ModelLoaded(Ok(Some((
        Box::new(newer.clone()),
        Source::Committed,
    )))));
    let generation = app.guardrails.generation;
    let effects = app.update(Msg::ArchLoaded(Ok(a)));
    assert_eq!(
        app.guardrails.generation, generation,
        "the older read isn't taken"
    );
    assert_eq!(
        app.guardrails.model.as_ref().map(|(m, _)| &**m),
        Some(&newer)
    );
    assert!(app.arch.analysis.is_none(), "nor shown");
    assert_eq!(effects, [Effect::LoadArch], "it is read again instead");
}

#[test]
fn badges_from_an_older_model_are_dropped() {
    let mut app = app(false);
    let wt = Entry::uncommitted();
    app.update(Msg::Worktree(Ok(Some(wt.clone()))));
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    let generation = app.guardrails.generation;
    app.guardrails.generation += 1;
    app.update(Msg::EntriesChecked {
        generation,
        badges: vec![EntryBadge {
            id: wt.id.clone(),
            target: wt.target,
            badge: Some(Badge::default()),
        }],
    });
    assert!(app.guardrails.badges.is_empty());
}

#[test]
fn components_know_their_branches_and_recent_commits() {
    let mut app = app(false);
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    let mut c = Entry::blank(Target::Commit(git2::Oid::ZERO_SHA1));
    c.time = app.now - 60;
    c.files = vec![crate::git::FileStat {
        path: "src/app.rs".to_owned(),
        old_path: None,
        status: crate::git::FileStatus::Modified,
        added: 1,
        removed: 0,
        binary: false,
    }];
    let mut old = c.clone();
    app.hotspots.window = crate::hotspots::Window::Week;
    old.time = app.now - 7 * 24 * 60 * 60 - 1;
    app.feed.commits = vec![c, old];
    app.refresh_activity();
    assert_eq!(app.component_activity("app"), 1);
    app.hotspots.window = crate::hotspots::Window::All;
    app.refresh_activity();
    assert_eq!(app.component_activity("app"), 2);
    app.hotspots.window = crate::hotspots::Window::Week;
    app.refresh_activity();
    assert_eq!(app.component_activity("jobs"), 0);
    assert_eq!(app.component_activity("nope"), 0);
    assert_eq!(app.component_branches("app"), [] as [String; 0]);
    assert_eq!(app.component_branches("nope"), [] as [String; 0]);
}

#[test]
fn a_violation_request_names_the_rule_and_why() {
    let v = Violation {
        path: "src/app.rs".to_owned(),
        line: 3,
        rule: "pure".to_owned(),
        kind: crate::arch::check::ViolationKind::ForbiddenComponent,
        import: "crate::jobs::run".to_owned(),
        from: "app".to_owned(),
        target: Some("jobs".to_owned()),
        reason: "App stays pure.".to_owned(),
    };
    assert_eq!(
        crate::fix::violation_request(&v),
        "This breaks the architecture rule `pure`: app must not use crate::jobs::run (part of jobs), because App stays pure. Remove the dependency without changing behaviour, moving the work to where the rule allows it."
    );
}

#[test]
fn g_goes_to_the_top_when_the_model_is_committed() {
    let mut app = app(true);
    press(&mut app, KeyCode::Char('5'));
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    select(&mut app, ArchItem::Drift);
    press(&mut app, KeyCode::Char('l'));
    press(&mut app, KeyCode::Char('G'));
    assert_eq!(press(&mut app, KeyCode::Char('g')), [], "no agent run");
    assert_eq!(app.arch.target, 0);
    assert!(app.arch.describing.is_none());
}

#[test]
fn badges_asked_for_against_an_older_model_are_dropped() {
    let mut app = app(false);
    app.update(Msg::Worktree(Ok(Some(Entry::uncommitted()))));
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    // The model changes while that pass runs.
    let (_t2, b) = analysis(Some(&MODEL.replace("stay pure", "still pure")));
    app.update(Msg::ArchLoaded(Ok(b)));
    let badge = Badge {
        violations: 9,
        drift: 0,
        api: 0,
        unread: 0,
    };
    let effects = app.update(checked(
        &app,
        vec![EntryBadge {
            id: Entry::uncommitted().id,
            target: Target::WorkingTree,
            badge: Some(badge),
        }],
    ));
    assert!(
        app.guardrails.badges.is_empty(),
        "worked out against the old model"
    );
    assert!(
        matches!(effects.as_slice(), [Effect::CheckEntries { entries: e, .. }] if e.len() == 1),
        "checked again: {effects:?}"
    );
}

/// The answer of a badge pass against the current model.
fn checked(app: &App, badges: Vec<EntryBadge>) -> Msg {
    Msg::EntriesChecked {
        generation: app.guardrails.generation,
        badges,
    }
}

/// `question`, asked about an empty model.
fn about(question: &str) -> Box<ArchQuestion> {
    Box::new(ArchQuestion {
        model: ArchModel::default(),
        report: CheckReport::default(),
        question: question.to_owned(),
    })
}

#[test]
fn code_changed_on_another_tab_is_read_when_the_tab_opens() {
    let mut app = app(false);
    press(&mut app, KeyCode::Char('5'));
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a.clone())));
    press(&mut app, KeyCode::Char('1'));
    let effects = app.update(Msg::Changed([Change::Workdir].into()));
    assert!(!effects.contains(&Effect::LoadArch), "not while off screen");
    assert!(press(&mut app, KeyCode::Char('5')).contains(&Effect::LoadArch));
    // It changes again before that read is done: one more follows.
    press(&mut app, KeyCode::Char('1'));
    app.update(Msg::Changed([Change::Workdir].into()));
    assert_eq!(press(&mut app, KeyCode::Char('5')), []);
    assert!(
        app.update(Msg::ArchLoaded(Ok(a.clone())))
            .contains(&Effect::LoadArch)
    );
    app.update(Msg::ArchLoaded(Ok(a)));
    press(&mut app, KeyCode::Char('1'));
    assert_eq!(press(&mut app, KeyCode::Char('5')), [], "nothing changed");
}

#[test]
fn leaving_search_for_the_arch_tab_catches_up() {
    let mut app = app(false);
    press(&mut app, KeyCode::Char('5'));
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    press(&mut app, KeyCode::Char('/'));
    assert_eq!(app.tab, Tab::Search);
    app.update(Msg::Changed([Change::Workdir].into()));
    assert!(press(&mut app, KeyCode::Esc).contains(&Effect::LoadArch));
    assert_eq!(app.tab, Tab::Arch);
}

fn export(model: &ArchModel, replace: bool) -> Effect {
    Effect::ExportArch {
        model: Box::new(model.clone()),
        replace,
    }
}

#[test]
fn g_waits_for_the_first_read() {
    let mut app = app(true);
    assert_eq!(press(&mut app, KeyCode::Char('5')), [Effect::LoadArch]);
    assert_eq!(press(&mut app, KeyCode::Char('g')), [], "no agent run");
    assert!(app.arch.describing.is_none());
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("Wait for the architecture"))
    );
}

#[test]
fn uncommitted_work_in_linked_worktrees_is_checked_as_it_changes() {
    let mut app = app(false);
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    let list = |time: i64| {
        let mut dirty = Entry::blank(Target::WorkingTree);
        dirty.id = "worktree:agent".to_owned();
        dirty.root = Some("/w/agent".into());
        dirty.time = time;
        let checkout = |name: &str, dirty| crate::git::branches::Branch {
            name: name.to_owned(),
            branch: None,
            remote: false,
            ahead_behind: None,
            changes: None,
            worktree: Some(crate::git::branches::Worktree {
                name: name.to_owned(),
                path: format!("/w/{name}").into(),
                current: name == "here",
                main: name == "here",
                dirty: Some(dirty),
            }),
        };
        Msg::Branches(Ok(crate::git::branches::Branches {
            base: None,
            // vert's own checkout is the feed's to check.
            branches: vec![
                checkout("here", Entry::uncommitted()),
                checkout("agent", dirty),
            ],
        }))
    };
    let asked = |effects: &[Effect]| -> Vec<String> {
        effects
            .iter()
            .filter_map(|e| match e {
                Effect::CheckEntries { entries, .. } => Some(entries),
                _ => None,
            })
            .flatten()
            .map(|e| e.id.clone())
            .collect()
    };
    assert_eq!(asked(&app.update(list(1))), ["worktree:agent"]);
    app.update(checked(&app, Vec::new()));
    assert!(asked(&app.update(list(1))).is_empty(), "nothing changed");
    assert_eq!(asked(&app.update(list(2))), ["worktree:agent"], "edited");
    // Edited again while that pass runs: its answer is out of date, and
    // one more pass follows it.
    assert_eq!(asked(&app.update(list(3))), [] as [String; 0]);
    let late = EntryBadge {
        id: "worktree:agent".to_owned(),
        target: Target::WorkingTree,
        badge: Some(Badge::default()),
    };
    let effects = app.update(checked(&app, vec![late]));
    assert_eq!(asked(&effects), ["worktree:agent"]);
    assert!(!app.guardrails.badges.contains_key("worktree:agent"));
}

#[test]
fn a_diff_without_a_check_says_why() {
    let mut app = app(false);
    assert_eq!(
        app.guardrails.check(7, app.arch.error.is_some()),
        Err(Unchecked::NoModel)
    );
    app.request_model();
    assert_eq!(
        app.guardrails.check(7, app.arch.error.is_some()),
        Err(Unchecked::Pending),
        "reading"
    );
    app.update(Msg::ModelLoaded(Ok(None)));
    assert_eq!(
        app.guardrails.check(7, app.arch.error.is_some()),
        Err(Unchecked::NoModel)
    );
    app.request_model();
    app.update(Msg::ModelLoaded(Err("bad toml".to_owned())));
    assert_eq!(
        app.guardrails.check(7, app.arch.error.is_some()),
        Err(Unchecked::Unreadable),
        "a file that doesn't parse isn't a missing one"
    );
    let (_t, a) = analysis(Some(MODEL));
    app.request_arch();
    app.update(Msg::ArchLoaded(Ok(a)));
    assert_eq!(
        app.guardrails.check(7, app.arch.error.is_some()),
        Err(Unchecked::Pending)
    );
    let generation = app.guardrails.generation;
    let mut came = |guard| {
        app.update(Msg::ChangeChecked {
            key: 7,
            generation,
            guard,
        });
        app.guardrails.check(7, app.arch.error.is_some()).cloned()
    };
    assert_eq!(came(None), Err(Unchecked::Unavailable));
    assert_eq!(came(Some(Box::default())), Ok(Guard::default()));
}

#[test]
fn a_read_older_than_the_model_never_replaces_the_screen() {
    let (_s, scan) = analysis(None);
    let (_c, described) = analysis(Some(MODEL));
    let described = Box::new(Analysis {
        source: Source::Cached,
        ..*described
    });
    let cached = || Some((Box::new(described.model.clone()), Source::Cached));
    let source = |app: &App| app.arch.analysis.as_ref().map(|a| a.source);
    let started = || {
        let mut app = app(true);
        press(&mut app, KeyCode::Char('5'));
        let effects = app.update(Msg::ArchLoaded(Ok(scan.clone())));
        assert_eq!(effects, [Effect::BootstrapArch]);
        // Read again while the agent describes it; the agent is first.
        assert_eq!(press(&mut app, KeyCode::Char('r')), [Effect::LoadArch]);
        app.update(Msg::ArchBootstrapped(Ok(described.clone())));
        app
    };
    // The model is read before the old scan lands: the scan is dropped.
    let mut app = started();
    app.update(Msg::ModelLoaded(Ok(cached())));
    let effects = app.update(Msg::ArchLoaded(Ok(scan.clone())));
    assert_eq!(effects, [Effect::LoadArch]);
    assert_eq!(source(&app), Some(Source::Cached));
    // Behind a read already asked for, none is added.
    press(&mut app, KeyCode::Char('r'));
    app.update(Msg::ModelLoaded(Ok(cached())));
    app.update(Msg::ArchLoaded(Ok(described.clone())));
    // On another tab, it is read when this one opens.
    let mut app = started();
    app.update(Msg::ModelLoaded(Ok(cached())));
    press(&mut app, KeyCode::Char('1'));
    assert_eq!(app.update(Msg::ArchLoaded(Ok(scan.clone()))), []);
    assert_eq!(source(&app), Some(Source::Cached));
    assert_eq!(press(&mut app, KeyCode::Char('5')), [Effect::LoadArch]);
    // The old scan lands before the model is read: read again then.
    let mut app = started();
    app.update(Msg::ArchLoaded(Ok(scan.clone())));
    let effects = app.update(Msg::ModelLoaded(Ok(cached())));
    assert!(effects.contains(&Effect::LoadArch), "{effects:?}");
}

#[test]
fn a_change_that_moves_while_it_is_checked_takes_no_badge_from_before() {
    let mut app = app(false);
    let (_t, a) = analysis(Some(MODEL));
    app.update(Msg::ArchLoaded(Ok(a)));
    let at = |byte: u8| {
        let mut e = Entry::blank(Target::Commit(
            git2::Oid::from_bytes(&[byte; 20]).expect("oid"),
        ));
        e.id = "moving".to_owned();
        e
    };
    let asked = |effects: &[Effect]| match effects {
        [Effect::CheckEntries { entries, .. }] => entries[0].target,
        other => panic!("{other:?}"),
    };
    let effects = app.update(Msg::Commits(Ok(vec![at(1)])));
    assert_eq!(asked(&effects), at(1).target);
    assert_eq!(app.update(Msg::Commits(Ok(vec![at(2)]))), []);
    let badge = |target| EntryBadge {
        id: "moving".to_owned(),
        target,
        badge: Some(Badge {
            violations: 1,
            ..Badge::default()
        }),
    };
    let effects = app.update(checked(&app, vec![badge(at(1).target)]));
    assert!(!app.guardrails.badges.contains_key("moving"));
    assert_eq!(asked(&effects), at(2).target, "and it is checked as it is");
    app.update(checked(&app, vec![badge(at(2).target)]));
    assert!(app.guardrails.badges.contains_key("moving"));
}

#[test]
fn w_waits_for_the_agent_s_model() {
    let mut app = app(true);
    press(&mut app, KeyCode::Char('5'));
    let (_s, scan) = analysis(None);
    let effects = app.update(Msg::ArchLoaded(Ok(scan)));
    assert_eq!(effects, [Effect::BootstrapArch]);
    assert_eq!(press(&mut app, KeyCode::Char('w')), []);
    assert!(!app.arch.confirm_export);
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|n| n.contains("still describing"))
    );
    let (_c, described) = analysis(Some(MODEL));
    let described = Box::new(Analysis {
        source: Source::Cached,
        ..*described
    });
    app.update(Msg::ArchBootstrapped(Ok(described.clone())));
    let effects = press(&mut app, KeyCode::Char('w'));
    assert!(
        matches!(effects.as_slice(), [Effect::ExportArch { model, .. }] if **model == described.model),
        "{effects:?}"
    );
}

#[test]
fn keys_that_need_the_architecture_say_why_there_is_none() {
    let mut app = app(true);
    press(&mut app, KeyCode::Char('5'));
    let says = |app: &mut App, needle: &str| {
        for key in ['g', 'a', 'w'] {
            assert_eq!(press(app, KeyCode::Char(key)), [], "{key}");
            let notice = app.notice.as_deref().unwrap_or_default();
            assert!(notice.contains(needle), "{key}: {notice}");
        }
    };
    says(&mut app, "Wait for the architecture");
    app.update(Msg::ArchLoaded(Err("bad toml".to_owned())));
    says(&mut app, "r tries again");
    assert_eq!(press(&mut app, KeyCode::Char('r')), [Effect::LoadArch]);
    says(&mut app, "Wait for the architecture");
}
