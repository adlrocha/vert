//! Architecture models vert made itself (see [`super::bootstrap`]) for
//! repositories without a committed `.vert/arch.toml`, kept in
//! `$XDG_CACHE_HOME/vert/arch` so the agent runs once per repository, not
//! every time the Arch tab opens.
//!
//! A model is stored under a fingerprint of the repository's git directory
//! (shared by all its worktrees). Models describe private code, so the
//! directory and its files are readable by their owner only, like the
//! explanation cache.

use std::path::{Path, PathBuf};

/// A directory of bootstrapped models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchCache {
    dir: PathBuf,
}

impl ArchCache {
    /// A cache kept in `dir`, created on first write.
    #[must_use]
    pub const fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Where the model for `fingerprint` lives.
    #[must_use]
    pub fn path(&self, fingerprint: &str) -> PathBuf {
        self.dir.join(format!("{fingerprint}.toml"))
    }

    /// The model text stored for `fingerprint`, if any.
    #[must_use]
    pub fn get(&self, fingerprint: &str) -> Option<String> {
        std::fs::read_to_string(self.path(fingerprint)).ok()
    }

    /// Stores `model` (TOML text) for `fingerprint`.
    ///
    /// # Errors
    /// The I/O error when the directory or file can't be written.
    pub fn put(&self, fingerprint: &str, model: &str) -> std::io::Result<()> {
        private_dir(&self.dir)?;
        write_atomic(&self.path(fingerprint), model, 0o600)
    }
}

/// Creates `dir` readable by its owner only.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Writes `text` to `path` through a temporary file beside it, created
/// with permissions `mode` (on Unix), then renamed over `path`, so a reader
/// never sees half a file.
///
/// The temporary file is created exclusively (`create_new`), which never
/// follows or reuses an existing file or link, under a name no checkout
/// can know in advance; it is removed when the write or the rename fails.
pub(super) fn write_atomic(path: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    const TRIES: u32 = 16;
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let mut last = None;
    for attempt in 0..TRIES {
        let tmp = path.with_file_name(format!(
            ".{name}.{}.{nanos:x}.{attempt}.tmp",
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
        #[cfg(not(unix))]
        let _ = mode;
        let mut file = match options.open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        let written = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| std::fs::rename(&tmp, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        return written;
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no free temporary file name")))
}

/// A stable name for the repository whose git directory is `git_dir`
/// (`Repository::commondir`), so every worktree of it shares one model.
#[must_use]
pub fn fingerprint(git_dir: &Path) -> String {
    let canonical = std::fs::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
    format!(
        "{:016x}",
        crate::explain::fingerprint([canonical.to_string_lossy().as_ref()])
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_models_readable_by_their_owner_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = ArchCache::new(dir.path().join("vert/arch"));
        assert_eq!(cache.get("abc"), None);
        cache.put("abc", "version = 1\n").expect("put");
        assert_eq!(cache.get("abc").as_deref(), Some("version = 1\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).expect("meta").permissions().mode() & 0o777;
            assert_eq!(mode(&dir.path().join("vert/arch")), 0o700);
            assert_eq!(mode(&cache.path("abc")), 0o600);
        }
        let blocked = ArchCache::new(cache.path("abc").join("sub"));
        assert!(blocked.put("x", "y").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn writes_replace_a_link_instead_of_following_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").expect("write");
        let target = dir.path().join("arch.toml");
        std::os::unix::fs::symlink(&victim, &target).expect("link");
        write_atomic(&target, "model", 0o644).expect("written");
        assert_eq!(std::fs::read_to_string(&victim).expect("read"), "keep");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "model");
        assert!(
            !std::fs::symlink_metadata(&target)
                .expect("meta")
                .file_type()
                .is_symlink()
        );
        let left: Vec<_> = std::fs::read_dir(dir.path()).expect("dir").collect();
        assert_eq!(left.len(), 2, "no temporary file left behind");
    }

    #[test]
    fn fingerprints_are_stable_per_git_directory() {
        let a = tempfile::tempdir().expect("tempdir");
        let b = tempfile::tempdir().expect("tempdir");
        assert_eq!(fingerprint(a.path()), fingerprint(a.path()));
        assert_ne!(fingerprint(a.path()), fingerprint(b.path()));
        assert_eq!(fingerprint(Path::new("/no/such/dir")).len(), 16);
    }
}
