//! The two sides of a change, file by file: what a file held before the
//! change and what it holds after, read from commits or a checkout, for
//! [`crate::ast::delta`].

use std::path::{Path, PathBuf};

use git2::{Oid, Repository};

use super::{Context, GitError, Target};
use crate::ast::{Files, Sides};

/// Where one side of a change is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Side {
    /// A commit's tree.
    Commit(Oid),
    /// The files on disk in a checkout.
    Workdir(PathBuf),
    /// Nowhere: the side isn't known (a pull request's base, a root
    /// commit's parent).
    Missing,
}

/// Both sides of a change in a repository.
pub struct Versions<'r> {
    repo: &'r Repository,
    old: Side,
    new: Side,
}

impl<'r> Versions<'r> {
    /// The sides of `target`, with uncommitted work read from `checkout`:
    /// the working tree against `HEAD`, a commit against its first parent,
    /// a range against its base. A pull request's diff comes from GitHub,
    /// so only its new side is known, from `checkout` when it is checked
    /// out (`Some`).
    ///
    /// # Errors
    /// Returns [`GitError`] when a commit can't be read.
    pub fn of(
        repo: &'r Repository,
        target: Target,
        checkout: Option<&Path>,
    ) -> Result<Self, GitError> {
        let workdir =
            |p: Option<&Path>| p.map_or(Side::Missing, |p| Side::Workdir(p.to_path_buf()));
        let (old, new) = match target {
            Target::WorkingTree => {
                let head = repo.head().ok().and_then(|h| h.target());
                let dir = checkout.or_else(|| repo.workdir());
                (head.map_or(Side::Missing, Side::Commit), workdir(dir))
            }
            Target::Commit(oid) => {
                let commit = repo.find_commit(oid).ctx("find commit")?;
                let parent = commit.parent_id(0).ok();
                (
                    parent.map_or(Side::Missing, Side::Commit),
                    Side::Commit(oid),
                )
            }
            Target::Range { base, head } => {
                (base.map_or(Side::Missing, Side::Commit), Side::Commit(head))
            }
            Target::PullRequest(_) => (Side::Missing, workdir(checkout)),
        };
        Ok(Self { repo, old, new })
    }

    /// The sides of everything since commit `base`: its tree against the
    /// files in `checkout`.
    #[must_use]
    pub fn since(repo: &'r Repository, base: Oid, checkout: &Path) -> Self {
        Self {
            repo,
            old: Side::Commit(base),
            new: Side::Workdir(checkout.to_path_buf()),
        }
    }

    /// Where the old side is read from.
    #[must_use]
    pub const fn old_side(&self) -> &Side {
        &self.old
    }

    /// Where the new side is read from.
    #[must_use]
    pub const fn new_side(&self) -> &Side {
        &self.new
    }

    fn read(&self, side: &Side, path: &str) -> Option<String> {
        match side {
            Side::Missing => None,
            Side::Workdir(dir) => std::fs::read_to_string(dir.join(path)).ok(),
            Side::Commit(oid) => read_blob(self.repo, *oid, path),
        }
    }
}

/// The files of a commit, read from its tree.
struct CommitFiles {
    repo: Repository,
    commit: Oid,
}

impl std::fmt::Debug for CommitFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CommitFiles").field(&self.commit).finish()
    }
}

impl CommitFiles {
    fn tree(&self) -> Option<git2::Tree<'_>> {
        self.repo.find_commit(self.commit).ok()?.tree().ok()
    }

    fn kind(&self, path: &str) -> Option<git2::ObjectType> {
        self.tree()?.get_path(Path::new(path)).ok()?.kind()
    }
}

impl Files for CommitFiles {
    fn is_file(&self, path: &str) -> bool {
        self.kind(path) == Some(git2::ObjectType::Blob)
    }

    fn is_dir(&self, path: &str) -> bool {
        path.is_empty() || self.kind(path) == Some(git2::ObjectType::Tree)
    }

    fn read(&self, path: &str) -> Option<String> {
        read_blob(&self.repo, self.commit, path)
    }

    fn list(&self, dir: &str) -> Vec<(String, bool)> {
        let Some(root) = self.tree() else {
            return Vec::new();
        };
        let tree = if dir.is_empty() {
            Some(root)
        } else {
            root.get_path(Path::new(dir))
                .and_then(|e| e.to_object(&self.repo))
                .and_then(|o| o.peel_to_tree())
                .ok()
        };
        let link = i32::from(git2::FileMode::Link);
        tree.iter()
            .flat_map(git2::Tree::iter)
            .filter(|e| e.filemode() != link)
            .filter_map(|e| {
                let is_dir = match e.kind()? {
                    git2::ObjectType::Tree => true,
                    git2::ObjectType::Blob => false,
                    _ => return None,
                };
                Some((e.name().ok()?.to_owned(), is_dir))
            })
            .collect()
    }
}

/// The text of `path` in `commit`, if it holds one there.
fn read_blob(repo: &Repository, commit: Oid, path: &str) -> Option<String> {
    let tree = repo.find_commit(commit).ok()?.tree().ok()?;
    let entry = tree.get_path(Path::new(path)).ok()?;
    let blob = entry.to_object(repo).ok()?.peel_to_blob().ok()?;
    String::from_utf8(blob.content().to_vec()).ok()
}

impl Sides for Versions<'_> {
    fn before(&self, path: &str) -> Option<String> {
        self.read(&self.old, path)
    }

    fn after(&self, path: &str) -> Option<String> {
        self.read(&self.new, path)
    }

    fn knows_old(&self) -> bool {
        self.old != Side::Missing
    }

    fn files(&self) -> Option<Box<dyn Files>> {
        let Side::Commit(commit) = self.new else {
            return None;
        };
        let repo = Repository::open(self.repo.path()).ok()?;
        Some(Box::new(CommitFiles { repo, commit }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testutil::TestRepo;

    #[test]
    fn a_commit_s_imports_resolve_against_its_own_files() {
        let t = TestRepo::new();
        t.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n[package]\nname = \"demo\"\n",
        );
        t.write("src/lib.rs", "");
        t.commit("before");
        t.write("crates/extra/Cargo.toml", "[package]\nname = \"extra\"\n");
        t.write("crates/extra/src/lib.rs", "pub mod deep;\n");
        t.write("crates/extra/src/deep.rs", "pub fn x() {}\n");
        let added = t.commit("a crate");
        std::fs::remove_dir_all(t.path().join("crates")).expect("rm");

        let sides = Versions::of(&t.repo, Target::Commit(added), None).expect("commit");
        let files = sides.files().expect("a commit's");
        assert!(files.is_file("src/lib.rs") && !files.is_file("src"));
        assert!(files.is_dir("crates/extra") && files.is_dir("") && !files.is_dir("gone"));
        assert_eq!(files.read("gone.rs"), None);
        assert_eq!(files.list("gone"), []);
        let mut names = files.list("crates/extra");
        names.sort();
        assert_eq!(
            names,
            [("Cargo.toml".to_owned(), false), ("src".to_owned(), true)]
        );
        assert!(format!("{files:?}").contains(&added.to_string()));
        let resolved = |repo: &crate::ast::Repo| {
            let facts = repo.facts("src/lib.rs", "use extra::deep::x;\n");
            facts.imports.first().and_then(|i| i.resolved.clone())
        };
        let then = crate::ast::Repo::over(t.path(), files);
        assert_eq!(resolved(&then).as_deref(), Some("crates/extra/src/deep.rs"));
        assert_eq!(resolved(&crate::ast::Repo::new(t.path())), None);
        let here = Versions::of(&t.repo, Target::WorkingTree, None).expect("worktree");
        assert!(here.files().is_none(), "the checkout's own");
    }

    #[test]
    fn reads_both_sides_of_each_target() {
        let t = TestRepo::new();
        t.write("a.rs", "one");
        let first = t.commit("first");
        t.write("a.rs", "two");
        let second = t.commit("second");
        t.write("a.rs", "three");
        t.write("b.rs", "new");

        let wt = Versions::of(&t.repo, Target::WorkingTree, None).expect("worktree");
        assert_eq!(wt.before("a.rs").as_deref(), Some("two"));
        assert_eq!(wt.after("a.rs").as_deref(), Some("three"));
        assert_eq!(wt.before("b.rs"), None);
        assert!(wt.knows_old());

        let commit = Versions::of(&t.repo, Target::Commit(second), None).expect("commit");
        assert_eq!(
            (
                commit.before("a.rs").as_deref(),
                commit.after("a.rs").as_deref()
            ),
            (Some("one"), Some("two"))
        );
        let root = Versions::of(&t.repo, Target::Commit(first), None).expect("root");
        assert_eq!(root.old_side(), &Side::Missing);
        assert!(!root.knows_old());

        let range = Versions::of(
            &t.repo,
            Target::Range {
                base: Some(first),
                head: second,
            },
            None,
        )
        .expect("range");
        assert_eq!(range.before("a.rs").as_deref(), Some("one"));
        assert_eq!(range.new_side(), &Side::Commit(second));

        let pr = Versions::of(&t.repo, Target::PullRequest(3), Some(t.path())).expect("pr");
        assert_eq!(pr.before("a.rs"), None);
        assert_eq!(pr.after("a.rs").as_deref(), Some("three"));
        let unchecked = Versions::of(&t.repo, Target::PullRequest(3), None).expect("pr");
        assert_eq!(unchecked.after("a.rs"), None);

        let since = Versions::since(&t.repo, first, t.path());
        assert_eq!(
            (
                since.before("a.rs").as_deref(),
                since.after("b.rs").as_deref()
            ),
            (Some("one"), Some("new"))
        );
        let files = crate::git::diff::load_since(&t.repo, first).expect("diff");
        let paths: Vec<&str> = files.iter().map(|f| f.stat.path.as_str()).collect();
        assert_eq!(paths, ["a.rs", "b.rs"]);
        assert!(Versions::of(&t.repo, Target::Commit(Oid::ZERO_SHA1), None).is_err());
    }
}
