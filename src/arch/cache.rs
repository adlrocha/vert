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

/// Writes through a temporary file readable by its owner only, so a reader
/// never sees half a model.
/// Writes `text` to `path` through a temporary file beside it, created
/// with permissions `mode` (on Unix), then renamed over `path`.
pub(super) fn write_atomic(path: &Path, text: &str, mode: u32) -> std::io::Result<()> {
    use std::io::Write as _;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    #[cfg(not(unix))]
    let _ = mode;
    options.open(&tmp)?.write_all(text.as_bytes())?;
    std::fs::rename(&tmp, path)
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
    fn fingerprints_are_stable_per_git_directory() {
        let a = tempfile::tempdir().expect("tempdir");
        let b = tempfile::tempdir().expect("tempdir");
        assert_eq!(fingerprint(a.path()), fingerprint(a.path()));
        assert_ne!(fingerprint(a.path()), fingerprint(b.path()));
        assert_eq!(fingerprint(Path::new("/no/such/dir")).len(), 16);
    }
}
