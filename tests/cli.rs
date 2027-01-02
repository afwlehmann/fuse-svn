//! Runs the binary for everything that needs no actual mount.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Output};
use std::thread;

use fuse_svn::content::{Evicted, Stats};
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
    // FUSE_SVN_CACHE_DIR is set, which must not make plain `prune` ask for --stale.
    for args in [
        &["list"][..],
        &["stats"],
        &["prune"],
        &["prune", "--idle", "5m"],
    ] {
        assert_eq!(cli.stdout(args), "no running mounts\n", "{args:?}");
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
        &["prune", "--stale", "/some/dir"][..],
        &["prune", "--stale", "--idle", "1m"],
        &["prune", "--cache-dir", "/some/dir"],
        &["https://example.org/svn", "/mnt"],
        &[],
    ] {
        assert_eq!(cli.run(args).status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn prune_stale_keeps_foreign_directories() {
    let cli = Cli::new();
    assert_eq!(
        cli.stdout(&["prune", "--stale"]),
        "removed 0 stale caches, 0 B\n"
    );
    let foreign = cli.dir.path().join("cache/foreign");
    fs::create_dir_all(&foreign).unwrap();
    cli.stdout(&["prune", "--stale"]);
    assert!(foreign.is_dir());
}

#[test]
fn prune_stale_removes_leftovers_of_crashed_mounts() {
    let cli = Cli::new();
    let leftover = |cache_dir: &str| {
        let cache_dir = cli.dir.path().join(cache_dir);
        let cache = fuse_svn::cache::MountCache::create(&cache_dir).unwrap();
        let root = cache_dir.join(cache.id());
        drop(cache);
        // A crashed mount leaves the same layout behind, with nobody holding the lock.
        fs::create_dir_all(root.join("content")).unwrap();
        fs::write(root.join("lock"), "").unwrap();
        fs::write(root.join("content/file"), [0; 2048]).unwrap();
        root
    };

    let from_env = leftover("cache");
    let from_option = leftover("other");
    let removed = "removed 1 stale cache, 2.0 KiB\n";
    assert_eq!(cli.stdout(&["prune", "--stale"]), removed);
    assert!(!from_env.exists());
    assert!(from_option.exists());

    let other = cli.dir.path().join("other");
    let args = ["prune", "--stale", "--cache-dir", other.to_str().unwrap()];
    assert_eq!(cli.stdout(&args), removed);
    assert!(!from_option.exists());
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
    let runtime_dir = cli.dir.path().join("run");
    fs::create_dir_all(&runtime_dir).unwrap();
    let listener = UnixListener::bind(runtime_dir.join(format!("{id}.sock"))).unwrap();
    let status = Response::Status(MountStatus {
        info: MountInfo {
            id: id.to_owned(),
            pid: 1,
            url: "file:///repo".to_owned(),
            revision: 7,
            mountpoint: format!("/mnt/{id}").into(),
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
                Request::Status => &status,
                Request::Prune { .. } => &pruned,
            };
            writeln!(stream, "{}", serde_json::to_string(response).unwrap()).unwrap();
        }
    });
}

#[test]
fn failed_prune_does_not_stop_the_others() {
    let cli = Cli::new();
    fake_mount(&cli, "a", Response::Error("broken".to_owned()));
    fake_mount(&cli, "b", Response::Pruned(Evicted { dirs: 2, bytes: 1 }));

    let out = cli.run(&["prune"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "/mnt/b: freed 2 directories, 1 B\n"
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
