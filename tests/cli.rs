//! Runs the binary for everything that needs no actual mount.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, SystemTime};

use fuse_svn::cache::{Location, MountCache};
use fuse_svn::content::{Evicted, Fetched, SavedDir, Stats};
use fuse_svn::control::{MountInfo, MountStatus, Request, Response};
use tempfile::TempDir;

struct Cli {
    dir: TempDir,
}

impl Cli {
    fn new() -> Cli {
        Cli {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fuse-svn"));
        cmd.args(args)
            .env("FUSE_SVN_RUNTIME_DIR", self.dir.path().join("run"))
            .env("FUSE_SVN_CACHE_DIR", self.dir.path().join("cache"));
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Stdout of a command that must succeed.
    fn stdout(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        String::from_utf8(out.stdout).unwrap()
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn no_mounts_are_reported_as_text() {
    let cli = Cli::new();
    for args in [["list"], ["stats"]] {
        assert_eq!(cli.stdout(&args), "no running mounts\n", "{args:?}");
    }
    for args in [&["prune"][..], &["prune", "--idle", "5m"], &["erase"]] {
        let nothing = "unused caches: freed 0 files, 0 B\n";
        assert_eq!(cli.stdout(args), nothing, "{args:?}");
    }
}

#[test]
fn no_mounts_are_an_empty_json_array() {
    let cli = Cli::new();
    for args in [["list", "--json"], ["stats", "--json"]] {
        assert_eq!(cli.stdout(&args), "[]\n", "{args:?}");
    }
}

#[test]
fn directory_outside_any_mount_is_an_error() {
    let cli = Cli::new();
    let existing = cli.dir.path().to_str().unwrap();
    for args in [
        ["stats", existing],
        ["prune", existing],
        ["erase", existing],
        ["fetch", existing],
        ["unmount", existing],
        ["stats", "/does/not/exist"],
    ] {
        let out = cli.run(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(
            stderr(&out).contains("not inside a running mount"),
            "{args:?}: {}",
            stderr(&out)
        );
    }
}

#[test]
fn conflicting_arguments_are_rejected() {
    let cli = Cli::new();
    for args in [
        &["prune", "--cache-dir", "/some/dir", "/mnt"][..],
        &["erase", "--cache-dir", "/some/dir", "/mnt"],
        &["erase", "--idle", "1m"],
        &["fetch"],
        &["fetch", "/mnt/a", "/mnt/b"],
        &["unmount"],
        &["https://example.org/svn", "/mnt"],
        &[],
    ] {
        assert_eq!(cli.run(args).status.code(), Some(2), "{args:?}");
    }
}

/// A cache whose mount has ended, last used `age` ago. Holds one file of 2 KiB.
fn unused_cache(cache_dir: &Path, age: Duration) -> PathBuf {
    let location = Location {
        uuid: "abc-123".into(),
        relative_url: "^/trunk".into(),
        revision: 7,
    };
    let (cache, _) = MountCache::open(cache_dir, &location).unwrap();
    let content = cache.content_dir();
    fs::write(content.join("file"), [0; 2048]).unwrap();
    let saved = SavedDir {
        path: String::new(),
        last_access: SystemTime::now() - age,
    };
    let evict_after = Duration::from_secs(600);
    cache.keep(location, evict_after, vec![saved]).unwrap();
    content
}

#[test]
fn prune_frees_expired_and_erase_all_unused_caches() {
    let cli = Cli::new();
    let cache_dir = cli.dir.path().join("cache");
    let foreign = cache_dir.join("foreign");
    fs::create_dir_all(&foreign).unwrap();
    let nothing = "unused caches: freed 0 files, 0 B\n";
    let one = "unused caches: freed 1 file, 2.0 KiB\n";

    let cache = unused_cache(&cache_dir, Duration::from_secs(300));
    assert_eq!(cli.stdout(&["prune"]), nothing);
    assert_eq!(cli.stdout(&["prune", "--idle", "10m"]), nothing);
    assert!(cache.exists());
    assert_eq!(cli.stdout(&["prune", "--idle", "1m"]), one);
    assert!(!cache.exists());

    unused_cache(&cache_dir, Duration::from_secs(900));
    assert_eq!(cli.stdout(&["prune"]), one);

    unused_cache(&cache_dir, Duration::ZERO);
    let other = cli.dir.path().join("other");
    unused_cache(&other, Duration::ZERO);
    assert_eq!(cli.stdout(&["erase"]), one);
    let args = ["erase", "--cache-dir", other.to_str().unwrap()];
    assert_eq!(cli.stdout(&args), one);
    assert!(foreign.is_dir());
}

#[test]
fn mount_point_must_exist() {
    let cli = Cli::new();
    let missing = cli.dir.path().join("missing");
    let out = cli.run(&["mount", "file:///does/not/exist", missing.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("cannot mount on"), "{}", stderr(&out));
}

/// Answers control requests like a mount at `/mnt/<id>` that responds to prune with `pruned`.
fn fake_mount(cli: &Cli, id: &str, pruned: Response) {
    fake_mount_at(cli, id, format!("/mnt/{id}").into(), pruned);
}

/// Reports the requested path of a fetch as the fetched directory.
fn fake_mount_at(cli: &Cli, id: &str, mountpoint: PathBuf, pruned: Response) {
    let runtime_dir = cli.dir.path().join("run");
    fs::create_dir_all(&runtime_dir).unwrap();
    let listener = UnixListener::bind(runtime_dir.join(format!("{id}.sock"))).unwrap();
    let status = Response::Status(MountStatus {
        info: MountInfo {
            id: id.to_owned(),
            pid: 1,
            url: "file:///repo".to_owned(),
            revision: 7,
            mountpoint,
            cache_dir: "/cache".into(),
            started_at: 0,
        },
        stats: Stats::default(),
    });
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let response = match serde_json::from_str(&line).unwrap() {
                Request::Status => status.clone(),
                Request::Prune { .. } => pruned.clone(),
                Request::Fetch { path } => Response::Fetched(Fetched {
                    dir: path.to_str().unwrap().to_owned(),
                    files: 1,
                    ..Fetched::default()
                }),
                Request::Unmount => Response::Unmounted,
            };
            writeln!(stream, "{}", serde_json::to_string(&response).unwrap()).unwrap();
        }
    });
}

#[test]
fn failed_prune_does_not_stop_the_others() {
    let cli = Cli::new();
    fake_mount(&cli, "a", Response::Error("broken".to_owned()));
    fake_mount(
        &cli,
        "b",
        Response::Pruned(Evicted {
            dirs: 1,
            files: 2,
            bytes: 1,
            dirs_in_use: 1,
        }),
    );

    let out = cli.run(&["prune"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "/mnt/b: freed 2 files, 1 B (kept 1 directory in use)\n\
         unused caches: freed 0 files, 0 B\n"
    );
    assert!(stderr(&out).contains("/mnt/a"), "{}", stderr(&out));

    assert!(cli.run(&["prune", "/mnt/b/sub"]).status.success());
}

#[test]
fn json_is_an_array_even_for_a_single_mount() {
    let cli = Cli::new();
    for id in ["a", "b"] {
        fake_mount(&cli, id, Response::Pruned(Evicted::default()));
    }
    let mountpoints = |args: &[&str]| -> Vec<String> {
        let mounts: Vec<MountStatus> = serde_json::from_str(&cli.stdout(args)).unwrap();
        mounts
            .iter()
            .map(|m| m.info.mountpoint.display().to_string())
            .collect()
    };
    assert_eq!(mountpoints(&["list", "--json"]), ["/mnt/a", "/mnt/b"]);
    assert_eq!(mountpoints(&["stats", "/mnt/b", "--json"]), ["/mnt/b"]);
}

#[test]
fn fetch_sends_the_path_inside_the_mount() {
    let cli = Cli::new();
    let dir = cli.dir.path().canonicalize().unwrap();
    let mountpoint = dir.join("mnt");
    fs::create_dir(&mountpoint).unwrap();
    fs::create_dir(mountpoint.join("sub")).unwrap();
    symlink(&dir, dir.join("link")).unwrap();
    symlink(mountpoint.join("sub"), dir.join("into")).unwrap();
    fake_mount_at(
        &cli,
        "a",
        mountpoint.clone(),
        Response::Pruned(Evicted::default()),
    );

    let root = mountpoint.to_str().unwrap();
    for (path, inside) in [
        ("mnt", ""),
        ("mnt/./sub/file", "/sub/file"),
        // Exists only in the eyes of the mount.
        ("link/mnt/sub", "/sub"),
        ("mnt/../mnt/sub", "/sub"),
        ("into", "/sub"),
        ("into/x", "/sub/x"),
    ] {
        let path = format!("{}/{path}", dir.display());
        assert_eq!(
            cli.stdout(&["fetch", &path]),
            format!("{root}{inside}: fetched 1 file, 0 B\n"),
            "{path}"
        );
    }
    let outside = format!("{root}/../other");
    assert_eq!(cli.run(&["fetch", &outside]).status.code(), Some(1));
}

#[test]
fn unmount_reports_the_mount_point() {
    let cli = Cli::new();
    fake_mount(&cli, "a", Response::Pruned(Evicted::default()));
    assert_eq!(
        cli.stdout(&["unmount", "/mnt/a/sub"]),
        "/mnt/a: unmounted\n"
    );
}
