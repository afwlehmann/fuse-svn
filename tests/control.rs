//! End-to-end tests of the control socket and the mount cache, without a real repository.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Result, bail};
use fuse_svn::cache::{Location, MountCache, Removed, prune_unused};
use fuse_svn::content::{ContentStore, Evicted, Fetched, Plan, Settings};
use fuse_svn::control::{ControlServer, MountInfo, Response, RunningMount, Stop, discover};
use fuse_svn::svn::{EntryKind, ExportDepth, ListEntry, RepoInfo, SpecialPaths, SvnBackend};
use fuse_svn::tree::{Ino, ROOT, Tree};
use tempfile::TempDir;

const HOUR: Duration = Duration::from_secs(3600);
const URL: &str = "fake://repo";
const MIB: u64 = 1024 * 1024;
const FILES: [(&str, u64); 2] = [("a.txt", 5), ("sub/b.txt", 2)];

/// Exports files of the given sizes, which are only pretended: each holds a few bytes at most.
struct FakeSvn {
    files: Vec<(&'static str, u64)>,
    server: Arc<FakeServer>,
}

#[derive(Default)]
struct FakeServer {
    state: Mutex<FakeState>,
    changed: Condvar,
}

#[derive(Default)]
struct FakeState {
    /// `dir/*` for the files of a directory, `dir/**` for everything below it.
    exports: Vec<String>,
    is_stuck: bool,
    is_cancelled: bool,
}

impl FakeServer {
    fn set_stuck(&self, is_stuck: bool) {
        self.state.lock().unwrap().is_stuck = is_stuck;
        self.changed.notify_all();
    }

    fn exports(&self) -> Vec<String> {
        self.state.lock().unwrap().exports.clone()
    }

    fn wait_for_export(&self) {
        let state = self.state.lock().unwrap();
        let (_state, timeout) = self
            .changed
            .wait_timeout_while(state, Duration::from_secs(10), |s| s.exports.is_empty())
            .unwrap();
        assert!(!timeout.timed_out());
    }
}

impl SvnBackend for FakeSvn {
    fn info(&self, _: &str, _: Option<u64>) -> Result<RepoInfo> {
        bail!("not needed")
    }

    fn list(&self, _: &str, _: u64) -> Result<Vec<ListEntry>> {
        bail!("not needed")
    }

    fn special_paths(&self, _: &str, _: u64) -> Result<SpecialPaths> {
        bail!("not needed")
    }

    fn export(&self, url: &str, _: u64, depth: ExportDepth, dest: &Path) -> Result<()> {
        let dir = url[URL.len()..].trim_start_matches('/');
        let pattern = match depth {
            ExportDepth::Files => "*",
            ExportDepth::Infinity => "**",
        };
        let mut state = self.server.state.lock().unwrap();
        state.exports.push(format!("{dir}/{pattern}"));
        self.server.changed.notify_all();
        let state = self
            .server
            .changed
            .wait_while(state, |s| s.is_stuck && !s.is_cancelled)
            .unwrap();
        if state.is_cancelled {
            bail!("cancelled");
        }
        drop(state);
        for (path, size) in &self.files {
            let Ok(rel) = Path::new(path).strip_prefix(dir) else {
                continue;
            };
            if depth == ExportDepth::Infinity || rel.components().count() == 1 {
                let target = dest.join(rel);
                fs::create_dir_all(target.parent().unwrap())?;
                fs::write(target, vec![b'x'; usize::try_from(*size)?.min(10)])?;
            }
        }
        Ok(())
    }

    fn cancel(&self) {
        self.server.state.lock().unwrap().is_cancelled = true;
        self.server.changed.notify_all();
    }
}

/// What a running mount consists of, minus FUSE.
struct Mount {
    server: ControlServer,
    store: Arc<ContentStore<FakeSvn>>,
    svn: Arc<FakeServer>,
    stopped: Receiver<Stop>,
    cache: MountCache,
    info: MountInfo,
    socket: PathBuf,
}

impl Mount {
    /// Accesses `path`, which caches its directory.
    fn read(&self, path: &str) {
        let file = self.file(path);
        let handle = self.store.open(file).unwrap();
        self.store.release(file, handle);
    }

    fn file(&self, path: &str) -> Ino {
        let tree = self.store.tree();
        path.split('/')
            .fold(ROOT, |dir, name| tree.lookup(dir, name).unwrap())
    }

    /// Accesses `a.txt`, which caches the top-level directory.
    fn fill_cache(&self) {
        self.read("a.txt");
    }

    fn unmount(self) {
        drop(self.server);
        let dirs = self.store.saved_dirs();
        self.cache.keep(location(), HOUR, dirs).unwrap();
    }
}

/// Short, because of the limited socket path length.
fn tempdir() -> TempDir {
    tempfile::Builder::new()
        .prefix("fsvn")
        .tempdir_in("/tmp")
        .unwrap()
}

fn runtime_dir(tmp: &TempDir) -> PathBuf {
    tmp.path().join("run")
}

fn location() -> Location {
    Location {
        uuid: "abc-123".into(),
        relative_url: "^/".into(),
        revision: 7,
    }
}

/// The mount as seen by the command line.
fn running(tmp: &TempDir) -> RunningMount {
    discover(&runtime_dir(tmp)).unwrap().remove(0)
}

fn mount(tmp: &TempDir, mountpoint: &str) -> Mount {
    mount_files(tmp, mountpoint, &FILES)
}

fn mount_files(tmp: &TempDir, mountpoint: &str, files: &[(&'static str, u64)]) -> Mount {
    let entry = |path: &str, kind, size| ListEntry {
        path: path.into(),
        kind,
        size,
        mtime: UNIX_EPOCH,
    };
    let entries: Vec<ListEntry> = files
        .iter()
        .map(|(path, size)| entry(path, EntryKind::File, *size))
        .collect();
    let tree = Tree::build(&entries, &SpecialPaths::default(), UNIX_EPOCH);
    let (cache, saved_dirs) = MountCache::open(&tmp.path().join("cache"), &location()).unwrap();
    let svn = Arc::new(FakeServer::default());
    let backend = FakeSvn {
        files: files.to_vec(),
        server: Arc::clone(&svn),
    };
    let store = ContentStore::new(
        backend,
        Arc::new(tree),
        URL.into(),
        7,
        cache.content_dir(),
        Settings::default(),
    );
    let store = Arc::new(store.unwrap());
    store.restore(&saved_dirs);
    let info = MountInfo {
        id: cache.id().into(),
        pid: std::process::id(),
        url: URL.into(),
        revision: 7,
        mountpoint: mountpoint.into(),
        cache_dir: cache.content_dir(),
        started_at: 1,
    };
    let (stop, stopped) = mpsc::channel();
    let server =
        ControlServer::start(&runtime_dir(tmp), info.clone(), store.clone(), stop).unwrap();
    Mount {
        server,
        store,
        svn,
        stopped,
        socket: runtime_dir(tmp).join(format!("{}.sock", cache.id())),
        cache,
        info,
    }
}

fn send_raw(socket: &Path, request: &[u8]) -> Response {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request).unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn reports_status_of_all_mounts_sorted_by_mount_point() {
    let tmp = tempdir();
    let second = mount(&tmp, "/mnt/b");
    let first = mount(&tmp, "/mnt/a");
    first.fill_cache();

    let mounts = discover(&runtime_dir(&tmp)).unwrap();
    let infos: Vec<_> = mounts.iter().map(|m| &m.status.info).collect();
    assert_eq!(infos, [&first.info, &second.info]);
    assert_eq!(mounts[0].socket, first.socket);
    assert_eq!(mounts[0].status.stats, first.store.stats());
    assert_eq!(mounts[0].status.stats.bytes_total, 7);
    assert_eq!(mounts[0].status.stats.bytes_cached, 5);
    assert_eq!(mounts[1].status.stats.bytes_cached, 0);
}

#[test]
fn prunes_idle_content() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    m.fill_cache();
    let file = m.cache.content_dir().join("a.txt");

    let running = running(&tmp);
    let kept = running.prune(None).unwrap();
    assert_eq!(kept, Evicted::default());
    assert!(file.exists());
    let evicted = running.prune(Some(Duration::ZERO)).unwrap();
    assert_eq!(
        evicted,
        Evicted {
            dirs: 1,
            files: 1,
            bytes: 5,
            dirs_in_use: 0
        }
    );
    assert!(!file.exists());
}

#[test]
fn bad_requests_are_answered_with_an_error() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    for request in [
        &b"nonsense\n"[..],
        b"\n",
        b"{\"Unknown\":1}\n",
        &[b'x'; 5000],
    ] {
        let response = send_raw(&m.socket, request);
        assert!(matches!(response, Response::Error(_)), "{response:?}");
    }
    assert!(matches!(
        send_raw(&m.socket, b"\"Status\"\n"),
        Response::Status(_)
    ));
}

#[test]
fn silent_client_does_not_block_others_forever() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let _silent = UnixStream::connect(&m.socket).unwrap();
    let response = send_raw(&m.socket, b"\"Status\"\n");
    assert!(matches!(response, Response::Status(_)), "{response:?}");
}

#[test]
fn drop_is_prompt_and_removes_the_socket() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let mode = fs::metadata(&m.socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    // Neither a silent client nor an unreachable socket may delay it.
    let _silent = UnixStream::connect(&m.socket).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let hidden = m.socket.with_extension("hidden");
    fs::rename(&m.socket, &hidden).unwrap();
    fs::write(&m.socket, "").unwrap();

    let start = Instant::now();
    drop(m.server);
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(!m.socket.exists());
    assert!(UnixStream::connect(&hidden).is_err());
}

#[test]
fn dead_sockets_are_removed_and_live_ones_kept() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let dead = runtime_dir(&tmp).join("dead.sock");
    drop(UnixListener::bind(&dead).unwrap());
    assert_eq!(discover(&runtime_dir(&tmp)).unwrap().len(), 1);
    assert!(!dead.exists());
    assert!(m.socket.exists());
}

#[test]
fn too_long_socket_path_is_explained() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let dir = tmp.path().join("x".repeat(100));
    let error =
        ControlServer::start(&dir, m.info.clone(), m.store.clone(), mpsc::channel().0).unwrap_err();
    assert!(error.to_string().contains("too long"), "{error}");
    assert!(!dir.exists());
}

#[test]
fn live_cache_survives_pruning_and_is_reused_by_the_next_mount() {
    let tmp = tempdir();
    let cache_dir = tmp.path().join("cache");
    let m = mount(&tmp, "/mnt/a");
    m.fill_cache();
    let crashed = cache_dir.join("crashed");
    fs::create_dir_all(crashed.join("content")).unwrap();
    fs::write(crashed.join("content/file"), "123").unwrap();
    fs::write(crashed.join("lock"), "").unwrap();

    let pruned = prune_unused(&cache_dir, Some(Duration::ZERO)).unwrap();
    assert_eq!(
        pruned,
        Removed {
            caches: 1,
            files: 1,
            bytes: 3
        }
    );
    assert!(!crashed.exists());
    assert!(m.cache.content_dir().join("a.txt").exists());
    m.unmount();

    let remounted = mount(&tmp, "/mnt/b");
    remounted.fill_cache();
    let stats = remounted.store.stats();
    assert_eq!((stats.hits, stats.misses, stats.exports), (1, 0, 0));
    remounted.unmount();
    assert_eq!(prune_unused(&cache_dir, None).unwrap(), Removed::default());
    assert_eq!(
        prune_unused(&cache_dir, Some(Duration::ZERO))
            .unwrap()
            .files,
        1
    );
    assert_eq!(fs::read_dir(&cache_dir).unwrap().count(), 0);
}

#[test]
fn fetches_everything_below_a_directory_once() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let first = running(&tmp).fetch(Path::new("")).unwrap();
    let all = Fetched {
        files: 2,
        bytes: 7,
        ..Fetched::default()
    };
    assert_eq!(first, all);
    assert_eq!(m.svn.exports(), ["/**"]);

    let again = running(&tmp).fetch(Path::new("sub")).unwrap();
    let cached = Fetched {
        dir: "sub".into(),
        files_cached: 1,
        bytes_cached: 2,
        ..Fetched::default()
    };
    assert_eq!(again, cached);
    m.read("a.txt");
    m.read("sub/b.txt");
    assert_eq!(m.svn.exports().len(), 1);
    // Fetching has left nothing pinned.
    assert_eq!(running(&tmp).prune(Some(Duration::ZERO)).unwrap().files, 2);
}

#[test]
fn fetching_spares_large_cached_parts() {
    let tmp = tempdir();
    let files = [("a/f", 1), ("a/b/f", 1), ("big/f", 300 * MIB)];
    let m = mount_files(&tmp, "/mnt/a", &files);
    m.read("big/f");
    let fetched = running(&tmp).fetch(Path::new("")).unwrap();
    assert_eq!((fetched.files, fetched.bytes), (2, 2));
    assert_eq!((fetched.files_cached, fetched.bytes_cached), (1, 300 * MIB));
    assert_eq!(m.svn.exports(), ["big/*", "a/**"]);
}

#[test]
fn fetching_a_file_fetches_its_directory() {
    let tmp = tempdir();
    let files = [("a/f", 1), ("a/g", 1), ("a/b/f", 1)];
    let m = mount_files(&tmp, "/mnt/a", &files);
    let fetched = running(&tmp).fetch(Path::new("a/f")).unwrap();
    assert_eq!((fetched.dir.as_str(), fetched.files), ("a", 2));
    assert_eq!(m.svn.exports(), ["a/*"]);
}

#[test]
fn invalid_paths_are_not_fetched() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    for (path, reason) in [
        ("missing", "no such file"),
        ("a.txt/x", "no such file"),
        ("../etc", "not a path inside"),
        ("sub/../../etc", "not a path inside"),
        ("/etc", "not a path inside"),
    ] {
        let error = format!("{:#}", running(&tmp).fetch(Path::new(path)).unwrap_err());
        assert!(error.contains(reason), "{path}: {error}");
    }
    assert!(m.svn.exports().is_empty());
}

#[test]
fn slow_fetch_is_shared_and_blocks_nobody_else() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let running = running(&tmp);
    m.svn.set_stuck(true);
    thread::scope(|scope| {
        let whole = scope.spawn(|| running.fetch(Path::new("")).unwrap());
        m.svn.wait_for_export();
        let part = scope.spawn(|| running.fetch(Path::new("sub")).unwrap());
        let (store, file) = (&m.store, m.file("sub/b.txt"));
        let reader = scope.spawn(move || store.release(file, store.open(file).unwrap()));
        let status = send_raw(&m.socket, b"\"Status\"\n");
        assert!(matches!(status, Response::Status(_)), "{status:?}");
        assert!(!whole.is_finished() && !part.is_finished() && !reader.is_finished());
        m.svn.set_stuck(false);
        assert_eq!(whole.join().unwrap().files, 2);
        assert_eq!(part.join().unwrap().files_cached, 1);
        reader.join().unwrap();
    });
    assert_eq!(m.svn.exports(), ["/**"]);
}

#[test]
fn shutdown_cancels_a_slow_fetch() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let running = running(&tmp);
    m.svn.set_stuck(true);
    thread::scope(|scope| {
        let fetch = scope.spawn(|| running.fetch(Path::new("")));
        m.svn.wait_for_export();
        let start = Instant::now();
        drop(m.server);
        assert!(start.elapsed() < Duration::from_secs(1));
        let error = format!("{:#}", fetch.join().unwrap().unwrap_err());
        assert!(error.contains("being unmounted"), "{error}");
    });
    assert!(m.store.saved_dirs().is_empty());
}

#[test]
fn abandoned_fetch_exports_nothing_more() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    assert!(m.store.fetch_ahead(Plan::Subtree(ROOT), || true).is_err());
    assert!(m.svn.exports().is_empty());
}

#[test]
fn unmount_waits_for_the_end_of_the_mount() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let running = running(&tmp);
    let receive = || m.stopped.recv_timeout(Duration::from_secs(10)).unwrap();
    thread::scope(|scope| {
        let unmount = scope.spawn(|| running.unmount());
        let Stop::Requested(request) = receive() else {
            panic!("not a request");
        };
        thread::sleep(Duration::from_millis(50));
        assert!(!unmount.is_finished());
        request.finish();
        unmount.join().unwrap().unwrap();

        let unmount = scope.spawn(|| running.unmount());
        // As when the process crashes.
        drop(receive());
        let error = format!("{:#}", unmount.join().unwrap().unwrap_err());
        assert!(error.contains("has ended"), "{error}");
    });
}

#[test]
fn unmount_is_refused_while_files_are_open() {
    let tmp = tempdir();
    let m = mount(&tmp, "/mnt/a");
    let handle = m.store.open(m.file("a.txt")).unwrap();
    let error = format!("{:#}", running(&tmp).unmount().unwrap_err());
    assert!(error.contains("1 open file(s)"), "{error}");
    assert!(m.stopped.try_recv().is_err());
    m.store.release(m.file("a.txt"), handle);
}
