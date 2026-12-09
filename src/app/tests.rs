use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::*;
use crate::git::diff::{DiffLine, Hunk};
use crate::git::{FileStat, FileStatus, Target};
use crate::labels::Size;

fn key(code: KeyCode) -> Msg {
    Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn ch(c: char) -> Msg {
    key(KeyCode::Char(c))
}

fn ctrl(c: char) -> Msg {
    Msg::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

fn stat(path: &str) -> FileStat {
    FileStat {
        path: path.to_owned(),
        old_path: None,
        status: FileStatus::Modified,
        added: 2,
        removed: 1,
        binary: false,
    }
}

fn entry(id: &str, time: i64, paths: &[&str]) -> Entry {
    let worktree = id == crate::git::feed::WORKTREE_ID;
    Entry {
        target: if worktree {
            Target::WorkingTree
        } else {
            Target::Commit(git2::Oid::ZERO_SHA1)
        },
        id: id.to_owned(),
        short: id.chars().take(7).collect(),
        summary: format!("summary {id}"),
        body: String::new(),
        author: "agent".to_owned(),
        time,
        files: paths.iter().map(|p| stat(p)).collect(),
        added: 2,
        removed: 1,
        modules: Vec::new(),
        size: Size::Small,
        wide: false,
        reverted: false,
        is_revert: false,
        root: None,
    }
}

fn file_diff(path: &str) -> FileDiff {
    let line = |kind, old_no, new_no, content: &str| DiffLine {
        kind,
        old_no,
        new_no,
        content: content.to_owned(),
    };
    FileDiff {
        stat: stat(path),
        hunks: vec![
            Hunk {
                header: "@@ -1,2 +1,2 @@".to_owned(),
                lines: vec![
                    line(LineKind::Context, Some(1), Some(1), "a"),
                    line(LineKind::Removed, Some(2), None, "b"),
                    line(LineKind::Added, None, Some(2), "B"),
                ],
            },
            Hunk {
                header: "@@ -20 +20 @@".to_owned(),
                lines: vec![line(LineKind::Added, None, Some(20), "z")],
            },
        ],
    }
}

fn info() -> RepoInfo {
    RepoInfo {
        name: "repo".to_owned(),
        branch: Some("main".to_owned()),
    }
}

/// A new app moved to the Feed tab, where most of these tests start.
fn on_feed((mut app, effects): (App, Vec<Effect>)) -> (App, Vec<Effect>) {
    app.tab = Tab::Feed;
    app.previous_tab = Tab::Feed;
    (app, effects)
}

#[test]
fn opens_on_the_branches_tab() {
    let (mut app, effects) = App::new(info(), 1, 1000, 0, false);
    assert_eq!(app.tab, Tab::Branches);
    assert_eq!(effects, [Effect::LoadCommits, Effect::LoadWorktree]);
    assert_eq!(app.open_tab(), [Effect::LoadBranches, Effect::LoadModel]);
    app.tab = Tab::Feed;
    assert_eq!(app.open_tab(), [], "the feed is already loading");
}

#[test]
fn a_watcher_that_fails_to_start_says_why() {
    let (mut app, _) = App::new(info(), 1, 1000, 0, false);
    assert_eq!(app.watch, WatchStatus::Live);
    assert_eq!(app.update(Msg::WatchFailed("inotify limit".to_owned())), []);
    assert_eq!(app.watch, WatchStatus::Failed("inotify limit".to_owned()));
}

#[test]
fn update_check_runs_once_at_start_when_enabled() {
    let (_, effects) = on_feed(App::new(info(), 1, 1000, 0, false));
    assert!(!effects.contains(&Effect::CheckUpdate), "off");
    // Built without git there is nothing to compare, so vert never asks.
    if crate::BUILD_SHA.is_none() {
        return;
    }
    let (mut app, effects) = on_feed(App::new(info(), 1, 1000, 0, true));
    assert!(effects.contains(&Effect::CheckUpdate));
    assert_eq!(app.update, None);
    app.update(Msg::Update(UpdateStatus::Available));
    assert_eq!(app.update, Some(UpdateStatus::Available));
    app.update(Msg::Update(UpdateStatus::Current));
    assert_eq!(app.update, Some(UpdateStatus::Current));
}

/// An app with three commits loaded and no working-tree changes.
fn loaded() -> App {
    let (mut app, effects) = on_feed(App::new(info(), 1, 1000, 10_000, false));
    assert_eq!(effects, [Effect::LoadCommits, Effect::LoadWorktree]);
    app.update(Msg::Commits(Ok(vec![
        entry("c3", 9_000, &["src/a.rs", "docs/x.md"]),
        entry("c2", 8_000, &["src/a.rs"]),
        entry("c1", 1_000, &["src/b.rs"]),
    ])));
    app.update(Msg::Worktree(Ok(None)));
    app
}

#[test]
fn initial_load_marks_nothing_fresh() {
    let app = loaded();
    assert!(app.feed.loaded);
    assert!(!app.feed.loading());
    assert!(app.feed.fresh.is_empty());
    assert_eq!(app.feed.visible(1).len(), 3);
    assert_eq!(app.hotspots.spots[0].key, "src/a.rs");
}

#[test]
fn new_commits_are_fresh_until_opened() {
    let mut app = loaded();
    let effects = app.update(Msg::Changed(BTreeSet::from([Change::Refs])));
    assert_eq!(effects, [Effect::LoadCommits, Effect::LoadWorktree]);
    app.update(Msg::Commits(Ok(vec![
        entry("c4", 9_500, &["src/new.rs"]),
        entry("c3", 9_000, &["src/a.rs"]),
    ])));
    assert!(app.feed.fresh.contains("c4"));
    // Selection stays on the previously selected entry (c3 moved to index 1).
    assert_eq!(app.feed.pos.selected, 1);
    app.update(ch('n'));
    assert_eq!(app.feed.pos.selected, 0);
    let effects = app.update(key(KeyCode::Enter));
    assert!(
        matches!(&effects[..], [Effect::LoadDiff { entry, refresh: false, .. }] if entry.id == "c4")
    );
    assert!(app.feed.fresh.is_empty());
}

#[test]
fn loads_coalesce_while_in_flight() {
    let (mut app, _) = on_feed(App::new(info(), 1, 1000, 0, false));
    let workdir = BTreeSet::from([Change::Workdir]);
    assert!(
        app.update(Msg::Changed(workdir.clone())).is_empty(),
        "worktree already loading"
    );
    assert_eq!(app.update(Msg::Changed(workdir)), []);
    assert_eq!(
        app.update(Msg::Worktree(Ok(None))),
        [Effect::LoadWorktree],
        "one follow-up"
    );
    assert_eq!(app.update(Msg::Worktree(Ok(None))), []);
    assert!(
        app.update(Msg::Changed(BTreeSet::from([Change::Refs])))
            .iter()
            .all(|e| *e != Effect::LoadCommits)
    );
    assert_eq!(app.update(Msg::Commits(Ok(vec![]))), [Effect::LoadCommits]);
    assert!(
        app.update(key(KeyCode::Char('r'))).is_empty(),
        "both busy: queued, not duplicated"
    );
    assert_eq!(app.update(Msg::Worktree(Ok(None))), [Effect::LoadWorktree]);
    assert_eq!(app.update(Msg::Commits(Ok(vec![]))), [Effect::LoadCommits]);
}

#[test]
fn load_errors_are_shown() {
    let (mut app, _) = on_feed(App::new(info(), 1, 1000, 0, false));
    app.update(Msg::Commits(Err("boom".to_owned())));
    assert_eq!(app.feed.error.as_deref(), Some("boom"));
    app.update(Msg::Worktree(Err("bad".to_owned())));
    assert_eq!(app.feed.error.as_deref(), Some("bad"));
}

#[test]
fn worktree_entry_comes_first_and_refreshes_open_detail() {
    let mut app = loaded();
    let wt = entry(crate::git::feed::WORKTREE_ID, 9_999, &["src/live.rs"]);
    app.update(Msg::Worktree(Ok(Some(wt.clone()))));
    assert!(app.feed.visible(1)[0].is_worktree());
    app.feed.pos.selected = 0;
    app.update(Msg::Diff {
        entry: Box::new(wt.clone()),
        result: Ok(vec![file_diff("src/a.rs"), file_diff("src/live.rs")]),
        refresh: false,
        file: None,
    });
    if let Some(View::Detail(d)) = app.views.last_mut() {
        d.pos.selected = 1;
    }
    app.update(Msg::Changed(BTreeSet::from([Change::Workdir])));
    let effects = app.update(Msg::Worktree(Ok(Some(wt.clone()))));
    assert!(matches!(
        &effects[..],
        [Effect::LoadDiff { refresh: true, .. }]
    ));
    app.update(Msg::Diff {
        entry: Box::new(wt),
        result: Ok(vec![file_diff("src/live.rs")]),
        refresh: true,
        file: None,
    });
    let Some(View::Detail(d)) = app.views.last() else {
        panic!("detail")
    };
    assert_eq!(d.files.len(), 1);
    assert_eq!(d.pos.selected, 0, "kept selection on src/live.rs");
}

#[test]
fn worktree_diff_under_an_explanation_stays_live() {
    let mut app = loaded();
    let wt = entry(crate::git::feed::WORKTREE_ID, 9_999, &["src/live.rs"]);
    app.update(Msg::Worktree(Ok(Some(wt.clone()))));
    app.feed.pos.selected = 0;
    app.update(Msg::Diff {
        entry: Box::new(wt.clone()),
        result: Ok(vec![file_diff("src/a.rs")]),
        refresh: false,
        file: None,
    });
    app.set_explainer(&Ok(crate::app::pi_for_tests()));
    app.update(ch('x'));
    assert!(matches!(app.views.last(), Some(View::Explain(_))));

    app.update(Msg::Changed(BTreeSet::from([Change::Workdir])));
    let effects = app.update(Msg::Worktree(Ok(Some(wt.clone()))));
    assert!(
        matches!(&effects[..], [Effect::LoadDiff { refresh: true, .. }]),
        "{effects:?}"
    );
    app.update(Msg::Diff {
        entry: Box::new(wt),
        result: Ok(vec![file_diff("src/a.rs"), file_diff("src/live.rs")]),
        refresh: true,
        file: None,
    });
    assert!(
        matches!(app.views.last(), Some(View::Explain(_))),
        "still on top"
    );
    app.update(key(KeyCode::Esc));
    let Some(View::Detail(d)) = app.views.last() else {
        panic!("detail")
    };
    assert_eq!(d.files.len(), 2, "the diff underneath was refreshed");
}

#[test]
fn feed_navigation() {
    let mut app = loaded();
    app.update(ch('j'));
    assert_eq!(app.feed.pos.selected, 1);
    app.update(ch('G'));
    assert_eq!(app.feed.pos.selected, 2);
    app.update(ch('j'));
    assert_eq!(app.feed.pos.selected, 2, "clamped");
    app.update(ch('g'));
    assert_eq!(app.feed.pos.selected, 0);
    app.update(key(KeyCode::Down));
    app.update(key(KeyCode::Up));
    assert_eq!(app.feed.pos.selected, 0);
    app.update(ctrl('d'));
    app.update(ctrl('u'));
    app.update(key(KeyCode::PageDown));
    app.update(key(KeyCode::PageUp));
    app.update(key(KeyCode::End));
    assert_eq!(app.feed.pos.selected, 2);
    app.update(key(KeyCode::Home));
    assert_eq!(app.feed.pos.selected, 0);
}

#[test]
fn list_pos_keeps_selection_visible() {
    let mut pos = ListPos {
        selected: 9,
        ..ListPos::default()
    };
    assert_eq!(pos.scrolled(5, 20), 5);
    pos.selected = 2;
    assert_eq!(pos.scrolled(5, 20), 2);
    pos.selected = 50;
    assert_eq!(pos.scrolled(5, 20), 15);
    assert_eq!(pos.selected, 19);
    assert_eq!(pos.scrolled(5, 0), 0);
    pos.move_by(1, 0);
    assert_eq!(pos.selected, 0);
}

#[test]
fn tabs_help_and_quit() {
    let mut app = loaded();
    app.update(ch('3'));
    assert_eq!(app.tab, Tab::Hotspots);
    app.update(key(KeyCode::Tab));
    assert_eq!(app.tab, Tab::Search);
    app.update(key(KeyCode::Esc));
    assert_eq!(app.tab, Tab::Hotspots, "esc returns to the previous tab");
    app.update(key(KeyCode::BackTab));
    assert_eq!(app.tab, Tab::Feed);
    app.update(key(KeyCode::BackTab));
    assert_eq!(app.tab, Tab::Branches);
    app.update(key(KeyCode::Tab));
    assert_eq!(app.tab, Tab::Feed);
    app.update(ch('1'));
    assert_eq!(app.tab, Tab::Branches);
    app.update(key(KeyCode::BackTab));
    assert_eq!(app.tab, Tab::Arch);
    app.update(key(KeyCode::BackTab));
    assert_eq!(app.tab, Tab::Search);
    app.update(key(KeyCode::Esc));
    app.update(ch('2'));
    app.update(ch('?'));
    assert!(app.help);
    assert!(app.update(ch('q')).is_empty(), "any key closes help");
    assert!(!app.help);
    assert_eq!(app.update(ch('q')), [Effect::Quit]);
    assert_eq!(app.update(ctrl('c')), [Effect::Quit]);
    let release = KeyEvent::new_with_kind(
        KeyCode::Char('q'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    );
    assert_eq!(app.update(Msg::Key(release)), []);
    let tab_names: Vec<_> = Tab::ALL.iter().map(|t| t.title()).collect();
    assert_eq!(
        tab_names,
        ["Branches", "Feed", "Hotspots", "Search", "Arch"]
    );
}

#[test]
fn hotspots_filter_feed_and_open_files() {
    let mut app = loaded();
    app.update(ch('3'));
    app.update(ch('w'));
    assert_eq!(app.hotspots.window, Window::Month);
    app.update(ch('w'));
    assert_eq!(app.hotspots.window, Window::All);
    assert_eq!(app.hotspots.spots.len(), 3);
    assert_eq!(
        app.update(ch('o')),
        [Effect::OpenFile {
            path: "src/a.rs".to_owned(),
            line: 1,
            marks: BTreeSet::new(),
            root: None,
        }]
    );
    assert_eq!(
        app.update(ch('e')),
        [Effect::Edit {
            path: "src/a.rs".to_owned(),
            line: 1,
            root: None,
        }]
    );
    app.update(key(KeyCode::Enter));
    assert_eq!(app.tab, Tab::Feed);
    assert_eq!(app.feed.visible(1).len(), 2);
    app.update(key(KeyCode::Esc));
    assert_eq!(app.feed.visible(1).len(), 3);

    app.update(ch('3'));
    app.update(ch('m'));
    assert_eq!(app.hotspots.grouping, Grouping::Modules);
    assert_eq!(app.hotspots.spots[0].key, "src");
    assert_eq!(app.update(ch('o')), []);
    assert!(app.notice.is_some());
    app.update(ch('j'));
    app.update(key(KeyCode::Enter));
    assert_eq!(
        app.feed.filter.as_ref().map(|f| f.key.as_str()),
        Some("docs")
    );
    assert_eq!(app.feed.visible(1).len(), 1);
}

#[test]
fn file_search_flow() {
    let mut app = loaded();
    assert_eq!(app.update(ch('/')), [Effect::LoadFiles]);
    assert_eq!(app.tab, Tab::Search);
    assert!(app.search.files_loading());
    assert!(app.update(ch('i')).is_empty(), "list already loading");
    app.update(Msg::Files(vec![
        "src/main.rs".to_owned(),
        "README.md".to_owned(),
    ]));
    assert_eq!(app.search.file_hits.len(), 1);
    assert_eq!(
        app.update(key(KeyCode::Enter)),
        [Effect::OpenFile {
            path: "src/main.rs".to_owned(),
            line: 1,
            marks: BTreeSet::new(),
            root: None,
        }]
    );
    assert_eq!(
        app.update(ctrl('e')),
        [Effect::Edit {
            path: "src/main.rs".to_owned(),
            line: 1,
            root: None,
        }]
    );
    app.update(key(KeyCode::Backspace));
    assert_eq!(app.search.file_hits.len(), 2);
    app.update(key(KeyCode::Down));
    assert_eq!(app.search.pos.selected, 1);
    app.update(ctrl('p'));
    assert_eq!(app.search.pos.selected, 0);
    // 'q' and digits are typed, not commands, while searching.
    assert_eq!(app.update(ch('q')), []);
    assert_eq!(app.search.query, "q");
    app.update(ch('/'));
    assert_eq!(app.search.query, "q/");

    // A working-tree change makes the list stale and reloads it.
    let effects = app.update(Msg::Changed(BTreeSet::from([Change::Workdir])));
    assert!(effects.contains(&Effect::LoadFiles));
}

#[test]
fn query_editing_keys() {
    let mut app = loaded();
    app.update(ch('/'));
    app.update(Msg::Files(Vec::new()));
    for c in "src/app foo".chars() {
        app.update(ch(c));
    }
    app.update(ctrl('w'));
    assert_eq!(app.search.query, "src/app ");
    app.update(ctrl('w'));
    assert_eq!(app.search.query, "src/");
    app.update(ctrl('u'));
    assert_eq!(app.search.query, "");
}

#[test]
fn text_search_discards_stale_results() {
    let mut app = loaded();
    app.update(ch('/'));
    app.update(key(KeyCode::Tab));
    assert_eq!(app.search.mode, SearchMode::Text);
    let first = app.update(ch('a'));
    assert_eq!(
        first,
        [Effect::SearchText {
            query: "a".to_owned(),
            generation: 2
        }]
    );
    app.update(ch('b'));
    assert!(app.search.text_running);
    let stale = TextResults {
        matches: vec![crate::search::TextMatch {
            path: "x".to_owned(),
            line: 1,
            text: "a".to_owned(),
            ranges: vec![(0, 1)],
        }],
        ..TextResults::default()
    };
    app.update(Msg::Text {
        generation: 2,
        result: Ok(stale.clone()),
    });
    assert!(
        app.search.text.matches.is_empty(),
        "stale generation ignored"
    );
    app.update(Msg::Text {
        generation: 3,
        result: Ok(stale),
    });
    assert_eq!(app.search.len(), 1);
    assert!(!app.search.is_empty());
    assert_eq!(app.search.selected(), Some(("x".to_owned(), 1)));
    app.update(Msg::Text {
        generation: 3,
        result: Err("bad".to_owned()),
    });
    assert_eq!(app.search.error.as_deref(), Some("bad"));
    app.update(key(KeyCode::Backspace));
    app.update(key(KeyCode::Backspace));
    assert!(!app.search.text_running);
    assert_eq!(app.search.text.matches, []);
    app.update(key(KeyCode::BackTab));
    assert_eq!(app.search.mode, SearchMode::Files);
}

fn open_detail(app: &mut App) {
    app.update(Msg::Diff {
        entry: Box::new(entry("c3", 9_000, &["src/a.rs", "docs/x.md"])),
        result: Ok(vec![file_diff("src/a.rs"), file_diff("docs/x.md")]),
        refresh: false,
        file: None,
    });
}

#[test]
fn detail_view_navigation() {
    let mut app = loaded();
    open_detail(&mut app);
    let detail = |app: &App| match app.views.last() {
        Some(View::Detail(d)) => (d.pos.selected, d.focus, d.cursor, d.hscroll),
        _ => panic!("not in detail"),
    };
    assert_eq!(detail(&app), (0, Focus::Files, 0, 0));
    app.update(ch('j'));
    assert_eq!(detail(&app).0, 1);
    app.update(ch('k'));
    app.update(key(KeyCode::Tab));
    assert_eq!(detail(&app).1, Focus::Diff);
    app.update(ch('j'));
    assert_eq!(detail(&app).2, 1);
    app.update(ch('k'));
    app.update(ch('n'));
    assert_eq!(detail(&app).2, 5, "jumps to second hunk");
    app.update(ch('N'));
    assert_eq!(detail(&app).2, 0);
    app.update(ch('G'));
    assert_eq!(detail(&app).2, 6, "last row");
    app.update(ch('g'));
    app.update(ch('J'));
    app.update(ch('K'));
    app.update(ctrl('d'));
    app.update(ctrl('u'));
    app.update(key(KeyCode::PageDown));
    app.update(key(KeyCode::PageUp));
    app.update(key(KeyCode::Right));
    assert_eq!(detail(&app).3, H_SCROLL_STEP);
    app.update(key(KeyCode::Left));
    app.update(ch('h'));
    assert_eq!(detail(&app).1, Focus::Files);
    app.update(ch('l'));
    // From the last hunk, `n` moves on to the next file.
    app.update(ch('G'));
    app.update(ch('n'));
    assert_eq!(detail(&app).0, 1);
    app.update(ch('N'));
    assert_eq!(detail(&app).0, 0, "N at the top goes to the previous file");
    app.update(ch('j'));
    app.update(ch('N'));
    assert_eq!(detail(&app).2, 0);

    let marks = BTreeSet::from([2, 20]);
    assert_eq!(
        app.update(key(KeyCode::Enter)),
        [Effect::OpenFile {
            path: "src/a.rs".to_owned(),
            line: 1,
            marks,
            root: None,
        }]
    );
    // The file opens at the cursor's line.
    app.update(ch('n'));
    let marks = BTreeSet::from([2, 20]);
    assert_eq!(
        app.update(key(KeyCode::Enter)),
        [Effect::OpenFile {
            path: "src/a.rs".to_owned(),
            line: 20,
            marks,
            root: None,
        }]
    );
    app.update(ch('h'));
    assert_eq!(
        app.update(ch('e')),
        [Effect::Edit {
            path: "src/a.rs".to_owned(),
            line: 2,
            root: None,
        }]
    );
    app.update(ch('?'));
    assert!(app.help);
    app.update(ch('x'));
    app.update(key(KeyCode::Esc));
    assert!(app.views.is_empty());
}

#[test]
fn slash_in_a_diff_finds_files_by_name() {
    let mut app = loaded();
    app.update(Msg::Diff {
        entry: Box::new(entry("c3", 9_000, &["src/a.rs", "docs/x.md", "src/b.rs"])),
        result: Ok(vec![
            file_diff("src/a.rs"),
            file_diff("docs/x.md"),
            file_diff("src/b.rs"),
        ]),
        refresh: false,
        file: None,
    });
    let detail = |app: &App| match app.views.last() {
        Some(View::Detail(d)) => (d.pos.selected, d.shown(), d.focus, d.filter_editing),
        _ => panic!("not in detail"),
    };
    app.update(key(KeyCode::Tab));
    app.update(ch('/'));
    assert_eq!(detail(&app), (0, vec![0, 1, 2], Focus::Files, true));
    // Keys type, even those bound elsewhere; the first match is selected.
    app.update(ch('M'));
    assert!(app.agents.picker.is_none(), "M types");
    app.update(key(KeyCode::Backspace));
    for c in "xq".chars() {
        app.update(ch(c));
    }
    assert_eq!(detail(&app).1, Vec::<usize>::new(), "nothing matches xq");
    app.update(key(KeyCode::Backspace));
    assert_eq!(detail(&app).0, 1, "docs/x.md");
    app.update(ctrl('u'));
    for c in "rs".chars() {
        app.update(ch(c));
    }
    assert_eq!(detail(&app).1, vec![0, 2]);
    assert_eq!(detail(&app).0, 0);
    // Moves go among the matches.
    app.update(key(KeyCode::Down));
    assert_eq!(detail(&app).0, 2, "skips docs/x.md");
    app.update(key(KeyCode::Up));
    app.update(ctrl('w'));
    assert_eq!(detail(&app).1, vec![0, 1, 2], "ctrl-w deleted the word");
    for c in "src/b".chars() {
        app.update(ch(c));
    }
    app.update(ctrl('w'));
    let Some(View::Detail(d)) = app.views.last() else {
        panic!("detail")
    };
    assert_eq!(d.filter, "src/", "back to the slash");
    app.update(ch('a'));
    // ⏎ goes to the file's diff, keeping the filter.
    app.update(key(KeyCode::Enter));
    assert_eq!(detail(&app), (0, vec![0], Focus::Diff, false));
    // n and N go only to files shown.
    app.update(key(KeyCode::Tab));
    app.update(ch('/'));
    app.update(key(KeyCode::Backspace));
    app.update(ch('b'));
    app.update(key(KeyCode::Esc));
    assert_eq!(detail(&app), (2, vec![2], Focus::Files, false));
    app.update(key(KeyCode::Tab));
    app.update(ch('N'));
    assert_eq!(detail(&app).0, 2, "no shown file before it");
    let Some(View::Detail(d)) = app.views.last_mut() else {
        panic!("detail")
    };
    "rs".clone_into(&mut d.filter);
    app.update(ch('N'));
    assert_eq!(detail(&app).0, 0, "N skips docs/x.md");
    app.update(ch('G'));
    app.update(ch('n'));
    assert_eq!(detail(&app).0, 2, "n skips docs/x.md");
    // In the file list, j and k go among the matches too.
    app.update(key(KeyCode::Tab));
    app.update(ch('k'));
    assert_eq!(detail(&app).0, 0);
    // An unbound key while typing does nothing.
    app.update(ch('/'));
    assert_eq!(app.update(ctrl('x')), []);
    app.update(key(KeyCode::Enter));
    // A refresh that leaves the selected file hidden clears the filter.
    let Some(View::Detail(d)) = app.views.last_mut() else {
        panic!("detail")
    };
    "a.rs".clone_into(&mut d.filter);
    app.update(Msg::Diff {
        entry: Box::new(entry("c3", 9_000, &["docs/x.md", "src/b.rs"])),
        result: Ok(vec![file_diff("docs/x.md"), file_diff("src/b.rs")]),
        refresh: true,
        file: None,
    });
    let Some(View::Detail(d)) = app.views.last_mut() else {
        panic!("detail")
    };
    assert_eq!(d.filter, "", "docs/x.md, selected, isn't a.rs");
    // So does leaving the filter with nothing matched.
    app.update(ch('/'));
    app.update(ch('z'));
    app.update(key(KeyCode::Esc));
    let Some(View::Detail(d)) = app.views.last_mut() else {
        panic!("detail")
    };
    assert_eq!((d.filter.as_str(), d.shown().len()), ("", 2));
    "b".clone_into(&mut d.filter);
    // esc clears the filter before it leaves the diff.
    app.update(key(KeyCode::Esc));
    assert_eq!(detail(&app).1, vec![0, 1]);
    app.update(key(KeyCode::Esc));
    assert!(app.views.is_empty());
}

#[test]
fn diff_errors_become_notices() {
    let mut app = loaded();
    app.update(Msg::Diff {
        entry: Box::new(entry("c1", 0, &[])),
        result: Err("nope".to_owned()),
        refresh: false,
        file: None,
    });
    assert!(app.views.is_empty());
    assert!(app.notice.as_deref().is_some_and(|n| n.contains("nope")));
    app.update(ch('j'));
    assert!(app.notice.is_none(), "cleared on next key");
    app.update(Msg::Notice("hi".to_owned()));
    assert_eq!(app.notice.as_deref(), Some("hi"));
}

#[test]
fn file_view_navigation() {
    let mut app = loaded();
    let content = (1..=100).fold(String::new(), |mut acc, i| {
        use std::fmt::Write;
        let _ = writeln!(acc, "line {i}");
        acc
    });
    app.update(Msg::File {
        path: "src/a.rs".to_owned(),
        content: Ok(content),
        line: 30,
        marks: BTreeSet::from([10, 11, 50, 80]),
        root: None,
    });
    // (first visible line, cursor line, sideways scroll), 0-based.
    let file = |app: &App| match app.views.last() {
        Some(View::File(f)) => (f.scroll, f.cursor, f.hscroll),
        _ => panic!("not in file view"),
    };
    assert_eq!(file(&app), (26, 29, 0), "the cursor starts on line 30");
    if let Some(View::File(f)) = app.views.last_mut() {
        f.height = 20;
        assert_eq!(f.language, "Rust");
        assert_eq!(f.lines.len(), 100);
    }
    app.update(ch('j'));
    assert_eq!(file(&app), (26, 30, 0), "the cursor moves, the view stays");
    app.update(ch('k'));
    app.update(ch('n'));
    assert_eq!(file(&app), (45, 49, 0), "next change block starts at 50");
    app.update(ch('n'));
    assert_eq!(file(&app).0..=file(&app).1, 75..=79);
    app.update(ch('N'));
    assert_eq!(file(&app).0..=file(&app).1, 45..=49);
    app.update(ch('N'));
    assert_eq!(file(&app).0..=file(&app).1, 5..=9);
    app.update(ch('G'));
    assert_eq!(
        file(&app).0..=file(&app).1,
        80..=99,
        "last line at the bottom of a 20-row viewport"
    );
    app.update(ch('g'));
    assert_eq!(file(&app), (0, 0, 0));
    app.update(ctrl('d'));
    assert_eq!(file(&app), (10, 10, 0), "half a page: view and cursor");
    app.update(ctrl('u'));
    app.update(key(KeyCode::PageDown));
    assert_eq!(file(&app), (20, 20, 0));
    app.update(key(KeyCode::PageUp));
    app.update(ch(' '));
    assert_eq!(file(&app), (20, 20, 0), "space pages down");
    app.update(key(KeyCode::PageUp));
    app.update(ch('l'));
    assert_eq!(file(&app).2, H_SCROLL_STEP);
    app.update(ch('h'));
    assert_eq!(
        app.update(ch('e')),
        [Effect::Edit {
            path: "src/a.rs".to_owned(),
            line: 1,
            root: None,
        }]
    );
    for _ in 0..29 {
        app.update(ch('j'));
    }
    assert_eq!(file(&app), (10, 29, 0), "the view follows the cursor down");
    assert_eq!(
        app.update(ch('e')),
        [Effect::Edit {
            path: "src/a.rs".to_owned(),
            line: 30,
            root: None,
        }],
        "edits at the cursor's line"
    );
    // v selects from the cursor; esc clears it before it leaves.
    app.update(ch('v'));
    app.update(ch('j'));
    let Some(View::File(f)) = app.views.last() else {
        panic!("file view")
    };
    assert_eq!(
        f.selection,
        Some(Selection {
            anchor: 29,
            end: 30,
            open: true
        })
    );
    app.update(key(KeyCode::Esc));
    assert!(matches!(app.views.last(), Some(View::File(f)) if f.selection.is_none()));
    app.update(ch('q'));
    assert!(app.views.is_empty());
}

#[test]
fn unreadable_files_show_a_notice() {
    let mut app = loaded();
    app.update(Msg::File {
        path: "x.bin".to_owned(),
        content: Err("binary".to_owned()),
        line: 0,
        marks: BTreeSet::new(),
        root: None,
    });
    let Some(View::File(f)) = app.views.last() else {
        panic!("file view")
    };
    assert_eq!(f.notice.as_deref(), Some("binary"));
    assert_eq!(f.target, 1);
}

#[test]
fn a_file_shown_as_a_notice_edits_at_the_line_it_was_opened_at() {
    let mut app = loaded();
    app.update(Msg::File {
        path: "big.rs".to_owned(),
        content: Err("too large".to_owned()),
        line: 42,
        marks: BTreeSet::new(),
        root: None,
    });
    assert_eq!(
        app.update(ch('e')),
        [Effect::Edit {
            path: "big.rs".to_owned(),
            line: 42,
            root: None,
        }]
    );
}

#[test]
fn page_keys_in_the_file_list_move_the_list() {
    let mut app = loaded();
    open_detail(&mut app);
    app.update(key(KeyCode::PageDown));
    let Some(View::Detail(d)) = app.views.last() else {
        panic!("detail")
    };
    assert_eq!((d.pos.selected, d.scroll), (1, 0));
}

#[test]
fn tick_advances_time() {
    let mut app = loaded();
    app.update(Msg::Tick(42));
    assert_eq!((app.tick, app.now), (1, 42));
}

#[test]
fn tab_cycle_and_ctrl_navigation() {
    let mut app = loaded();
    app.update(key(KeyCode::Tab));
    assert_eq!(app.tab, Tab::Hotspots);
    app.update(key(KeyCode::BackTab));
    assert_eq!(app.tab, Tab::Feed);
    app.update(key(KeyCode::Tab));
    app.update(key(KeyCode::Tab));
    assert_eq!(app.tab, Tab::Search);
    app.update(key(KeyCode::Esc));
    app.update(ch('4'));
    app.update(key(KeyCode::BackTab));
    assert_eq!(
        app.tab,
        Tab::Search,
        "BackTab toggles search mode inside search"
    );
    app.update(key(KeyCode::Esc));
    app.update(ch('2'));
    app.update(ctrl('n'));
    assert_eq!(app.feed.pos.selected, 1);
    app.update(ctrl('k'));
    assert_eq!(app.feed.pos.selected, 0);
    assert!(app.update(ch('z')).is_empty(), "unbound keys are ignored");
    app.update(ch('3'));
    assert_eq!(app.update(ch('z')), []);
    app.update(ch('4'));
    assert_eq!(app.update(ctrl('x')), []);
}

#[test]
fn empty_lists_ignore_actions() {
    let (mut app, _) = on_feed(App::new(info(), 1, 1000, 0, false));
    app.update(Msg::Commits(Ok(Vec::new())));
    app.update(Msg::Worktree(Ok(None)));
    assert_eq!(app.update(key(KeyCode::Enter)), []);
    app.update(ch('n'));
    app.update(ch('3'));
    assert_eq!(app.update(key(KeyCode::Enter)), []);
    assert_eq!(app.update(ch('o')), []);
    assert_eq!(app.update(ch('e')), []);
    app.update(ch('4'));
    app.update(Msg::Files(Vec::new()));
    assert_eq!(app.update(key(KeyCode::Enter)), []);
    assert_eq!(app.update(ctrl('e')), []);
}

#[test]
fn detail_view_edge_keys() {
    let mut app = loaded();
    open_detail(&mut app);
    app.update(key(KeyCode::Tab));
    app.update(key(KeyCode::Tab));
    let focus = |app: &App| match app.views.last() {
        Some(View::Detail(d)) => d.focus,
        _ => panic!("detail"),
    };
    assert_eq!(focus(&app), Focus::Files);
    assert_eq!(app.update(ch('z')), []);
    app.update(ch('l'));
    assert_eq!(app.update(ch('z')), []);
    // Scrolling within the diff, then `N` returns to the hunk above.
    app.update(ch('J'));
    app.update(ch('J'));
    app.update(ch('N'));
    let Some(View::Detail(d)) = app.views.last() else {
        panic!("detail")
    };
    assert_eq!(d.scroll, 0);
}

#[test]
fn file_view_ignores_unbound_keys() {
    let mut app = loaded();
    app.update(Msg::File {
        path: "a.txt".to_owned(),
        content: Ok("x\n".to_owned()),
        line: 1,
        marks: BTreeSet::new(),
        root: None,
    });
    assert_eq!(app.update(ch('z')), []);
    app.views.push(View::File(Box::new(FileView {
        path: String::new(),
        language: String::new(),
        lines: Vec::new(),
        text: Vec::new(),
        target: 1,
        marks: BTreeSet::new(),
        scroll: 0,
        cursor: 0,
        selection: None,
        hscroll: 0,
        height: 0,
        notice: None,
        root: None,
    })));
    assert_eq!(app.views.len(), 2);
    // An empty file has no lines for the cursor.
    assert_eq!(app.update(ch('j')), []);
    assert_eq!(app.update(ch('v')), []);
    assert!(matches!(app.views.last(), Some(View::File(f)) if f.selection.is_none()));
}

#[test]
fn deleting_a_word_after_a_wide_space_keeps_the_text_whole() {
    let (mut app, _) = on_feed(App::new(info(), 1, 100, 1_000, false));
    app.update(ch('4'));
    for c in "a\u{a0}b".chars() {
        app.update(ch(c));
    }
    app.update(ctrl('w'));
    assert_eq!(app.search.query, "a\u{a0}");
    app.update(ctrl('w'));
    assert_eq!(app.search.query, "");
    for c in "src/ma".chars() {
        app.update(ch(c));
    }
    app.update(ctrl('w'));
    assert_eq!(app.search.query, "src/", "a slash ends a word too");
}

/// `n` numbered lines, `line 1` to `line n`.
fn numbered(n: usize) -> String {
    (1..=n).fold(String::new(), |mut acc, i| {
        use std::fmt::Write;
        let _ = writeln!(acc, "line {i}");
        acc
    })
}

/// The file viewer on top.
fn file_view(app: &App) -> &FileView {
    app.views
        .last()
        .and_then(View::as_file)
        .unwrap_or_else(|| panic!("not in file view"))
}

#[test]
fn an_open_file_reloads_when_it_changes_on_disk() {
    let mut app = loaded();
    assert_eq!(
        app.update(Msg::Changed(BTreeSet::from([Change::Workdir])))
            .iter()
            .filter(|e| matches!(e, Effect::ReloadFile { .. }))
            .count(),
        0,
        "nothing open, nothing to read"
    );
    app.update(Msg::File {
        path: "src/a.rs".to_owned(),
        content: Ok(numbered(50)),
        line: 40,
        marks: BTreeSet::new(),
        root: None,
    });
    if let Some(View::File(f)) = app.views.last_mut() {
        f.height = 10;
    }
    app.update(ch('v'));
    assert!(file_view(&app).selection.is_some());

    let effects = app.update(Msg::Changed(BTreeSet::from([Change::Workdir])));
    let reload = Effect::ReloadFile {
        path: "src/a.rs".to_owned(),
        root: None,
    };
    assert!(effects.contains(&reload), "{effects:?}");

    // The same text changes nothing, not even the selection.
    app.update(Msg::FileReloaded {
        path: "src/a.rs".to_owned(),
        root: None,
        content: Ok(numbered(50)),
    });
    assert!(file_view(&app).selection.is_some());

    // Other files, and the same path in another checkout, are left alone.
    for (path, root) in [("src/b.rs", None), ("src/a.rs", Some(PathBuf::from("/wt")))] {
        app.update(Msg::FileReloaded {
            path: path.to_owned(),
            root,
            content: Ok(numbered(3)),
        });
        assert_eq!(file_view(&app).text.len(), 50);
    }

    // New text: shown, the cursor and scroll kept as far as the file
    // reaches, the selection dropped.
    let (cursor, scroll) = (file_view(&app).cursor, file_view(&app).scroll);
    app.update(Msg::FileReloaded {
        path: "src/a.rs".to_owned(),
        root: None,
        content: Ok(numbered(60)),
    });
    let f = file_view(&app);
    assert_eq!((f.text.len(), f.lines.len()), (60, 60));
    assert_eq!((f.cursor, f.scroll), (cursor, scroll));
    assert!(f.selection.is_none());

    app.update(Msg::FileReloaded {
        path: "src/a.rs".to_owned(),
        root: None,
        content: Ok(numbered(5)),
    });
    let f = file_view(&app);
    assert_eq!((f.cursor, f.scroll), (4, 0), "clamped to the shorter file");

    // A file that can no longer be read says why.
    app.update(Msg::FileReloaded {
        path: "src/a.rs".to_owned(),
        root: None,
        content: Err("gone".to_owned()),
    });
    let f = file_view(&app);
    assert_eq!(f.notice.as_deref(), Some("gone"));
    assert!(f.lines.is_empty() && f.text.is_empty());
    assert_eq!((f.cursor, f.scroll), (0, 0));
}

#[test]
fn a_file_opened_from_a_diff_marks_what_the_diff_adds_now() {
    let mut app = loaded();
    let wt = entry(crate::git::feed::WORKTREE_ID, 9_999, &["src/a.rs"]);
    app.update(Msg::Worktree(Ok(Some(wt.clone()))));
    app.update(Msg::Diff {
        entry: Box::new(wt.clone()),
        result: Ok(vec![file_diff("src/a.rs")]),
        refresh: false,
        file: None,
    });
    let open = app.update(key(KeyCode::Enter));
    let [
        Effect::OpenFile {
            path, marks, root, ..
        },
    ] = &open[..]
    else {
        panic!("{open:?}")
    };
    assert_eq!(*marks, BTreeSet::from([2, 20]));
    app.update(Msg::File {
        path: path.clone(),
        content: Ok(numbered(30)),
        line: 2,
        marks: marks.clone(),
        root: root.clone(),
    });

    // The diff reloads under the file: its marks follow.
    let mut grown = file_diff("src/a.rs");
    grown.hunks[1].lines[0].new_no = Some(25);
    app.update(Msg::Diff {
        entry: Box::new(wt.clone()),
        result: Ok(vec![grown]),
        refresh: true,
        file: None,
    });
    assert_eq!(file_view(&app).marks, BTreeSet::from([2, 25]));

    // Once the diff no longer has the file, nothing is marked.
    app.update(Msg::Diff {
        entry: Box::new(wt),
        result: Ok(vec![file_diff("src/other.rs")]),
        refresh: true,
        file: None,
    });
    assert!(file_view(&app).marks.is_empty());
}

#[test]
fn a_file_not_opened_from_a_diff_keeps_its_marks() {
    let mut app = loaded();
    app.update(Msg::File {
        path: "src/a.rs".to_owned(),
        content: Ok(numbered(5)),
        line: 1,
        marks: BTreeSet::from([3]),
        root: None,
    });
    app.update(Msg::FileReloaded {
        path: "src/a.rs".to_owned(),
        root: None,
        content: Ok(numbered(6)),
    });
    assert_eq!(file_view(&app).marks, BTreeSet::from([3]));

    // Nor one read from another checkout than the diff below it.
    open_detail(&mut app);
    app.update(Msg::File {
        path: "src/a.rs".to_owned(),
        content: Ok(numbered(5)),
        line: 1,
        marks: BTreeSet::from([4]),
        root: Some(PathBuf::from("/wt")),
    });
    app.update(Msg::FileReloaded {
        path: "src/a.rs".to_owned(),
        root: Some(PathBuf::from("/wt")),
        content: Ok(numbered(6)),
    });
    assert_eq!(file_view(&app).marks, BTreeSet::from([4]));
}

#[test]
fn a_diff_reloaded_before_its_file_arrives_still_marks_the_file() {
    let mut app = loaded();
    let wt = entry(crate::git::feed::WORKTREE_ID, 9_999, &["src/a.rs"]);
    app.update(Msg::Worktree(Ok(Some(wt.clone()))));
    app.update(Msg::Diff {
        entry: Box::new(wt.clone()),
        result: Ok(vec![file_diff("src/a.rs")]),
        refresh: false,
        file: None,
    });
    let open = app.update(key(KeyCode::Enter));
    let [Effect::OpenFile { path, marks, .. }] = &open[..] else {
        panic!("{open:?}")
    };
    let mut grown = file_diff("src/a.rs");
    grown.hunks[1].lines[0].new_no = Some(25);
    app.update(Msg::Diff {
        entry: Box::new(wt),
        result: Ok(vec![grown]),
        refresh: true,
        file: None,
    });
    app.update(Msg::File {
        path: path.clone(),
        content: Ok(numbered(30)),
        line: 2,
        marks: marks.clone(),
        root: None,
    });
    assert_eq!(file_view(&app).marks, BTreeSet::from([2, 25]));
}

#[test]
fn a_step_stops_at_either_end_of_a_list() {
    assert_eq!(step(1, 1, 3), 2);
    assert_eq!(step(2, 5, 3), 2);
    assert_eq!(step(1, -4, 3), 0);
    assert_eq!(step(7, 0, 3), 2, "the list got shorter");
    assert_eq!(step(7, 1, 0), 0, "an empty list");
}
