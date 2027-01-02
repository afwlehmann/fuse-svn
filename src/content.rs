//! On-demand content cache: batching, de-duplication and eviction.
//!
//! Content is fetched per *directory*: the first access to any file fetches all files of
//! its directory in a single `svn export`. When accesses hop between neighbouring
//! directories (a recursive scan such as `grep -r`), the fetch is escalated to a whole
//! subtree. Cached content is immutable (the revision is pinned) and is deleted again once
//! a directory has been idle for the configured time.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::svn::{ExportDepth, SvnBackend, encode_url_path};
use crate::tree::{Ino, NodeKind, ROOT, Tree};

#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// Two fetches closer together than this count as one recursive scan.
    pub batch_window: Duration,
    /// Upper bound for the content size of an escalated subtree fetch.
    pub max_batch_bytes: u64,
    /// Idle time after which the content of a directory expires; zero means never.
    pub evict_after: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            batch_window: Duration::from_secs(2),
            max_batch_bytes: 256 * 1024 * 1024,
            evict_after: Duration::from_secs(600),
        }
    }
}

/// Usage figures of a mount. Counters start at zero with the mount.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    /// Directories, files (including symlinks) and content bytes of the mounted revision.
    pub dirs_total: u64,
    pub files_total: u64,
    pub bytes_total: u64,
    /// The part of the above that is cached right now.
    pub dirs_cached: u64,
    pub files_cached: u64,
    pub bytes_cached: u64,
    pub open_files: u64,
    /// Accesses served from the cache.
    pub hits: u64,
    /// Accesses that had to fetch, or wait for a fetch.
    pub misses: u64,
    /// Number of `svn export` runs, including failed ones.
    pub exports: u64,
    pub bytes_fetched: u64,
    pub dirs_evicted: u64,
    pub bytes_evicted: u64,
}

/// What an eviction freed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evicted {
    pub dirs: u64,
    pub files: u64,
    pub bytes: u64,
    /// Cached directories that were kept because of open files.
    pub dirs_in_use: u64,
}

/// A cached directory, as remembered from one mount to the next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDir {
    /// Relative to the mount root, which itself is `""`.
    pub path: String,
    pub last_access: SystemTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Fetch only the files directly inside this directory.
    DirFiles(Ino),
    /// Fetch this directory with everything below it.
    Subtree(Ino),
}

/// Decides how to satisfy a request for the content of directory `target`.
///
/// `previous` is the directory fetched last and how long ago that was. A fetch right after
/// one of a sibling or parent directory looks like a recursive scan, so the whole
/// neighbourhood is fetched at once, as long as its uncached part stays below `max_bytes`.
pub fn plan(
    tree: &Tree,
    settings: &Settings,
    previous: Option<(Ino, Duration)>,
    target: Ino,
    is_uncached: impl Fn(Ino) -> bool,
) -> Plan {
    let parent_of = |i: Ino| tree.get(i).map_or(ROOT, |n| n.parent);
    let scan_root = previous
        .filter(|(_, age)| *age <= settings.batch_window)
        .and_then(|(prev, _)| {
            if target == ROOT || prev == target {
                None
            } else if parent_of(prev) == parent_of(target) {
                Some(parent_of(target))
            } else if parent_of(target) == prev {
                Some(target)
            } else {
                None
            }
        });
    match scan_root {
        Some(root) => {
            let bytes: u64 = tree
                .subtree_dirs(root)
                .into_iter()
                .filter(|d| is_uncached(*d))
                .map(|d| tree.dir_bytes(d))
                .sum();
            if bytes <= settings.max_batch_bytes {
                Plan::Subtree(root)
            } else {
                Plan::DirFiles(target)
            }
        }
        None => Plan::DirFiles(target),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirState {
    Uncached,
    Fetching,
    Cached,
    /// Its files are being deleted; accesses wait and then fetch again.
    Evicting,
}

#[derive(Debug, Clone, Copy)]
struct DirInfo {
    state: DirState,
    last_access: Instant,
    /// Open handles plus accesses in progress; a pinned directory is never evicted.
    pins: u32,
}

/// Number and size of a set of directories, according to the tree.
#[derive(Debug, Clone, Copy)]
struct Usage {
    dirs: u64,
    files: u64,
    bytes: u64,
}

impl Usage {
    fn of(tree: &Tree, dirs: &[Ino]) -> Usage {
        Usage {
            dirs: dirs.len() as u64,
            files: dirs.iter().map(|d| tree.files_in(*d).len() as u64).sum(),
            bytes: dirs.iter().map(|d| tree.dir_bytes(*d)).sum(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Counters {
    hits: u64,
    misses: u64,
    exports: u64,
    bytes_fetched: u64,
    dirs_evicted: u64,
    bytes_evicted: u64,
}

#[derive(Default)]
struct Inner {
    dirs: HashMap<Ino, DirInfo>,
    last_fetch: Option<(Ino, Instant)>,
    handles: HashMap<u64, File>,
    next_handle: u64,
    counters: Counters,
}

impl Inner {
    fn state(&self, dir: Ino) -> DirState {
        self.dirs.get(&dir).map_or(DirState::Uncached, |d| d.state)
    }

    fn set_state(&mut self, dir: Ino, state: DirState, now: Instant) {
        let info = self.dirs.entry(dir).or_insert(DirInfo {
            state,
            last_access: now,
            pins: 0,
        });
        info.state = state;
        info.last_access = now;
    }

    fn pin(&mut self, dir: Ino) {
        if let Some(info) = self.dirs.get_mut(&dir) {
            info.pins += 1;
            info.last_access = Instant::now();
        }
    }

    fn unpin(&mut self, dir: Ino) {
        if let Some(info) = self.dirs.get_mut(&dir) {
            info.pins = info.pins.saturating_sub(1);
            info.last_access = Instant::now();
        }
    }
}

pub struct ContentStore<B> {
    backend: B,
    tree: Arc<Tree>,
    base_url: String,
    revision: u64,
    cache_root: PathBuf,
    settings: Settings,
    total: Usage,
    inner: Mutex<Inner>,
    /// Signalled when directories leave the state Fetching or Evicting.
    settled: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<B: SvnBackend> ContentStore<B> {
    /// `cache_root` must be dedicated to this mount. Content that it holds already is only used
    /// after [`ContentStore::restore`].
    pub fn new(
        backend: B,
        tree: Arc<Tree>,
        base_url: String,
        revision: u64,
        cache_root: PathBuf,
        settings: Settings,
    ) -> Result<Self> {
        let tmp = cache_root.join(".tmp");
        if tmp.exists() {
            fs::remove_dir_all(&tmp).with_context(|| format!("cannot clear {}", tmp.display()))?;
        }
        fs::create_dir_all(&tmp)?;
        let total = Usage::of(&tree, &tree.subtree_dirs(ROOT));
        Ok(ContentStore {
            backend,
            tree,
            base_url: base_url.trim_end_matches('/').to_owned(),
            revision,
            cache_root,
            settings,
            total,
            inner: Mutex::new(Inner::default()),
            settled: Condvar::new(),
        })
    }

    pub fn tree(&self) -> &Tree {
        &self.tree
    }

    /// Takes over the content that an earlier mount of the same revision has left behind, as far as
    /// it is complete and has not expired. The rest is deleted.
    pub fn restore(&self, saved: &[SavedDir]) {
        let (now, wall_now) = (Instant::now(), SystemTime::now());
        let evict_after = self.settings.evict_after;
        let mut inner = lock(&self.inner);
        for SavedDir { path, last_access } in saved {
            let Some(dir) = self.tree.find_dir(path) else {
                continue;
            };
            let idle = wall_now.duration_since(*last_access).unwrap_or_default();
            let is_expired = !evict_after.is_zero() && idle >= evict_after;
            if is_expired || !self.is_complete(dir) {
                let path = self.cache_path(dir);
                remove_files(&path);
                remove_empty_dirs(&path, &self.cache_root);
            } else {
                // `Instant` may be unable to represent times before the last boot.
                let last_access = now.checked_sub(idle).unwrap_or(now);
                inner.set_state(dir, DirState::Cached, last_access);
            }
        }
    }

    /// Whether all files of `dir` are in the cache, judging by their type and size.
    fn is_complete(&self, dir: Ino) -> bool {
        self.tree.files_in(dir).into_iter().all(|file| {
            let Ok(found) = fs::symlink_metadata(self.cache_path(file)) else {
                return false;
            };
            self.tree.get(file).is_some_and(|node| match node.kind {
                NodeKind::Symlink => found.is_symlink(),
                _ => found.is_file() && found.len() == node.size,
            })
        })
    }

    /// The cached directories, for [`ContentStore::restore`] in a later mount.
    pub fn saved_dirs(&self) -> Vec<SavedDir> {
        let (now, wall_now) = (Instant::now(), SystemTime::now());
        lock(&self.inner)
            .dirs
            .iter()
            .filter(|(_, i)| i.state == DirState::Cached)
            .map(|(dir, i)| SavedDir {
                path: self.tree.path(*dir),
                last_access: wall_now - now.saturating_duration_since(i.last_access),
            })
            .collect()
    }

    pub fn stats(&self) -> Stats {
        let (cached, open_files, counters) = {
            let inner = lock(&self.inner);
            let cached: Vec<Ino> = inner
                .dirs
                .iter()
                .filter(|(_, i)| i.state == DirState::Cached)
                .map(|(d, _)| *d)
                .collect();
            (cached, inner.handles.len() as u64, inner.counters)
        };
        let cached = Usage::of(&self.tree, &cached);
        Stats {
            dirs_total: self.total.dirs,
            files_total: self.total.files,
            bytes_total: self.total.bytes,
            dirs_cached: cached.dirs,
            files_cached: cached.files,
            bytes_cached: cached.bytes,
            open_files,
            hits: counters.hits,
            misses: counters.misses,
            exports: counters.exports,
            bytes_fetched: counters.bytes_fetched,
            dirs_evicted: counters.dirs_evicted,
            bytes_evicted: counters.bytes_evicted,
        }
    }

    pub fn cache_path(&self, ino: Ino) -> PathBuf {
        self.cache_root.join(self.tree.path(ino))
    }

    fn url_of(&self, dir: Ino) -> String {
        match self.tree.path(dir).as_str() {
            "" => self.base_url.clone(),
            p => format!("{}/{}", self.base_url, encode_url_path(p)),
        }
    }

    /// Marks directory `dir` as recently used (keeps it from being evicted).
    pub fn touch(&self, dir: Ino) {
        if let Some(info) = lock(&self.inner).dirs.get_mut(&dir) {
            info.last_access = Instant::now();
        }
    }

    /// Makes sure the files of directory `dir` are on disk, fetching them if needed, and
    /// pins it against eviction. On success the caller must `unpin` it eventually.
    fn pin_cached(&self, dir: Ino) -> Result<()> {
        let (plan, claimed) = {
            let mut inner = lock(&self.inner);
            if inner.state(dir) == DirState::Cached {
                inner.counters.hits += 1;
            } else {
                inner.counters.misses += 1;
            }
            loop {
                match inner.state(dir) {
                    DirState::Cached => {
                        inner.pin(dir);
                        return Ok(());
                    }
                    DirState::Fetching | DirState::Evicting => {
                        inner = self
                            .settled
                            .wait(inner)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    DirState::Uncached => break,
                }
            }
            let now = Instant::now();
            let previous = inner.last_fetch.map(|(d, at)| (d, now.duration_since(at)));
            let plan = plan(&self.tree, &self.settings, previous, dir, |d| {
                inner.state(d) == DirState::Uncached
            });
            let claimed: Vec<Ino> = match plan {
                Plan::DirFiles(d) => vec![d],
                Plan::Subtree(root) => self
                    .tree
                    .subtree_dirs(root)
                    .into_iter()
                    .filter(|d| inner.state(*d) == DirState::Uncached)
                    .collect(),
            };
            for d in &claimed {
                inner.set_state(*d, DirState::Fetching, now);
            }
            inner.last_fetch = Some((dir, now));
            (plan, claimed)
        };

        let result = self.fetch(plan, &claimed);
        // A subtree export also transfers directories that are cached already.
        let bytes = match plan {
            Plan::DirFiles(d) => self.tree.dir_bytes(d),
            Plan::Subtree(root) => Usage::of(&self.tree, &self.tree.subtree_dirs(root)).bytes,
        };

        let mut inner = lock(&self.inner);
        let now = Instant::now();
        let outcome = if result.is_ok() {
            DirState::Cached
        } else {
            DirState::Uncached
        };
        for d in &claimed {
            inner.set_state(*d, outcome, now);
        }
        if result.is_ok() {
            inner.counters.bytes_fetched += bytes;
            inner.pin(dir);
        }
        drop(inner);
        self.settled.notify_all();
        result
    }

    fn fetch(&self, plan: Plan, claimed: &[Ino]) -> Result<()> {
        let (root, depth) = match plan {
            Plan::DirFiles(d) => (d, ExportDepth::Files),
            Plan::Subtree(r) => (r, ExportDepth::Infinity),
        };
        let tmp_id = {
            let mut inner = lock(&self.inner);
            inner.counters.exports += 1;
            inner.counters.exports
        };
        let tmp = self.cache_root.join(".tmp").join(tmp_id.to_string());
        let export_dir = tmp.join("export");
        let result = self
            .backend
            .export(&self.url_of(root), self.revision, depth, &export_dir)
            .and_then(|()| {
                let root_path = self.tree.path(root);
                claimed.iter().try_for_each(|d| {
                    let rel = self.tree.path(*d);
                    let rel = rel
                        .strip_prefix(&root_path)
                        .unwrap_or(&rel)
                        .trim_start_matches('/');
                    // Eviction removes empty parent directories; the lock keeps it from doing
                    // so between creating the directory and filling it.
                    let _inner = lock(&self.inner);
                    install_files(&export_dir.join(rel), &self.cache_path(*d))
                        .with_context(|| format!("cannot install files of /{}", self.tree.path(*d)))
                })
            });
        let _ = fs::remove_dir_all(&tmp);
        result
    }

    /// Opens a file for reading, fetching its directory first. Returns a handle for [`read`].
    pub fn open(&self, ino: Ino) -> Result<u64> {
        let node = self.tree.get(ino).context("no such inode")?;
        let dir = node.parent;
        self.pin_cached(dir)?;
        let file = File::open(self.cache_path(ino))
            .with_context(|| format!("cannot open cached /{}", self.tree.path(ino)));
        let mut inner = lock(&self.inner);
        match file {
            Ok(file) => {
                // The pin is kept until `release`.
                inner.next_handle += 1;
                let fh = inner.next_handle;
                inner.handles.insert(fh, file);
                Ok(fh)
            }
            Err(e) => {
                inner.unpin(dir);
                Err(e)
            }
        }
    }

    pub fn read(&self, fh: u64, offset: u64, size: usize) -> io::Result<Vec<u8>> {
        let file = lock(&self.inner)
            .handles
            .get(&fh)
            .map(File::try_clone)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EBADF))??;
        let mut buf = vec![0; size];
        let mut filled = 0;
        while filled < size {
            let n = file.read_at(&mut buf[filled..], offset + filled as u64)?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        buf.truncate(filled);
        Ok(buf)
    }

    pub fn release(&self, ino: Ino, fh: u64) {
        let mut inner = lock(&self.inner);
        if inner.handles.remove(&fh).is_some()
            && let Some(node) = self.tree.get(ino)
        {
            inner.unpin(node.parent);
        }
    }

    pub fn read_link(&self, ino: Ino) -> Result<PathBuf> {
        let node = self.tree.get(ino).context("no such inode")?;
        debug_assert_eq!(node.kind, NodeKind::Symlink);
        self.pin_cached(node.parent)?;
        let target = fs::read_link(self.cache_path(ino)).context("cannot read cached symlink");
        lock(&self.inner).unpin(node.parent);
        target
    }

    /// Frees content that is idle for `idle_for`, by default for the configured idle time.
    pub fn prune(&self, idle_for: Option<Duration>) -> Evicted {
        let evict_after = self.settings.evict_after;
        match idle_for.or((!evict_after.is_zero()).then_some(evict_after)) {
            Some(idle_for) => self.evict_idle(Instant::now(), idle_for),
            None => Evicted::default(),
        }
    }

    /// Deletes the cached files of every directory that is idle since `idle_for` before
    /// `now` and has no open files.
    pub fn evict_idle(&self, now: Instant, idle_for: Duration) -> Evicted {
        let mut inner = lock(&self.inner);
        let dirs_in_use = inner
            .dirs
            .values()
            .filter(|i| i.state == DirState::Cached && i.pins > 0)
            .count() as u64;
        let idle: Vec<Ino> = inner
            .dirs
            .iter_mut()
            .filter(|(_, i)| {
                i.state == DirState::Cached
                    && i.pins == 0
                    && now.saturating_duration_since(i.last_access) >= idle_for
            })
            .map(|(d, i)| {
                i.state = DirState::Evicting;
                *d
            })
            .collect();
        drop(inner);
        for dir in &idle {
            let path = self.cache_path(*dir);
            let bytes = self.tree.dir_bytes(*dir);
            // Without the lock, so that a large eviction does not stall other accesses.
            remove_files(&path);
            let mut inner = lock(&self.inner);
            // With the lock, so that no fetch is installing files below these directories.
            remove_empty_dirs(&path, &self.cache_root);
            inner.dirs.remove(dir);
            inner.counters.dirs_evicted += 1;
            inner.counters.bytes_evicted += bytes;
            drop(inner);
            self.settled.notify_all();
        }
        let Usage { dirs, files, bytes } = Usage::of(&self.tree, &idle);
        Evicted {
            dirs,
            files,
            bytes,
            dirs_in_use,
        }
    }
}

/// Moves all non-directory entries of `src` into `dst`.
fn install_files(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    let entries = match fs::read_dir(src) {
        Ok(e) => e,
        // A directory without files may not have been exported at all.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            fs::rename(entry.path(), dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Removes all non-directory entries of `dir`.
fn remove_files(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| !t.is_dir()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Removes `dir` and its ancestors up to `stop` while they are empty.
fn remove_empty_dirs(dir: &Path, stop: &Path) {
    let mut cur = Some(dir);
    while let Some(d) = cur.filter(|d| *d != stop && d.starts_with(stop)) {
        if fs::remove_dir(d).is_err() {
            break;
        }
        cur = d.parent();
    }
}

/// Background thread that periodically evicts idle directories; stops when dropped.
pub struct Reaper {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Reaper {
    pub fn spawn<B: SvnBackend + 'static>(
        store: Arc<ContentStore<B>>,
        idle_for: Duration,
    ) -> Reaper {
        let (stop, rx) = mpsc::channel::<()>();
        let interval = (idle_for / 4).max(Duration::from_millis(100));
        let thread = thread::spawn(move || {
            while matches!(
                rx.recv_timeout(interval),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                let n = store.evict_idle(Instant::now(), idle_for).dirs;
                if n > 0 {
                    tracing::debug!("evicted {n} idle directories");
                }
            }
        });
        Reaper {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::sample;

    fn settings() -> Settings {
        Settings {
            max_batch_bytes: 1000,
            ..Settings::default()
        }
    }

    fn dirs(t: &Tree) -> (Ino, Ino, Ino) {
        let src = t.lookup(ROOT, "src").unwrap();
        let lib = t.lookup(src, "lib").unwrap();
        (ROOT, src, lib)
    }

    #[test]
    fn first_fetch_is_single_directory() {
        let t = sample();
        let (_, src, _) = dirs(&t);
        assert_eq!(
            plan(&t, &settings(), None, src, |_| true),
            Plan::DirFiles(src)
        );
    }

    #[test]
    fn descending_escalates_to_subtree_of_target() {
        let t = sample();
        let (_, src, lib) = dirs(&t);
        let prev = Some((src, Duration::from_millis(10)));
        assert_eq!(
            plan(&t, &settings(), prev, lib, |_| true),
            Plan::Subtree(lib)
        );
    }

    #[test]
    fn sibling_escalates_to_parent_subtree() {
        let t = Tree::build(
            &[
                crate::tree::tests::entry("a", crate::svn::EntryKind::Dir, 0),
                crate::tree::tests::entry("b", crate::svn::EntryKind::Dir, 0),
            ],
            &Default::default(),
            std::time::UNIX_EPOCH,
        );
        let a = t.lookup(ROOT, "a").unwrap();
        let b = t.lookup(ROOT, "b").unwrap();
        let prev = Some((a, Duration::from_millis(10)));
        assert_eq!(
            plan(&t, &settings(), prev, b, |_| true),
            Plan::Subtree(ROOT)
        );
    }

    #[test]
    fn stale_previous_fetch_does_not_escalate() {
        let t = sample();
        let (_, src, lib) = dirs(&t);
        let prev = Some((src, Duration::from_secs(60)));
        assert_eq!(
            plan(&t, &settings(), prev, lib, |_| true),
            Plan::DirFiles(lib)
        );
    }

    #[test]
    fn oversized_subtree_falls_back_to_directory() {
        let t = sample();
        let (_, src, lib) = dirs(&t);
        let tiny = Settings {
            max_batch_bytes: 1,
            ..settings()
        };
        let prev = Some((src, Duration::from_millis(10)));
        assert_eq!(plan(&t, &tiny, prev, lib, |_| true), Plan::DirFiles(lib));
    }

    #[test]
    fn already_cached_directories_do_not_count_towards_budget() {
        let t = sample();
        let (_, src, lib) = dirs(&t);
        let tiny = Settings {
            max_batch_bytes: 1,
            ..settings()
        };
        let prev = Some((src, Duration::from_millis(10)));
        assert_eq!(plan(&t, &tiny, prev, lib, |_| false), Plan::Subtree(lib));
    }
}
