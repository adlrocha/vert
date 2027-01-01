//! Background jobs: the I/O behind each [`Effect`], turned into a [`Msg`].
//!
//! Each job is a plain blocking function so it can run on a worker thread in
//! the binary and be tested directly here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::app::{Effect, Msg, UpdateStatus};
use crate::arch::check::{Checker, Walk};
use crate::explain::Explainer;
use crate::fix::Fixer;
use crate::git::Target;
use crate::git::feed::Entry;
use crate::github::{self, Client, Endpoint, GhError, PullsError, Slug};
use crate::labels::Labeler;
use crate::{age, editor, git, search};

/// The GitHub CLI, asked for a token when none is in the environment.
pub const GH_PROGRAM: &str = "gh";

/// vert's own repository and branch, which the update check reads.
const VERT_REPO: &str = "adlrocha/vert";
const VERT_BRANCH: &str = "main";
/// How often the update check actually talks to GitHub.
const UPDATE_EVERY_SECS: i64 = 24 * 60 * 60;

/// How to reach GitHub.
#[derive(Debug, Clone)]
pub struct GitHub {
    /// API location.
    pub endpoint: Endpoint,
    /// Request timeout.
    pub timeout: Duration,
    /// Maximum pull requests to list.
    pub max_prs: u16,
}

/// How to check whether a newer vert exists.
#[derive(Debug, Clone)]
pub struct Update {
    /// The GitHub API to ask about vert's own repository.
    pub endpoint: Endpoint,
    /// Request timeout.
    pub timeout: Duration,
    /// File remembering the last answer, so GitHub is asked at most daily.
    pub cache: PathBuf,
}

/// Where a GitHub token comes from.
#[derive(Debug, Clone)]
pub struct TokenSource {
    /// Reads an environment variable.
    pub env: fn(&str) -> Option<String>,
    /// The `gh` executable to fall back to.
    pub gh: String,
}

impl Default for TokenSource {
    fn default() -> Self {
        Self {
            env: |k| std::env::var(k).ok(),
            gh: GH_PROGRAM.to_owned(),
        }
    }
}

/// Everything a job needs, cheap to clone onto a worker thread.
#[derive(Debug, Clone)]
pub struct Context {
    /// Repository working directory.
    pub workdir: PathBuf,
    /// Change labelling thresholds.
    pub labeler: Labeler,
    /// Maximum commits to load.
    pub commit_limit: usize,
    /// Maximum content-search matches.
    pub search_limit: usize,
    /// Largest file the viewer opens, in bytes.
    pub max_file_bytes: u64,
    /// Generation of the newest content search; older searches cancel.
    pub search_generation: Arc<AtomicU64>,
    /// Commits already diffed, shared across reloads.
    pub commit_cache: Arc<Mutex<git::feed::CommitCache>>,
    /// Branch to compare branches against; detected when `None`.
    pub base: Option<String>,
    /// Maximum branches without a worktree to load.
    pub branch_limit: usize,
    /// Branch ranges already diffed, shared across reloads.
    pub branch_cache: Arc<Mutex<git::branches::RangeCache>>,
    /// Files that never count as a collision.
    pub overlap_ignore: Vec<String>,
    /// Maximum merge checks in one pass.
    pub max_overlap_checks: usize,
    /// Merge checks already run, shared across reloads.
    pub overlap_cache: Arc<Mutex<git::overlap::MergeCache>>,
    /// GitHub access, or `None` when network access is off.
    pub github: Option<GitHub>,
    /// How to check for a newer vert, or `None` when that is off.
    pub update: Option<Update>,
    /// Where tokens come from.
    pub tokens: TokenSource,
    /// The last token that worked, so `gh` is not asked on every refresh.
    pub token: Arc<Mutex<Option<github::Token>>>,
    /// How to explain changes, or `None` when that is unavailable.
    pub explain: Option<Explainer>,
    /// How to fix changes, or `None` when that is unavailable.
    pub fix: Option<Fixer>,
    /// The coding agents running now, stopped when vert exits.
    pub agents: crate::explain::agent::Groups,
    /// How to look at the repository's architecture.
    pub arch: crate::arch::Settings,
}

impl Context {
    /// The GitHub client and repository for `origin`.
    fn github(&self) -> Result<(Client, Slug, &GitHub), PullsError> {
        let gh = self.github.as_ref().ok_or_else(|| {
            PullsError::Unsupported("network access is off (--no-network)".to_owned())
        })?;
        let host = gh.endpoint.web_host();
        let repo = git::open(&self.workdir).map_err(|e| PullsError::Failed(describe(&e)))?;
        let remote = repo.find_remote(github::ORIGIN).map_err(|_| {
            PullsError::Unsupported("this repository has no origin remote".to_owned())
        })?;
        let slug = remote
            .url()
            .ok()
            .and_then(|url| github::parse_remote(url, &host))
            .ok_or_else(|| PullsError::Unsupported(format!("origin is not on {host}")))?;
        let mut cached = self.token.lock().unwrap_or_else(PoisonError::into_inner);
        let token = if let Some(token) = cached.clone() {
            token
        } else {
            let token =
                github::resolve_token(self.tokens.env, || github::gh_token(&self.tokens.gh, &host))
                    .ok_or(PullsError::NoToken)?;
            *cached = Some(token.clone());
            token
        };
        Ok((
            Client::new(gh.endpoint.clone(), token, gh.timeout),
            slug,
            gh,
        ))
    }

    /// Forgets a token GitHub rejected, so the next request looks again.
    fn rejected(&self, e: &GhError) {
        if *e == GhError::Unauthorized {
            *self.token.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    /// The directory `root` refers to: a linked worktree, or vert's own.
    fn dir<'a>(&'a self, root: Option<&'a Path>) -> &'a Path {
        root.unwrap_or(&self.workdir)
    }

    /// Reads `path` in `root` for the file viewer, or says why it can't be
    /// shown.
    fn read_file(&self, root: Option<&Path>, path: &str) -> Result<String, String> {
        editor::read_text(&self.dir(root).join(path), self.max_file_bytes)
    }
}

/// Formats an error with its chain of causes.
#[must_use]
pub fn describe(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        out.push_str(": ");
        out.push_str(&s.to_string());
        source = s.source();
    }
    out
}

/// Whether `effect` is background I/O handled by [`run`] (as opposed to
/// quitting or launching the editor, which need the terminal, or changing
/// the agent, which changes what the runtime hands its workers).
#[must_use]
pub const fn is_background(effect: &Effect) -> bool {
    !matches!(
        effect,
        Effect::Quit | Effect::Edit { .. } | Effect::SetAgent(_)
    )
}

/// Records a new content search as the latest; call before spawning [`run`].
pub fn begin(effect: &Effect, ctx: &Context) {
    if let Effect::SearchText { generation, .. } = effect {
        ctx.search_generation.store(*generation, Ordering::Release);
    }
}

/// Lists the repository's worktrees and branches.
fn load_branches(ctx: &Context) -> Result<git::branches::Branches, String> {
    let mut cache = ctx
        .branch_cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    git::open(&ctx.workdir)
        .and_then(|repo| {
            git::branches::load(
                &repo,
                git::branches::Options {
                    base: ctx.base.as_deref(),
                    limit: ctx.branch_limit,
                    labeler: &ctx.labeler,
                    now: age::now(),
                },
                &mut cache,
            )
        })
        .map_err(|e| describe(&e))
}

/// Loads the diff of `entry`, keeping what the request asked for with it.
fn diff_message(mut entry: Box<Entry>, refresh: bool, file: Option<String>, ctx: &Context) -> Msg {
    let result = load_diff(&mut entry, ctx);
    Msg::Diff {
        entry,
        result,
        refresh,
        file,
    }
}

/// Loads `entry`'s diff for the explanation reload `reload`.
fn reload_message(reload: u64, mut entry: Box<Entry>, ctx: &Context) -> Msg {
    let result = load_diff(&mut entry, ctx);
    Msg::Reloaded {
        reload,
        entry,
        result,
    }
}

/// Finds where the lines of work in `list` collide.
fn find_overlaps(
    list: &git::branches::Branches,
    ctx: &Context,
) -> Result<git::overlap::Overlaps, String> {
    let mut cache = ctx
        .overlap_cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let opts = git::overlap::Options {
        ignore: &ctx.overlap_ignore,
        max_checks: ctx.max_overlap_checks,
    };
    git::open(&ctx.workdir)
        .and_then(|repo| git::overlap::find(&repo, list, opts, &mut cache))
        .map_err(|e| describe(&e))
}

/// Performs a background effect, returning the message with its outcome.
///
/// Returns `None` for effects that are not background work (see
/// [`is_background`]), or when the update check has nothing to say.
#[must_use]
pub fn run(effect: Effect, ctx: &Context) -> Option<Msg> {
    let open = || git::open(&ctx.workdir);
    Some(match effect {
        Effect::Quit | Effect::Edit { .. } | Effect::SetAgent(_) => return None,
        // The update check may have nothing to say; every other effect answers.
        Effect::CheckUpdate => return check_update(ctx),
        Effect::LoadCommits => Msg::Commits(load_commits(ctx)),
        Effect::LoadWorktree => Msg::Worktree(
            open()
                .and_then(|repo| git::feed::load_worktree(&repo, &ctx.labeler, age::now()))
                .map_err(|e| describe(&e)),
        ),
        Effect::LoadFiles => Msg::Files(search::list_files(&ctx.workdir)),
        Effect::SearchText { query, generation } => {
            let latest = Arc::clone(&ctx.search_generation);
            let cancelled = move || latest.load(Ordering::Acquire) != generation;
            let result = search::search_text(&ctx.workdir, &query, ctx.search_limit, &cancelled)
                .map_err(|e| describe(&e));
            Msg::Text { generation, result }
        }
        Effect::LoadDiff {
            entry,
            refresh,
            file,
        } => diff_message(entry, refresh, file, ctx),
        Effect::ReloadDiff { reload, entry } => reload_message(reload, entry, ctx),
        Effect::LoadBranches => Msg::Branches(load_branches(ctx)),
        Effect::LoadOverlaps(list) => Msg::Overlaps(find_overlaps(&list, ctx)),
        Effect::LoadPulls => Msg::Pulls(open_pulls(ctx)),
        Effect::Explain {
            key,
            entry,
            files,
            fresh,
            model,
        } => explain(ctx, key, (&entry, &files, model.as_deref()), fresh),
        Effect::Ask(asked) => ask(ctx, &asked),
        Effect::CheckChange {
            key,
            entry,
            files,
            model,
            generation,
        } => Msg::ChangeChecked {
            key,
            generation,
            guard: check_with(ctx, &entry, &files, &model).map(Box::new),
        },
        Effect::CheckEntries {
            entries,
            model,
            generation,
        } => Msg::EntriesChecked {
            generation,
            badges: badges(ctx, &entries, &model),
        },
        Effect::LoadArch => Msg::ArchLoaded(analyze(ctx).map(Box::new)),
        Effect::LoadModel => Msg::ModelLoaded(load_model(ctx)),
        Effect::BootstrapArch => Msg::ArchBootstrapped(bootstrap(ctx).map(Box::new)),
        Effect::ExportArch { model, replace } => {
            Msg::ArchExported(export_arch(ctx, &model, replace))
        }
        Effect::AskArch(asked) => Msg::ArchAnswered {
            result: ask_arch(ctx, &asked),
            asked,
        },
        Effect::Fix { id, root, request } => fix(ctx, id, root.as_deref(), &request),
        Effect::Remove { worktree, branch } => {
            let (removed, error) = remove(
                open(),
                worktree.as_ref(),
                branch.as_ref(),
                &ctx.labeler,
                age::now(),
            );
            Msg::Removed { removed, error }
        }
        Effect::OpenFile {
            path,
            line,
            marks,
            root,
        } => Msg::File {
            content: ctx.read_file(root.as_deref(), &path),
            path,
            line,
            marks,
            root,
        },
        Effect::ReloadFile { path, root } => Msg::FileReloaded {
            content: ctx.read_file(root.as_deref(), &path),
            path,
            root,
        },
    })
}

/// Performs a confirmed removal: the worktree first, then the branch. A
/// checkout that turned dirty, or a branch that gained commits, is refused —
/// what changed deserves a fresh confirmation. Returns what went, named for
/// the user, and the failure that stopped the rest, phrased to acknowledge
/// what had already gone.
fn remove(
    repo: Result<git2::Repository, git::GitError>,
    worktree: Option<&(String, PathBuf)>,
    branch: Option<&crate::app::BranchRemoval>,
    labeler: &Labeler,
    now: i64,
) -> (Vec<String>, Option<String>) {
    let mut removed = Vec::new();
    let outcome = repo.and_then(|repo| {
        if let Some((name, path)) = worktree {
            git::branches::remove_worktree(&repo, path, labeler, now)?;
            removed.push(format!("worktree {name}"));
        }
        if let Some(branch) = branch {
            git::branches::delete_branch(&repo, &branch.name, branch.tip)?;
            removed.push(format!("branch {}", branch.name));
        }
        Ok(())
    });
    let error = outcome.err().map(|e| {
        if removed.is_empty() {
            describe(&e)
        } else {
            format!("removed {}, but {}", removed.join(" and "), describe(&e))
        }
    });
    (removed, error)
}

/// The update check's answer, or `None` when there is nothing to say.
fn check_update(ctx: &Context) -> Option<Msg> {
    ctx.update
        .as_ref()
        .and_then(|update| update_status(update, age::now()))
        .map(Msg::Update)
}

/// Asks the configured agent to explain `entry`, in the checkout it belongs to.
fn explain(
    ctx: &Context,
    key: u64,
    (entry, files, model): (
        &Entry,
        &[git::diff::FileDiff],
        Option<&crate::arch::model::ArchModel>,
    ),
    fresh: bool,
) -> Msg {
    let result = ctx
        .explain
        .as_ref()
        .ok_or_else(|| "explanations are unavailable".to_owned())
        .and_then(|ex| {
            let grounding = ground(ctx, (entry, files, model), ex.max_diff_bytes);
            ex.explain(
                (entry, files, grounding.as_deref()),
                ctx.dir(entry.root.as_deref()),
                fresh,
                &ctx.agents,
            )
        });
    Msg::Explained { key, result }
}

/// The repository checked out at `dir`, and the root of that checkout.
fn checkout(dir: &Path) -> Result<(git2::Repository, PathBuf), String> {
    let repo = git::open(dir).map_err(|e| describe(&e))?;
    let root = git::workdir(&repo).map_err(|e| describe(&e))?;
    Ok((repo, root))
}

/// What vert can work out about `entry`'s change, whose diff is `files`,
/// without an agent: the part of the architecture model it touches and
/// its check against it, or the repository's agent notes when there is no
/// model. `model` is the one the app holds, so the agent and the pane go by
/// the same rules even while `.vert/arch.toml` doesn't parse; without it,
/// the model is read here. `None` when there is neither, or the checkout
/// can't be read.
fn ground(
    ctx: &Context,
    (entry, files, model): (
        &Entry,
        &[git::diff::FileDiff],
        Option<&crate::arch::model::ArchModel>,
    ),
    notes_budget: usize,
) -> Option<String> {
    use crate::arch::guard;
    let (_, root) = checkout(ctx.dir(entry.root.as_deref())).ok()?;
    // vert's own model, as the badges and guardrails use: a linked worktree
    // may have another one checked out.
    let read = match model {
        Some(_) => None,
        None => load_model(ctx).ok().flatten(),
    };
    let Some(model) = model.or(read.as_ref().map(|(m, _)| m.as_ref())) else {
        return guard::notes_context(&root, notes_budget);
    };
    let found = check_with(ctx, entry, files, model);
    Some(guard::context(model, files, found.as_ref()))
}

/// Checks `entry`'s change with `checker`, reading its sides from `repo`,
/// checked out at `root`, which `walk` listed.
fn check_change(
    (repo, root, walk): (&git2::Repository, &Path, &Walk),
    entry: &Entry,
    files: &[git::diff::FileDiff],
    checker: &Checker<'_>,
) -> Option<crate::arch::guard::Guard> {
    let versions = git::versions::Versions::of(repo, entry.target, Some(root)).ok()?;
    Some(crate::arch::guard::check(
        checker,
        (root, walk),
        files,
        &versions,
    ))
}

/// Reads the feed's commits, reusing what the last load worked out.
fn load_commits(ctx: &Context) -> Result<Vec<Entry>, String> {
    // Loads are serialised by the app, so this lock is uncontended.
    let mut cache = ctx
        .commit_cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    git::open(&ctx.workdir)
        .and_then(|repo| {
            git::feed::load_commits_cached(&repo, ctx.commit_limit, &ctx.labeler, &mut cache)
        })
        .map_err(|e| describe(&e))
}

/// The check of `entry`'s change, whose diff is `files`, against `model`;
/// `None` when its checkout can't be read. A pull request isn't checked,
/// even with its branch checked out: the diff is GitHub's, and the files
/// here may be at another commit or edited since.
fn check_with(
    ctx: &Context,
    entry: &Entry,
    files: &[git::diff::FileDiff],
    model: &crate::arch::model::ArchModel,
) -> Option<crate::arch::guard::Guard> {
    if matches!(entry.target, Target::PullRequest(_)) {
        return None;
    }
    let (repo, root) = checkout(ctx.dir(entry.root.as_deref())).ok()?;
    let checker = Checker::new(model).ok()?;
    let walk = checker.walk(&root);
    check_change((&repo, &root, &walk), entry, files, &checker)
}

/// Badges for `entries`: each change's diff checked against `model`.
/// Pull requests, and changes whose diff can't be read, get none. Each
/// checkout is listed once, however many of its changes are checked.
fn badges(
    ctx: &Context,
    entries: &[Entry],
    model: &crate::arch::model::ArchModel,
) -> Vec<crate::app::EntryBadge> {
    let checker = Checker::new(model).ok();
    let mut walks: HashMap<PathBuf, Walk> = HashMap::new();
    let mut badge = |e: &Entry| {
        let checker = checker.as_ref()?;
        let (repo, root) = checkout(ctx.dir(e.root.as_deref())).ok()?;
        let files = git::diff::load(&repo, e.target).ok()?;
        let walk = walks
            .entry(root.clone())
            .or_insert_with(|| checker.walk(&root));
        Some(check_change((&repo, &root, walk), e, &files, checker)?.badge())
    };
    entries
        .iter()
        .filter(|e| !matches!(e.target, Target::PullRequest(_)))
        .map(|e| crate::app::EntryBadge {
            id: e.id.clone(),
            target: e.target,
            badge: badge(e),
        })
        .collect()
}

/// Writes `model` to `.vert/arch.toml` and returns that path. A file
/// already there is kept unless `replace`: the app may not have seen it.
fn export_arch(
    ctx: &Context,
    model: &crate::arch::model::ArchModel,
    replace: bool,
) -> Result<String, String> {
    let path = crate::arch::MODEL_PATH;
    let (_, root) = checkout(&ctx.workdir)?;
    if !replace && root.join(path).exists() {
        return Err(format!("{path} exists now; r on the Arch tab reads it"));
    }
    crate::arch::write(&root, model).map(|_| path.to_owned())
}

/// Reads the architecture model alone, without the repository.
fn load_model(
    ctx: &Context,
) -> Result<Option<(Box<crate::arch::model::ArchModel>, crate::arch::Source)>, String> {
    let (repo, root) = checkout(&ctx.workdir)?;
    crate::arch::load(&root, repo.commondir(), &ctx.arch)
        .map(|m| m.map(|(model, source)| (Box::new(model), source)))
        .map_err(|e| e.to_string())
}

/// Reads and checks the whole repository against its model.
fn analyze(ctx: &Context) -> Result<crate::arch::Analysis, String> {
    let (repo, root) = checkout(&ctx.workdir)?;
    crate::arch::analyze(&root, repo.commondir(), &ctx.arch)
}

/// Asks the agent once, read-only, to describe the architecture, keeps
/// its model in the cache, and reads the repository against it.
fn bootstrap(ctx: &Context) -> Result<crate::arch::Analysis, String> {
    use crate::arch::{bootstrap, cache};
    let explainer = ctx
        .explain
        .as_ref()
        .ok_or_else(|| "no agent is set up to describe the architecture".to_owned())?;
    // Checked first: without a cache the agent's work would be lost.
    let store = ctx
        .arch
        .cache
        .as_ref()
        .ok_or_else(|| "vert has no cache directory to keep the model in".to_owned())?;
    let (repo, root) = checkout(&ctx.workdir)?;
    let model = bootstrap::Survey::of(&root, &ctx.arch)?.refine(explainer, &ctx.agents)?;
    store
        .put(&cache::fingerprint(repo.commondir()), &model.to_toml())
        .map_err(|e| format!("can't keep the model: {e}"))?;
    crate::arch::analyze(&root, repo.commondir(), &ctx.arch)
}

/// Asks the agent a question about the architecture, in vert's checkout.
fn ask_arch(ctx: &Context, asked: &crate::app::ArchQuestion) -> Result<String, String> {
    let explainer = ctx
        .explain
        .as_ref()
        .ok_or_else(|| "no agent is set up to answer".to_owned())?;
    crate::arch::ask::ask(
        explainer,
        &ctx.workdir,
        (&asked.model, &asked.report),
        &asked.question,
        &ctx.agents,
    )
}

/// Asks the configured agent a follow-up question about a change it
/// explained, where the change's files are.
fn ask(ctx: &Context, asked: &crate::explain::question::Ask) -> Msg {
    let result = ctx
        .explain
        .as_ref()
        .ok_or_else(|| "explanations are unavailable".to_owned())
        .and_then(|ex| ex.ask(asked, ctx.dir(asked.entry.root.as_deref()), &ctx.agents));
    Msg::Answered {
        key: asked.key,
        result,
    }
}

/// Asks the configured agent to act on `request`, editing the checkout at
/// `root` (vert's own when `None`), and commits its edits there unless
/// that is turned off.
fn fix(ctx: &Context, id: u64, root: Option<&Path>, request: &crate::fix::Request) -> Msg {
    let result = ctx
        .fix
        .as_ref()
        .ok_or_else(|| "fixes are unavailable".to_owned())
        .and_then(|fixer| fixer.fix(request, ctx.dir(root), &ctx.agents));
    Msg::Fixed { id, result }
}

/// Open pull requests of the repository `origin` points at.
pub(crate) fn open_pulls(
    ctx: &Context,
) -> Result<(String, Vec<crate::github::PullRequest>), PullsError> {
    let (client, slug, gh) = ctx.github()?;
    client
        .open_pulls(&slug, gh.max_prs)
        .map(|pulls| (slug.to_string(), pulls))
        .map_err(|e| {
            ctx.rejected(&e);
            e.into()
        })
}

/// A pull request read whole: what GitHub says of it and its diff.
#[derive(Debug)]
pub(crate) struct PullChange {
    /// `owner/name` of the repository.
    pub repository: String,
    /// The pull request.
    pub pull: github::PullDetail,
    /// Its diff, at `pull`'s head commit.
    pub files: Vec<git::diff::FileDiff>,
    /// The checkout that has its head commit checked out, if one does.
    pub checkout: Option<PathBuf>,
}

/// How often a pull request pushed to while it was read is read again.
const PULL_READS: usize = 3;

/// Reads pull request `number` and its diff, both at the same head commit.
pub(crate) fn pull_change(ctx: &Context, number: u64) -> Result<PullChange, String> {
    let (client, slug, _) = ctx.github().map_err(refusal)?;
    let failed = |e: GhError| {
        ctx.rejected(&e);
        e.to_string()
    };
    let mut pull = client.pull(&slug, number).map_err(failed)?;
    for _ in 0..PULL_READS {
        let text = client.pull_diff(&slug, number).map_err(failed)?;
        // GitHub's diff doesn't say which commit it is of.
        let after = client.pull(&slug, number).map_err(failed)?;
        let settled = after.pull.head_sha == pull.pull.head_sha;
        pull = after;
        if settled {
            return Ok(PullChange {
                repository: slug.to_string(),
                files: git::diff::parse(&text).map_err(|e| describe(&e))?,
                checkout: checkout_at(&ctx.workdir, &pull.pull.head_sha),
                pull,
            });
        }
    }
    Err(format!("#{number} keeps changing; try again in a moment"))
}

/// The checkout of the repository at `dir` whose `HEAD` is commit `sha`.
fn checkout_at(dir: &Path, sha: &str) -> Option<PathBuf> {
    let repo = git::open(dir).ok()?;
    let main = git::open(repo.commondir())
        .ok()
        .and_then(|main| git::workdir(&main).ok());
    let linked = repo.worktrees().ok()?;
    linked
        .iter()
        .flatten()
        .flatten()
        .filter_map(|name| Some(repo.find_worktree(name).ok()?.path().to_path_buf()))
        .chain(main)
        .find(|path| {
            git::open(path)
                .ok()
                .and_then(|r| r.head().ok()?.target())
                .is_some_and(|head| head.to_string() == sha)
        })
}

/// Why GitHub couldn't be read, for people.
pub(crate) fn refusal(e: PullsError) -> String {
    match e {
        PullsError::NoToken => "no GitHub token: set GH_TOKEN or run `gh auth login`".to_owned(),
        PullsError::Unsupported(why) | PullsError::Failed(why) => why,
    }
}

/// What the latest commit of vert's own `main` means for this build. The
/// answer is remembered for a day; a failure is `None`, silent, worth
/// retrying on the next start.
fn update_status(update: &Update, now: i64) -> Option<UpdateStatus> {
    let sha = crate::BUILD_SHA?;
    let built = crate::BUILD_TIME
        .and_then(|t| t.parse::<i64>().ok())
        .unwrap_or(0);
    if let Some((checked, tip)) = read_update_cache(&update.cache)
        && now - checked < UPDATE_EVERY_SECS
    {
        return Some(classify(sha, built, &tip));
    }
    let tip = Client::anonymous(update.endpoint.clone(), update.timeout)
        .tip(VERT_REPO, VERT_BRANCH)
        .ok()?;
    write_update_cache(&update.cache, now, &tip);
    Some(classify(sha, built, &tip))
}

/// Whether `tip` is past the commit this build was made from: a different
/// commit that is not older, so a local build ahead of `main` is not an
/// update.
fn classify(built_sha: &str, built_time: i64, tip: &github::Tip) -> UpdateStatus {
    if tip.sha != built_sha && tip.time >= built_time {
        UpdateStatus::Available
    } else {
        UpdateStatus::Current
    }
}

/// The cached answer: when it was fetched, and the tip it named.
fn read_update_cache(path: &Path) -> Option<(i64, github::Tip)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut fields = text.split_whitespace();
    let checked = fields.next()?.parse().ok()?;
    let sha = fields.next()?.to_owned();
    let time = fields.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    Some((checked, github::Tip { sha, time }))
}

/// Remembers `tip` for the next day; a failure just means asking again.
fn write_update_cache(path: &Path, now: i64, tip: &github::Tip) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, format!("{} {} {}", now, tip.sha, tip.time));
}

/// Loads the diff of `entry`: from git, or from GitHub for a pull request,
/// whose entry then gains the changed files.
fn load_diff(entry: &mut Entry, ctx: &Context) -> Result<Vec<git::diff::FileDiff>, String> {
    if let Target::PullRequest(number) = entry.target {
        let (client, slug, _) = ctx.github().map_err(refusal)?;
        let text = client.pull_diff(&slug, number).map_err(|e| {
            ctx.rejected(&e);
            e.to_string()
        })?;
        let files = git::diff::parse(&text).map_err(|e| describe(&e))?;
        entry.relabel(files.iter().map(|f| f.stat.clone()).collect(), &ctx.labeler);
        return Ok(files);
    }
    let repo = git::open(ctx.dir(entry.root.as_deref())).map_err(|e| describe(&e))?;
    // A commit vert only knows by id (a fix's, made on a branch the feed
    // doesn't walk) is described from the commit itself.
    if let Target::Commit(oid) = entry.target
        && entry.summary.is_empty()
    {
        let mut known =
            git::feed::commit_entry(&repo, oid, &ctx.labeler).map_err(|e| describe(&e))?;
        known.root = entry.root.take();
        *entry = known;
    }
    let files = git::diff::load(&repo, entry.target).map_err(|e| describe(&e))?;
    // Uncommitted changes move: the entry says what they are now.
    if entry.target == Target::WorkingTree {
        entry.relabel(files.iter().map(|f| f.stat.clone()).collect(), &ctx.labeler);
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::git::testutil::TestRepo;
    use crate::github::testserver::serve;

    fn ctx(t: &TestRepo) -> Context {
        Context {
            workdir: t.path().to_path_buf(),
            update: None,
            labeler: Labeler::new(5, 20, 100, 2, 1).expect("labeler"),
            commit_limit: 10,
            search_limit: 100,
            max_file_bytes: 1 << 20,
            search_generation: Arc::new(AtomicU64::new(0)),
            commit_cache: Arc::default(),
            base: None,
            branch_limit: 10,
            branch_cache: Arc::default(),
            overlap_ignore: Vec::new(),
            max_overlap_checks: 10,
            overlap_cache: Arc::default(),
            github: None,
            tokens: TokenSource {
                env: |_| None,
                gh: "false".to_owned(),
            },
            token: Arc::default(),
            explain: None,
            fix: None,
            agents: crate::explain::agent::Groups::default(),
            arch: crate::arch::Settings {
                cache: None,
                max_files: 1000,
                depth: 1,
            },
        }
    }

    /// A context whose `origin` is `o/r` on a fake GitHub at `url`.
    fn online(t: &TestRepo, url: &str, token: Option<&str>) -> Context {
        t.repo
            .remote("origin", &format!("{url}/o/r.git"))
            .expect("remote");
        let mut c = ctx(t);
        c.github = Some(GitHub {
            endpoint: Endpoint::new(url),
            timeout: Duration::from_secs(5),
            max_prs: 10,
        });
        *c.token.lock().expect("lock") = token.map(github::Token::new);
        c
    }

    /// A branch removal to ask for, optionally pinned to a tip.
    fn branch(name: &str, tip: Option<git2::Oid>) -> crate::app::BranchRemoval {
        crate::app::BranchRemoval {
            name: name.to_owned(),
            tip,
        }
    }

    fn repo() -> TestRepo {
        let t = TestRepo::new();
        t.write("src/main.rs", "fn main() {}\n");
        t.commit("init");
        t.write("src/main.rs", "fn main() { todo!() }\n");
        t
    }

    #[test]
    fn classifies_effects() {
        assert!(!is_background(&Effect::Quit));
        assert!(!is_background(&Effect::Edit {
            path: String::new(),
            line: 1,
            root: None,
        }));
        let pick = Effect::SetAgent(crate::explain::agent::Setting {
            pick: crate::explain::agent::Pick::Command,
            model: None,
        });
        assert!(!is_background(&pick));
        assert!(is_background(&Effect::LoadFiles));
        let t = repo();
        assert!(run(Effect::Quit, &ctx(&t)).is_none());
        assert!(run(pick, &ctx(&t)).is_none());
    }

    #[test]
    fn loads_commits_worktree_and_files() {
        let t = repo();
        let c = ctx(&t);
        let Some(Msg::Commits(Ok(commits))) = run(Effect::LoadCommits, &c) else {
            panic!("commits")
        };
        assert_eq!(commits.len(), 1);
        let Some(Msg::Worktree(Ok(Some(wt)))) = run(Effect::LoadWorktree, &c) else {
            panic!("worktree")
        };
        assert_eq!(wt.files.len(), 1);
        let Some(Msg::Files(files)) = run(Effect::LoadFiles, &c) else {
            panic!("files")
        };
        assert_eq!(files, ["src/main.rs"]);

        let Some(Msg::Diff {
            result: Ok(diff),
            refresh: true,
            ..
        }) = run(
            Effect::LoadDiff {
                entry: Box::new(wt.clone()),
                refresh: true,
                file: None,
            },
            &c,
        )
        else {
            panic!("diff")
        };
        assert_eq!(diff[0].stat.path, "src/main.rs");

        // A commit known only by id is described from the commit.
        let Some(Msg::Diff {
            entry: described,
            result: Ok(_),
            ..
        }) = run(
            Effect::LoadDiff {
                entry: Box::new(Entry::blank(commits[0].target)),
                refresh: false,
                file: None,
            },
            &c,
        )
        else {
            panic!("commit diff")
        };
        assert_eq!(described.summary, commits[0].summary);
        assert_eq!(described.files, commits[0].files);

        // An entry that doesn't know its files yet learns them.
        let Some(Msg::Reloaded {
            reload: 7,
            result: Ok(diff),
            entry,
        }) = run(
            Effect::ReloadDiff {
                reload: 7,
                entry: Box::new(Entry::blank(Target::WorkingTree)),
            },
            &c,
        )
        else {
            panic!("reloaded diff")
        };
        assert_eq!(diff[0].stat.path, "src/main.rs");
        assert_eq!(entry.files, wt.files);
        assert_eq!((entry.added, entry.removed), (wt.added, wt.removed));
    }

    #[test]
    fn reports_repository_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut c = ctx(&repo());
        c.workdir = dir.path().join("missing");
        let Some(Msg::Commits(Err(e))) = run(Effect::LoadCommits, &c) else {
            panic!("error expected")
        };
        assert!(e.contains("not inside a git repository"), "{e}");
        assert!(matches!(
            run(Effect::LoadWorktree, &c),
            Some(Msg::Worktree(Err(_)))
        ));
    }

    #[test]
    fn searches_and_cancels_stale_generations() {
        let t = repo();
        let c = ctx(&t);
        let effect = Effect::SearchText {
            query: "todo".to_owned(),
            generation: 7,
        };
        begin(&effect, &c);
        let Some(Msg::Text {
            generation: 7,
            result: Ok(found),
        }) = run(effect, &c)
        else {
            panic!("search")
        };
        assert_eq!(found.matches.len(), 1);

        // A newer search has started: this one reports itself cancelled.
        c.search_generation.store(9, Ordering::Release);
        let stale = Effect::SearchText {
            query: "todo".to_owned(),
            generation: 8,
        };
        let Some(Msg::Text {
            result: Ok(res), ..
        }) = run(stale, &c)
        else {
            panic!("search")
        };
        assert!(res.cancelled);
        begin(&Effect::LoadFiles, &c);
        assert_eq!(c.search_generation.load(Ordering::Acquire), 9);
    }

    #[test]
    fn opens_files() {
        let t = repo();
        let Some(Msg::File {
            content, line: 3, ..
        }) = run(
            Effect::OpenFile {
                path: "src/main.rs".to_owned(),
                line: 3,
                marks: BTreeSet::new(),
                root: None,
            },
            &ctx(&t),
        )
        else {
            panic!("file")
        };
        assert!(content.expect("text").contains("todo"));
    }

    #[test]
    fn reloads_open_files() {
        let t = repo();
        let Some(Msg::FileReloaded {
            path,
            root: None,
            content,
        }) = run(
            Effect::ReloadFile {
                path: "src/main.rs".to_owned(),
                root: None,
            },
            &ctx(&t),
        )
        else {
            panic!("file")
        };
        assert_eq!(path, "src/main.rs");
        assert!(content.expect("text").contains("todo"));
        assert!(is_background(&Effect::ReloadFile { path, root: None }));
    }

    #[test]
    fn default_tokens_read_the_environment_and_gh() {
        let source = TokenSource::default();
        assert_eq!(source.gh, GH_PROGRAM);
        assert_eq!((source.env)("PATH"), std::env::var("PATH").ok());
    }

    #[test]
    fn finds_collisions_and_reports_failures() {
        let t = repo();
        let c = ctx(&t);
        let Some(Msg::Branches(Ok(list))) = run(Effect::LoadBranches, &c) else {
            panic!("branches")
        };
        let effect = Effect::LoadOverlaps(Box::new(list));
        let Some(Msg::Overlaps(Ok(found))) = run(effect.clone(), &c) else {
            panic!("overlaps")
        };
        assert_eq!(found, git::overlap::Overlaps::default());
        let gone = Context {
            workdir: t.path().join("gone"),
            ..ctx(&t)
        };
        assert!(matches!(run(effect, &gone), Some(Msg::Overlaps(Err(_)))));
    }

    #[test]
    fn loads_branches() {
        let t = repo();
        let Some(Msg::Branches(Ok(list))) = run(Effect::LoadBranches, &ctx(&t)) else {
            panic!("branches")
        };
        assert_eq!(list.branches.len(), 1);
        let mut c = ctx(&t);
        c.base = Some("missing".to_owned());
        assert!(matches!(
            run(Effect::LoadBranches, &c),
            Some(Msg::Branches(Err(_)))
        ));
    }

    #[test]
    fn diffs_and_files_of_linked_worktrees() {
        let t = repo();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("wt");
        t.repo.worktree("wt", &path, None).expect("worktree");
        std::fs::write(path.join("extra.txt"), "x\n").expect("write");
        let c = ctx(&t);
        let Some(Msg::Branches(Ok(list))) = run(Effect::LoadBranches, &c) else {
            panic!("branches")
        };
        let dirty = list
            .branches
            .iter()
            .filter_map(|b| b.worktree.as_ref()?.dirty.clone())
            .find(|e| e.root.is_some())
            .expect("linked worktree is dirty");
        let root = dirty.root.clone();
        let Some(Msg::Diff {
            result: Ok(files),
            file,
            ..
        }) = run(
            Effect::LoadDiff {
                entry: Box::new(dirty),
                refresh: false,
                file: Some("extra.txt".to_owned()),
            },
            &c,
        )
        else {
            panic!("diff")
        };
        assert_eq!(files[0].stat.path, "extra.txt");
        assert_eq!(file.as_deref(), Some("extra.txt"));
        let Some(Msg::File {
            content: Ok(text),
            root: back,
            ..
        }) = run(
            Effect::OpenFile {
                path: "extra.txt".to_owned(),
                line: 1,
                marks: BTreeSet::new(),
                root: root.clone(),
            },
            &c,
        )
        else {
            panic!("file")
        };
        assert_eq!(text, "x\n");
        assert_eq!(back, root);
    }

    #[test]
    fn pull_requests_need_network_origin_and_token() {
        let t = repo();
        let Some(Msg::Pulls(Err(PullsError::Unsupported(off)))) = run(Effect::LoadPulls, &ctx(&t))
        else {
            panic!("off")
        };
        assert!(off.contains("--no-network"), "{off}");

        let c = online(&t, "http://127.0.0.1:9", None);
        assert_eq!(
            run(Effect::LoadPulls, &c).map(|m| matches!(m, Msg::Pulls(Err(PullsError::NoToken)))),
            Some(true)
        );
        t.repo
            .remote_set_url("origin", "https://gitlab.com/o/r")
            .expect("url");
        let Some(Msg::Pulls(Err(PullsError::Unsupported(why)))) = run(Effect::LoadPulls, &c) else {
            panic!("unsupported")
        };
        assert_eq!(why, "origin is not on 127.0.0.1");
        t.repo.remote_delete("origin").expect("delete");
        let Some(Msg::Pulls(Err(PullsError::Unsupported(why)))) = run(Effect::LoadPulls, &c) else {
            panic!("no origin")
        };
        assert!(why.contains("no origin"), "{why}");
    }

    #[test]
    fn tokens_come_from_the_environment_and_are_cached() {
        let t = repo();
        let (url, requests) = serve(vec![
            (
                200,
                vec![],
                r#"{"data":{"repository":{"pullRequests":{"nodes":[]}}}}"#.to_owned(),
            ),
            (401, vec![], String::new()),
        ]);
        let mut c = online(&t, &url, None);
        c.tokens.env = |k| (k == "GITHUB_TOKEN").then(|| "env-token".to_owned());
        let Some(Msg::Pulls(Ok((repo, pulls)))) = run(Effect::LoadPulls, &c) else {
            panic!("pulls")
        };
        assert_eq!(repo, "o/r");
        assert_eq!(pulls, []);
        assert!(requests.recv().expect("req").contains("env-token"));
        assert_eq!(
            c.token
                .lock()
                .expect("lock")
                .as_ref()
                .map(github::Token::expose),
            Some("env-token")
        );

        let Some(Msg::Pulls(Err(PullsError::Failed(why)))) = run(Effect::LoadPulls, &c) else {
            panic!("rejected")
        };
        assert!(why.contains("gh auth login"), "{why}");
        assert_eq!(
            *c.token.lock().expect("lock"),
            None,
            "rejected token forgotten"
        );
    }

    #[test]
    fn pull_request_diffs_come_from_github() {
        let t = repo();
        let diff = "diff --git a/n.txt b/n.txt\nnew file mode 100644\nindex 0000000..92d5444\n--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1 @@\n+fresh\n";
        let (url, _requests) = serve(vec![
            (200, vec![], diff.to_owned()),
            (401, vec![], String::new()),
            (200, vec![], "diff --git a/x b/x\n@@ broken".to_owned()),
        ]);
        let c = online(&t, &url, Some("tok"));
        let pull = crate::github::PullRequest {
            number: 3,
            title: "Add n".to_owned(),
            author: "claude".to_owned(),
            draft: false,
            head: "agent/n".to_owned(),
            head_sha: "a1b2c3d".to_owned(),
            base: "main".to_owned(),
            url: String::new(),
            review: None,
            fork: false,
            updated: 5,
            added: 1,
            removed: 0,
            checks: None,
        };
        let load = |c: &Context| {
            let Some(Msg::Diff { entry, result, .. }) = run(
                Effect::LoadDiff {
                    entry: Box::new(crate::app::pull_entry(&pull)),
                    refresh: false,
                    file: None,
                },
                c,
            ) else {
                panic!("diff msg")
            };
            (entry, result)
        };
        let (entry, files) = load(&c);
        assert_eq!(files.expect("files")[0].stat.path, "n.txt");
        assert_eq!(entry.files.len(), 1, "entry gains the files");
        assert_eq!(entry.modules, ["."], "and is labelled like any change");
        assert_eq!((entry.added, entry.removed), (1, 0));
        assert_eq!(entry.short, "#3");
        let (_, rejected) = load(&c);
        assert!(rejected.expect_err("401").contains("rejected"));
        *c.token.lock().expect("lock") = Some(github::Token::new("tok"));
        let (_, broken) = load(&c);
        assert!(broken.expect_err("bad diff").contains("parse diff"));
        *c.token.lock().expect("lock") = None;
        let (_, no_token) = load(&c);
        assert!(no_token.expect_err("no token").contains("gh auth login"));
        let (_, off) = load(&ctx(&t));
        assert!(off.expect_err("off").contains("--no-network"));
    }

    #[test]
    fn removes_worktrees_and_branches() {
        let t = repo();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("agent");
        t.repo.worktree("agent", &path, None).expect("worktree");
        let c = ctx(&t);
        let Some(Msg::Removed {
            removed,
            error: None,
        }) = run(
            Effect::Remove {
                worktree: Some(("agent".to_owned(), path.clone())),
                branch: Some(branch("agent", None)),
            },
            &c,
        )
        else {
            panic!("removed")
        };
        assert_eq!(removed, ["worktree agent", "branch agent"]);
        assert!(!path.exists(), "the checkout directory is gone");
        assert!(
            t.repo
                .find_branch("agent", git2::BranchType::Local)
                .is_err(),
            "and so is the branch"
        );

        // What fails is reported, naming the step.
        let Some(Msg::Removed {
            removed,
            error: Some(e),
        }) = run(
            Effect::Remove {
                worktree: None,
                branch: Some(branch("missing", None)),
            },
            &c,
        )
        else {
            panic!("error")
        };
        assert!(removed.is_empty(), "{removed:?}");
        assert!(e.contains("failed to find the branch"), "{e}");

        // A partial removal names what already went.
        let second = dir.path().join("second");
        t.repo.worktree("second", &second, None).expect("worktree");
        let Some(Msg::Removed {
            removed,
            error: Some(e),
        }) = run(
            Effect::Remove {
                worktree: Some(("second".to_owned(), second.clone())),
                branch: Some(branch("missing", None)),
            },
            &c,
        )
        else {
            panic!("partial")
        };
        assert_eq!(removed, ["worktree second"]);
        assert!(e.starts_with("removed worktree second, but "), "{e}");
        assert!(!second.exists());

        // A branch that gained commits since the confirmation is refused.
        commit_on_head(&t, "moved");
        let tip = t
            .repo
            .find_reference("refs/heads/moved")
            .expect("ref")
            .peel_to_commit()
            .expect("tip")
            .id();
        commit_on_head(&t, "moved");
        let Some(Msg::Removed { error: Some(e), .. }) = run(
            Effect::Remove {
                worktree: None,
                branch: Some(branch("moved", Some(tip))),
            },
            &c,
        ) else {
            panic!("moved")
        };
        assert!(e.contains("moved since the confirmation"), "{e}");
        assert!(t.repo.find_branch("moved", git2::BranchType::Local).is_ok());
    }

    /// Commits on `branch`, creating it from HEAD if needed.
    fn commit_on_head(t: &TestRepo, branch: &str) {
        let reference = format!("refs/heads/{branch}");
        let parent = t
            .repo
            .find_reference(&reference)
            .and_then(|r| r.peel_to_commit())
            .or_else(|_| t.repo.head().and_then(|h| h.peel_to_commit()))
            .expect("tip");
        let sig = t
            .repo
            .signature()
            .or_else(|_| git2::Signature::now("a", "a@x"))
            .expect("sig");
        let tree = parent.tree().expect("tree");
        t.repo
            .commit(Some(&reference), &sig, &sig, "c", &tree, &[&parent])
            .expect("commit");
    }

    #[test]
    fn classifies_tips_against_the_build() {
        let tip = |sha: &str, time: i64| github::Tip {
            sha: sha.to_owned(),
            time,
        };
        assert_eq!(
            classify("old", 100, &tip("new", 200)),
            UpdateStatus::Available
        );
        assert_eq!(
            classify("same", 100, &tip("same", 200)),
            UpdateStatus::Current,
            "the commit this build is from"
        );
        assert_eq!(
            classify("ahead", 300, &tip("behind", 200)),
            UpdateStatus::Current,
            "a local build past main is not an update"
        );
        assert_eq!(
            classify("equal", 200, &tip("other", 200)),
            UpdateStatus::Available
        );
    }

    #[test]
    fn remembers_the_update_answer_for_a_day() {
        if crate::BUILD_SHA.is_none() {
            return; // built without git; the check would not run at all
        }
        let update_at = |url: &str, cache: PathBuf| Update {
            endpoint: Endpoint::new(url),
            timeout: Duration::from_secs(5),
            cache,
        };
        let dir = tempfile::tempdir().expect("tempdir");
        // GitHub names the very commit this build is from: still current.
        let same = format!(
            r#"{{"sha":"{}","commit":{{"committer":{{"date":"2030-01-01T00:00:00Z"}}}}}}"#,
            crate::BUILD_SHA.expect("sha")
        );
        let (url, requests) = serve(vec![(200, vec![], same)]);
        let mut c = ctx(&repo());
        c.update = Some(update_at(&url, dir.path().join("update")));
        assert!(matches!(
            run(Effect::CheckUpdate, &c),
            Some(Msg::Update(UpdateStatus::Current))
        ));
        assert!(requests.recv().expect("asked").contains("commits/main"));
        // The answer is remembered: no second request (none is left to serve).
        assert!(matches!(
            run(Effect::CheckUpdate, &c),
            Some(Msg::Update(UpdateStatus::Current))
        ));
        assert!(requests.try_recv().is_err(), "no second request");

        // A newer tip on main is an update, fresh or cached.
        let (url, _) = serve(vec![(
            200,
            vec![],
            r#"{"sha":"newer","commit":{"committer":{"date":"2031-01-01T00:00:00Z"}}}"#.to_owned(),
        )]);
        let mut c = ctx(&repo());
        c.update = Some(update_at(&url, dir.path().join("stale")));
        std::fs::write(dir.path().join("stale"), "0 whatever 0").expect("stale");
        assert!(matches!(
            run(Effect::CheckUpdate, &c),
            Some(Msg::Update(UpdateStatus::Available))
        ));
        std::fs::write(
            dir.path().join("fresh"),
            format!("{} newer 1900000000", age::now() - 60),
        )
        .expect("fresh");
        c.update = Some(update_at("http://127.0.0.1:9", dir.path().join("fresh")));
        assert!(
            matches!(
                run(Effect::CheckUpdate, &c),
                Some(Msg::Update(UpdateStatus::Available))
            ),
            "answered without a reachable server"
        );

        // Off, or nothing to compare: silent.
        c.update = None;
        assert!(run(Effect::CheckUpdate, &c).is_none());
    }

    /// A crate with a model forbidding `std::fs` in `app`, and uncommitted
    /// work that breaks it.
    fn arch_repo() -> TestRepo {
        let t = TestRepo::new();
        t.write("Cargo.toml", "[package]\nname = \"demo\"\n");
        t.write("src/lib.rs", "mod app;\n");
        t.write("src/app.rs", "pub struct App;\n");
        t.write(
            crate::arch::MODEL_PATH,
            "version = 1\n[components.app]\npaths = [\"src/app.rs\"]\n[components.lib]\npaths = [\"src/lib.rs\"]\n[[boundaries]]\nid = \"pure\"\nfrom = \"app\"\nforbid_imports = [\"std::fs\"]\n",
        );
        t.commit("init");
        t.write("src/app.rs", "use std::fs;\npub struct App;\n");
        t
    }

    #[test]
    fn the_model_is_read_alone() {
        let t = arch_repo();
        let Some(Msg::ModelLoaded(Ok(Some((_, crate::arch::Source::Committed))))) =
            run(Effect::LoadModel, &ctx(&t))
        else {
            panic!("model")
        };
    }

    #[test]
    fn a_file_a_branch_adds_is_checked_though_the_checkout_lacks_it() {
        let t = arch_repo();
        let c = ctx(&t);
        t.write("src/app.rs", "pub struct App;\n");
        let base = t.commit("clean");
        t.write("src/extra.rs", "pub fn extra() {}\n");
        t.write(".storybook/preview.ts", "export const hidden = 1;\n");
        let head = t.commit("extra");
        // Not in the checkout: as on a branch without a worktree. The
        // hidden one stays out, as it does when checked out.
        std::fs::remove_file(t.path().join("src/extra.rs")).expect("rm");
        std::fs::remove_dir_all(t.path().join(".storybook")).expect("rm");
        let mut e = Entry::blank(Target::Range {
            base: Some(base),
            head,
        });
        e.id = "branch:extra".to_owned();
        let [b] = badges_of(&c, &e).try_into().expect("one");
        let badge = b.badge.expect("checked");
        assert_eq!(
            (badge.drift, badge.api),
            (1, 1),
            "unmapped and new: {badge:?}"
        );
    }

    #[test]
    fn a_branch_s_imports_resolve_against_its_own_files() {
        let t = arch_repo();
        let c = ctx(&t);
        t.write(
            crate::arch::MODEL_PATH,
            "version = 1\n[components.app]\npaths = [\"src/app.rs\"]\n[components.lib]\npaths = [\"src/lib.rs\"]\n[components.jobs]\npaths = [\"src/jobs/**\"]\n[[boundaries]]\nid = \"pure\"\nfrom = \"app\"\nforbid_components = [\"jobs\"]\n",
        );
        t.write("src/app.rs", "pub struct App;\n");
        let base = t.commit("clean");
        t.write("src/lib.rs", "mod app;\nmod jobs;\n");
        t.write("src/jobs/mod.rs", "pub fn run() {}\n");
        t.write("src/app.rs", "use crate::jobs::run;\npub struct App;\n");
        let head = t.commit("a forbidden module");
        // The checkout is back at the base, without the module.
        t.write("src/lib.rs", "mod app;\n");
        t.write("src/app.rs", "pub struct App;\n");
        std::fs::remove_dir_all(t.path().join("src/jobs")).expect("rm");
        let mut e = Entry::blank(Target::Range {
            base: Some(base),
            head,
        });
        e.id = "branch:forbidden".to_owned();
        let [b] = badges_of(&c, &e).try_into().expect("one");
        assert_eq!(b.badge.expect("checked").violations, 1);
    }

    #[test]
    fn checks_changes_and_the_repository_against_the_model() {
        let t = arch_repo();
        let c = ctx(&t);
        let wt = git::feed::load_worktree(&t.repo, &c.labeler, 0)
            .expect("worktree")
            .expect("dirty");
        let files = git::diff::load(&t.repo, wt.target).expect("diff");
        let model = model_of(&c);
        let Some(Msg::ChangeChecked {
            key: 3,
            generation: 5,
            guard: Some(g),
        }) = run(
            Effect::CheckChange {
                key: 3,
                entry: Box::new(wt.clone()),
                files: files.clone(),
                model: std::sync::Arc::clone(&model),
                generation: 5,
            },
            &c,
        )
        else {
            panic!("checked")
        };
        assert_eq!(g.report.violations.len(), 1);
        assert_eq!(g.report.violations[0].rule, "pure");
        let Some(Msg::EntriesChecked {
            generation: 5,
            badges,
        }) = run(
            Effect::CheckEntries {
                entries: vec![wt.clone()],
                model: std::sync::Arc::clone(&model),
                generation: 5,
            },
            &c,
        )
        else {
            panic!("badges")
        };
        assert_eq!(
            badges,
            [crate::app::EntryBadge {
                id: wt.id.clone(),
                target: wt.target,
                badge: Some(g.badge()),
            }]
        );
        // Explaining grounds the agent in the touched part of the model.
        let grounding = ground(&c, (&wt, &files, None), 8 * 1024).expect("grounded");
        assert!(grounding.contains("pure"), "{}", grounding);
        assert!(grounding.contains("What vert found"), "{}", grounding);
        let Some(Msg::ArchLoaded(Ok(a))) = run(Effect::LoadArch, &c) else {
            panic!("loaded")
        };
        assert_eq!(a.source, crate::arch::Source::Committed);
        assert_eq!(a.report.violations.len(), 1);
        // A pull request isn't checked, even with its branch checked out:
        // what this checkout holds (the import above) isn't its doing.
        let mut pr = wt;
        pr.target = Target::PullRequest(1);
        for root in [None, Some(t.path().to_owned())] {
            pr.root = root;
            let Some(Msg::ChangeChecked { guard: None, .. }) = run(
                Effect::CheckChange {
                    key: 4,
                    entry: Box::new(pr.clone()),
                    files: files.clone(),
                    model: std::sync::Arc::clone(&model),
                    generation: 5,
                },
                &c,
            ) else {
                panic!("unchecked")
            };
            assert_eq!(badges_of(&c, &pr), Vec::new());
        }
    }

    fn badges_of(c: &Context, e: &Entry) -> Vec<crate::app::EntryBadge> {
        badges(c, std::slice::from_ref(e), &model_of(c))
    }

    /// The model `c`'s repository has.
    fn model_of(c: &Context) -> std::sync::Arc<crate::arch::model::ArchModel> {
        let Ok(Some((model, _))) = load_model(c) else {
            panic!("a model")
        };
        std::sync::Arc::from(model)
    }

    #[test]
    fn a_badge_pass_checks_each_change_in_its_own_checkout() {
        let t = arch_repo();
        let dir = tempfile::tempdir().expect("tempdir");
        let linked = dir.path().join("linked");
        t.repo.worktree("linked", &linked, None).expect("worktree");
        // A file only the linked checkout has, and no component covers.
        std::fs::write(linked.join("src/extra.rs"), "pub fn extra() {}\n").expect("write");
        let mut here = Entry::blank(Target::WorkingTree);
        here.id = "here".to_owned();
        let mut there = Entry::blank(Target::WorkingTree);
        there.id = "there".to_owned();
        there.root = Some(linked);
        let c = ctx(&t);
        let found: Vec<_> = badges(&c, &[here.clone(), there, here], &model_of(&c))
            .into_iter()
            .map(|b| b.badge.map(|b| (b.violations, b.drift, b.api)))
            .collect();
        assert_eq!(found, [Some((1, 0, 0)), Some((0, 1, 1)), Some((1, 0, 0))]);
    }

    #[test]
    fn a_changed_file_that_cannot_be_read_is_counted_on_the_badge() {
        let t = arch_repo();
        std::fs::write(
            t.path().join("src/app.rs"),
            b"// caf\xe9\npub struct App;\n",
        )
        .expect("write");
        let [b] = badges_of(&ctx(&t), &Entry::blank(Target::WorkingTree))
            .try_into()
            .expect("one");
        let badge = b.badge.expect("checked");
        assert_eq!((badge.violations, badge.unread), (0, 1));
    }

    #[test]
    fn a_change_is_checked_against_the_model_sent_not_its_checkout_s() {
        let t = arch_repo();
        let dir = tempfile::tempdir().expect("tempdir");
        let linked = dir.path().join("linked");
        t.repo.worktree("linked", &linked, None).expect("worktree");
        // Its own model forbids nothing of what its change does.
        let own = linked.join(crate::arch::MODEL_PATH);
        let text = std::fs::read_to_string(&own).expect("read");
        std::fs::write(&own, text.replace("std::fs", "std::net")).expect("write");
        std::fs::write(linked.join("src/app.rs"), "use std::fs;\npub struct App;\n")
            .expect("write");
        let mut there = Entry::blank(Target::WorkingTree);
        there.root = Some(linked.clone());
        let c = ctx(&t);
        let model = model_of(&c);
        let [b] = badges(&c, std::slice::from_ref(&there), &model)
            .try_into()
            .expect("one");
        assert_eq!(b.badge.expect("checked").violations, 1);
        let repo = git::open(&linked).expect("open");
        let files = git::diff::load(&repo, there.target).expect("diff");
        let guard = check_with(&c, &there, &files, &model).expect("checked");
        assert_eq!(guard.report.violations.len(), 1);
    }

    #[test]
    fn a_linked_worktree_s_change_is_explained_with_vert_s_own_model() {
        let t = arch_repo();
        let dir = tempfile::tempdir().expect("tempdir");
        let linked = dir.path().join("linked");
        t.repo.worktree("linked", &linked, None).expect("worktree");
        // Its checkout has another rule than the one vert runs in.
        let model = linked.join(crate::arch::MODEL_PATH);
        let text = std::fs::read_to_string(&model).expect("read");
        std::fs::write(&model, text.replace("\"pure\"", "\"theirs\"")).expect("write");
        std::fs::write(linked.join("src/app.rs"), "use std::fs;\npub struct App;\n")
            .expect("write");
        let mut wt = Entry::blank(Target::WorkingTree);
        wt.root = Some(linked.clone());
        let repo = git::open(&linked).expect("open");
        let files = git::diff::load(&repo, wt.target).expect("diff");
        let grounding = ground(&ctx(&t), (&wt, &files, None), 8 * 1024).expect("grounded");
        let context = &grounding;
        assert!(context.contains("pure"), "{context}");
        assert!(!context.contains("theirs"), "{context}");
        // While vert's own file doesn't parse, the model the app holds is
        // the one the agent is told about.
        let held = model_of(&ctx(&t));
        t.write(crate::arch::MODEL_PATH, "<<<<<<< HEAD\n");
        assert!(load_model(&ctx(&t)).is_err());
        let held = ground(&ctx(&t), (&wt, &files, Some(&*held)), 8 * 1024).expect("grounded");
        assert_eq!(held, *context);
    }

    #[test]
    fn without_a_model_explanations_read_the_agent_notes() {
        let t = repo();
        let c = ctx(&t);
        let wt = git::feed::load_worktree(&t.repo, &c.labeler, 0)
            .expect("worktree")
            .expect("dirty");
        let files = git::diff::load(&t.repo, wt.target).expect("diff");
        assert!(
            ground(&c, (&wt, &files, None), 8 * 1024).is_none(),
            "no model, no notes"
        );
        t.write("AGENTS.md", "Never touch the build.\n");
        let g = ground(&c, (&wt, &files, None), 8 * 1024).expect("notes");
        assert!(g.contains("AGENTS.md") && g.contains("Never touch the build"));
    }

    #[test]
    fn writes_describes_and_answers_about_the_architecture() {
        let t = arch_repo();
        let mut c = ctx(&t);
        let Some(Msg::ArchLoaded(Ok(a))) = run(Effect::LoadArch, &c) else {
            panic!("loaded")
        };
        let export = |replace| Effect::ExportArch {
            model: Box::new(a.model.clone()),
            replace,
        };
        let Some(Msg::ArchExported(Ok(path))) = run(export(true), &c) else {
            panic!("exported")
        };
        // Without a yes, a file that is there stays.
        let Some(Msg::ArchExported(Err(why))) = run(export(false), &c) else {
            panic!("kept")
        };
        assert!(why.contains("exists now"), "{why}");
        assert_eq!(path, crate::arch::MODEL_PATH);
        let written = std::fs::read_to_string(t.path().join(path)).expect("written");
        assert!(written.contains("[components.app]"), "{written}");
        let question = crate::app::ArchQuestion {
            model: a.model.clone(),
            report: a.report.clone(),
            question: "Why?".to_owned(),
        };
        let Some(Msg::ArchAnswered { result: Err(e), .. }) =
            run(Effect::AskArch(Box::new(question.clone())), &c)
        else {
            panic!("no agent")
        };
        assert!(e.contains("no agent"), "{e}");
        let Some(Msg::ArchBootstrapped(Err(e))) = run(Effect::BootstrapArch, &c) else {
            panic!("no agent")
        };
        assert!(e.contains("no agent"), "{e}");
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("answer.json");
        std::fs::write(
            &script,
            r#"{"components": [{"name": "core", "paths": ["src/**"], "role": "everything"}]}"#,
        )
        .expect("write");
        c.explain = Some(Explainer {
            agent: crate::explain::agent::Agent::Custom(format!(
                "touch {}; cat > /dev/null; cat {}",
                dir.path().join("ran").display(),
                script.display()
            )),
            model: None,
            timeout: Duration::from_secs(10),
            max_diff_bytes: 1024,
            cache: None,
        });
        let Some(Msg::ArchAnswered {
            result: Ok(answer), ..
        }) = run(Effect::AskArch(Box::new(question)), &c)
        else {
            panic!("answered")
        };
        assert!(answer.contains("core"), "{answer}");
        // Without a cache there is nowhere to keep a described model, so
        // the agent isn't even asked.
        std::fs::remove_file(dir.path().join("ran")).expect("the question ran it");
        let Some(Msg::ArchBootstrapped(Err(e))) = run(Effect::BootstrapArch, &c) else {
            panic!("no cache")
        };
        assert!(e.contains("cache"), "{e}");
        assert!(!dir.path().join("ran").exists(), "no agent run");
        c.arch.cache = Some(crate::arch::cache::ArchCache::new(dir.path().join("cache")));
        // A committed model wins over the cache, so read one without it.
        std::fs::remove_file(t.path().join(crate::arch::MODEL_PATH)).expect("rm");
        let Some(Msg::ArchBootstrapped(Ok(a))) = run(Effect::BootstrapArch, &c) else {
            panic!("described")
        };
        assert_eq!(a.source, crate::arch::Source::Cached);
        assert_eq!(a.model.components["core"].role, "everything");
        // A repository with no supported code has nothing to describe.
        let empty = TestRepo::new();
        empty.write("README.md", "hi\n");
        empty.commit("init");
        let mut e = ctx(&empty);
        e.explain = c.explain.clone();
        e.arch.cache = c.arch.cache.clone();
        let Some(Msg::ArchBootstrapped(Err(why))) = run(Effect::BootstrapArch, &e) else {
            panic!("nothing")
        };
        assert!(why.contains("no Rust"), "{why}");
    }

    #[test]
    fn explains_in_the_checkout_the_change_belongs_to() {
        let t = repo();
        let mut c = ctx(&t);
        let wt = git::feed::load_worktree(&t.repo, &c.labeler, 0)
            .expect("worktree")
            .expect("dirty");
        let files = git::diff::load(&t.repo, wt.target).expect("diff");
        let ask = |c: &Context, entry: &Entry| {
            run(
                Effect::Explain {
                    key: 9,
                    entry: Box::new(entry.clone()),
                    files: files.clone(),
                    fresh: true,
                    model: None,
                },
                c,
            )
        };
        let Some(Msg::Explained { key: 9, result }) = ask(&c, &wt) else {
            panic!("explained")
        };
        assert_eq!(result, Err("explanations are unavailable".to_owned()));

        // The agent runs where the change's files are.
        c.explain = Some(Explainer {
            agent: crate::explain::agent::Agent::Custom(
                r#"cat > /dev/null; printf '{"intent": "%s"}' "$(basename "$PWD")""#.to_owned(),
            ),
            model: None,
            timeout: Duration::from_secs(10),
            max_diff_bytes: 1024,
            cache: None,
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let linked = dir.path().join("linked-wt");
        std::fs::create_dir(&linked).expect("dir");
        let mut elsewhere = wt.clone();
        elsewhere.root = Some(linked);
        let Some(Msg::Explained {
            result: Ok(answer), ..
        }) = ask(&c, &elsewhere)
        else {
            panic!("answered")
        };
        assert_eq!(answer.explanation.intent, "linked-wt");
        assert_eq!(answer.explanation.unexplained.len(), 1);
        assert!(!answer.cached);
    }

    #[test]
    fn follow_up_questions_are_answered_in_the_change_checkout() {
        let t = repo();
        let mut c = ctx(&t);
        let wt = git::feed::load_worktree(&t.repo, &c.labeler, 0)
            .expect("worktree")
            .expect("dirty");
        let files = git::diff::load(&t.repo, wt.target).expect("diff");
        let explanation =
            crate::explain::Explanation::validate(r#"{"intent": "x"}"#, &files).expect("valid");
        let dir = tempfile::tempdir().expect("tempdir");
        let linked = dir.path().join("linked-wt");
        std::fs::create_dir(&linked).expect("dir");
        let mut elsewhere = wt;
        elsewhere.root = Some(linked);
        let asking = Effect::Ask(Box::new(crate::explain::question::Ask {
            key: 4,
            entry: elsewhere,
            files,
            explanation: Some(explanation),
            earlier: Vec::new(),
            about: None,
            question: "Where?".to_owned(),
        }));
        let Some(Msg::Answered { key: 4, result }) = run(asking.clone(), &c) else {
            panic!("answered")
        };
        assert_eq!(result, Err("explanations are unavailable".to_owned()));
        c.explain = Some(Explainer {
            agent: crate::explain::agent::Agent::Custom(
                r#"cat > /dev/null; printf '{"answer": "In %s"}' "$(basename "$PWD")""#.to_owned(),
            ),
            model: None,
            timeout: Duration::from_secs(10),
            max_diff_bytes: 1024,
            cache: None,
        });
        let Some(Msg::Answered {
            result: Ok(answer), ..
        }) = run(asking, &c)
        else {
            panic!("answered")
        };
        assert_eq!(answer.answer, "In linked-wt");
        assert_eq!(answer.question, "Where?");
    }

    #[test]
    fn fixes_edit_the_checkout_they_are_sent_to() {
        let t = repo();
        let mut c = ctx(&t);
        let request = crate::fix::Request {
            change: "abc Add".to_owned(),
            place: None,
            excerpt: String::new(),
            feedback: "write the marker".to_owned(),
        };
        let fix = |c: &Context, root: Option<PathBuf>| {
            run(
                Effect::Fix {
                    id: 4,
                    root,
                    request: request.clone(),
                },
                c,
            )
        };
        let Some(Msg::Fixed { id: 4, result }) = fix(&c, None) else {
            panic!("answered")
        };
        assert_eq!(result, Err("fixes are unavailable".to_owned()));

        c.fix = Some(crate::fix::Fixer {
            agent: crate::explain::agent::Agent::Custom(
                "grep -q 'write the marker' && touch marker && echo 'SUMMARY: wrote it'".to_owned(),
            ),
            model: None,
            timeout: Duration::from_secs(10),
            max_excerpt_bytes: 1024,
            commit: true,
        });
        // Not a checkout, so there is nothing to commit to.
        let dir = tempfile::tempdir().expect("tempdir");
        let Some(Msg::Fixed { result, .. }) = fix(&c, Some(dir.path().to_path_buf())) else {
            panic!("answered")
        };
        let done = result.expect("fixed");
        assert_eq!(done.summary, "wrote it");
        assert!(
            matches!(&done.outcome, crate::git::commit::Outcome::Kept(why) if why.contains("couldn't record")),
            "{:?}",
            done.outcome
        );
        assert!(dir.path().join("marker").exists(), "the linked worktree");
        assert!(!t.path().join("marker").exists());

        let mut config = t.repo.config().expect("config");
        config.set_str("user.name", "Reviewer").expect("name");
        config
            .set_str("user.email", "reviewer@example.com")
            .expect("email");
        let Some(Msg::Fixed { result, .. }) = fix(&c, None) else {
            panic!("answered")
        };
        assert!(t.path().join("marker").exists(), "vert's own checkout");
        let crate::git::commit::Outcome::Committed { id, .. } = result.expect("fixed").outcome
        else {
            panic!("committed")
        };
        let head = t
            .repo
            .head()
            .expect("head")
            .peel_to_commit()
            .expect("commit");
        assert_eq!(head.id(), id);
        assert_eq!(head.summary().ok().flatten(), Some("fix: wrote it"));
        assert!(head.tree().expect("tree").get_name("marker").is_some());
    }

    #[test]
    fn describes_error_chains() {
        let Err(err) = git::open(std::path::Path::new("/definitely/not/here")) else {
            panic!("expected an error")
        };
        let text = describe(&err);
        assert!(text.contains(": "), "includes the cause: {text}");
    }
}
