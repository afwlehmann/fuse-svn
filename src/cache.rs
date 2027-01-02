//! Cache directories: creation, locking, reuse by later mounts and cleanup.
//!
//! Every running mount owns a directory `<cache_dir>/<id>/` holding `lock` (exclusively locked
//! while the mount runs) and `content/`. A mount that ends properly leaves its content behind,
//! described by `state.json`, for a later mount of the same location to take over. An unlocked
//! directory without a valid `state.json` stems from a crash; its content cannot be trusted.

use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::content::SavedDir;

const LOCK: &str = "lock";
const CONTENT: &str = "content";
const STATE: &str = "state.json";
/// A state that is not written completely yet.
const PARTIAL_STATE: &str = "state.new";
/// To be increased whenever older caches must not be reused.
const FORMAT: u32 = 1;
/// Left by the macOS Finder in every directory it shows.
const FINDER_METADATA: &str = ".DS_Store";
const MAX_ATTEMPTS: usize = 1000;

/// What a cache holds the content of. The same location has the same content forever.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub uuid: String,
    pub relative_url: String,
    pub revision: u64,
}

/// Description of a cache that no mount is using.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SavedState {
    format: u32,
    location: Location,
    /// Idle time after which the content expires; zero means never.
    evict_after: Duration,
    dirs: Vec<SavedDir>,
}

impl SavedState {
    /// Whether nothing was accessed for `idle`, by default for the cache's own idle time.
    fn is_expired(&self, now: SystemTime, idle: Option<Duration>) -> bool {
        let last_access = self.dirs.iter().map(|d| d.last_access).max();
        let age = last_access.map_or(Duration::MAX, |at| {
            now.duration_since(at).unwrap_or_default()
        });
        match idle {
            Some(idle) => age >= idle,
            None => !self.evict_after.is_zero() && age >= self.evict_after,
        }
    }
}

/// The cache directory of one running mount. Deleted when dropped, unless kept with
/// [`MountCache::keep`].
#[derive(Debug)]
pub struct MountCache {
    id: String,
    dir: PathBuf,
    /// Keeps the directory locked; released only after `drop` has deleted it.
    _lock: File,
    keep: bool,
}

/// What [`prune_unused`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Removed {
    pub caches: u64,
    pub files: u64,
    pub bytes: u64,
}

impl MountCache {
    /// Takes over an unused cache of `location`, or creates a new one. Also returns the
    /// directories that the cache holds already.
    pub fn open(cache_dir: &Path, location: &Location) -> Result<(MountCache, Vec<SavedDir>)> {
        let root = std::path::absolute(cache_dir)?;
        let reused = unused_caches(&root)?.find_map(|(dir, lock)| {
            let state = read_state(&dir).filter(|s| s.location == *location)?;
            let id = dir.file_name()?.to_str()?.to_owned();
            // From now on the content changes: after a crash it must not be reused.
            fs::remove_file(dir.join(STATE)).ok()?;
            let cache = MountCache {
                id,
                dir,
                _lock: lock,
                keep: false,
            };
            Some((cache, state.dirs))
        });
        match reused {
            Some(reused) => Ok(reused),
            None => Ok((Self::create(&root)?, Vec::new())),
        }
    }

    /// Leaves the content to a later mount of `location`. Nobody may be using it any more.
    pub fn keep(
        mut self,
        location: Location,
        evict_after: Duration,
        dirs: Vec<SavedDir>,
    ) -> Result<()> {
        let state = SavedState {
            format: FORMAT,
            location,
            evict_after,
            dirs,
        };
        let partial = self.dir.join(PARTIAL_STATE);
        fs::write(&partial, serde_json::to_vec(&state)?)
            .and_then(|()| fs::rename(&partial, self.dir.join(STATE)))
            .with_context(|| format!("cannot save the state of cache {}", self.dir.display()))?;
        self.keep = true;
        Ok(())
    }

    /// Creates and locks a new, uniquely named directory below `cache_dir`.
    fn create(cache_dir: &Path) -> Result<MountCache> {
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

    /// `None` if the name is taken or [`prune_unused`] got hold of the directory first.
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
            keep: false,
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
        if self.keep {
            return;
        }
        if let Err(e) = remove_cache(&self.dir) {
            tracing::warn!("cannot delete cache {}: {e}", self.dir.display());
        }
    }
}

/// Deletes the caches below `cache_dir` that no mount is using and that were not accessed for
/// `idle`, by default for the idle time of the mount they stem from. Caches of crashed mounts are
/// always deleted; running mounts and anything that is not a cache are left alone.
pub fn prune_unused(cache_dir: &Path, idle: Option<Duration>) -> Result<Removed> {
    let now = SystemTime::now();
    let mut removed = Removed::default();
    // The lock is held until the cache is deleted.
    for (dir, _lock) in unused_caches(cache_dir)? {
        if read_state(&dir).is_some_and(|s| !s.is_expired(now, idle)) {
            continue;
        }
        match disk_usage(&dir.join(CONTENT)).and_then(|usage| remove_cache(&dir).map(|()| usage)) {
            Ok((files, bytes)) => {
                removed.caches += 1;
                removed.files += files;
                removed.bytes += bytes;
            }
            Err(e) => tracing::warn!("cannot delete unused cache {}: {e}", dir.display()),
        }
    }
    Ok(removed)
}

/// Locks and returns the caches below `cache_dir` that no mount is using, one after the other. A
/// missing `cache_dir` is not an error.
fn unused_caches(cache_dir: &Path) -> Result<impl Iterator<Item = (PathBuf, File)>> {
    let entries = match fs::read_dir(cache_dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        entries => Some(
            entries
                .with_context(|| format!("cannot read cache directory {}", cache_dir.display()))?,
        ),
    };
    Ok(entries
        .into_iter()
        .flatten()
        .flatten()
        // `file_type` does not follow symlinks.
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| {
            let dir = entry.path();
            match lock_unused(&dir) {
                Ok(lock) => lock.map(|lock| (dir, lock)),
                Err(e) => {
                    tracing::warn!("cannot examine cache {}: {e}", dir.display());
                    None
                }
            }
        }))
}

/// The lock of `dir`, or `None` if a mount is using it or it is not a cache.
fn lock_unused(dir: &Path) -> io::Result<Option<File>> {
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
        // Somebody has just deleted it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        lock => lock?,
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    let is_cache = is_same_file(&lock, &lock_path)? && has_only_cache_entries(dir)?;
    Ok(is_cache.then_some(lock))
}

/// `None` if there is no state, or none that this version understands.
fn read_state(dir: &Path) -> Option<SavedState> {
    let json = fs::read(dir.join(STATE)).ok()?;
    serde_json::from_slice::<SavedState>(&json)
        .ok()
        .filter(|s| s.format == FORMAT)
}

/// Guards directories of other programs that happen to contain a file called `lock`.
fn has_only_cache_entries(dir: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if ![LOCK, CONTENT, STATE, PARTIAL_STATE, FINDER_METADATA]
            .iter()
            .any(|known| name == *known)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Deletes a cache directory whose lock the caller holds. An interrupted deletion leaves a cache
/// without state, and thus one that is deleted later: the state goes first and the lock last.
fn remove_cache(dir: &Path) -> io::Result<()> {
    let ignore_missing = |result: io::Result<()>| match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    for file in [STATE, PARTIAL_STATE, FINDER_METADATA] {
        ignore_missing(fs::remove_file(dir.join(file)))?;
    }
    ignore_missing(fs::remove_dir_all(dir.join(CONTENT)))?;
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

/// Number and total size of all non-directories at or below `path`, without following symlinks.
fn disk_usage(path: &Path) -> io::Result<(u64, u64)> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::read_dir(path)?.try_fold((0, 0), |(files, bytes), e| {
            let (more_files, more_bytes) = disk_usage(&e?.path())?;
            Ok((files + more_files, bytes + more_bytes))
        }),
        Ok(meta) => Ok((1, meta.len())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((0, 0)),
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

    fn location(revision: u64) -> Location {
        Location {
            uuid: "abc-123".into(),
            relative_url: "^/trunk".into(),
            revision,
        }
    }

    fn saved_dir(path: &str, age: Duration) -> SavedDir {
        SavedDir {
            path: path.into(),
            last_access: SystemTime::now() - age,
        }
    }

    /// Mounts and properly unmounts `location`, last used `age` ago, leaving one file of 3 bytes.
    fn unmounted(root: &Path, location: Location, evict_after: Duration, age: Duration) -> PathBuf {
        let (cache, _) = MountCache::open(root, &location).unwrap();
        fs::write(cache.content_dir().join("file"), "123").unwrap();
        let dir = cache.dir.clone();
        cache
            .keep(location, evict_after, vec![saved_dir("", age)])
            .unwrap();
        dir
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn remount_takes_over_the_content() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = unmounted(tmp.path(), location(7), 10 * MINUTE, MINUTE);

        let (other, dirs) = MountCache::open(tmp.path(), &location(8)).unwrap();
        assert_ne!(other.dir, dir);
        assert!(dirs.is_empty());

        let (reused, dirs) = MountCache::open(tmp.path(), &location(7)).unwrap();
        assert_eq!(reused.dir, dir);
        assert_eq!(dirs.len(), 1);
        assert!(reused.content_dir().join("file").exists());
        // In use, and without state in case of a crash.
        assert!(!dir.join(STATE).exists());
        let (second, dirs) = MountCache::open(tmp.path(), &location(7)).unwrap();
        assert_ne!(second.dir, dir);
        assert!(dirs.is_empty());
    }

    #[test]
    fn unused_caches_are_pruned_once_expired() {
        let tmp = tempfile::tempdir().unwrap();
        let prune = |idle| prune_unused(tmp.path(), idle).unwrap().caches;
        let recent = unmounted(tmp.path(), location(1), 10 * MINUTE, 5 * MINUTE);
        let expired = unmounted(tmp.path(), location(2), 10 * MINUTE, 15 * MINUTE);
        let forever = unmounted(tmp.path(), location(3), Duration::ZERO, 60 * MINUTE);
        assert_eq!(prune(None), 1);
        assert!(recent.exists() && !expired.exists() && forever.exists());
        assert_eq!(prune(Some(30 * MINUTE)), 1);
        assert!(recent.exists() && !forever.exists());
        assert_eq!(
            prune_unused(tmp.path(), Some(Duration::ZERO)).unwrap(),
            Removed {
                caches: 1,
                files: 1,
                bytes: 3
            }
        );
        assert!(!recent.exists());
    }

    #[test]
    fn unreadable_state_is_treated_like_a_crash() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = unmounted(tmp.path(), location(1), Duration::ZERO, MINUTE);
        fs::write(dir.join(STATE), "{").unwrap();
        let (cache, dirs) = MountCache::open(tmp.path(), &location(1)).unwrap();
        assert_ne!(cache.dir, dir);
        assert!(dirs.is_empty());
        assert_eq!(prune_unused(tmp.path(), None).unwrap().caches, 1);
        assert!(!dir.exists());
    }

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
            prune_unused(tmp.path(), None).unwrap(),
            Removed {
                caches: 2,
                files: 2,
                bytes: 10
            }
        );
        assert!(stale.iter().all(|d| !d.exists()));
        assert!(live.content_dir().is_dir());
        assert_eq!(prune_unused(tmp.path(), None).unwrap(), Removed::default());
    }

    #[test]
    fn missing_cache_dir_is_fine() {
        let tmp = tempfile::tempdir().unwrap();
        let pruned = prune_unused(&tmp.path().join("missing"), None).unwrap();
        assert_eq!(pruned, Removed::default());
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

        assert_eq!(prune_unused(root, None).unwrap(), Removed::default());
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
        assert_eq!(prune_unused(tmp.path(), None).unwrap().caches, 1);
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
        assert_eq!(prune_unused(tmp.path(), None).unwrap().caches, 2);
        assert!(broken.join(LOCK).exists());
    }

    #[test]
    fn concurrent_prune_never_takes_a_live_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let done = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    prune_unused(tmp.path(), None).unwrap();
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
