//! Command line definition and rendering of command output (no I/O).

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};

use fuse_svn::cache::Removed;
use fuse_svn::content::{Evicted, Fetched, Stats};
use fuse_svn::control::MountStatus;

pub const NO_MOUNTS: &str = "no running mounts";

/// Lean, read-only FUSE filesystem for Subversion.
#[derive(Parser, Debug)]
#[command(version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    Mount(MountArgs),
    /// List the running mounts.
    List {
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Show cache and access statistics of running mounts.
    Stats {
        /// Only the mount containing this directory (default: all mounts).
        dir: Option<PathBuf>,
        /// Print a JSON array instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Load everything at or below a path into the cache ahead of use.
    ///
    /// Content is cached per directory, so a file stands for all files directly in its
    /// directory. Fetched content is freed again once it is idle for the --evict-after of the
    /// mount.
    Fetch {
        /// File or directory inside a running mount.
        path: PathBuf,
    },
    /// Free cached content that has not been used for a while.
    ///
    /// Covers running mounts and caches left behind by earlier ones. Directories with open files
    /// are kept. Freed content is fetched again when it is next read.
    Prune {
        #[command(flatten)]
        target: CacheTarget,
        /// Free what is idle for at least this long (default: the --evict-after of each mount).
        #[arg(long, value_name = "DURATION", value_parser = humantime::parse_duration)]
        idle: Option<Duration>,
    },
    /// Free all cached content, no matter how recently it was used.
    ///
    /// Covers running mounts and caches left behind by earlier ones. Only directories with open
    /// files are kept. Erased content is fetched again when it is next read.
    Erase {
        #[command(flatten)]
        target: CacheTarget,
    },
    /// Unmount a running mount and wait until it has ended.
    ///
    /// Refused while files are open. The cache is kept for the next mount.
    Unmount {
        /// The mount containing this directory.
        dir: PathBuf,
    },
}

/// Mount a Subversion URL as a lean, read-only filesystem.
///
/// The whole tree is listed at mount time; file content is fetched on first access,
/// one directory (or subtree, for recursive scans) at a time, and freed again when idle.
#[derive(Args, Debug)]
pub struct MountArgs {
    /// Repository URL (including any sub-path) to mount.
    pub url: String,
    /// Directory to mount on.
    pub mountpoint: PathBuf,
    /// Revision to mount (default: HEAD at mount time).
    #[arg(short, long)]
    pub revision: Option<u64>,
    /// Where fetched content is cached.
    #[arg(long, env = "FUSE_SVN_CACHE_DIR")]
    pub cache_dir: Option<PathBuf>,
    /// Free cached content of directories idle for this long ("0s" disables eviction).
    #[arg(long, default_value = "10m", value_parser = humantime::parse_duration)]
    pub evict_after: Duration,
    /// A fetch this soon after the previous one, or after the last use of what that one fetched,
    /// continues the same recursive scan ("0s" fetches every directory on its own).
    #[arg(long, default_value = "2s", value_parser = humantime::parse_duration)]
    pub batch_window: Duration,
    /// Largest subtree (in bytes, with its cached part) fetched in one go for a recursive scan.
    /// `fetch` splits larger ones if that does not take too many exports.
    #[arg(long, default_value_t = 256 * 1024 * 1024)]
    pub max_batch_bytes: u64,
    /// Subversion user name.
    #[arg(long)]
    pub username: Option<String>,
    /// Read the Subversion password from the first line of stdin.
    #[arg(long)]
    pub password_from_stdin: bool,
    /// Accept untrusted server certificates.
    #[arg(long)]
    pub trust_server_cert: bool,
    /// Allow other users to access the mount.
    #[arg(long)]
    pub allow_other: bool,
}

#[derive(Args, Debug)]
pub struct CacheTarget {
    /// Only the running mount containing this directory (default: all mounts and unused caches).
    pub dir: Option<PathBuf>,
    // No `env` here: clap would treat the variable as a given option that conflicts with DIR.
    /// Where to look for unused caches [env: FUSE_SVN_CACHE_DIR].
    #[arg(long, conflicts_with = "dir")]
    pub cache_dir: Option<PathBuf>,
}

/// Size in binary units, e.g. `1.5 MiB`.
pub fn human_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"]
        .into_iter()
        .zip(1..)
        .map(|(unit, exponent)| (bytes as f64 / 1024f64.powi(exponent), unit))
        // 1023.95 would be rounded to 1024.0, so it already belongs to the next unit.
        .find(|(value, _)| *value < 1023.95)
        .map_or_else(
            || format!("{bytes} B"),
            |(value, unit)| format!("{value:.1} {unit}"),
        )
}

/// Share of accesses served from the cache, or `-` before the first access.
pub fn hit_rate(stats: &Stats) -> String {
    match stats.hits.saturating_add(stats.misses) {
        0 => "-".to_owned(),
        total => format!("{:.1}%", stats.hits as f64 * 100.0 / total as f64),
    }
}

fn uptime(started_at: u64, now: u64) -> String {
    humantime::format_duration(Duration::from_secs(now.saturating_sub(started_at))).to_string()
}

fn directories(n: u64) -> String {
    format!("{n} {}", if n == 1 { "directory" } else { "directories" })
}

fn files(n: u64) -> String {
    format!("{n} {}", if n == 1 { "file" } else { "files" })
}

/// Left-aligned columns separated by two spaces.
fn table<const N: usize>(rows: &[[String; N]]) -> String {
    let widths: [usize; N] = std::array::from_fn(|i| {
        rows.iter()
            .map(|r| r[i].chars().count())
            .max()
            .unwrap_or_default()
    });
    rows.iter()
        .map(|row| {
            let line: Vec<String> = row
                .iter()
                .zip(widths)
                .map(|(cell, width)| format!("{cell:width$}"))
                .collect();
            line.join("  ").trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Table of mounts; `now` is in seconds since the Unix epoch.
pub fn render_list(mounts: &[&MountStatus], now: u64) -> String {
    if mounts.is_empty() {
        return NO_MOUNTS.to_owned();
    }
    let header = ["MOUNT POINT", "URL", "REVISION", "UPTIME", "CACHED"].map(str::to_owned);
    let rows = mounts.iter().map(|m| {
        [
            m.info.mountpoint.display().to_string(),
            m.info.url.clone(),
            m.info.revision.to_string(),
            uptime(m.info.started_at, now),
            human_bytes(m.stats.bytes_cached),
        ]
    });
    table(&std::iter::once(header).chain(rows).collect::<Vec<_>>())
}

/// One block per mount; `now` is in seconds since the Unix epoch.
pub fn render_stats(mounts: &[&MountStatus], now: u64) -> String {
    if mounts.is_empty() {
        return NO_MOUNTS.to_owned();
    }
    mounts
        .iter()
        .map(|m| render_mount_stats(m, now))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn render_mount_stats(MountStatus { info, stats: s }: &MountStatus, now: u64) -> String {
    let rows = [
        ("URL", info.url.clone()),
        ("Revision", info.revision.to_string()),
        ("Uptime", uptime(info.started_at, now)),
        ("PID", info.pid.to_string()),
        ("Cache", info.cache_dir.display().to_string()),
        (
            "Cached dirs",
            format!("{} of {}", s.dirs_cached, s.dirs_total),
        ),
        (
            "Cached files",
            format!("{} of {}", s.files_cached, s.files_total),
        ),
        (
            "Cached size",
            format!(
                "{} of {}",
                human_bytes(s.bytes_cached),
                human_bytes(s.bytes_total)
            ),
        ),
        ("Open files", s.open_files.to_string()),
        ("Hits", s.hits.to_string()),
        ("Misses", s.misses.to_string()),
        ("Hit rate", hit_rate(s)),
        ("Exports", s.exports.to_string()),
        ("Fetched", human_bytes(s.bytes_fetched)),
        (
            "Evicted",
            format!(
                "{}, {}",
                directories(s.dirs_evicted),
                human_bytes(s.bytes_evicted)
            ),
        ),
    ]
    .map(|(label, value)| [format!("  {label}:"), value]);
    format!("{}\n{}", info.mountpoint.display(), table(&rows))
}

pub fn render_evicted(evicted: &Evicted) -> String {
    let freed = format!(
        "freed {}, {}",
        files(evicted.files),
        human_bytes(evicted.bytes)
    );
    match evicted.dirs_in_use {
        0 => freed,
        n => format!("{freed} (kept {} in use)", directories(n)),
    }
}

pub fn render_fetched(fetched: &Fetched) -> String {
    let fetched_now = format!(
        "fetched {}, {}",
        files(fetched.files),
        human_bytes(fetched.bytes)
    );
    match fetched.files_cached {
        0 => fetched_now,
        n => format!(
            "{fetched_now} (cached already: {}, {})",
            files(n),
            human_bytes(fetched.bytes_cached)
        ),
    }
}

pub fn render_removed(removed: &Removed) -> String {
    format!(
        "unused caches: freed {}, {}",
        files(removed.files),
        human_bytes(removed.bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuse_svn::control::MountInfo;

    fn status(mountpoint: &str, stats: Stats) -> MountStatus {
        MountStatus {
            info: MountInfo {
                id: "abc".to_owned(),
                pid: 42,
                url: "https://example.org/svn/trunk".to_owned(),
                revision: 7,
                mountpoint: mountpoint.into(),
                cache_dir: "/cache/abc/content".into(),
                started_at: 1_000,
            },
            stats,
        }
    }

    #[test]
    fn sizes_use_binary_units() {
        for (bytes, expected) in [
            (0, "0 B"),
            (1023, "1023 B"),
            (1024, "1.0 KiB"),
            (1536, "1.5 KiB"),
            (1024 * 1024 - 1, "1.0 MiB"),
            (256 * 1024 * 1024, "256.0 MiB"),
            (u64::MAX, "16.0 EiB"),
        ] {
            assert_eq!(human_bytes(bytes), expected);
        }
    }

    #[test]
    fn hit_rate_handles_no_accesses() {
        let rate = |hits, misses| {
            hit_rate(&Stats {
                hits,
                misses,
                ..Stats::default()
            })
        };
        assert_eq!(rate(0, 0), "-");
        assert_eq!(rate(3, 1), "75.0%");
        assert_eq!(rate(0, 5), "0.0%");
    }

    #[test]
    fn list_is_an_aligned_table() {
        let cached = Stats {
            bytes_cached: 2048,
            ..Stats::default()
        };
        let (a, b) = (
            status("/a", cached),
            status("/much/longer", Stats::default()),
        );
        assert_eq!(
            render_list(&[&a, &b], 1_090),
            "\
MOUNT POINT   URL                            REVISION  UPTIME  CACHED
/a            https://example.org/svn/trunk  7         1m 30s  2.0 KiB
/much/longer  https://example.org/svn/trunk  7         1m 30s  0 B"
        );
    }

    #[test]
    fn clock_going_backwards_is_no_uptime() {
        assert_eq!(uptime(1_000, 10), "0s");
    }

    #[test]
    fn stats_show_cached_and_total() {
        let m = status(
            "/a",
            Stats {
                dirs_total: 10,
                dirs_cached: 3,
                bytes_total: 4096,
                bytes_cached: 1024,
                dirs_evicted: 1,
                ..Stats::default()
            },
        );
        let text = render_stats(&[&m], 1_000);
        for line in [
            "/a",
            "  Cached dirs:   3 of 10",
            "  Cached size:   1.0 KiB of 4.0 KiB",
            "  Hit rate:      -",
            "  Evicted:       1 directory, 0 B",
        ] {
            assert!(text.lines().any(|l| l == line), "{line:?} not in\n{text}");
        }
    }

    #[test]
    fn no_mounts_are_reported() {
        assert_eq!(render_list(&[], 0), NO_MOUNTS);
        assert_eq!(render_stats(&[], 0), NO_MOUNTS);
    }

    #[test]
    fn fetched_content_is_summarised() {
        let fetched = Fetched {
            files: 2,
            bytes: 1024,
            ..Fetched::default()
        };
        assert_eq!(render_fetched(&fetched), "fetched 2 files, 1.0 KiB");
        let partly = Fetched {
            files_cached: 1,
            bytes_cached: 3,
            ..fetched
        };
        assert_eq!(
            render_fetched(&partly),
            "fetched 2 files, 1.0 KiB (cached already: 1 file, 3 B)"
        );
    }

    #[test]
    fn freed_content_is_summarised() {
        let evicted = Evicted {
            dirs: 2,
            files: 12,
            bytes: 1024,
            dirs_in_use: 0,
        };
        assert_eq!(render_evicted(&evicted), "freed 12 files, 1.0 KiB");
        let in_use = Evicted {
            dirs_in_use: 1,
            ..evicted
        };
        assert_eq!(
            render_evicted(&in_use),
            "freed 12 files, 1.0 KiB (kept 1 directory in use)"
        );
        let removed = Removed {
            caches: 1,
            files: 1,
            bytes: 0,
        };
        assert_eq!(render_removed(&removed), "unused caches: freed 1 file, 0 B");
    }
}
