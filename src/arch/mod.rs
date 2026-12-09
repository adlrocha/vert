//! A repository's architecture, written down and checked.
//!
//! The model ([`model::ArchModel`]) names the components, the flows
//! through them, the boundaries between them, the invariants changes must
//! keep and the decisions behind them. It is committed as
//! `.vert/arch.toml`; a repository without one gets a model vert infers
//! ([`bootstrap`]) and keeps in its cache ([`cache`]). [`check`] holds the
//! code to the model deterministically, from the facts [`crate::ast`]
//! reads, and [`cli`] runs it as `vert check` and `vert arch`. [`guard`]
//! checks one change, for its badge and its explanation, and [`ask`] puts
//! questions about the model to the user's agent.

pub mod ask;
pub mod bootstrap;
pub mod cache;
pub mod check;
pub mod cli;
pub mod guard;
pub mod model;

use std::path::{Path, PathBuf};

use self::cache::ArchCache;
use self::check::{CheckReport, Checker};
use self::model::{ArchModel, ModelError};
use crate::ast::{self, FileFacts};

/// Where the committed model lives, relative to the repository root.
pub const MODEL_PATH: &str = ".vert/arch.toml";

/// Where a model came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The repository's committed `.vert/arch.toml`.
    Committed,
    /// vert's cache: a model made by an agent pass.
    Cached,
    /// Inferred from the files alone, just now.
    Scan,
}

impl Source {
    /// How the source is named to people.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Committed => ".vert/arch.toml",
            Self::Cached => "cached model",
            Self::Scan => "scan only",
        }
    }
}

/// How to look at a repository's architecture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// Where bootstrapped models are kept. `Config::arch_settings` always
    /// sets one; `None` (tests, or a library caller) keeps vert out of any
    /// cache: `--cached` and `init --cache` then refuse.
    pub cache: Option<ArchCache>,
    /// Most files a whole-repository check reads (`--arch-max-files`).
    pub max_files: usize,
    /// Directory depth of the modules a skeleton starts from
    /// (`--module-depth`).
    pub depth: usize,
}

/// The committed model of the repository at `root`, if it has one.
///
/// # Errors
/// [`ModelError`] when `.vert/arch.toml` exists but isn't a valid model.
pub fn committed(root: &Path) -> Result<Option<ArchModel>, ModelError> {
    match std::fs::read_to_string(root.join(MODEL_PATH)) {
        Ok(text) => ArchModel::from_toml(&text).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ModelError::Parse(format!("can't read {MODEL_PATH}: {e}"))),
    }
}

/// The cached model of the repository whose git directory is `git_dir`,
/// if a valid one is cached.
#[must_use]
pub fn cached(settings: &Settings, git_dir: &Path) -> Option<ArchModel> {
    let text = settings.cache.as_ref()?.get(&cache::fingerprint(git_dir))?;
    ArchModel::from_toml(&text).ok()
}

/// The model to use for the repository at `root`: the committed one, else
/// the cached one, else `None`.
///
/// # Errors
/// [`ModelError`] when the committed model is invalid; a broken cached
/// one is passed over.
pub fn load(
    root: &Path,
    git_dir: &Path,
    settings: &Settings,
) -> Result<Option<(ArchModel, Source)>, ModelError> {
    if let Some(model) = committed(root)? {
        return Ok(Some((model, Source::Committed)));
    }
    Ok(cached(settings, git_dir).map(|m| (m, Source::Cached)))
}

/// Writes `model` to `.vert/arch.toml` under `root`, with a header saying
/// what the file is, creating `.vert` when needed. Returns where it went.
/// A `.vert` or `.vert/arch.toml` that is a symbolic link is refused, so a
/// repository can't make vert write outside it.
///
/// # Errors
/// A message when the directory or file can't be written, or is a link.
pub fn write(root: &Path, model: &ArchModel) -> Result<PathBuf, String> {
    let path = root.join(MODEL_PATH);
    let dir = path.parent().unwrap_or(root);
    for p in [dir, path.as_path()] {
        if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!(
                "{} is a symbolic link; vert won't write through it",
                p.display()
            ));
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("can't create {}: {e}", dir.display()))?;
    let text = format!(
        "# The architecture of this repository, checked by `vert check`\n# (https://github.com/adlrocha/vert). Edit freely.\n\n{}",
        model.to_toml()
    );
    // A temporary file renamed over the old one: an interrupted write
    // never leaves half a model.
    cache::write_atomic(&path, &text, 0o644)
        .map_err(|e| format!("can't write {}: {e}", path.display()))?;
    Ok(path)
}

/// A whole repository read and checked against a model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Analysis {
    /// The model.
    pub model: ArchModel,
    /// Where it came from.
    pub source: Source,
    /// What the check found.
    pub report: CheckReport,
    /// Every file read, with its facts.
    pub files: Vec<(String, FileFacts)>,
}

/// `text` cut to at most `max` bytes, on a character boundary.
///
/// ```
/// assert_eq!(vert::arch::cut_at("héllo", 2), "h");
/// assert_eq!(vert::arch::cut_at("hi", 9), "hi");
/// ```
#[must_use]
pub fn cut_at(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What [`read_repo`] read of a repository.
#[derive(Debug, Clone, Default)]
pub struct RepoFiles {
    /// Every file read, with its facts.
    pub files: Vec<(String, FileFacts)>,
    /// How many files were left out past `--arch-max-files`.
    pub skipped: usize,
    /// Source files that couldn't be read or decoded, and paths the walk
    /// couldn't list or doesn't follow.
    pub unread: Vec<String>,
}

/// The files of the repository at `root` that `ignoring` lets through,
/// read (at most `max_files` of those vert understands).
#[must_use]
pub fn read_repo(
    repo: &ast::Repo,
    root: &Path,
    ignoring: &model::Matcher,
    max_files: usize,
) -> RepoFiles {
    let walk = check::walk(root, ignoring);
    let (paths, skipped) = check::cap(walk.files, max_files);
    let (files, mut unread) = check::scan(repo, &paths);
    unread.extend(walk.unlisted);
    RepoFiles {
        files,
        skipped,
        unread,
    }
}

/// The ignore list of a repository without a model.
///
/// # Errors
/// Never in practice: the default globs compile.
pub fn default_ignores() -> Result<model::Matcher, String> {
    model::Matcher::new(&ArchModel::default()).map_err(|e| e.to_string())
}

/// `read` (from [`read_repo`]) checked by `checker` as a whole
/// repository: the one place truncated and unread files are recorded, so
/// `--strict` treats every caller alike.
#[must_use]
pub fn check_repo(checker: &Checker, repo: &ast::Repo, read: &RepoFiles) -> CheckReport {
    let mut report = checker.check(repo, &read.files, true);
    report.truncated(read.skipped);
    report.unread(read.unread.clone());
    report
}

/// Reads every file of the repository at `root` (at most
/// `settings.max_files`) and checks it against its model, or against a
/// skeleton inferred from the files when it has none.
///
/// # Errors
/// A message when the committed model is invalid.
pub fn analyze(root: &Path, git_dir: &Path, settings: &Settings) -> Result<Analysis, String> {
    let loaded = load(root, git_dir, settings).map_err(|e| e.to_string())?;
    let repo = ast::Repo::new(root);
    // Without a model, the default ignore list.
    let ignoring = match &loaded {
        Some((m, _)) => model::Matcher::new(m).map_err(|e| e.to_string())?,
        None => default_ignores()?,
    };
    let read = read_repo(&repo, root, &ignoring, settings.max_files);
    let (model, source) = loaded.unwrap_or_else(|| {
        (
            bootstrap::skeleton(&read.files, settings.depth),
            Source::Scan,
        )
    });
    let checker = Checker::new(&model).map_err(|e| e.to_string())?;
    let report = check_repo(&checker, &repo, &read);
    let files = read.files;
    Ok(Analysis {
        model,
        source,
        report,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;

    #[test]
    fn writes_the_model_but_never_through_a_link() {
        let t = TestRepo::new();
        let path = write(t.path(), &ArchModel::default()).expect("written");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.starts_with("# The architecture of this repository"));
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir().expect("tempdir");
            std::fs::remove_dir_all(t.path().join(".vert")).expect("rm");
            std::os::unix::fs::symlink(elsewhere.path(), t.path().join(".vert")).expect("link");
            let refused = write(t.path(), &ArchModel::default());
            assert!(refused.is_err_and(|e| e.contains("symbolic link")));
            assert!(!elsewhere.path().join("arch.toml").exists());
        }
    }

    fn settings(dir: &Path) -> Settings {
        Settings {
            cache: Some(ArchCache::new(dir.join("cache"))),
            max_files: 100,
            depth: 1,
        }
    }

    #[test]
    fn committed_models_win_over_cached_ones() {
        let t = TestRepo::new();
        t.write("src/lib.rs", "pub mod a;\n");
        t.write("src/a.rs", "pub fn f() {}\n");
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let s = settings(cache_dir.path());
        let git_dir = t.repo.commondir().to_path_buf();
        assert_eq!(load(t.path(), &git_dir, &s), Ok(None));

        let scan = analyze(t.path(), &git_dir, &s).expect("analysis");
        assert_eq!(scan.source, Source::Scan);
        assert_eq!(scan.files.len(), 2);
        assert!(scan.report.passes(true), "{:?}", scan.report);

        let cached_model = "version = 1\n[components.all]\npaths = [\"src/**\"]\n";
        let cache = s.cache.clone().expect("cache");
        cache
            .put(&cache::fingerprint(&git_dir), cached_model)
            .expect("put");
        let (_, source) = load(t.path(), &git_dir, &s).expect("load").expect("model");
        assert_eq!(source, Source::Cached);

        t.write(
            MODEL_PATH,
            "version = 1\n[components.lib]\npaths = [\"src/lib.rs\"]\n",
        );
        let a = analyze(t.path(), &git_dir, &s).expect("analysis");
        assert_eq!(a.source, Source::Committed);
        assert_eq!(a.report.drift.len(), 1, "src/a.rs is unmapped");

        t.write(MODEL_PATH, "version = 1\n");
        assert!(load(t.path(), &git_dir, &s).is_err());
        assert!(analyze(t.path(), &git_dir, &s).is_err());

        cache
            .put(&cache::fingerprint(&git_dir), "broken")
            .expect("put");
        assert_eq!(cached(&s, &git_dir), None);
        let none = Settings { cache: None, ..s };
        assert_eq!(cached(&none, &git_dir), None);
        for source in [Source::Committed, Source::Cached, Source::Scan] {
            assert_ne!(source.label(), "");
        }
    }

    #[test]
    fn unreadable_models_are_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(MODEL_PATH))
            .expect("a directory where the file goes");
        assert!(matches!(committed(dir.path()), Err(ModelError::Parse(_))));
    }
}
