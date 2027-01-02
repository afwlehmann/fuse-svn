//! Thin wrapper around the `svn` command line client.
//!
//! All repository access goes through the [`SvnBackend`] trait so the rest of the
//! program (and its tests) never depend on a real `svn` binary.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Identity of the mounted repository location, resolved once at mount time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoInfo {
    pub uuid: String,
    /// Repository-relative URL of the mounted location, e.g. `^/trunk`.
    pub relative_url: String,
    /// The pinned revision all reads refer to.
    pub revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
}

/// One node of the recursive listing. `path` is relative to the mounted URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListEntry {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime: SystemTime,
}

/// Paths (relative to the mounted URL) carrying interesting properties.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpecialPaths {
    pub executable: HashSet<String>,
    /// `svn:special` files, i.e. symbolic links.
    pub special: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportDepth {
    /// Only the files directly inside the directory.
    Files,
    /// The directory with everything below it.
    Infinity,
}

pub trait SvnBackend: Send + Sync {
    fn info(&self, url: &str, revision: Option<u64>) -> Result<RepoInfo>;
    fn list(&self, url: &str, revision: u64) -> Result<Vec<ListEntry>>;
    fn special_paths(&self, url: &str, revision: u64) -> Result<SpecialPaths>;
    /// Export `url@revision` into `dest`, which must not exist yet.
    fn export(&self, url: &str, revision: u64, depth: ExportDepth, dest: &Path) -> Result<()>;
    /// Called when the mount ends: lets running exports fail soon, and later ones at once.
    fn cancel(&self) {}
}

/// Credentials passed to every `svn` invocation. The password is only ever sent via stdin.
#[derive(Debug, Clone, Default)]
pub struct Credentials {
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Default)]
pub struct SvnCli {
    credentials: Credentials,
    trust_server_cert: bool,
    running: Mutex<Running>,
}

/// The `svn` processes that [`SvnCli::cancel`] has to kill.
#[derive(Debug, Default)]
struct Running {
    is_cancelled: bool,
    /// By process id, which stays unique until the child has been waited for.
    children: HashMap<u32, Child>,
}

fn read_all(pipe: Option<impl Read>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut bytes)?;
    }
    Ok(bytes)
}

impl SvnCli {
    pub fn new(credentials: Credentials, trust_server_cert: bool) -> SvnCli {
        SvnCli {
            credentials,
            trust_server_cert,
            running: Mutex::default(),
        }
    }

    fn running(&self) -> MutexGuard<'_, Running> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `svn` and returns its standard output.
    fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut cmd = Command::new("svn");
        cmd.arg("--non-interactive");
        if self.trust_server_cert {
            cmd.arg(
                "--trust-server-cert-failures=unknown-ca,cn-mismatch,expired,not-yet-valid,other",
            );
        }
        if let Some(user) = &self.credentials.username {
            cmd.args(["--username", user]);
        }
        if self.credentials.password.is_some() {
            cmd.arg("--password-from-stdin");
        }
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let name = args.first().copied().unwrap_or_default();
        let (pid, stdin, stdout, stderr) = {
            // Held while starting the process, so that `cancel` cannot miss it.
            let mut running = self.running();
            if running.is_cancelled {
                bail!("svn {name} was cancelled");
            }
            let mut child = cmd.spawn().context("failed to start `svn`")?;
            let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
            let pid = child.id();
            running.children.insert(pid, child);
            (pid, pipes.0, pipes.1, pipes.2)
        };
        // Dropping stdin afterwards closes it, so svn never waits for input.
        let mut stdin = stdin.context("no stdin")?;
        if let Some(password) = &self.credentials.password {
            // A write error means svn exited early; its status is reported below.
            let _ = writeln!(stdin, "{password}");
        }
        drop(stdin);
        // Both end when svn does; until then it can be killed.
        let (stdout, stderr) = thread::scope(|scope| {
            let stderr = scope.spawn(|| read_all(stderr));
            (read_all(stdout), stderr.join())
        });
        let (child, is_cancelled) = {
            let mut running = self.running();
            (running.children.remove(&pid), running.is_cancelled)
        };
        let status = child.context("svn vanished")?.wait()?;
        if !status.success() {
            if is_cancelled {
                bail!("svn {name} was cancelled");
            }
            let stderr = stderr.ok().and_then(Result::ok).unwrap_or_default();
            bail!(
                "svn {name} failed: {}",
                String::from_utf8_lossy(&stderr).trim()
            );
        }
        Ok(stdout?)
    }
}

impl SvnBackend for SvnCli {
    fn info(&self, url: &str, revision: Option<u64>) -> Result<RepoInfo> {
        let target = peg(url, revision);
        let out = self.run(&["info", "--xml", &target])?;
        parse_info(&String::from_utf8(out)?)
    }

    fn list(&self, url: &str, revision: u64) -> Result<Vec<ListEntry>> {
        let out = self.run(&["list", "-R", "--xml", &peg(url, Some(revision))])?;
        parse_list(&String::from_utf8(out)?)
    }

    fn special_paths(&self, url: &str, revision: u64) -> Result<SpecialPaths> {
        let target = peg(url, Some(revision));
        let prop = |name: &str| -> Result<HashSet<String>> {
            let out = self.run(&["propget", "-R", "--xml", name, &target])?;
            parse_propget(&String::from_utf8(out)?, url)
        };
        Ok(SpecialPaths {
            executable: prop("svn:executable")?,
            special: prop("svn:special")?,
        })
    }

    fn export(&self, url: &str, revision: u64, depth: ExportDepth, dest: &Path) -> Result<()> {
        let depth = match depth {
            ExportDepth::Files => "files",
            ExportDepth::Infinity => "infinity",
        };
        let dest = dest.to_str().context("non-UTF-8 destination path")?;
        self.run(&[
            "export",
            "--quiet",
            "--force",
            "--ignore-externals",
            "--ignore-keywords",
            "--depth",
            depth,
            &peg(url, Some(revision)),
            dest,
        ])?;
        Ok(())
    }

    fn cancel(&self) {
        let mut running = self.running();
        running.is_cancelled = true;
        for child in running.children.values_mut() {
            // It fails only for a process that has ended already.
            let _ = child.kill();
        }
    }
}

fn peg(url: &str, revision: Option<u64>) -> String {
    match revision {
        Some(r) => format!("{url}@{r}"),
        None => format!("{url}@HEAD"),
    }
}

/// Percent-encode a repository-relative path for use inside a URL.
pub fn encode_url_path(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            segment
                .bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| std::str::from_utf8(&bytes[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match decoded {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// XML parsing (pure, unit-tested)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct XmlInfo {
    entry: XmlInfoEntry,
}

#[derive(Deserialize)]
struct XmlInfoEntry {
    #[serde(rename = "@revision")]
    revision: u64,
    #[serde(rename = "relative-url")]
    relative_url: String,
    repository: XmlRepository,
}

#[derive(Deserialize)]
struct XmlRepository {
    uuid: String,
}

pub fn parse_info(xml: &str) -> Result<RepoInfo> {
    let info: XmlInfo = quick_xml::de::from_str(xml).context("cannot parse `svn info` output")?;
    let uuid = &info.entry.repository.uuid;
    if uuid.is_empty() || !uuid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        bail!("invalid repository UUID {uuid:?}");
    }
    // `relative_url` becomes part of the cache path, so it must not climb out of it. The `^/`
    // prefix also keeps it from being absolute, which would replace the cache directory.
    let is_contained = info
        .entry
        .relative_url
        .strip_prefix("^/")
        .is_some_and(|path| !path.split('/').any(|c| c == "." || c == ".."));
    if !is_contained {
        bail!("invalid relative URL {:?}", info.entry.relative_url);
    }
    Ok(RepoInfo {
        uuid: info.entry.repository.uuid,
        relative_url: info.entry.relative_url,
        revision: info.entry.revision,
    })
}

#[derive(Deserialize)]
struct XmlLists {
    list: XmlList,
}

#[derive(Deserialize)]
struct XmlList {
    #[serde(rename = "entry", default)]
    entries: Vec<XmlListEntry>,
}

#[derive(Deserialize)]
struct XmlListEntry {
    #[serde(rename = "@kind")]
    kind: String,
    name: String,
    size: Option<u64>,
    commit: Option<XmlCommit>,
}

#[derive(Deserialize)]
struct XmlCommit {
    date: Option<String>,
}

pub fn parse_list(xml: &str) -> Result<Vec<ListEntry>> {
    let lists: XmlLists = quick_xml::de::from_str(xml).context("cannot parse `svn list` output")?;
    lists
        .list
        .entries
        .into_iter()
        .map(|e| {
            let kind = match e.kind.as_str() {
                "file" => EntryKind::File,
                "dir" => EntryKind::Dir,
                other => bail!("unknown entry kind {other:?} for {}", e.name),
            };
            if e.name.is_empty() || e.name.split('/').any(|c| matches!(c, "" | "." | "..")) {
                bail!("invalid entry name {:?}", e.name);
            }
            let mtime = e
                .commit
                .and_then(|c| c.date)
                .and_then(|d| parse_svn_date(&d))
                .unwrap_or(UNIX_EPOCH);
            Ok(ListEntry {
                path: e.name,
                kind,
                size: e.size.unwrap_or(0),
                mtime,
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct XmlProperties {
    #[serde(rename = "target", default)]
    targets: Vec<XmlTarget>,
}

#[derive(Deserialize)]
struct XmlTarget {
    #[serde(rename = "@path")]
    path: String,
}

/// Paths below `base_url` that carry the queried property, relative to `base_url`.
pub fn parse_propget(xml: &str, base_url: &str) -> Result<HashSet<String>> {
    let props: XmlProperties =
        quick_xml::de::from_str(xml).context("cannot parse `svn propget` output")?;
    let base = percent_decode(base_url.trim_end_matches('/'));
    Ok(props
        .targets
        .into_iter()
        .filter_map(|t| {
            let decoded = percent_decode(&t.path);
            decoded
                .strip_prefix(&base)
                .map(|rest| rest.trim_start_matches('/').to_owned())
        })
        .filter(|p| !p.is_empty())
        .collect())
}

/// Parses `2024-05-01T12:34:56.123456Z` into a `SystemTime`.
pub fn parse_svn_date(s: &str) -> Option<SystemTime> {
    let (date, time) = s.trim_end_matches('Z').split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let mut t = hms.split(':').map(|p| p.parse::<i64>().ok());
    let (h, min, sec) = (t.next()??, t.next()??, t.next()??);
    let micros: u64 = format!("{frac:0<6}")[..6].parse().ok()?;
    // days_from_civil (Howard Hinnant)
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + min * 60 + sec;
    let secs = u64::try_from(secs).ok()?;
    Some(UNIX_EPOCH + Duration::new(secs, 0) + Duration::from_micros(micros))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_runs_after_cancelling() {
        let svn = SvnCli::default();
        svn.cancel();
        let error = svn.info("file:///does/not/exist", None).unwrap_err();
        assert_eq!(error.to_string(), "svn info was cancelled");
    }

    #[test]
    fn parses_dates() {
        let t = parse_svn_date("2024-05-01T12:34:56.500000Z").unwrap();
        assert_eq!(
            t.duration_since(UNIX_EPOCH).unwrap(),
            Duration::new(1_714_566_896, 500_000_000)
        );
        assert_eq!(
            parse_svn_date("1970-01-01T00:00:00.000000Z"),
            Some(UNIX_EPOCH)
        );
        assert_eq!(parse_svn_date("garbage"), None);
    }

    #[test]
    fn parses_list() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<lists><list path="file:///repo/trunk">
<entry kind="dir"><name>src</name><commit revision="3"><author>a</author><date>2024-05-01T12:34:56.000000Z</date></commit></entry>
<entry kind="file"><name>src/main.c</name><size>42</size><commit revision="3"><author>a</author><date>2024-05-01T12:34:56.000000Z</date></commit></entry>
</list></lists>"#;
        let entries = parse_list(xml).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, EntryKind::Dir);
        assert_eq!(entries[1].path, "src/main.c");
        assert_eq!(entries[1].size, 42);
    }

    #[test]
    fn parses_empty_list() {
        let xml = r#"<?xml version="1.0"?><lists><list path="file:///r"></list></lists>"#;
        assert!(parse_list(xml).unwrap().is_empty());
    }

    #[test]
    fn parses_info() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<info><entry kind="dir" path="trunk" revision="17"><url>file:///repo/trunk</url>
<relative-url>^/trunk</relative-url>
<repository><root>file:///repo</root><uuid>abc-123</uuid></repository></entry></info>"#;
        assert_eq!(
            parse_info(xml).unwrap(),
            RepoInfo {
                uuid: "abc-123".into(),
                relative_url: "^/trunk".into(),
                revision: 17
            }
        );
    }

    #[test]
    fn rejects_hostile_info() {
        let info = |uuid: &str, rel: &str| {
            format!(
                "<info><entry kind=\"dir\" path=\"t\" revision=\"1\"><url>file:///r</url>\
<relative-url>{rel}</relative-url>\
<repository><root>file:///r</root><uuid>{uuid}</uuid></repository></entry></info>"
            )
        };
        assert!(parse_info(&info("../../x", "^/trunk")).is_err());
        assert!(parse_info(&info("", "^/trunk")).is_err());
        assert!(parse_info(&info("abc-123", "^/../x")).is_err());
        assert!(parse_info(&info("abc-123", "/home/alice/data")).is_err());
        assert!(parse_info(&info("abc-123", "trunk")).is_err());
        assert!(parse_info(&info("abc-123", "^/")).is_ok());
    }

    #[test]
    fn rejects_traversing_entry_names() {
        for name in ["..", "a/../b", "", "./a", "a//b"] {
            let xml = format!(
                "<lists><list path=\"x\"><entry kind=\"file\"><name>{name}</name><size>1</size></entry></list></lists>"
            );
            assert!(parse_list(&xml).is_err(), "{name:?} accepted");
        }
    }

    #[test]
    fn parses_propget_relative_to_base() {
        let xml = r#"<?xml version="1.0"?><properties>
<target path="file:///repo/my%20trunk/run.sh"><property name="svn:executable">*</property></target>
<target path="file:///repo/my trunk/bin/x"><property name="svn:executable">*</property></target>
</properties>"#;
        let set = parse_propget(xml, "file:///repo/my%20trunk").unwrap();
        assert_eq!(
            set,
            HashSet::from(["run.sh".to_owned(), "bin/x".to_owned()])
        );
    }

    #[test]
    fn parses_empty_propget() {
        let xml = r#"<?xml version="1.0"?><properties></properties>"#;
        assert!(parse_propget(xml, "file:///r").unwrap().is_empty());
    }

    #[test]
    fn encodes_paths() {
        assert_eq!(encode_url_path("a b/c%d/é"), "a%20b/c%25d/%C3%A9");
    }
}
