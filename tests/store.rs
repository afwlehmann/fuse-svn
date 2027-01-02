//! Integration tests against a real local Subversion repository (needs `svn`/`svnadmin`).

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use fuse_svn::content::{ContentStore, Evicted, SavedDir, Settings, Stats};
use fuse_svn::svn::{ExportDepth, ListEntry, RepoInfo, SpecialPaths, SvnBackend, SvnCli};
use fuse_svn::tree::{NodeKind, ROOT, Tree};

/// Counts `svn export` invocations, i.e. content fetches.
struct Counting {
    inner: SvnCli,
    exports: Arc<AtomicUsize>,
    /// Additional duration of every export.
    delay: Duration,
}

impl SvnBackend for Counting {
    fn info(&self, url: &str, rev: Option<u64>) -> anyhow::Result<RepoInfo> {
        self.inner.info(url, rev)
    }
    fn list(&self, url: &str, rev: u64) -> anyhow::Result<Vec<ListEntry>> {
        self.inner.list(url, rev)
    }
    fn special_paths(&self, url: &str, rev: u64) -> anyhow::Result<SpecialPaths> {
        self.inner.special_paths(url, rev)
    }
    fn export(&self, url: &str, rev: u64, depth: ExportDepth, dest: &Path) -> anyhow::Result<()> {
        self.exports.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        self.inner.export(url, rev, depth, dest)
    }
}

fn run(cmd: &mut Command) {
    let out = cmd.output().expect("failed to spawn");
    assert!(
        out.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Fixture {
    dir: tempfile::TempDir,
    store: ContentStore<Counting>,
    exports: Arc<AtomicUsize>,
}

/// Repository layout:
/// a.txt, run.sh (executable), link -> a.txt, d1/f1, d1/d2/f2, d1/d3/f3, d1/d3/f4
fn fixture(settings: Settings) -> Fixture {
    slow_fixture(settings, Duration::ZERO)
}

fn slow_fixture(settings: Settings, delay: Duration) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let wc = dir.path().join("wc");
    run(Command::new("svnadmin").arg("create").arg(&repo));
    fs::create_dir_all(wc.join("d1/d2")).unwrap();
    fs::create_dir_all(wc.join("d1/d3")).unwrap();
    for (p, c) in [
        ("a.txt", "alpha\n"),
        ("run.sh", "#!/bin/sh\n"),
        ("d1/f1", "one\n"),
        ("d1/d2/f2", "two\n"),
        ("d1/d3/f3", "three\n"),
        ("d1/d3/f4", "four\n"),
    ] {
        fs::write(wc.join(p), c).unwrap();
    }
    std::os::unix::fs::symlink("a.txt", wc.join("link")).unwrap();
    let url = format!("file://{}", repo.display());
    run(Command::new("svn")
        .args(["import", "-q", "-m", "init"])
        .arg(&wc)
        .arg(&url));
    let co = dir.path().join("co");
    run(Command::new("svn")
        .args(["checkout", "-q"])
        .arg(&url)
        .arg(&co));
    run(Command::new("svn")
        .args(["propset", "-q", "svn:executable", "*"])
        .arg(co.join("run.sh")));
    run(Command::new("svn")
        .args(["commit", "-q", "-m", "exec"])
        .arg(&co));

    let cli = SvnCli::default();
    let info = cli.info(&url, None).unwrap();
    let entries = cli.list(&url, info.revision).unwrap();
    let specials = cli.special_paths(&url, info.revision).unwrap();
    let tree = Arc::new(Tree::build(&entries, &specials, SystemTime::now()));
    let exports = Arc::new(AtomicUsize::new(0));
    let backend = Counting {
        inner: cli,
        exports: Arc::clone(&exports),
        delay,
    };
    let store = ContentStore::new(
        backend,
        tree,
        url,
        info.revision,
        dir.path().join("cache"),
        settings,
    )
    .unwrap();
    Fixture {
        dir,
        store,
        exports,
    }
}

/// The content of one directory was freed.
fn evicted(files: u64, bytes: u64) -> Evicted {
    Evicted {
        dirs: 1,
        files,
        bytes,
        dirs_in_use: 0,
    }
}

fn ino(store: &ContentStore<Counting>, path: &str) -> u64 {
    path.split('/')
        .fold(ROOT, |p, n| store.tree().lookup(p, n).expect(path))
}

fn read_all(store: &ContentStore<Counting>, path: &str) -> String {
    let i = ino(store, path);
    let fh = store.open(i).unwrap();
    let data = store.read(fh, 0, 4096).unwrap();
    store.release(i, fh);
    String::from_utf8(data).unwrap()
}

#[test]
fn listing_needs_no_content_fetch() {
    let f = fixture(Settings::default());
    assert_eq!(f.store.tree().path(ino(&f.store, "d1/d3/f4")), "d1/d3/f4");
    assert_eq!(f.exports.load(Ordering::SeqCst), 0);
    let run_sh = f.store.tree().get(ino(&f.store, "run.sh")).unwrap();
    assert!(run_sh.executable);
    let link = f.store.tree().get(ino(&f.store, "link")).unwrap();
    assert_eq!(link.kind, NodeKind::Symlink);
    assert_eq!(link.size, "a.txt".len() as u64);
}

#[test]
fn files_of_one_directory_share_a_single_fetch() {
    let f = fixture(Settings::default());
    assert_eq!(read_all(&f.store, "d1/d3/f3"), "three\n");
    assert_eq!(read_all(&f.store, "d1/d3/f4"), "four\n");
    assert_eq!(f.exports.load(Ordering::SeqCst), 1);
}

#[test]
fn recursive_scan_is_escalated_to_few_fetches() {
    let f = fixture(Settings::default());
    for p in ["a.txt", "d1/f1", "d1/d2/f2", "d1/d3/f3", "d1/d3/f4"] {
        assert!(!read_all(&f.store, p).is_empty());
    }
    // root files, then one escalated subtree fetch for everything below
    let n = f.exports.load(Ordering::SeqCst);
    assert!(n <= 2, "{n} exports");
}

#[test]
fn symlinks_are_served() {
    let f = fixture(Settings::default());
    let link = ino(&f.store, "link");
    assert_eq!(f.store.read_link(link).unwrap(), Path::new("a.txt"));
}

#[test]
fn idle_directories_are_evicted_and_refetched() {
    let f = fixture(Settings::default());
    assert_eq!(read_all(&f.store, "d1/f1"), "one\n");
    let cached = f.store.cache_path(ino(&f.store, "d1/f1"));
    assert!(cached.exists());

    // Not idle long enough: stays.
    assert_eq!(
        f.store
            .evict_idle(Instant::now(), Duration::from_secs(3600)),
        Evicted::default()
    );
    assert!(cached.exists());

    // Idle: removed, then transparently fetched again.
    let later = Instant::now() + Duration::from_secs(7200);
    assert_eq!(
        f.store.evict_idle(later, Duration::from_secs(3600)),
        evicted(1, 4)
    );
    assert!(!cached.exists());
    assert_eq!(read_all(&f.store, "d1/f1"), "one\n");
    assert_eq!(f.exports.load(Ordering::SeqCst), 2);
}

#[test]
fn directories_with_open_files_are_not_evicted() {
    let f = fixture(Settings::default());
    let i = ino(&f.store, "d1/f1");
    let fh = f.store.open(i).unwrap();
    // There is no limit to how long a file may stay open.
    let later = Instant::now() + Duration::from_hours(30 * 24);
    assert_eq!(
        f.store.evict_idle(later, Duration::from_secs(3600)),
        Evicted {
            dirs_in_use: 1,
            ..Evicted::default()
        }
    );
    assert!(f.store.cache_path(i).exists());
    assert_eq!(f.store.read(fh, 0, 16).unwrap(), b"one\n");
    f.store.release(i, fh);
    assert_eq!(
        f.store.evict_idle(later, Duration::from_secs(3600)),
        evicted(1, 4)
    );
}

#[test]
fn idle_time_starts_when_the_file_is_closed() {
    let f = fixture(Settings::default());
    let idle = Duration::from_millis(300);
    let i = ino(&f.store, "d1/f1");
    let fh = f.store.open(i).unwrap();
    std::thread::sleep(idle);
    f.store.release(i, fh);
    assert_eq!(f.store.evict_idle(Instant::now(), idle).dirs, 0);
    std::thread::sleep(idle);
    assert_eq!(f.store.evict_idle(Instant::now(), idle).dirs, 1);
}

/// Figures after a new store has restored what `f` left behind, with `change` applied in between.
fn restored(f: &Fixture, change: impl FnOnce(&mut Vec<SavedDir>)) -> (ContentStore<SvnCli>, Stats) {
    let mut saved = f.store.saved_dirs();
    change(&mut saved);
    let store = ContentStore::new(
        SvnCli::default(),
        Arc::new(f.store.tree().clone()),
        format!("file://{}", f.dir.path().join("repo").display()),
        2,
        f.store.cache_path(ROOT),
        Settings::default(),
    )
    .unwrap();
    store.restore(&saved);
    let stats = store.stats();
    (store, stats)
}

#[test]
fn content_survives_a_remount() {
    let f = fixture(unbatched());
    for path in ["a.txt", "d1/d2/f2"] {
        read_all(&f.store, path);
    }
    let before = f.store.stats();
    let (_, stats) = restored(&f, |_| {});
    assert_eq!(stats.dirs_cached, 2);
    assert_eq!(stats.files_cached, before.files_cached);
    assert_eq!((stats.hits, stats.exports), (0, 0));
}

#[test]
fn expired_content_is_not_restored() {
    let f = fixture(unbatched());
    for path in ["d1/f1", "d1/d2/f2"] {
        read_all(&f.store, path);
    }
    let (store, stats) = restored(&f, |saved| {
        let old = saved.iter_mut().find(|d| d.path == "d1/d2").unwrap();
        old.last_access -= Duration::from_secs(601);
    });
    assert_eq!(stats.dirs_cached, 1);
    assert!(!store.cache_path(ino(&f.store, "d1/d2")).exists());
    // The time that has passed since the last access counts after the remount, too.
    assert_eq!(store.prune(None).dirs, 0);
}

#[test]
fn damaged_content_is_fetched_again() {
    let f = fixture(unbatched());
    for path in ["d1/f1", "d1/d2/f2", "d1/d3/f3"] {
        read_all(&f.store, path);
    }
    fs::write(f.store.cache_path(ino(&f.store, "d1/f1")), "x").unwrap();
    fs::remove_file(f.store.cache_path(ino(&f.store, "d1/d3/f4"))).unwrap();
    let (store, stats) = restored(&f, |saved| {
        saved.push(SavedDir {
            path: "no/such/dir".into(),
            last_access: SystemTime::now(),
        });
    });
    assert_eq!(stats.dirs_cached, 1);
    let i = ino(&f.store, "d1/f1");
    let fh = store.open(i).unwrap();
    assert_eq!(store.read(fh, 0, 16).unwrap(), b"one\n");
}

#[test]
fn concurrent_readers_of_one_directory_fetch_once() {
    let f = fixture(Settings::default());
    std::thread::scope(|s| {
        for p in ["d1/d3/f3", "d1/d3/f4", "d1/d3/f3", "d1/d3/f4"] {
            let f = &f;
            s.spawn(move || assert!(!read_all(&f.store, p).is_empty()));
        }
    });
    assert_eq!(f.exports.load(Ordering::SeqCst), 1);
}

/// Every directory is fetched on its own.
fn unbatched() -> Settings {
    Settings {
        batch_window: Duration::ZERO,
        ..Settings::default()
    }
}

/// Figures of the fixture repository before any access.
const UNUSED: Stats = Stats {
    dirs_total: 4,
    files_total: 7,
    bytes_total: 40,
    dirs_cached: 0,
    files_cached: 0,
    bytes_cached: 0,
    open_files: 0,
    hits: 0,
    misses: 0,
    exports: 0,
    bytes_fetched: 0,
    dirs_evicted: 0,
    bytes_evicted: 0,
};

#[test]
fn stats_follow_accesses_and_evictions() {
    let f = fixture(unbatched());
    assert_eq!(f.store.stats(), UNUSED);

    read_all(&f.store, "d1/d3/f3");
    read_all(&f.store, "d1/d3/f4");
    let link = ino(&f.store, "link");
    f.store.read_link(link).unwrap();
    f.store.read_link(link).unwrap();
    let i = ino(&f.store, "a.txt");
    let fh = f.store.open(i).unwrap();
    let used = Stats {
        dirs_cached: 2,
        files_cached: 5,
        bytes_cached: 32,
        open_files: 1,
        hits: 3,
        misses: 2,
        exports: 2,
        bytes_fetched: 32,
        ..UNUSED
    };
    assert_eq!(f.store.stats(), used);

    // Only the directory without open files goes.
    let freed = f.store.evict_idle(Instant::now(), Duration::ZERO);
    assert_eq!(
        freed,
        Evicted {
            dirs_in_use: 1,
            ..evicted(2, 11)
        }
    );
    let pruned = Stats {
        dirs_cached: 1,
        files_cached: 3,
        bytes_cached: 21,
        dirs_evicted: 1,
        bytes_evicted: 11,
        ..used
    };
    assert_eq!(f.store.stats(), pruned);

    // The symlink reads left no pin behind.
    f.store.release(i, fh);
    let freed = f.store.evict_idle(Instant::now(), Duration::ZERO);
    assert_eq!(freed, evicted(3, 21));
    assert_eq!(
        f.store.stats(),
        Stats {
            dirs_cached: 0,
            files_cached: 0,
            bytes_cached: 0,
            open_files: 0,
            dirs_evicted: 2,
            bytes_evicted: 32,
            ..pruned
        }
    );
}

#[test]
fn escalated_fetch_counts_everything_it_transfers() {
    let f = fixture(Settings {
        batch_window: Duration::from_secs(3600),
        ..Settings::default()
    });
    read_all(&f.store, "d1/d2/f2");
    assert_eq!(f.store.stats().bytes_fetched, 4);
    // Exports d1 with everything below, including d2, which is cached already.
    read_all(&f.store, "d1/f1");
    let stats = f.store.stats();
    assert_eq!((stats.exports, stats.dirs_cached), (2, 3));
    assert_eq!(stats.bytes_fetched, 4 + 19);
}

#[test]
fn escalated_fetch_is_no_larger_than_needed() {
    let f = fixture(Settings {
        batch_window: Duration::from_secs(3600),
        ..Settings::default()
    });
    read_all(&f.store, "a.txt");
    // Everything that is missing is below d1.
    read_all(&f.store, "d1/f1");
    let stats = f.store.stats();
    assert_eq!((stats.exports, stats.dirs_cached), (2, 4));
    assert_eq!(stats.bytes_fetched, stats.bytes_total);
}

#[test]
fn slow_exports_and_reads_do_not_end_a_scan() {
    let batch_window = Duration::from_millis(400);
    let settings = Settings {
        batch_window,
        ..Settings::default()
    };
    // The window starts when the export is done.
    let f = slow_fixture(settings, batch_window * 2);
    read_all(&f.store, "d1/d2/f2");
    read_all(&f.store, "d1/f1");
    assert_eq!(f.store.stats().dirs_cached, 3);

    // It starts again when a file of that export is closed.
    let f = fixture(settings);
    let i = ino(&f.store, "d1/d2/f2");
    let fh = f.store.open(i).unwrap();
    std::thread::sleep(batch_window * 2);
    f.store.release(i, fh);
    read_all(&f.store, "d1/f1");
    assert_eq!(f.store.stats().dirs_cached, 3);

    // Later fetches are unrelated.
    let f = fixture(settings);
    read_all(&f.store, "d1/d2/f2");
    std::thread::sleep(batch_window * 2);
    read_all(&f.store, "d1/f1");
    assert_eq!(f.store.stats().dirs_cached, 2);
}

#[test]
fn failed_fetch_is_a_miss_without_bytes() {
    let f = fixture(unbatched());
    fs::rename(f.dir.path().join("repo"), f.dir.path().join("gone")).unwrap();
    assert!(f.store.open(ino(&f.store, "d1/f1")).is_err());
    assert!(f.store.read_link(ino(&f.store, "link")).is_err());
    assert_eq!(
        f.store.stats(),
        Stats {
            misses: 2,
            exports: 2,
            ..UNUSED
        }
    );
}

#[test]
fn failed_open_releases_its_pin() {
    let f = fixture(unbatched());
    read_all(&f.store, "d1/f1");
    let i = ino(&f.store, "d1/f1");
    fs::remove_file(f.store.cache_path(i)).unwrap();
    assert!(f.store.open(i).is_err());
    assert_eq!(f.store.stats().open_files, 0);
    assert_eq!(f.store.evict_idle(Instant::now(), Duration::ZERO).dirs, 1);
}

#[test]
fn readers_survive_constant_eviction() {
    const ROUNDS: usize = 15;
    let f = fixture(unbatched());
    let files = [
        ("a.txt", "alpha\n"),
        ("d1/f1", "one\n"),
        ("d1/d2/f2", "two\n"),
        ("d1/d3/f3", "three\n"),
        ("d1/d3/f4", "four\n"),
    ];
    let link = ino(&f.store, "link");
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let evictor = s.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                f.store.evict_idle(Instant::now(), Duration::ZERO);
                std::thread::yield_now();
            }
        });
        let readers: Vec<_> = (0..files.len())
            .map(|n| {
                let (f, files) = (&f, &files);
                s.spawn(move || {
                    for (path, content) in files.iter().cycle().skip(n).take(ROUNDS) {
                        assert_eq!(read_all(&f.store, path), *content);
                        assert_eq!(f.store.read_link(link).unwrap(), Path::new("a.txt"));
                    }
                })
            })
            .collect();
        // Stop the evictor before reporting a failed reader, or the scope never ends.
        let results: Vec<_> = readers.into_iter().map(|r| r.join()).collect();
        done.store(true, Ordering::SeqCst);
        evictor.join().unwrap();
        assert!(results.iter().all(Result::is_ok));
    });

    f.store.evict_idle(Instant::now(), Duration::ZERO);
    let stats = f.store.stats();
    assert_eq!(stats.hits + stats.misses, (2 * ROUNDS * files.len()) as u64);
    assert_eq!(stats.exports, f.exports.load(Ordering::SeqCst) as u64);
    assert_eq!(stats.bytes_fetched, stats.bytes_evicted);
    assert_eq!((stats.open_files, stats.dirs_cached), (0, 0));
}
