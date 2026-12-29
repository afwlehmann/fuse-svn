//! Integration tests against a real local Subversion repository (needs `svn`/`svnadmin`).

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use fuse_svn::content::{ContentStore, Settings};
use fuse_svn::svn::{ExportDepth, ListEntry, RepoInfo, SpecialPaths, SvnBackend, SvnCli};
use fuse_svn::tree::{NodeKind, ROOT, Tree};

/// Counts `svn export` invocations, i.e. content fetches.
struct Counting {
    inner: SvnCli,
    exports: Arc<AtomicUsize>,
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
    _dir: tempfile::TempDir,
    store: ContentStore<Counting>,
    exports: Arc<AtomicUsize>,
}

/// Repository layout:
/// a.txt, run.sh (executable), link -> a.txt, d1/f1, d1/d2/f2, d1/d3/f3, d1/d3/f4
fn fixture(settings: Settings) -> Fixture {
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
        _dir: dir,
        store,
        exports,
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
        0
    );
    assert!(cached.exists());

    // Idle: removed, then transparently fetched again.
    let later = Instant::now() + Duration::from_secs(7200);
    assert_eq!(f.store.evict_idle(later, Duration::from_secs(3600)), 1);
    assert!(!cached.exists());
    assert_eq!(read_all(&f.store, "d1/f1"), "one\n");
    assert_eq!(f.exports.load(Ordering::SeqCst), 2);
}

#[test]
fn directories_with_open_files_are_not_evicted() {
    let f = fixture(Settings::default());
    let i = ino(&f.store, "d1/f1");
    let fh = f.store.open(i).unwrap();
    let later = Instant::now() + Duration::from_secs(7200);
    assert_eq!(f.store.evict_idle(later, Duration::from_secs(3600)), 0);
    assert_eq!(f.store.read(fh, 0, 16).unwrap(), b"one\n");
    f.store.release(i, fh);
    assert_eq!(f.store.evict_idle(later, Duration::from_secs(3600)), 1);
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
