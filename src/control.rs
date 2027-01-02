//! Control channel between the CLI and running mounts.
//!
//! Every mount listens on the Unix socket `<runtime_dir>/<id>.sock`. A client sends one
//! [`Request`] as a JSON line and receives one [`Response`] as a JSON line.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::mem::offset_of;
use std::net::Shutdown;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::content::{ContentStore, Evicted, Stats};
use crate::svn::SvnBackend;

/// How long the server waits for a client, and a client for a status.
const IO_TIMEOUT: Duration = Duration::from_secs(3);
/// Deleting a large cache may take a while.
const PRUNE_TIMEOUT: Duration = Duration::from_secs(120);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_REQUEST_BYTES: usize = 4096;
const MAX_RESPONSE_BYTES: u64 = 64 * 1024;
/// Size of `sun_path`, including the terminating NUL.
const SUN_PATH_BYTES: usize =
    size_of::<libc::sockaddr_un>() - offset_of!(libc::sockaddr_un, sun_path);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountInfo {
    pub id: String,
    pub pid: u32,
    pub url: String,
    pub revision: u64,
    /// Canonical path of the mount point.
    pub mountpoint: PathBuf,
    /// Directory holding the cached content.
    pub cache_dir: PathBuf,
    /// Start time in seconds since the Unix epoch.
    pub started_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountStatus {
    #[serde(flatten)]
    pub info: MountInfo,
    pub stats: Stats,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Status,
    /// Free the content of directories without open files that are idle for at least `idle`, by
    /// default for the idle time configured for the mount.
    Prune {
        idle: Option<Duration>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Response {
    Status(MountStatus),
    Pruned(Evicted),
    Error(String),
}

/// Serves control requests in the background; stops and removes the socket when dropped.
#[derive(Debug)]
pub struct ControlServer {
    socket: PathBuf,
    stop: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl ControlServer {
    pub fn start<B: SvnBackend + 'static>(
        runtime_dir: &Path,
        info: MountInfo,
        store: Arc<ContentStore<B>>,
    ) -> Result<ControlServer> {
        let socket = runtime_dir.join(format!("{}.sock", info.id));
        let len = socket.as_os_str().as_bytes().len();
        ensure!(
            len < SUN_PATH_BYTES,
            "control socket path {} is too long ({len} bytes, at most {} are possible); \
             set FUSE_SVN_RUNTIME_DIR to a shorter directory",
            socket.display(),
            SUN_PATH_BYTES - 1
        );
        prepare_runtime_dir(runtime_dir)?;
        let (stop, stopped) = UnixStream::pair().context("cannot create control channel")?;
        let listener =
            bind(&socket).with_context(|| format!("cannot listen on {}", socket.display()))?;
        let thread = thread::spawn(move || {
            if let Err(e) = serve(&listener, &StopSignal(stopped), &info, &store) {
                tracing::error!("control socket failed: {e}");
            }
        });
        Ok(ControlServer {
            socket,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        // Unlike closing, this also works if a child process has inherited the descriptor.
        let _ = self.stop.shutdown(Shutdown::Both);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        remove_socket(&self.socket);
    }
}

/// Creates `dir` for the current user only, or checks that it is private already.
fn prepare_runtime_dir(dir: &Path) -> Result<()> {
    let create = |dir: &Path, recursive| {
        DirBuilder::new()
            .recursive(recursive)
            .mode(0o700)
            .create(dir)
    };
    let cannot_create = || format!("cannot create runtime directory {}", dir.display());
    if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        create(parent, true).with_context(cannot_create)?;
    }
    match create(dir, false) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        result => result.with_context(cannot_create)?,
    }
    let meta = fs::symlink_metadata(dir).with_context(cannot_create)?;
    ensure!(
        meta.is_dir(),
        "runtime directory {} is not a directory",
        dir.display()
    );
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        meta.uid() == uid,
        "runtime directory {} belongs to another user",
        dir.display()
    );
    ensure!(
        meta.mode() & 0o077 == 0,
        "runtime directory {} is accessible to other users; run `chmod 700` on it",
        dir.display()
    );
    Ok(())
}

/// Binds under a temporary name first: between `bind` and `listen` a socket refuses connections,
/// which [`discover`] would take for a dead mount.
fn bind(socket: &Path) -> io::Result<UnixListener> {
    // Not longer than the final name, so it fits into `sun_path` as well.
    let tmp = socket.with_extension("new");
    let listener = UnixListener::bind(&tmp)?;
    listener
        .set_nonblocking(true)
        .and_then(|()| fs::set_permissions(&tmp, Permissions::from_mode(0o600)))
        .and_then(|()| fs::rename(&tmp, socket))
        .inspect_err(|_| remove_socket(&tmp))?;
    Ok(listener)
}

fn remove_socket(socket: &Path) {
    match fs::remove_file(socket) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            tracing::warn!("cannot remove socket {}: {e}", socket.display());
        }
        _ => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Ready,
    Stopped,
    TimedOut,
}

/// Becomes readable once the server is to stop.
struct StopSignal(UnixStream);

impl StopSignal {
    /// Waits until `fd` is readable, the server is to stop, or `deadline` has passed.
    fn wait(&self, fd: Option<BorrowedFd>, deadline: Option<Instant>) -> io::Result<Wait> {
        let mut fds: Vec<libc::pollfd> = std::iter::once(self.0.as_fd())
            .chain(fd)
            .map(|fd| libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            })
            .collect();
        loop {
            let timeout = deadline.map_or(-1, |d| {
                let left = d.saturating_duration_since(Instant::now());
                i32::try_from(left.as_micros().div_ceil(1000)).unwrap_or(i32::MAX)
            });
            // SAFETY: the pointer and length describe `fds`, whose descriptors are all borrowed
            // for the duration of the call.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
            match n {
                0 => return Ok(Wait::TimedOut),
                1.. if fds[0].revents != 0 => return Ok(Wait::Stopped),
                1.. => return Ok(Wait::Ready),
                _ => {
                    let e = io::Error::last_os_error();
                    if !matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) {
                        return Err(e);
                    }
                }
            }
        }
    }
}

/// Handles one connection after the other until stopped. Only pruning, which may take long, runs
/// on the side, so that the mount keeps answering status requests meanwhile.
fn serve<B: SvnBackend>(
    listener: &UnixListener,
    stop: &StopSignal,
    info: &MountInfo,
    store: &ContentStore<B>,
) -> io::Result<()> {
    thread::scope(|scope| {
        while stop.wait(Some(listener.as_fd()), None)? != Wait::Stopped {
            let client = match listener.accept() {
                Ok((client, _)) => client,
                Err(e) => {
                    // E.g. out of descriptors: the connection stays pending, so do not spin on it.
                    tracing::debug!("cannot accept control connection: {e}");
                    stop.wait(None, Some(Instant::now() + ACCEPT_RETRY_DELAY))?;
                    continue;
                }
            };
            let result = prepare_client(&client).and_then(|()| match read_request(&client, stop) {
                Ok(None) => Ok(()),
                Ok(Some(Request::Status)) => {
                    let status = MountStatus {
                        info: info.clone(),
                        stats: store.stats(),
                    };
                    respond(&client, &Response::Status(status))
                }
                Ok(Some(Request::Prune { idle })) => {
                    scope.spawn(move || {
                        let evicted = store.prune(idle);
                        log_failure(respond(&client, &Response::Pruned(evicted)));
                    });
                    Ok(())
                }
                Err(e) => respond(&client, &Response::Error(format!("{e:#}"))),
            });
            log_failure(result);
        }
        Ok(())
    })
}

fn prepare_client(client: &UnixStream) -> Result<()> {
    // Some platforms let accepted sockets inherit the mode of the listener.
    client.set_nonblocking(false)?;
    client.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(())
}

fn respond(mut client: &UnixStream, response: &Response) -> Result<()> {
    // Paths that are not UTF-8 have no JSON representation.
    let line = json_line(response).or_else(|e| json_line(&Response::Error(format!("{e:#}"))))?;
    client.write_all(&line)?;
    Ok(())
}

fn log_failure(result: Result<()>) {
    if let Err(e) = result {
        tracing::debug!("control connection failed: {e}");
    }
}

/// Reads one request; `None` if the server is to stop. The deadline covers the whole request, so
/// a client that sends byte by byte cannot occupy the server either.
fn read_request(mut client: &UnixStream, stop: &StopSignal) -> Result<Option<Request>> {
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut request = Vec::new();
    let mut chunk = [0; 512];
    let end = loop {
        match stop.wait(Some(client.as_fd()), Some(deadline))? {
            Wait::Ready => {}
            Wait::Stopped => return Ok(None),
            Wait::TimedOut => bail!("timed out waiting for the request"),
        }
        let n = client.read(&mut chunk)?;
        request.extend_from_slice(&chunk[..n]);
        let newline = request.iter().position(|b| *b == b'\n');
        if newline.is_some() || n == 0 {
            break newline.unwrap_or(request.len());
        }
        ensure!(request.len() <= MAX_REQUEST_BYTES, "request too long");
    };
    serde_json::from_slice(&request[..end])
        .map(Some)
        .context("malformed request")
}

fn json_line(message: &impl Serialize) -> Result<Vec<u8>> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(line)
}

/// Sends a request and waits for its response; `Response::Error` becomes an error.
fn ask(mut stream: &UnixStream, request: &Request, timeout: Duration) -> Result<Response> {
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.write_all(&json_line(request)?)?;
    let mut line = Vec::new();
    BufReader::new(stream.take(MAX_RESPONSE_BYTES)).read_until(b'\n', &mut line)?;
    match serde_json::from_slice(&line).context("malformed response")? {
        Response::Error(e) => bail!("mount reported: {e}"),
        response => Ok(response),
    }
}

/// A mount that answered on its control socket.
#[derive(Debug, Clone)]
pub struct RunningMount {
    pub status: MountStatus,
    pub socket: PathBuf,
}

impl RunningMount {
    pub fn prune(&self, idle: Option<Duration>) -> Result<Evicted> {
        let failed = || {
            format!(
                "cannot prune the mount at {}",
                self.status.info.mountpoint.display()
            )
        };
        let stream = UnixStream::connect(&self.socket).with_context(failed)?;
        match ask(&stream, &Request::Prune { idle }, PRUNE_TIMEOUT).with_context(failed)? {
            Response::Pruned(evicted) => Ok(evicted),
            other => bail!("{}: unexpected response {other:?}", failed()),
        }
    }
}

/// Directory of the control sockets: `$FUSE_SVN_RUNTIME_DIR`, else `$XDG_RUNTIME_DIR/fuse-svn`,
/// else `$HOME/.local/state/fuse-svn`.
pub fn runtime_dir() -> Result<PathBuf> {
    runtime_dir_from(|name| std::env::var_os(name))
}

fn runtime_dir_from(var: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    let dir = |name: &str| var(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    dir("FUSE_SVN_RUNTIME_DIR")
        .or_else(|| dir("XDG_RUNTIME_DIR").map(|d| d.join("fuse-svn")))
        .or_else(|| dir("HOME").map(|d| d.join(".local/state/fuse-svn")))
        .context(
            "no directory for control sockets: set FUSE_SVN_RUNTIME_DIR, XDG_RUNTIME_DIR or HOME",
        )
}

/// All running mounts, sorted by mount point. Sockets of dead mounts are removed.
pub fn discover(runtime_dir: &Path) -> Result<Vec<RunningMount>> {
    let cannot_read = || format!("cannot read runtime directory {}", runtime_dir.display());
    let entries = match fs::read_dir(runtime_dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries.with_context(cannot_read)?,
    };
    let mut mounts = Vec::new();
    for entry in entries {
        let entry = entry.with_context(cannot_read)?;
        let socket = entry.path();
        if socket.extension().is_some_and(|e| e == "sock")
            && entry.file_type().is_ok_and(|t| t.is_socket())
        {
            mounts.extend(query(socket));
        }
    }
    mounts.sort_by(|a, b| a.status.info.mountpoint.cmp(&b.status.info.mountpoint));
    Ok(mounts)
}

/// Asks the mount behind `socket` for its status, removing the socket if nobody listens.
fn query(socket: PathBuf) -> Option<RunningMount> {
    let answer = match UnixStream::connect(&socket) {
        Ok(stream) => ask(&stream, &Request::Status, IO_TIMEOUT),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            remove_socket(&socket);
            return None;
        }
        // Unmounted since the directory was read.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => Err(e.into()),
    };
    match answer {
        Ok(Response::Status(status)) => Some(RunningMount { status, socket }),
        Ok(other) => {
            tracing::warn!("{}: unexpected response {other:?}", socket.display());
            None
        }
        Err(e) => {
            tracing::warn!("no status from {}: {e:#}", socket.display());
            None
        }
    }
}

/// The mount that contains `path` (the innermost one if mounts are nested).
pub fn find_mount<'a>(mounts: &'a [RunningMount], path: &Path) -> Option<&'a RunningMount> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.status.info.mountpoint))
        .max_by_key(|m| m.status.info.mountpoint.components().count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    /// Short, because of the limited socket path length.
    fn tempdir() -> TempDir {
        tempfile::Builder::new()
            .prefix("fsvn")
            .tempdir_in("/tmp")
            .unwrap()
    }

    fn mount(mountpoint: &str) -> RunningMount {
        RunningMount {
            status: MountStatus {
                info: MountInfo {
                    id: "1-a".into(),
                    pid: 1,
                    url: "file:///r".into(),
                    revision: 7,
                    mountpoint: mountpoint.into(),
                    cache_dir: "/c".into(),
                    started_at: 1,
                },
                stats: Stats::default(),
            },
            socket: "/s".into(),
        }
    }

    #[test]
    fn runtime_dir_prefers_specific_variables_and_ignores_empty_ones() {
        let resolve = |vars: &[(&str, &str)]| {
            runtime_dir_from(|name| {
                vars.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, v)| OsString::from(v))
            })
            .ok()
        };
        let all = [
            ("FUSE_SVN_RUNTIME_DIR", "/own"),
            ("XDG_RUNTIME_DIR", "/xdg"),
            ("HOME", "/home"),
        ];
        assert_eq!(resolve(&all), Some("/own".into()));
        assert_eq!(resolve(&all[1..]), Some("/xdg/fuse-svn".into()));
        assert_eq!(
            resolve(&[("FUSE_SVN_RUNTIME_DIR", ""), all[1]]),
            Some("/xdg/fuse-svn".into())
        );
        assert_eq!(
            resolve(&[("XDG_RUNTIME_DIR", ""), all[2]]),
            Some("/home/.local/state/fuse-svn".into())
        );
        assert_eq!(resolve(&[("HOME", "")]), None);
    }

    #[test]
    fn finds_innermost_mount_by_path_component() {
        let mounts = [mount("/m/a"), mount("/m/a/b/c"), mount("/m/a/b")];
        let find = |path: &str| {
            find_mount(&mounts, Path::new(path))
                .map(|m| m.status.info.mountpoint.to_str().unwrap().to_owned())
        };
        assert_eq!(find("/m/a").as_deref(), Some("/m/a"));
        assert_eq!(find("/m/a/b/x").as_deref(), Some("/m/a/b"));
        assert_eq!(find("/m/a/b/c/d").as_deref(), Some("/m/a/b/c"));
        assert_eq!(find("/m/ab"), None);
        assert_eq!(find("/m"), None);
    }

    #[test]
    fn messages_survive_json() {
        let response = Response::Status(mount("/m").status);
        let line = json_line(&response).unwrap();
        assert_eq!(serde_json::from_slice::<Response>(&line).unwrap(), response);
        let request = Request::Prune {
            idle: Some(Duration::from_millis(1500)),
        };
        let line = json_line(&request).unwrap();
        assert_eq!(serde_json::from_slice::<Request>(&line).unwrap(), request);
    }

    #[test]
    fn creates_private_runtime_dir() {
        let tmp = tempdir();
        let dir = tmp.path().join("a/b");
        prepare_runtime_dir(&dir).unwrap();
        prepare_runtime_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    }

    #[test]
    fn refuses_shared_or_symlinked_runtime_dir() {
        let tmp = tempdir();
        let shared = tmp.path().join("shared");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, Permissions::from_mode(0o750)).unwrap();
        assert!(prepare_runtime_dir(&shared).is_err());
        assert_eq!(fs::metadata(&shared).unwrap().mode() & 0o777, 0o750);

        let link = tmp.path().join("link");
        symlink(tmp.path(), &link).unwrap();
        assert!(prepare_runtime_dir(&link).is_err());
    }

    #[test]
    fn discover_keeps_everything_but_dead_sockets() {
        let tmp = tempdir();
        assert!(discover(&tmp.path().join("missing")).unwrap().is_empty());

        let path = |name: &str| tmp.path().join(name);
        drop(UnixListener::bind(path("dead.sock")).unwrap());
        drop(UnixListener::bind(path("starting.new")).unwrap());
        fs::write(path("file.sock"), "").unwrap();
        symlink(path("starting.new"), path("link.sock")).unwrap();
        assert!(discover(tmp.path()).unwrap().is_empty());
        assert!(!path("dead.sock").exists());
        assert!(path("starting.new").exists());
        assert!(path("file.sock").exists());
        assert!(path("link.sock").is_symlink());
    }

    #[test]
    fn discover_skips_but_keeps_mounts_that_answer_badly() {
        let tmp = tempdir();
        let socket = tmp.path().join("bad.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut request = String::new();
            BufReader::new(&client).read_line(&mut request).unwrap();
            client.write_all(b"nonsense\n").unwrap();
            listener
        });
        assert!(discover(tmp.path()).unwrap().is_empty());
        assert!(socket.exists());
        server.join().unwrap();
    }

    #[test]
    fn stop_signal_interrupts_and_times_out() {
        let (stop, stopped) = UnixStream::pair().unwrap();
        let signal = StopSignal(stopped);
        let soon = || Some(Instant::now() + Duration::from_millis(10));
        assert_eq!(signal.wait(None, soon()).unwrap(), Wait::TimedOut);
        // A duplicate, as a child process might have inherited it, must not matter.
        let _inherited = stop.try_clone().unwrap();
        stop.shutdown(Shutdown::Both).unwrap();
        assert_eq!(signal.wait(None, None).unwrap(), Wait::Stopped);
    }
}
