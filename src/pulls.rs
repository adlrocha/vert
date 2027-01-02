//! `vert prs` and `vert pr N --json`: open pull requests, and one pull
//! request's diff and explanation, without the terminal UI, for other
//! programs to show.
//!
//! The JSON carries [`VERSION`], raised when a field changes meaning or
//! goes away, so a reader can tell output it doesn't know.

use std::fmt::Write as _;
use std::io::Write;
use std::process::ExitCode;

use serde::Serialize;

use crate::app::{Effect, Msg, pull_entry};
#[cfg(unix)]
use crate::arch::cli::stop_on_signal;
use crate::config::{Config, Open};
use crate::explain::agent::Groups;
use crate::explain::{Explainer, Explanation};
use crate::git::{self, diff::FileDiff};
use crate::github::{ChecksRead, OpenPulls, PullDetail, PullRequest};
use crate::highlight::sanitize;
use crate::jobs::{self, describe};

/// Version of the JSON both commands print.
pub const VERSION: u32 = 1;

/// What `vert prs --json` prints.
#[derive(Debug, Serialize)]
struct PullList {
    version: u32,
    repository: String,
    /// How many are open: more than `pulls` has when `--max-prs` cut it.
    total: u64,
    pulls: Vec<PullRequest>,
}

/// What `vert pr N --json` prints.
#[derive(Debug, Serialize)]
struct PullOutput {
    version: u32,
    repository: String,
    pull: PullDetail,
    files: Vec<FileDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    explanation: Option<Explained>,
}

/// An explanation and who gave it.
#[derive(Debug, Serialize)]
struct Explained {
    agent: Option<String>,
    cached: bool,
    #[serde(flatten)]
    explanation: Explanation,
}

/// Runs the subcommand `config` names, if it is one of these: `None`
/// leaves the terminal UI to start.
#[must_use]
pub fn run(config: &Config) -> Option<ExitCode> {
    let printed = execute(config, &mut std::io::stdout())?;
    Some(match printed {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("vert: {}", sanitize(&e));
            ExitCode::FAILURE
        }
    })
}

/// Runs the subcommand `config` names, writing to `out`, or says why it
/// couldn't. `None` when `config` names none of these.
pub fn execute(config: &Config, out: &mut dyn Write) -> Option<Result<(), String>> {
    let text = match &config.open {
        Some(Open::Prs { json, .. }) => context(config, None).and_then(|ctx| list(&ctx, *json)),
        Some(Open::Pr {
            number,
            json: true,
            explain,
            fresh,
            ..
        }) => pull(config, *number, explain.then_some(*fresh)),
        _ => return None,
    };
    Some(text.and_then(|text| {
        out.write_all(text.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| format!("can't write the output: {e}"))
    }))
}

/// `vert pr N --json`; `explain` as in [`show`].
fn pull(config: &Config, number: u64, explain: Option<bool>) -> Result<String, String> {
    // First, so that a missing agent is said before anything is fetched.
    let explainer = explain
        .map(|_| config.explainer(std::env::var_os("PATH").as_deref()))
        .transpose()?;
    let ctx = context(config, explainer)?;
    #[cfg(unix)]
    let watching = explain.map(|_| stop_on_signal(&ctx.agents)).transpose()?;
    let shown = show(&ctx, number, explain);
    #[cfg(unix)]
    if let Some(watching) = watching {
        watching.close();
    }
    ctx.agents.stop_all();
    shown
}

/// What the jobs behind these commands need.
fn context(config: &Config, explainer: Option<Explainer>) -> Result<jobs::Context, String> {
    let labeler = config.labeler().map_err(|e| describe(&e))?;
    let repo = git::open(config.repo_path()).map_err(|e| describe(&e))?;
    let workdir = git::workdir(&repo).map_err(|e| describe(&e))?;
    Ok(config.jobs_context(workdir, labeler, (explainer, None), Groups::default()))
}

fn to_json(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value)
        .map(|json| json + "\n")
        .map_err(|e| e.to_string())
}

/// The open pull requests, as JSON or a line each.
fn list(ctx: &jobs::Context, json: bool) -> Result<String, String> {
    let (repository, OpenPulls { total, pulls }) =
        jobs::open_pulls(ctx, ChecksRead::Each).map_err(jobs::refusal)?;
    if json {
        return to_json(&PullList {
            version: VERSION,
            repository,
            total,
            pulls,
        });
    }
    Ok(pulls.iter().fold(String::new(), |mut text, p| {
        // Writing to a String can't fail.
        let _ = writeln!(
            text,
            "#{}  {}  +{} −{}  {}",
            p.number,
            sanitize(&p.head),
            p.added,
            p.removed,
            sanitize(&p.title)
        );
        text
    }))
}

/// Pull request `number` with its diff, and its explanation when `explain`
/// says so: `Some(true)` asks the agent again rather than reading its
/// saved answer.
fn show(ctx: &jobs::Context, number: u64, explain: Option<bool>) -> Result<String, String> {
    let change = jobs::pull_change(ctx, number)?;
    if explain.is_some() && change.files.is_empty() {
        return Err("nothing to explain: the change is empty".to_owned());
    }
    let explanation = explain
        .map(|fresh| explanation(ctx, &change, fresh))
        .transpose()?;
    to_json(&PullOutput {
        version: VERSION,
        repository: change.repository,
        pull: change.pull,
        files: change.files,
        explanation,
    })
}

fn explanation(
    ctx: &jobs::Context,
    change: &jobs::PullChange,
    fresh: bool,
) -> Result<Explained, String> {
    let mut entry = pull_entry(&change.pull.pull);
    entry.root.clone_from(&change.checkout);
    let asked = Effect::Explain {
        key: change.pull.pull.number,
        entry: Box::new(entry),
        files: change.files.clone(),
        fresh,
        model: None,
    };
    match jobs::run(asked, ctx) {
        Some(Msg::Explained { result, .. }) => result.map(|answer| Explained {
            agent: answer.agent,
            cached: answer.cached,
            explanation: answer.explanation,
        }),
        _ => Err("the agent gave no explanation".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use serde_json::Value;

    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::github::{Token, testserver::serve};

    const DIFF: &str = "diff --git a/n.txt b/n.txt\nnew file mode 100644\nindex 0000000..92d5444\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1 @@\n+fresh\n";

    fn fields(sha: &str) -> String {
        format!(
            r#""number":3,"title":"Add n","url":"https://github.com/o/r/pull/3","isDraft":false,
            "headRefName":"agent/n","headRefOid":"{sha}","baseRefName":"main",
            "isCrossRepository":false,"updatedAt":"2026-10-13T10:00:00Z","additions":1,
            "deletions":0,"reviewDecision":null,"author":{{"__typename":"User","login":"claude"}},
            "mergeable":"MERGEABLE","commits":{{"nodes":[{{"commit":{{"statusCheckRollup":{{
            "state":"SUCCESS","contexts":{{"totalCount":0,"nodes":[]}}}}}}}}]}}"#
        )
    }

    fn pull(sha: &str) -> (u16, Vec<(&'static str, &'static str)>, String) {
        let fields = fields(sha);
        let body = format!(
            r#"{{"data":{{"repository":{{"pullRequest":{{{fields},"body":"Why","state":"OPEN"}}}}}}}}"#
        );
        (200, vec![], body)
    }

    fn diff() -> (u16, Vec<(&'static str, &'static str)>, String) {
        (200, vec![], DIFF.to_owned())
    }

    fn repo() -> TestRepo {
        let t = TestRepo::new();
        t.write("a.txt", "a\n");
        t.commit("first");
        t.repo
            .remote("origin", "https://127.0.0.1/o/r.git")
            .expect("origin");
        t
    }

    /// The jobs' context for `t`, with GitHub at `url` and `explain` as the
    /// agent's command.
    fn online(t: &TestRepo, url: &str, explain: &str) -> jobs::Context {
        let path = t.path().to_str().expect("path");
        let config = Config::parse_from([
            "vert",
            "--github-api",
            url,
            "--explain-cmd",
            explain,
            "prs",
            path,
        ]);
        let explainer = config.explainer(None).expect("the command");
        let mut ctx = context(&config, Some(explainer)).expect("context");
        ctx.token = std::sync::Arc::new(std::sync::Mutex::new(Some(Token::new("tok"))));
        // Never the user's own cache.
        if let Some(ex) = ctx.explain.as_mut() {
            ex.cache = None;
        }
        ctx
    }

    fn json(text: &str) -> Value {
        serde_json::from_str(text).expect("json")
    }

    #[test]
    fn lists_pull_requests() {
        let t = repo();
        let body = format!(
            r#"{{"data":{{"repository":{{"pullRequests":{{"totalCount":9,"nodes":[{{{}}}]}}}}}}}}"#,
            fields("abc")
        );
        let (url, _requests) = serve(vec![(200, vec![], body.clone()), (200, vec![], body)]);
        let ctx = online(&t, &url, "true");
        let out = json(&list(&ctx, true).expect("list"));
        assert_eq!(out["version"], 1);
        assert_eq!(out["repository"], "o/r");
        assert_eq!(out["total"], 9, "says that the list is cut");
        let first = &out["pulls"][0];
        assert_eq!(first["number"], 3);
        assert_eq!(first["head"], "agent/n");
        assert_eq!(first["head_sha"], "abc");
        assert_eq!(first["base"], "main");
        assert_eq!(first["checks"], "passing");
        assert_eq!(first["review"], Value::Null);
        assert_eq!(first["open_checks"], Value::Array(Vec::new()));
        assert_eq!(first["conflicts"], false);
        assert_eq!(first["bot"], false);
        assert_eq!(
            list(&ctx, false).expect("list"),
            "#3  agent/n  +1 −0  Add n\n"
        );
    }

    #[test]
    fn prints_a_pull_request_with_its_diff() {
        let t = repo();
        let (url, _requests) = serve(vec![pull("abc"), diff(), pull("abc")]);
        let out = json(&show(&online(&t, &url, "true"), 3, None).expect("show"));
        assert_eq!(out["pull"]["body"], "Why");
        assert_eq!(out["pull"]["state"], "open");
        assert_eq!(out["pull"]["title"], "Add n", "the list's fields are flat");
        let file = &out["files"][0];
        assert_eq!(file["path"], "n.txt");
        assert_eq!(file["status"], "added");
        let line = &file["hunks"][0]["lines"][0];
        assert_eq!(line["kind"], "added");
        assert_eq!(line["new_no"], 1);
        assert_eq!(line["old_no"], Value::Null);
        assert_eq!(line["content"], "fresh");
        assert!(out.get("explanation").is_none());
    }

    #[test]
    fn a_push_while_reading_is_read_again() {
        let t = repo();
        let (url, _requests) = serve(vec![pull("old"), diff(), pull("new"), diff(), pull("new")]);
        let out = json(&show(&online(&t, &url, "true"), 3, None).expect("show"));
        assert_eq!(out["pull"]["head_sha"], "new");
    }

    #[cfg(unix)]
    #[test]
    fn explains_where_the_pull_request_is_checked_out() {
        let t = repo();
        t.write("b.txt", "b\n");
        let head = t.commit("second");
        let other = tempfile::tempdir().expect("dir");
        let linked = other.path().join("linked");
        t.repo.worktree("linked", &linked, None).expect("worktree");
        // The main checkout moves on, so only the linked one has the head.
        t.write("c.txt", "c\n");
        t.commit("third");
        let sha = head.to_string();
        let (url, _requests) = serve(vec![pull(&sha), diff(), pull(&sha)]);
        let agent = r#"cat >/dev/null; printf '{"intent":"in %s","steps":[{"title":"n","detail":"adds n","refs":[{"file":"n.txt","hunk":1}]}]}' "$(basename "$PWD")""#;
        let out = json(&show(&online(&t, &url, agent), 3, Some(false)).expect("show"));
        let explained = &out["explanation"];
        assert_eq!(explained["intent"], "in linked");
        assert_eq!(explained["cached"], false);
        assert_eq!(explained["steps"][0]["refs"][0]["path"], "n.txt");
        assert!(explained.get("guard").is_none());
    }

    #[test]
    fn an_empty_change_is_not_explained() {
        let t = repo();
        let empty = || (200, vec![], String::new());
        let (url, _requests) = serve(vec![pull("abc"), empty(), pull("abc")]);
        let refused = show(&online(&t, &url, "false"), 3, Some(false)).expect_err("refused");
        assert_eq!(refused, "nothing to explain: the change is empty");
    }

    #[test]
    fn says_why_it_cannot_answer() {
        let t = repo();
        let path = t.path().to_str().expect("path");
        let refused = |args: &[&str]| {
            let config = Config::parse_from(args);
            execute(&config, &mut Vec::new())
                .expect("one of these commands")
                .expect_err("refused")
        };
        let off = refused(&["vert", "--no-network", "prs", path]);
        assert!(off.contains("--no-network"), "{off}");
        let off = refused(&[
            "vert",
            "--no-network",
            "pr",
            "3",
            path,
            "--json",
            "--explain",
        ]);
        assert!(off.contains("--no-network"), "{off}");
        let nowhere = tempfile::tempdir().expect("dir");
        let dir = nowhere.path().to_str().expect("path");
        refused(&["vert", "prs", dir, "--json"]);
    }

    #[test]
    fn only_json_keeps_the_terminal_ui_closed() {
        let opens = |args: &[&str]| execute(&Config::parse_from(args), &mut Vec::new()).is_none();
        assert!(opens(&["vert", "pr", "3"]));
        assert!(opens(&["vert"]));
        assert!(Config::try_parse_from(["vert", "pr", "3", "--explain"]).is_err());
        assert!(Config::try_parse_from(["vert", "pr", "3", "--json", "--fresh"]).is_err());
    }
}
