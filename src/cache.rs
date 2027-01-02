//! Per-mount cache directories: creation, locking and cleanup of leftovers.
//!
//! Every mount owns a private directory `<cache_dir>/<id>/` holding `lock` (exclusively locked
//! while the mount runs) and `content/`. Nothing in it outlives the mount, so a directory whose
//! lock is free was left behind by a crash.

use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

const LOCK: &str = "lock";
const CONTENT: &str = "content";
/// Left by the macOS Finder in every directory it shows.
const FINDER_METADATA: &str = ".DS_Store";
const MAX_ATTEMPTS: usize = 1000;

/// The cache directory of one running mount. Deleted when dropped.
#[derive(Debug)]
pub struct MountCache {
    id: String,
    dir: PathBuf,
    /// Keeps the directory locked; released only after `drop` has deleted it.
    _lock: File,
}

/// What [`prune_stale`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StaleCaches {
    pub caches: usize,
    pub bytes: u64,
}

impl MountCache {
    /// Creates and locks a new, uniquely named directory below `cache_dir`.
    pub fn create(cache_dir: &Path) -> Result<MountCache> {
        let cannot_create = || format!("cannot create a cache in {}", cache_dir.display());
        let root = std::path::absolute(cache_dir).with_context(cannot_create)?;
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .with_context(cannot_create)?;
        for _ in 0..MAX_ATTEMPTS {
            if let Some(cache) = Self::try_create(&root, new_id()).with_context(cannot_create)? {
                return Ok(cache);
            }
        }
        bail!("{}: no unused name found", cannot_create());
    }

    /// `None` if the name is taken or [`prune_stale`] got hold of the directory first.
    fn try_create(root: &Path, id: String) -> io::Result<Option<MountCache>> {
        let dir = root.join(&id);
        match DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(None),
            result => result?,
        }
        let lock_path = dir.join(LOCK);
        let lock = File::create_new(&lock_path).inspect_err(|_| {
            let _ = fs::remove_dir(&dir);
        })?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(e)) => {
                let _ = remove_cache(&dir);
                return Err(e);
            }
        }
        // A prune between creating and locking has deleted the file we now hold.
        if !is_same_file(&lock, &lock_path)? {
            return Ok(None);
        }
        let cache = MountCache {
            id,
            dir,
            _lock: lock,
        };
        DirBuilder::new().mode(0o700).create(cache.content_dir())?;
        Ok(Some(cache))
    }

    /// Short unique name of the mount, also used for its control socket.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Where the content store keeps fetched files.
    pub fn content_dir(&self) -> PathBuf {
        self.dir.join(CONTENT)
    }
}

impl Drop for MountCache {
    fn drop(&mut self) {
        if let Err(e) = remove_cache(&self.dir) {
            tracing::warn!("cannot delete cache {}: {e}", self.dir.display());
        }
    }
}

/// Deletes the directories of crashed mounts below `cache_dir`. Running mounts and anything
/// that is not a mount cache are left alone. A missing `cache_dir` is not an error.
pub fn prune_stale(cache_dir: &Path) -> Result<StaleCaches> {
    let cannot_read = || format!("cannot read cache directory {}", cache_dir.display());
    let entries = match fs::read_dir(cache_dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(StaleCaches::default()),
        entries => entries.with_context(cannot_read)?,
    };
    let mut pruned = StaleCaches::default();
    for entry in entries {
        let entry = entry.with_context(cannot_read)?;
        // `file_type` does not follow symlinks.
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        match prune_if_stale(&entry.path()) {
            Ok(Some(bytes)) => {
                pruned.caches += 1;
                pruned.bytes += bytes;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("cannot delete stale cache {}: {e}", entry.path().display());
            }
        }
    }
    Ok(pruned)
}

/// Deletes `dir` if it is the cache of a dead mount and returns the freed bytes.
fn prune_if_stale(dir: &Path) -> io::Result<Option<u64>> {
    let lock_path = dir.join(LOCK);
    if !fs::symlink_metadata(&lock_path).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    let lock = match OpenOptions::new()
        .read(true)
        // Exclusive locks on NFS need a writable descriptor.
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock_path)
    {
        // Its mount, or another prune, has just deleted it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        lock => lock?,
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    if !is_same_file(&lock, &lock_path)? || !has_only_cache_entries(dir)? {
        return Ok(None);
    }
    let bytes = disk_usage(&dir.join(CONTENT))?;
    remove_cache(dir)?;
    Ok(Some(bytes))
}

/// Guards directories of other programs that happen to contain a file called `lock`.
fn has_only_cache_entries(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if name != LOCK && name != CONTENT && name != FINDER_METADATA {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Deletes a cache directory whose lock the caller holds. The lock file goes after the content,
/// so that an interrupted deletion is still recognised as a stale cache.
fn remove_cache(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir.join(CONTENT)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        result => result?,
    }
    match fs::remove_file(dir.join(FINDER_METADATA)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        result => result?,
    }
    fs::remove_file(dir.join(LOCK))?;
    fs::remove_dir(dir)
}

fn is_same_file(file: &File, path: &Path) -> io::Result<bool> {
    let opened = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(found) => Ok((found.dev(), found.ino()) == (opened.dev(), opened.ino())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Total size of all non-directories at or below `path`, without following symlinks.
fn disk_usage(path: &Path) -> io::Result<u64> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::read_dir(path)?
            .map(|entry| disk_usage(&entry?.path()))
            .sum(),
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

/// Kept short because the control socket path, which contains it, is limited to ~100 bytes.
fn new_id() -> String {
    let micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    format!("{}-{:08x}", process::id(), micros as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    /// A cache directory as a crashed mount leaves it behind: 5 content bytes, lock free.
    fn stale_cache(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(dir.join("content/sub")).unwrap();
        fs::write(dir.join("content/sub/file"), "12345").unwrap();
        fs::write(dir.join(LOCK), "ignored").unwrap();
        dir
    }

    #[test]
    fn creates_private_unique_directories_and_deletes_them_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("a/b");
        let first = MountCache::create(&root).unwrap();
        let second = MountCache::create(&root).unwrap();
        assert_ne!(first.id(), second.id());
        let dir = root.join(first.id());
        assert_eq!(first.content_dir(), dir.join("content"));
        assert!(first.content_dir().is_dir());
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);

        fs::write(first.content_dir().join("file"), "x").unwrap();
        drop(first);
        assert!(!dir.exists());
        assert!(second.content_dir().is_dir());
    }

    #[test]
    fn taken_name_is_not_reused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("id")).unwrap();
        let cache = MountCache::try_create(tmp.path(), "id".into()).unwrap();
        assert!(cache.is_none());
    }

    #[test]
    fn prunes_only_unlocked_caches() {
        let tmp = tempfile::tempdir().unwrap();
        let live = MountCache::create(tmp.path()).unwrap();
        let stale = [stale_cache(tmp.path(), "x"), stale_cache(tmp.path(), "y")];
        fs::write(stale[0].join(FINDER_METADATA), "x").unwrap();
        assert_eq!(
            prune_stale(tmp.path()).unwrap(),
            StaleCaches {
                caches: 2,
                bytes: 10
            }
        );
        assert!(stale.iter().all(|d| !d.exists()));
        assert!(live.content_dir().is_dir());
        assert_eq!(prune_stale(tmp.path()).unwrap(), StaleCaches::default());
    }

    #[test]
    fn missing_cache_dir_is_fine() {
        let tmp = tempfile::tempdir().unwrap();
        let pruned = prune_stale(&tmp.path().join("missing")).unwrap();
        assert_eq!(pruned, StaleCaches::default());
    }

    #[test]
    fn leaves_foreign_entries_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = stale_cache(outside.path(), "target");
        let root = tmp.path();
        symlink(&target, root.join("link")).unwrap();
        fs::create_dir_all(root.join("no-lock/content")).unwrap();
        fs::create_dir_all(root.join("lock-is-dir/lock")).unwrap();
        fs::create_dir(root.join("lock-is-link")).unwrap();
        symlink(target.join(LOCK), root.join("lock-is-link/lock")).unwrap();
        fs::write(stale_cache(root, "other-program").join("data"), "x").unwrap();
        fs::write(root.join("file"), "x").unwrap();

        assert_eq!(prune_stale(root).unwrap(), StaleCaches::default());
        assert_eq!(fs::read_dir(root).unwrap().count(), 6);
        assert!(!root.join("no-lock/lock").exists());
        assert!(target.join("content/sub/file").exists());
    }

    #[test]
    fn deletes_symlinks_in_content_but_not_their_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("precious"), "x").unwrap();
        let stale = stale_cache(tmp.path(), "stale");
        symlink(outside.path(), stale.join("content/link")).unwrap();
        assert_eq!(prune_stale(tmp.path()).unwrap().caches, 1);
        assert!(!stale.exists());
        assert!(outside.path().join("precious").exists());
    }

    #[test]
    fn undeletable_cache_does_not_stop_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        // `content` is not a directory, so deleting it as one fails, even for root.
        let broken = tmp.path().join("broken");
        fs::create_dir(&broken).unwrap();
        fs::write(broken.join(LOCK), "").unwrap();
        fs::write(broken.join(CONTENT), "").unwrap();
        stale_cache(tmp.path(), "a");
        stale_cache(tmp.path(), "z");
        assert_eq!(prune_stale(tmp.path()).unwrap().caches, 2);
        assert!(broken.join(LOCK).exists());
    }

    #[test]
    fn concurrent_prune_never_takes_a_live_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    prune_stale(tmp.path()).unwrap();
                }
            });
            let caches: Vec<_> = (0..200).map(|_| MountCache::create(tmp.path())).collect();
            done.store(true, Ordering::Relaxed);
            for cache in caches {
                let cache = cache.unwrap();
                assert!(cache.content_dir().is_dir());
                assert!(cache.dir.join(LOCK).is_file());
            }
        });
    }
}
