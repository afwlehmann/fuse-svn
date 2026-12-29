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
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::svn::{ExportDepth, SvnBackend, encode_url_path};
use crate::tree::{Ino, NodeKind, ROOT, Tree};

#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// Two fetches closer together than this count as one recursive scan.
    pub batch_window: Duration,
    /// Upper bound for the content size of an escalated subtree fetch.
    pub max_batch_bytes: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            batch_window: Duration::from_secs(2),
            max_batch_bytes: 256 * 1024 * 1024,
        }
    }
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
}

#[derive(Debug, Clone, Copy)]
struct DirInfo {
    state: DirState,
    last_access: Instant,
    open_files: u32,
}

#[derive(Default)]
struct Inner {
    dirs: HashMap<Ino, DirInfo>,
    last_fetch: Option<(Ino, Instant)>,
    handles: HashMap<u64, File>,
    next_handle: u64,
    next_tmp: u64,
}

impl Inner {
    fn state(&self, dir: Ino) -> DirState {
        self.dirs.get(&dir).map_or(DirState::Uncached, |d| d.state)
    }

    fn set_state(&mut self, dir: Ino, state: DirState, now: Instant) {
        let info = self.dirs.entry(dir).or_insert(DirInfo {
            state,
            last_access: now,
            open_files: 0,
        });
        info.state = state;
        info.last_access = now;
    }
}

pub struct ContentStore<B> {
    backend: B,
    tree: Arc<Tree>,
    base_url: String,
    revision: u64,
    cache_root: PathBuf,
    settings: Settings,
    inner: Mutex<Inner>,
    fetched: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<B: SvnBackend> ContentStore<B> {
    /// `cache_root` is wiped, so it must be dedicated to this mount.
    pub fn new(
        backend: B,
        tree: Arc<Tree>,
        base_url: String,
        revision: u64,
        cache_root: PathBuf,
        settings: Settings,
    ) -> Result<Self> {
        if cache_root.exists() {
            fs::remove_dir_all(&cache_root)
                .with_context(|| format!("cannot clear cache {}", cache_root.display()))?;
        }
        fs::create_dir_all(cache_root.join(".tmp"))?;
        Ok(ContentStore {
            backend,
            tree,
            base_url: base_url.trim_end_matches('/').to_owned(),
            revision,
            cache_root,
            settings,
            inner: Mutex::new(Inner::default()),
            fetched: Condvar::new(),
        })
    }

    pub fn tree(&self) -> &Tree {
        &self.tree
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

    /// Makes sure the files of directory `dir` are on disk, fetching them if needed.
    pub fn ensure_cached(&self, dir: Ino) -> Result<()> {
        let (plan, claimed) = {
            let mut inner = lock(&self.inner);
            loop {
                match inner.state(dir) {
                    DirState::Cached => {
                        inner.set_state(dir, DirState::Cached, Instant::now());
                        return Ok(());
                    }
                    DirState::Fetching => {
                        inner = self
                            .fetched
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
        drop(inner);
        self.fetched.notify_all();
        result
    }

    fn fetch(&self, plan: Plan, claimed: &[Ino]) -> Result<()> {
        let (root, depth) = match plan {
            Plan::DirFiles(d) => (d, ExportDepth::Files),
            Plan::Subtree(r) => (r, ExportDepth::Infinity),
        };
        let tmp_id = {
            let mut inner = lock(&self.inner);
            inner.next_tmp += 1;
            inner.next_tmp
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
        self.ensure_cached(dir)?;
        let file = File::open(self.cache_path(ino))
            .with_context(|| format!("cannot open cached /{}", self.tree.path(ino)))?;
        let mut inner = lock(&self.inner);
        inner.next_handle += 1;
        let fh = inner.next_handle;
        inner.handles.insert(fh, file);
        if let Some(info) = inner.dirs.get_mut(&dir) {
            info.open_files += 1;
            info.last_access = Instant::now();
        }
        Ok(fh)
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
            && let Some(info) = self
                .tree
                .get(ino)
                .and_then(|n| inner.dirs.get_mut(&n.parent))
        {
            info.open_files = info.open_files.saturating_sub(1);
            info.last_access = Instant::now();
        }
    }

    pub fn read_link(&self, ino: Ino) -> Result<PathBuf> {
        let node = self.tree.get(ino).context("no such inode")?;
        debug_assert_eq!(node.kind, NodeKind::Symlink);
        self.ensure_cached(node.parent)?;
        fs::read_link(self.cache_path(ino)).context("cannot read cached symlink")
    }

    /// Deletes the cached files of every directory that is idle since `idle_for` before
    /// `now` and has no open files. Returns the number of directories evicted.
    pub fn evict_idle(&self, now: Instant, idle_for: Duration) -> usize {
        let mut inner = lock(&self.inner);
        let idle: Vec<Ino> = inner
            .dirs
            .iter()
            .filter(|(_, i)| {
                i.state == DirState::Cached
                    && i.open_files == 0
                    && now.saturating_duration_since(i.last_access) >= idle_for
            })
            .map(|(d, _)| *d)
            .collect();
        for dir in &idle {
            // Holding the lock keeps a concurrent fetch of this directory out.
            inner.dirs.remove(dir);
            remove_dir_files(&self.cache_path(*dir), &self.cache_root);
        }
        idle.len()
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

/// Removes the files of `dir`, then `dir` and its ancestors up to `stop` while they are empty.
fn remove_dir_files(dir: &Path, stop: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| !t.is_dir()) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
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
                let n = store.evict_idle(Instant::now(), idle_for);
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
            batch_window: Duration::from_secs(2),
            max_batch_bytes: 1000,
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
