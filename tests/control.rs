//! End-to-end tests of the control socket and the mount cache, without a real repository.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Result, bail};
use fuse_svn::cache::{Location, MountCache, Removed, prune_unused};
use fuse_svn::content::{ContentStore, Evicted, Settings};
use fuse_svn::control::{ControlServer, MountInfo, Response, discover};
use fuse_svn::svn::{EntryKind, ExportDepth, ListEntry, RepoInfo, SpecialPaths, SvnBackend};
use fuse_svn::tree::{ROOT, Tree};
use tempfile::TempDir;

const HOUR: Duration = Duration::from_secs(3600);
const URL: &str = "fake://repo";
const FILES: [(&str, &str); 2] = [("a.txt", "hello"), ("sub/b.txt", "hi")];

struct FakeSvn;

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
        for (path, content) in FILES {
            let Ok(rel) = Path::new(path).strip_prefix(dir) else {
                continue;
            };
            if depth == ExportDepth::Infinity || rel.components().count() == 1 {
                let target = dest.join(rel);
                fs::create_dir_all(target.parent().unwrap())?;
                fs::write(target, content)?;
            }
        }
        Ok(())
    }
}

/// What a running mount consists of, minus FUSE.
struct Mount {
    server: ControlServer,
    store: Arc<ContentStore<FakeSvn>>,
    cache: MountCache,
    info: MountInfo,
    socket: PathBuf,
}

impl Mount {
    /// Accesses `a.txt`, which caches the top-level directory.
    fn fill_cache(&self) {
        let file = self.store.tree().lookup(ROOT, "a.txt").unwrap();
        let handle = self.store.open(file).unwrap();
        self.store.release(file, handle);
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

fn mount(tmp: &TempDir, mountpoint: &str) -> Mount {
    let entry = |path: &str, kind, size| ListEntry {
        path: path.into(),
        kind,
        size,
        mtime: UNIX_EPOCH,
    };
    let entries: Vec<ListEntry> = std::iter::once(entry("sub", EntryKind::Dir, 0))
        .chain(FILES.map(|(path, content)| entry(path, EntryKind::File, content.len() as u64)))
        .collect();
    let tree = Tree::build(&entries, &SpecialPaths::default(), UNIX_EPOCH);
    let (cache, saved_dirs) = MountCache::open(&tmp.path().join("cache"), &location()).unwrap();
    let store = ContentStore::new(
        FakeSvn,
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
    let server = ControlServer::start(&runtime_dir(tmp), info.clone(), store.clone()).unwrap();
    Mount {
        server,
        store,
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

    let running = discover(&runtime_dir(&tmp)).unwrap().remove(0);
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
    let error = ControlServer::start(&dir, m.info.clone(), m.store.clone()).unwrap_err();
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
