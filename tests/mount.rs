//! Runs the binary with real mounts of a local repository and uses them through the kernel.
//!
//! Mounting needs privileges that are not available everywhere, so these tests are ignored by
//! default. Run them with `cargo test --test mount -- --ignored`; then a failing mount is a failing
//! test.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::iter;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use fuse_svn::control::MountStatus;
use tempfile::TempDir;

/// Generous, because it only matters when something is broken.
const DEADLINE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Larger than what the kernel reads ahead, so that reading its end has to reach the mount.
const BIG_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Too many for a single reply to a directory listing.
const MANY_FILES: usize = 500;

/// Polls `ready` until it returns a value; panics once the deadline has passed.
fn wait_for<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(POLL_INTERVAL);
    }
}

fn run(cmd: &mut Command) -> String {
    let out = cmd.output().expect("failed to spawn");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{cmd:?}: {stderr}");
    String::from_utf8(out.stdout).unwrap()
}

fn unmount(mountpoint: &Path, force: bool) -> io::Result<Output> {
    let (program, flag) = match (cfg!(target_os = "macos"), force) {
        (true, false) => ("umount", None),
        (true, true) => ("umount", Some("-f")),
        (false, false) => ("fusermount3", Some("-u")),
        (false, true) => ("fusermount3", Some("-uz")),
    };
    Command::new(program).args(flag).arg(mountpoint).output()
}

/// A repository, and directories for the sockets, caches and mount points of its mounts.
struct Env {
    _dir: TempDir,
    /// Canonical path of `_dir`.
    root: PathBuf,
    url: String,
}

impl Env {
    fn new() -> Env {
        // Short, because of the limited socket path length.
        let dir = tempfile::Builder::new()
            .prefix("fsvn")
            .tempdir_in("/tmp")
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (repo, import) = (root.join("repo"), root.join("import"));

        fs::create_dir_all(import.join("dir/with space")).unwrap();
        fs::create_dir(import.join("empty")).unwrap();
        fs::create_dir(import.join("many")).unwrap();
        fs::create_dir(import.join("big")).unwrap();
        fs::write(import.join("a.txt"), "alpha\n").unwrap();
        fs::write(import.join("dir/b.txt"), "beta\n").unwrap();
        fs::write(import.join("dir/with space/c.txt"), "gamma\n").unwrap();
        fs::write(import.join("big/file"), big_content()).unwrap();
        for i in 0..MANY_FILES {
            fs::write(import.join(format!("many/{i}")), i.to_string()).unwrap();
        }
        // `svn import` turns these into the properties svn:executable and svn:special.
        let script = import.join("run.sh");
        fs::write(&script, "#!/bin/sh\necho it runs\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        symlink("dir/b.txt", import.join("link")).unwrap();

        let url = format!("file://{}", repo.display());
        run(Command::new("svnadmin").arg("create").arg(&repo));
        run(Command::new("svn")
            .args(["import", "-q", "-m", "init"])
            .args([import.as_os_str(), url.as_ref()]));
        Env {
            _dir: dir,
            root,
            url,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = iter::once(self.root.join("bin")).chain(std::env::split_paths(&path));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_fuse-svn"));
        cmd.args(args)
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .env("FUSE_SVN_RUNTIME_DIR", self.root.join("run"))
            .env("FUSE_SVN_CACHE_DIR", self.root.join("cache"));
        cmd
    }

    fn mounts(&self, command: &str) -> Vec<MountStatus> {
        let json = run(&mut self.command(&[command, "--json"]));
        serde_json::from_str(&json).unwrap()
    }

    /// Mounts the repository on the directory `name` and waits until it is usable.
    /// Without batching, so that the number of exports does not depend on the timing.
    fn mount(&self, name: &str) -> Mount<'_> {
        let mountpoint = self.root.join(name);
        fs::create_dir_all(&mountpoint).unwrap();
        let log = self.root.join(format!("{name}.log"));
        let child = self
            .command(&["mount", "--batch-window", "0s", &self.url])
            .arg(&mountpoint)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let mut mount = Mount {
            env: self,
            mountpoint,
            child,
            log,
        };
        wait_for("the mount", || {
            if let Some(status) = mount.child.try_wait().unwrap() {
                panic!("mounting failed with {status}");
            }
            mount.find("list")
        });
        mount
    }

    /// From now on, exports of new mounts hang for as long as the returned file exists. They create
    /// the other one when they start.
    fn hold_exports(&self) -> (PathBuf, PathBuf) {
        let (hold, started) = (self.root.join("hold"), self.root.join("started"));
        let path = std::env::var_os("PATH").unwrap();
        let svn = std::env::split_paths(&path)
            .map(|dir| dir.join("svn"))
            .find(|svn| svn.is_file())
            .unwrap();
        let script = format!(
            "#!/bin/sh\ncase \" $* \" in *' export '*)\n  : > '{}'\n  while [ -e '{}' ]; do sleep 0.05; done;;\nesac\nexec '{}' \"$@\"\n",
            started.display(),
            hold.display(),
            svn.display()
        );
        let wrapper = self.root.join("bin/svn");
        fs::create_dir(self.root.join("bin")).unwrap();
        fs::write(&wrapper, script).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        (hold, started)
    }

    fn sockets(&self) -> Vec<PathBuf> {
        fs::read_dir(self.root.join("run"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }
}

/// A running mount. Dropping it ends the process and removes the mount, whatever state they are in.
struct Mount<'a> {
    env: &'a Env,
    mountpoint: PathBuf,
    child: Child,
    log: PathBuf,
}

impl Mount<'_> {
    fn path(&self, path: &str) -> PathBuf {
        self.mountpoint.join(path)
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.path(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn find(&self, command: &str) -> Option<MountStatus> {
        self.env
            .mounts(command)
            .into_iter()
            .find(|m| m.info.mountpoint == self.mountpoint)
    }

    fn status(&self) -> MountStatus {
        self.find("stats").expect("mount is not running")
    }

    fn terminate(&self) {
        let pid = libc::pid_t::try_from(self.child.id()).unwrap();
        // SAFETY: `kill` has no memory safety preconditions. The child has not been waited for
        // successfully (see `is_running`), so the process id still belongs to it.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn wait_for_exit(&mut self) -> ExitStatus {
        wait_for("the process to exit", || self.child.try_wait().unwrap())
    }

    /// The process has ended as it should: successfully, without leaving a mount or socket.
    fn assert_ends_cleanly(&mut self) {
        let status = self.wait_for_exit();
        assert_eq!(status.code(), Some(0), "{status}");
        let device = |path: &Path| fs::metadata(path).unwrap().dev();
        assert_eq!(
            device(&self.mountpoint),
            device(&self.env.root),
            "still mounted"
        );
    }
}

impl Drop for Mount<'_> {
    fn drop(&mut self) {
        if self.is_running() {
            self.terminate();
            let deadline = Instant::now() + DEADLINE;
            while self.is_running() && Instant::now() < deadline {
                thread::sleep(POLL_INTERVAL);
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // Fails if nothing is mounted any more, which is the normal case.
        let _ = unmount(&self.mountpoint, true);
        if thread::panicking() {
            let log = fs::read_to_string(&self.log).unwrap_or_default();
            eprintln!("log of {}:\n{log}", self.mountpoint.display());
        }
    }
}

fn big_content() -> Vec<u8> {
    (0..BIG_FILE_BYTES).map(|i| (i % 251) as u8).collect()
}

/// Everything below `dir`: relative paths, with the mode (type and permissions) of each.
fn walk(dir: &Path) -> BTreeMap<String, u32> {
    fn visit(root: &Path, dir: &Path, found: &mut BTreeMap<String, u32>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            found.insert(name.to_owned(), meta.mode());
            if meta.is_dir() {
                visit(root, &path, found);
            }
        }
    }
    let mut found = BTreeMap::new();
    visit(dir, dir, &mut found);
    found
}

#[test]
#[ignore = "needs the privilege to mount; run with --ignored"]
fn tree_is_complete_and_read_only() {
    let env = Env::new();
    let mount = env.mount("mnt");

    let (dir, file) = (0o040_555, 0o100_444);
    let expected: BTreeMap<String, u32> = [
        ("a.txt", file),
        ("big", dir),
        ("big/file", file),
        ("dir", dir),
        ("dir/b.txt", file),
        ("dir/with space", dir),
        ("dir/with space/c.txt", file),
        ("empty", dir),
        ("link", 0o120_777),
        ("many", dir),
        ("run.sh", 0o100_555),
    ]
    .into_iter()
    .map(|(path, mode)| (path.to_owned(), mode))
    .chain((0..MANY_FILES).map(|i| (format!("many/{i}"), file)))
    .collect();
    assert_eq!(walk(&mount.mountpoint), expected);
    // Listing must not fetch any content.
    assert_eq!(mount.status().stats.exports, 0);

    assert_eq!(mount.read("a.txt"), "alpha\n");
    assert_eq!(mount.read("dir/with space/c.txt"), "gamma\n");
    assert_eq!(mount.read("many/499"), "499");
    assert!(fs::read(mount.path("big/file")).unwrap() == big_content());
    assert_eq!(
        fs::read_link(mount.path("link")).unwrap(),
        Path::new("dir/b.txt")
    );
    assert_eq!(mount.read("link"), "beta\n");
    assert_eq!(run(&mut Command::new(mount.path("run.sh"))), "it runs\n");

    let existing = mount.path("a.txt");
    for (what, result) in [
        (
            "open for writing",
            OpenOptions::new().write(true).open(&existing).map(drop),
        ),
        ("create", File::create(mount.path("new")).map(drop)),
        ("create directory", fs::create_dir(mount.path("new"))),
        ("remove", fs::remove_file(&existing)),
        ("rename", fs::rename(&existing, mount.path("new"))),
    ] {
        let kind = result.expect_err(what).kind();
        assert_eq!(kind, ErrorKind::ReadOnlyFilesystem, "{what}");
    }
    assert_eq!(mount.read("a.txt"), "alpha\n");
}

#[test]
#[ignore = "needs the privilege to mount; run with --ignored"]
fn open_file_survives_erase() {
    let env = Env::new();
    let mount = env.mount("mnt");
    assert_eq!(mount.read("dir/b.txt"), "beta\n");

    let mut file = File::open(mount.path("big/file")).unwrap();
    let mut content = vec![0; 10];
    file.read_exact(&mut content).unwrap();
    // The kernel may report the closing of the other file with a delay.
    wait_for("one open file", || {
        (mount.status().stats.open_files == 1).then_some(())
    });
    let mountpoint = mount.mountpoint.to_str().unwrap();
    let erase = || run(&mut env.command(&["erase", mountpoint]));
    assert_eq!(
        erase(),
        format!("{mountpoint}: freed 1 file, 5 B (kept 1 directory in use)\n")
    );

    file.read_to_end(&mut content).unwrap();
    assert!(content == big_content());
    let stats = mount.status().stats;
    assert_eq!((stats.dirs_cached, stats.exports), (1, 2));

    drop(file);
    wait_for("no open files", || {
        (mount.status().stats.open_files == 0).then_some(())
    });
    assert_eq!(erase(), format!("{mountpoint}: freed 1 file, 4.0 MiB\n"));
}

#[test]
#[ignore = "needs the privilege to mount; run with --ignored"]
fn fetched_content_is_read_without_export() {
    let env = Env::new();
    let mount = env.mount("mnt");
    let dir = mount.path("dir").to_str().unwrap().to_owned();
    assert_eq!(
        run(&mut env.command(&["fetch", &dir])),
        format!("{dir}: fetched 2 files, 11 B\n")
    );
    assert_eq!(mount.read("dir/b.txt"), "beta\n");
    assert_eq!(mount.read("dir/with space/c.txt"), "gamma\n");
    let stats = mount.status().stats;
    assert_eq!((stats.exports, stats.misses), (1, 0));
}

#[test]
#[ignore = "needs the privilege to mount; run with --ignored"]
fn fetch_does_not_hold_up_other_accesses() {
    let env = Env::new();
    let (hold, started) = env.hold_exports();
    let mount = env.mount("mnt");
    assert_eq!(mount.read("a.txt"), "alpha\n");

    fs::remove_file(&started).unwrap();
    File::create(&hold).unwrap();
    thread::scope(|scope| {
        let waiting = scope.spawn(|| mount.read("dir/b.txt"));
        wait_for("the export", || started.exists().then_some(()));
        let (done, others) = mpsc::channel();
        let mount = &mount;
        scope.spawn(move || {
            // Cached by the first export, but not known to the kernel yet.
            let script = mount.read("run.sh");
            let listed = walk(&mount.path("many")).len();
            let _ = done.send((script, listed));
        });
        let others = others.recv_timeout(DEADLINE / 4);
        let was_waiting = !waiting.is_finished();
        // Before anything can fail, so that no thread is left waiting.
        fs::remove_file(&hold).unwrap();
        assert_eq!(waiting.join().unwrap(), "beta\n");
        let (script, listed) = others.expect("held up by the fetch");
        assert!(was_waiting && script.contains("it runs"));
        assert_eq!(listed, MANY_FILES);
    });
}

#[test]
#[ignore = "needs the privilege to mount; run with --ignored"]
fn unmount_command_spares_open_files() {
    let env = Env::new();
    let mut mount = env.mount("mnt");
    let mountpoint = mount.mountpoint.to_str().unwrap().to_owned();
    let mut unmount = env.command(&["unmount", &mountpoint]);

    let mut file = File::open(mount.path("big/file")).unwrap();
    let refused = unmount.output().unwrap();
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success() && stderr.contains("1 open file"));
    let mut content = Vec::new();
    file.read_to_end(&mut content).unwrap();
    assert!(content == big_content());

    drop(file);
    wait_for("no open files", || {
        (mount.status().stats.open_files == 0).then_some(())
    });
    assert_eq!(run(&mut unmount), format!("{mountpoint}: unmounted\n"));
    // Gone as soon as the command returns.
    assert_eq!(env.sockets(), [] as [PathBuf; 0]);
    mount.assert_ends_cleanly();
}

#[test]
#[ignore = "needs the privilege to mount; run with --ignored"]
fn external_unmount_ends_the_process() {
    let env = Env::new();
    let mut mount = env.mount("mnt");
    assert_eq!(mount.read("a.txt"), "alpha\n");
    assert_eq!(env.sockets().len(), 1);

    // Others (such as an indexer) may look at a new mount, which then is busy for a moment.
    wait_for("unmounting", || {
        let out = unmount(&mount.mountpoint, false).unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let is_busy = stderr.to_lowercase().contains("busy");
        assert!(out.status.success() || is_busy, "{stderr}");
        out.status.success().then_some(())
    });
    mount.assert_ends_cleanly();
    assert_eq!(env.sockets(), [] as [PathBuf; 0]);
}

#[test]
#[ignore = "needs the privilege to mount; run with --ignored"]
fn remount_after_sigterm_is_served_from_the_cache() {
    let env = Env::new();
    let mut first = env.mount("mnt");
    assert_eq!(first.read("dir/b.txt"), "beta\n");
    assert_eq!(first.status().stats.exports, 1);
    assert_eq!(env.sockets().len(), 1);
    first.terminate();
    first.assert_ends_cleanly();
    assert_eq!(env.sockets(), [] as [PathBuf; 0]);
    drop(first);

    let second = env.mount("mnt");
    assert_eq!(second.read("dir/b.txt"), "beta\n");
    let stats = second.status().stats;
    assert_eq!((stats.exports, stats.misses), (0, 0));
    assert!(stats.hits > 0, "{stats:?}");
}

#[test]
#[ignore = "needs the privilege to mount; run with --ignored"]
fn simultaneous_mounts_of_the_same_url_are_independent() {
    let env = Env::new();
    let mut first = env.mount("first");
    let second = env.mount("second");

    let mountpoints: Vec<PathBuf> = env
        .mounts("list")
        .into_iter()
        .map(|m| m.info.mountpoint)
        .collect();
    assert_eq!(
        mountpoints,
        [first.mountpoint.clone(), second.mountpoint.clone()]
    );

    assert_eq!(first.read("a.txt"), "alpha\n");
    let (a, b) = (first.status(), second.status());
    assert_eq!((a.stats.exports, b.stats.exports), (1, 0));
    assert_eq!((&a.info.url, &b.info.url), (&env.url, &env.url));
    assert_ne!(a.info.cache_dir, b.info.cache_dir);

    first.terminate();
    first.assert_ends_cleanly();
    assert_eq!(second.read("a.txt"), "alpha\n");
    assert_eq!(second.status().stats.exports, 1);
}
