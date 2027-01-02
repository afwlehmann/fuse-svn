//! On-demand content cache: batching, de-duplication and eviction.
//!
//! Content is fetched per *directory*: the first access to any file fetches all files of
//! its directory in a single `svn export`. When fetches follow each other like those of a
//! recursive scan such as `grep -r`, in whatever order it visits the directories, they are
//! escalated to ever larger subtrees. Cached content is immutable (the revision is pinned)
//! and is deleted again once a directory has been idle for the configured time.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::svn::{ExportDepth, SvnBackend, encode_url_path};
use crate::tree::{Ino, NodeKind, ROOT, Tree};

#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// A fetch this soon after the previous one has ended, or after the last use of what that
    /// one has fetched, continues the same scan. Zero turns escalation off.
    pub batch_window: Duration,
    /// Upper bound for the content size of an escalated subtree fetch, including content that
    /// is cached already and transferred again.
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
    /// Cached directories that were kept because of open files or a running fetch.
    pub dirs_in_use: u64,
}

/// What [`ContentStore::fetch_ahead`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetched {
    /// The directory, relative to the mount root, which itself is `""`.
    pub dir: String,
    pub files: u64,
    pub bytes: u64,
    /// What was cached already, or fetched by somebody else meanwhile.
    pub files_cached: u64,
    pub bytes_cached: u64,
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

/// Each unit of evidence doubles the number of directories that a fetch may cover. A step that
/// looks like part of a recursive scan counts more than one that merely comes soon after the
/// previous fetch. The latter still counts, so that no order of traversal, not even a random or
/// parallel one, needs more than a logarithmic number of fetches (within `max_batch_bytes`).
const EVIDENCE_OF_SCAN_STEP: u32 = 3;
const EVIDENCE_OF_OTHER_STEP: u32 = 1;
const MAX_EVIDENCE: u32 = 32;

/// Downloading this many bytes again is as bad as one more `svn export`.
const EXPORT_COST: u64 = 1024 * 1024;

/// What a series of fetches in quick succession tells about the access pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scan {
    /// The directory requested last.
    target: Ino,
    /// The deepest directory that contains all requested ones.
    scope: Ino,
    evidence: u32,
    /// Directories with files that were fetched so far.
    dirs_fetched: u64,
}

impl Scan {
    pub fn start(target: Ino) -> Scan {
        Scan {
            target,
            scope: target,
            evidence: 0,
            dirs_fetched: 0,
        }
    }

    /// The scan after `target` turned out to be the next directory to fetch.
    pub fn step(self, tree: &Tree, target: Ino, is_uncached: impl Fn(Ino) -> bool) -> Scan {
        let evidence = if target == self.target {
            0
        } else if is_scan_step(tree, self.target, target, is_uncached) {
            EVIDENCE_OF_SCAN_STEP
        } else {
            EVIDENCE_OF_OTHER_STEP
        };
        Scan {
            target,
            scope: common_ancestor(tree, self.scope, target),
            evidence: (self.evidence + evidence).min(MAX_EVIDENCE),
            ..self
        }
    }

    fn fetched(self, dirs: u64) -> Scan {
        Scan {
            dirs_fetched: self.dirs_fetched + dirs,
            ..self
        }
    }
}

fn common_ancestor(tree: &Tree, a: Ino, b: Ino) -> Ino {
    let above_a: Vec<Ino> = tree.ancestors(a).collect();
    tree.ancestors(b)
        .find(|i| above_a.contains(i))
        .unwrap_or(ROOT)
}

/// Whether a recursive scan would proceed from directory `prev` to `target`.
fn is_scan_step(tree: &Tree, prev: Ino, target: Ino, is_uncached: impl Fn(Ino) -> bool) -> bool {
    let is_done = |d: Ino| !is_uncached(d) || tree.files_in(d).is_empty();
    let common = common_ancestor(tree, prev, target);
    // Descending.
    if common == prev {
        return true;
    }
    let parent_of = |i: Ino| tree.get(i).map_or(ROOT, |n| n.parent);
    let (prev_parent, target_parent) = (parent_of(prev), parent_of(target));
    if target != ROOT && prev_parent == target_parent {
        return true;
    }
    // Depth-first scans only leave a directory once everything below it is done.
    let left = tree.ancestors(prev).take_while(|i| *i != common).last();
    if left.is_some_and(|d| tree.subtree_dirs(d).into_iter().all(is_done)) {
        return true;
    }
    // Breadth-first scans do all siblings, and have done the level above.
    target != ROOT && is_done(target_parent) && tree.dirs_in(prev_parent).all(is_done)
}

/// Decides how to satisfy a request for the content of the directory that `scan` arrived at.
///
/// Picks the largest enclosing subtree with at most as many uncached directories as the evidence
/// for a recursive scan justifies. Outside the scope of the scan, where it may never get to, that
/// is at most as many as it has fetched so far. The whole subtree, including what is cached
/// already, stays within `max_batch_bytes`.
pub fn plan(
    tree: &Tree,
    settings: &Settings,
    scan: &Scan,
    is_uncached: impl Fn(Ino) -> bool,
) -> Plan {
    let mut best = Plan::DirFiles(scan.target);
    let mut best_new_dirs = 1;
    let mut budget = 1u64 << scan.evidence;
    let (mut new_dirs, mut new_bytes, mut cached_bytes) = (0u64, 0u64, 0u64);
    let mut below = None;
    for root in tree.ancestors(scan.target) {
        // What `root` adds to the subtree looked at before.
        let mut pending = vec![root];
        while let Some(dir) = pending.pop() {
            let bytes = tree.dir_bytes(dir);
            if !is_uncached(dir) {
                cached_bytes += bytes;
            } else if !tree.files_in(dir).is_empty() {
                new_dirs += 1;
                new_bytes += bytes;
            }
            if new_dirs > budget || new_bytes + cached_bytes > settings.max_batch_bytes {
                return best;
            }
            pending.extend(tree.dirs_in(dir).filter(|d| Some(*d) != below));
        }
        // As much again as the new content, plus what the saved exports are worth.
        let refetch_limit = new_bytes.saturating_add(budget.saturating_mul(EXPORT_COST));
        if new_dirs > best_new_dirs && cached_bytes <= refetch_limit {
            best = Plan::Subtree(root);
            best_new_dirs = new_dirs;
        }
        if root == scan.scope {
            budget = budget.min(scan.dirs_fetched);
        }
        below = Some(root);
    }
    best
}

/// A subtree above the batch limit is only split into exports of at least this fraction of the
/// limit on average; otherwise a directory with thousands of small ones would need as many exports.
const MIN_BATCH_FRACTION: u64 = 16;

const UNMOUNTING: &str = "the filesystem is being unmounted";

/// How to fetch a directory with everything below it.
#[derive(Debug, Clone, Copy, Default)]
struct SubtreePlan {
    bytes: u64,
    exports: u64,
    cost: u64,
    /// With a single export, rather than its files and each child on their own.
    is_whole: bool,
}

/// Exports that together fetch all `is_missing` directories at or below `root`.
///
/// Weighs the number of exports against what would be downloaded although it is not missing.
/// Exports above `max_bytes` are split up where that does not take too many: this way, others
/// wait less for a directory, and less is lost if an export fails.
pub fn plan_fetch(
    tree: &Tree,
    root: Ino,
    max_bytes: u64,
    is_missing: impl Fn(Ino) -> bool,
) -> Vec<Plan> {
    let mut plans: HashMap<Ino, SubtreePlan> = HashMap::new();
    // Children before parents, so that an entry holds the sum of the children when it is visited.
    for dir in tree.subtree_dirs(root).into_iter().rev() {
        let children = plans.remove(&dir).unwrap_or_default();
        let own_bytes = tree.dir_bytes(dir);
        let bytes = children.bytes.saturating_add(own_bytes);
        let (own_exports, own_cost) = if is_missing(dir) {
            (1, EXPORT_COST.saturating_add(own_bytes))
        } else {
            (0, 0)
        };
        let split = SubtreePlan {
            bytes,
            exports: children.exports + own_exports,
            cost: children.cost.saturating_add(own_cost),
            is_whole: false,
        };
        let whole = SubtreePlan {
            bytes,
            exports: 1,
            cost: EXPORT_COST.saturating_add(bytes),
            is_whole: true,
        };
        let is_too_large =
            bytes > max_bytes && split.exports <= bytes / (max_bytes / MIN_BATCH_FRACTION).max(1);
        let plan = if split.exports <= 1 || split.cost < whole.cost || is_too_large {
            split
        } else {
            whole
        };
        plans.insert(dir, plan);
        if let Some(node) = tree.get(dir).filter(|_| dir != root) {
            let siblings = plans.entry(node.parent).or_default();
            siblings.bytes = siblings.bytes.saturating_add(plan.bytes);
            siblings.exports += plan.exports;
            siblings.cost = siblings.cost.saturating_add(plan.cost);
        }
    }

    let mut exports = Vec::new();
    let mut pending = vec![root];
    while let Some(dir) = pending.pop() {
        let Some(plan) = plans.get(&dir).filter(|p| p.exports > 0) else {
            continue;
        };
        if plan.is_whole {
            exports.push(Plan::Subtree(dir));
            continue;
        }
        if is_missing(dir) {
            exports.push(Plan::DirFiles(dir));
        }
        let children = tree.get(dir).map_or(&[][..], |n| &n.children);
        // Files have no plan.
        pending.extend(children.iter().rev().map(|(_, child)| *child));
    }
    exports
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
    /// The fetch that brought its content, zero if an earlier mount did.
    fetch_id: u64,
}

/// The scan that the next fetch may continue.
#[derive(Debug, Clone, Copy)]
struct RecentScan {
    scan: Scan,
    /// Its latest fetch.
    fetch_id: u64,
    /// When that fetch ended or its content was used last.
    last_activity: Instant,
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
    recent_scan: Option<RecentScan>,
    last_fetch_id: u64,
    fetches_running: u32,
    handles: HashMap<u64, File>,
    next_handle: u64,
    counters: Counters,
    is_cancelled: bool,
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
            fetch_id: 0,
        });
        info.state = state;
        info.last_access = now;
    }

    fn pin(&mut self, dir: Ino) {
        if let Some(info) = self.dirs.get_mut(&dir) {
            info.pins += 1;
            self.note_use(dir);
        }
    }

    fn note_use(&mut self, dir: Ino) {
        let now = Instant::now();
        if let Some(info) = self.dirs.get_mut(&dir) {
            info.last_access = now;
            // A scan that is busy reading what it has fetched is still going on.
            if let Some(recent) = &mut self.recent_scan
                && recent.fetch_id == info.fetch_id
            {
                recent.last_activity = now;
            }
        }
    }

    /// The scan that a fetch of `target` belongs to.
    fn scan_to(&self, tree: &Tree, batch_window: Duration, target: Ino) -> Scan {
        self.recent_scan
            .filter(|r| {
                !batch_window.is_zero()
                    && (self.fetches_running > 0 || r.last_activity.elapsed() <= batch_window)
            })
            .map_or(Scan::start(target), |r| {
                r.scan
                    .step(tree, target, |d| self.state(d) == DirState::Uncached)
            })
    }

    fn unpin(&mut self, dir: Ino) {
        if let Some(info) = self.dirs.get_mut(&dir) {
            info.pins = info.pins.saturating_sub(1);
            self.note_use(dir);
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
            let scan = inner.scan_to(&self.tree, self.settings.batch_window, dir);
            let plan = plan(&self.tree, &self.settings, &scan, |d| {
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
            inner.last_fetch_id += 1;
            inner.fetches_running += 1;
            let fetch_id = inner.last_fetch_id;
            for d in &claimed {
                inner.set_state(*d, DirState::Fetching, now);
                if let Some(info) = inner.dirs.get_mut(d) {
                    info.fetch_id = fetch_id;
                }
            }
            let has_files = |d: &&Ino| !self.tree.files_in(**d).is_empty();
            inner.recent_scan = Some(RecentScan {
                scan: scan.fetched(claimed.iter().filter(has_files).count() as u64),
                fetch_id,
                last_activity: now,
            });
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
        inner.fetches_running -= 1;
        if result.is_ok() {
            inner.counters.bytes_fetched += bytes;
            if let Some(recent) = &mut inner.recent_scan {
                recent.last_activity = now;
            }
            inner.pin(dir);
        } else {
            // Start over with single directories, in case only a part of a subtree is unreadable.
            inner.recent_scan = None;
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

    /// Makes sure that everything in `scope` is cached, with as many exports as that takes. Nothing
    /// of it is evicted before this returns; from then on it counts as just used. What was fetched
    /// before a failure stays cached. Gives up before the next export once `is_abandoned`.
    pub fn fetch_ahead(&self, scope: Plan, is_abandoned: impl Fn() -> bool) -> Result<Fetched> {
        let (dir, dirs) = match scope {
            Plan::DirFiles(dir) => (dir, vec![dir]),
            Plan::Subtree(dir) => (dir, self.tree.subtree_dirs(dir)),
        };
        // A directory without files needs no fetch.
        let wanted: Vec<Ino> = dirs
            .into_iter()
            .filter(|d| !self.tree.files_in(*d).is_empty())
            .collect();
        let total = Usage::of(&self.tree, &wanted);
        let mut missing: HashSet<Ino> = wanted.iter().copied().collect();
        let fetched = self.fetch_missing(dir, &mut missing, is_abandoned);
        let mut inner = lock(&self.inner);
        for d in wanted.iter().filter(|d| !missing.contains(d)) {
            inner.unpin(*d);
        }
        drop(inner);
        let Usage { files, bytes, .. } = Usage::of(&self.tree, &fetched?);
        Ok(Fetched {
            dir: self.tree.path(dir),
            files,
            bytes,
            files_cached: total.files - files,
            bytes_cached: total.bytes - bytes,
        })
    }

    /// Pins all `missing` directories, which are at or below `dir`, and removes them from the set
    /// as they turn out to be cached or are fetched. Returns those that it has fetched.
    fn fetch_missing(
        &self,
        dir: Ino,
        missing: &mut HashSet<Ino>,
        is_abandoned: impl Fn() -> bool,
    ) -> Result<Vec<Ino>> {
        let mut fetched = Vec::new();
        loop {
            ensure!(!is_abandoned(), "nobody waits for the fetch any more");
            let Some((plan, claimed)) = self.claim_missing(dir, missing)? else {
                return Ok(fetched);
            };
            let result = self.fetch(plan, &claimed);
            let mut inner = lock(&self.inner);
            let now = Instant::now();
            for d in &claimed {
                if result.is_ok() {
                    inner.set_state(*d, DirState::Cached, now);
                    if missing.remove(d) {
                        inner.pin(*d);
                    }
                } else {
                    inner.set_state(*d, DirState::Uncached, now);
                }
            }
            if result.is_ok() {
                inner.counters.bytes_fetched += match plan {
                    Plan::DirFiles(d) => self.tree.dir_bytes(d),
                    Plan::Subtree(root) => {
                        Usage::of(&self.tree, &self.tree.subtree_dirs(root)).bytes
                    }
                };
            }
            let is_cancelled = inner.is_cancelled;
            drop(inner);
            self.settled.notify_all();
            if result.is_err() {
                ensure!(!is_cancelled, UNMOUNTING);
            }
            result?;
            fetched.extend(claimed);
        }
    }

    /// Claims the directories of the next export for [`ContentStore::fetch_missing`]; `None` once
    /// nothing is missing. Waits for what others are fetching only when nothing else is left.
    fn claim_missing(
        &self,
        dir: Ino,
        missing: &mut HashSet<Ino>,
    ) -> Result<Option<(Plan, Vec<Ino>)>> {
        let mut inner = lock(&self.inner);
        loop {
            ensure!(!inner.is_cancelled, UNMOUNTING);
            missing.retain(|d| {
                let is_cached = inner.state(*d) == DirState::Cached;
                if is_cached {
                    inner.pin(*d);
                }
                !is_cached
            });
            if missing.is_empty() {
                return Ok(None);
            }
            // Planned anew each time, as others may have fetched something meanwhile.
            let plans = plan_fetch(&self.tree, dir, self.settings.max_batch_bytes, |d| {
                missing.contains(&d) && inner.state(d) == DirState::Uncached
            });
            if let Some(plan) = plans.first().copied() {
                let claimed: Vec<Ino> = match plan {
                    Plan::DirFiles(d) => vec![d],
                    Plan::Subtree(root) => (self.tree.subtree_dirs(root).into_iter())
                        .filter(|d| inner.state(*d) == DirState::Uncached)
                        .collect(),
                };
                let now = Instant::now();
                for d in &claimed {
                    inner.set_state(*d, DirState::Fetching, now);
                }
                return Ok(Some((plan, claimed)));
            }
            inner = self
                .settled
                .wait(inner)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Called when the mount ends: lets running fetches fail instead of delaying that.
    pub fn cancel(&self) {
        lock(&self.inner).is_cancelled = true;
        self.settled.notify_all();
        self.backend.cancel();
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
    use crate::svn::EntryKind;
    use crate::tree::tests::{entry, sample};
    use std::collections::HashSet;

    fn settings() -> Settings {
        Settings {
            max_batch_bytes: 1000,
            ..Settings::default()
        }
    }

    /// A tree of `files` with their sizes, and the planned exports as patterns.
    fn fetch_plan(files: &[(&str, u64)], max_bytes: u64, cached: &[&str]) -> Vec<String> {
        let entries: Vec<_> = files
            .iter()
            .map(|(path, size)| crate::tree::tests::entry(path, crate::svn::EntryKind::File, *size))
            .collect();
        let t = Tree::build(&entries, &Default::default(), std::time::UNIX_EPOCH);
        let is_missing = |d| !t.files_in(d).is_empty() && !cached.contains(&t.path(d).as_str());
        plan_fetch(&t, ROOT, max_bytes, is_missing)
            .into_iter()
            .map(|plan| match plan {
                Plan::DirFiles(d) => format!("{}/*", t.path(d)),
                Plan::Subtree(d) => format!("{}/**", t.path(d)),
            })
            .collect()
    }

    const MIB: u64 = 1024 * 1024;

    #[test]
    fn fetching_ahead_downloads_little_again() {
        let files = [("a/f", 1), ("a/b/f", 1), ("big/f", 50 * MIB), ("c/f", 1)];
        let plan = |cached| fetch_plan(&files, 256 * MIB, cached);
        assert_eq!(plan(&[]), ["/**"]);
        assert_eq!(plan(&["big"]), ["a/**", "c/*"]);
        // Not worth another export.
        assert_eq!(plan(&["a"]), ["/**"]);
        assert_eq!(plan(&["a", "a/b", "big"]), ["c/*"]);
        assert!(plan(&["a", "a/b", "big", "c"]).is_empty());
    }

    #[test]
    fn fetching_ahead_splits_large_subtrees_within_reason() {
        let files = [
            ("f", 1),
            ("a/f", 6 * MIB),
            ("a/b/f", 6 * MIB),
            ("c/d/f", 20 * MIB),
            ("c/e/f", 1),
        ];
        assert_eq!(
            fetch_plan(&files, 16 * MIB, &[]),
            ["/*", "a/**", "c/d/*", "c/e/*"]
        );
        // A limit of zero must not divide by zero.
        assert_eq!(fetch_plan(&files, 0, &[]).len(), 5);
        // Many tiny directories are fetched at once all the same.
        let names: Vec<String> = (0..1000).map(|i| format!("{i}/f")).collect();
        let tiny: Vec<(&str, u64)> = names.iter().map(|n| (n.as_str(), MIB / 10)).collect();
        assert_eq!(fetch_plan(&tiny, 16 * MIB, &[]), ["/**"]);
    }

    #[test]
    fn first_fetch_is_single_directory() {
        let t = sample();
        let src = t.find_dir("src").unwrap();
        assert_eq!(
            plan(&t, &settings(), &Scan::start(src), |_| true),
            Plan::DirFiles(src)
        );
    }

    #[test]
    fn child_before_parent_is_a_scan() {
        let t = generated(2, 3, &[], 10);
        let [child, parent] = ["d0/d1/d0", "d0/d1"].map(|p| t.find_dir(p).unwrap());
        let is_uncached = |d| d != child;
        let scan = Scan::start(child).step(&t, parent, is_uncached);
        assert_eq!(scan.evidence, EVIDENCE_OF_SCAN_STEP);
        assert_eq!(
            plan(&t, &settings(), &scan, is_uncached),
            Plan::Subtree(parent)
        );
        // What is cached is transferred, too, and counts towards the limit.
        let tiny = Settings {
            max_batch_bytes: 29,
            ..settings()
        };
        assert_eq!(plan(&t, &tiny, &scan, is_uncached), Plan::DirFiles(parent));
    }

    #[test]
    fn large_cached_content_is_not_transferred_again() {
        let entries = [("big/f", 200 * EXPORT_COST), ("a/f", 1), ("b/f", 1)]
            .map(|(path, size)| entry(path, EntryKind::File, size));
        let t = Tree::build(&entries, &Default::default(), std::time::UNIX_EPOCH);
        let [big, a] = ["big", "a"].map(|p| t.find_dir(p).unwrap());
        let scan = Scan::start(big).step(&t, a, |d| d != big);
        let plan_with =
            |is_uncached: &dyn Fn(Ino) -> bool| plan(&t, &Settings::default(), &scan, is_uncached);
        assert_eq!(plan_with(&|d| d != big), Plan::DirFiles(a));
        // Without anything cached, the same export is worth it.
        assert_eq!(plan_with(&|_| true), Plan::Subtree(ROOT));
    }

    /// `width` directories per directory, `depth` levels deep, with one file of `size` bytes
    /// each. Those on a level in `without_files` contain directories only.
    fn generated(width: usize, depth: usize, without_files: &[usize], size: u64) -> Tree {
        let mut entries = Vec::new();
        let mut level = vec![String::new()];
        for n in 0..=depth {
            if !without_files.contains(&n) {
                let files = level.iter().map(|d| format!("{d}f"));
                entries.extend(files.map(|f| entry(&f, EntryKind::File, size)));
            }
            level = level
                .iter()
                .flat_map(|d| (0..width).map(move |i| format!("{d}d{i}/")))
                .collect();
        }
        Tree::build(&entries, &Default::default(), std::time::UNIX_EPOCH)
    }

    /// A tree of irregular shape.
    fn uneven() -> Tree {
        let full = generated(6, 4, &[], 10);
        let entries: Vec<_> = full
            .subtree_dirs(ROOT)
            .into_iter()
            .filter(|d| disorder(*d).is_multiple_of(5))
            .map(|d| entry(&format!("{}/f", full.path(d)), EntryKind::File, 10))
            .collect();
        Tree::build(&entries, &Default::default(), std::time::UNIX_EPOCH)
    }

    fn disorder(ino: Ino) -> u64 {
        ino.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(20)
    }

    fn shuffle(dirs: &mut [Ino]) {
        dirs.sort_by_key(|d| disorder(*d));
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Order {
        Pre,
        Post,
        /// A directory's files come between its subdirectories, as in a listing sorted by name.
        Mixed,
        Breadth,
        /// Like that of parallel readers, with nothing to recognise.
        Random,
    }

    /// `dir` and everything below it in the order in which a program may visit it.
    fn visit(t: &Tree, dir: Ino, order: Order, sort: fn(&mut [Ino])) -> Vec<Ino> {
        let children = |d: Ino| {
            let mut children: Vec<Ino> = t.dirs_in(d).collect();
            sort(&mut children);
            children
        };
        match order {
            Order::Random => {
                let mut dirs = t.subtree_dirs(dir);
                shuffle(&mut dirs);
                dirs
            }
            Order::Breadth => {
                let mut dirs = vec![dir];
                let mut i = 0;
                while i < dirs.len() {
                    dirs.extend(children(dirs[i]));
                    i += 1;
                }
                dirs
            }
            Order::Pre | Order::Post | Order::Mixed => {
                let children = children(dir);
                let before = match order {
                    Order::Pre => 0,
                    Order::Post => children.len(),
                    _ => children.len() / 2,
                };
                let below = |dirs: &[Ino]| -> Vec<Ino> {
                    dirs.iter()
                        .flat_map(|d| visit(t, *d, order, sort))
                        .collect()
                };
                [
                    below(&children[..before]),
                    vec![dir],
                    below(&children[before..]),
                ]
                .concat()
            }
        }
    }

    fn all_orders(t: &Tree, dir: Ino) -> Vec<(Order, Vec<Ino>)> {
        let sorts: [fn(&mut [Ino]); 3] = [|_| (), |d| d.reverse(), shuffle];
        [
            Order::Pre,
            Order::Post,
            Order::Mixed,
            Order::Breadth,
            Order::Random,
        ]
        .into_iter()
        .flat_map(|o| sorts.map(|sort| (o, visit(t, dir, o, sort))))
        .collect()
    }

    #[derive(Debug, Default)]
    struct Outcome {
        exports: usize,
        bytes: u64,
        largest_export: u64,
        /// Directories with files only.
        fetched: HashSet<Ino>,
    }

    /// Reads directories in quick succession.
    fn read(t: &Tree, settings: &Settings, dirs: &[Ino]) -> Outcome {
        let mut out = Outcome::default();
        let mut scan: Option<Scan> = None;
        for dir in dirs.iter().filter(|d| !t.files_in(**d).is_empty()) {
            if out.fetched.contains(dir) {
                continue;
            }
            let is_uncached = |d: Ino| !out.fetched.contains(&d);
            let next = scan.map_or(Scan::start(*dir), |s| s.step(t, *dir, is_uncached));
            let exported = match plan(t, settings, &next, is_uncached) {
                Plan::DirFiles(d) => vec![d],
                Plan::Subtree(d) => t.subtree_dirs(d),
            };
            assert!(exported.contains(dir));
            let bytes = Usage::of(t, &exported).bytes;
            let before = out.fetched.len();
            let with_files = exported.into_iter().filter(|d| !t.files_in(*d).is_empty());
            out.fetched.extend(with_files);
            scan = Some(next.fetched((out.fetched.len() - before) as u64));
            out.exports += 1;
            out.bytes += bytes;
            out.largest_export = out.largest_export.max(bytes);
        }
        out
    }

    #[test]
    fn scans_in_any_order_need_few_exports() {
        for (name, tree, limit) in [
            ("156 directories", generated(5, 3, &[], 1024 * 1024), 7),
            ("irregular", uneven(), 7),
            ("files in leaves only", generated(5, 3, &[0, 1, 2], 10), 7),
            (
                "files in every other level",
                generated(4, 4, &[1, 3], 10),
                7,
            ),
            ("2001 directories, flat", generated(2000, 1, &[], 10), 7),
            ("19531 directories", generated(5, 6, &[], 10), 10),
            ("chain of 61 directories", generated(1, 60, &[], 10), 10),
        ] {
            let total = Usage::of(&tree, &tree.subtree_dirs(ROOT)).bytes;
            for (order, dirs) in all_orders(&tree, ROOT) {
                let out = read(&tree, &Settings::default(), &dirs);
                let Outcome { exports, bytes, .. } = out;
                println!("{name}, {order:?}: {exports} exports, {bytes} of {total} bytes");
                let limit = if order == Order::Random { 16 } else { limit };
                assert!(exports <= limit, "{name}, {order:?}: {exports} exports");
                assert!(bytes * 2 <= 5 * total, "{name}, {order:?}: {bytes} bytes");
            }
        }
    }

    #[test]
    fn scan_of_a_part_fetches_little_else() {
        let t = generated(6, 4, &[], 10);
        let part = t.find_dir("d2/d3").unwrap();
        let wanted = t.subtree_dirs(part).len();
        for (order, dirs) in all_orders(&t, part) {
            let Outcome {
                exports, fetched, ..
            } = read(&t, &Settings::default(), &dirs);
            assert!(exports <= 8, "{order:?}: {exports} exports");
            assert!(fetched.len() <= 2 * wanted, "{order:?}: {}", fetched.len());
        }
    }

    #[test]
    fn unrelated_accesses_fetch_little_else() {
        let t = generated(10, 3, &[], 10);
        let dirs = ["d1/d2/d3", "d8/d5/d1", "d4/d0/d7", "d6/d9"].map(|p| t.find_dir(p).unwrap());
        let fetched = |dirs: &[Ino]| read(&t, &Settings::default(), dirs).fetched.len();
        assert_eq!(fetched(&dirs[..2]), 2);
        assert_eq!(fetched(&dirs), 4);
    }

    #[test]
    fn limit_leads_to_smaller_subtrees() {
        // Everything below one of the topmost directories is 310 bytes.
        let t = generated(5, 3, &[], 10);
        let limited = Settings {
            max_batch_bytes: 400,
            ..settings()
        };
        for (order, dirs) in all_orders(&t, ROOT) {
            let out = read(&t, &limited, &dirs);
            println!("limited, {order:?}: {} exports", out.exports);
            assert!(out.largest_export <= 400, "{order:?}: {out:?}");
            assert!(out.exports <= 20, "{order:?}: {} exports", out.exports);
        }
    }
}
