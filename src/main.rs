use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use fuser::{Config, MountOption, Session};

use fuse_svn::content::{ContentStore, Reaper, Settings};
use fuse_svn::fs;
use fuse_svn::svn::{Credentials, RepoInfo, SvnBackend, SvnCli, encode_url_path};
use fuse_svn::tree::Tree;

/// Mount a Subversion URL as a lean, read-only filesystem.
///
/// The whole tree is listed at mount time; file content is fetched on first access,
/// one directory (or subtree, for recursive scans) at a time, and freed again when idle.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Repository URL (including any sub-path) to mount.
    url: String,
    /// Directory to mount on.
    mountpoint: PathBuf,
    /// Revision to mount (default: HEAD at mount time).
    #[arg(short, long)]
    revision: Option<u64>,
    /// Where fetched content is cached.
    #[arg(long, env = "FUSE_SVN_CACHE_DIR")]
    cache_dir: Option<PathBuf>,
    /// Free cached content of directories idle for this long ("0s" disables eviction).
    #[arg(long, default_value = "10m", value_parser = humantime::parse_duration)]
    evict_after: Duration,
    /// Consecutive directory fetches closer together than this count as a recursive scan.
    #[arg(long, default_value = "2s", value_parser = humantime::parse_duration)]
    batch_window: Duration,
    /// Largest subtree (in bytes) fetched in one go when a recursive scan is detected.
    #[arg(long, default_value_t = 256 * 1024 * 1024)]
    max_batch_bytes: u64,
    /// Subversion user name.
    #[arg(long)]
    username: Option<String>,
    /// Read the Subversion password from the first line of stdin.
    #[arg(long)]
    password_from_stdin: bool,
    /// Accept untrusted server certificates.
    #[arg(long)]
    trust_server_cert: bool,
    /// Allow other users to access the mount.
    #[arg(long)]
    allow_other: bool,
}

fn default_cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("fuse-svn")
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();

    let password = if args.password_from_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_to_string(&mut line)?;
        Some(line.lines().next().unwrap_or_default().to_owned())
    } else {
        None
    };
    let backend = SvnCli {
        credentials: Credentials {
            username: args.username.clone(),
            password,
        },
        trust_server_cert: args.trust_server_cert,
    };

    let url = args.url.trim_end_matches('/').to_owned();
    let info = backend
        .info(&url, args.revision)
        .context("cannot query repository")?;
    tracing::info!("mounting {url}@{}", info.revision);

    let entries = backend
        .list(&url, info.revision)
        .context("cannot list repository")?;
    let specials = backend
        .special_paths(&url, info.revision)
        .context("cannot read file properties")?;
    let tree = Arc::new(Tree::build(
        &entries,
        &specials,
        std::time::SystemTime::now(),
    ));
    tracing::info!("{} entries", entries.len());

    let cache_root = cache_root(&args.cache_dir.unwrap_or_else(default_cache_dir), &info)?;
    let settings = Settings {
        batch_window: args.batch_window,
        max_batch_bytes: args.max_batch_bytes,
    };
    let store = Arc::new(ContentStore::new(
        backend,
        tree,
        url,
        info.revision,
        cache_root.clone(),
        settings,
    )?);
    let _reaper =
        (!args.evict_after.is_zero()).then(|| Reaper::spawn(Arc::clone(&store), args.evict_after));

    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::RO,
        MountOption::FSName("fuse-svn".to_owned()),
        MountOption::AutoUnmount,
    ];
    if args.allow_other {
        config.acl = fuser::SessionACL::All;
    }
    let session = Session::new(fs::SvnFs::new(store), &args.mountpoint, &config)
        .with_context(|| format!("cannot mount on {}", args.mountpoint.display()))?
        .spawn()?;

    let (tx, rx) = mpsc::channel();
    ctrlc::set_handler(move || {
        let _ = tx.send(());
    })?;
    tracing::info!(
        "mounted on {}; press Ctrl-C to unmount",
        args.mountpoint.display()
    );
    if rx.recv().is_err() {
        bail!("signal handler vanished");
    }
    drop(session);
    let _ = std::fs::remove_dir_all(cache_root);
    Ok(())
}

/// The directory dedicated to this mount. It is deleted recursively on start and on unmount, so
/// anything that is not strictly inside `cache_dir` is refused.
fn cache_root(cache_dir: &Path, info: &RepoInfo) -> Result<PathBuf> {
    let root = cache_dir
        .join(&info.uuid)
        .join(encode_url_path(&info.relative_url))
        .join(format!("r{}", info.revision));
    let is_inside = root.strip_prefix(cache_dir).is_ok_and(|inner| {
        inner
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    });
    if !is_inside {
        bail!(
            "cache path {} is outside the cache directory {}",
            root.display(),
            cache_dir.display()
        );
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::{Args, cache_root};
    use clap::CommandFactory;
    use fuse_svn::svn::RepoInfo;
    use std::path::{Path, PathBuf};

    #[test]
    fn cache_root_stays_inside_cache_dir() {
        let root = |uuid: &str, relative_url: &str| {
            let info = RepoInfo {
                uuid: uuid.to_owned(),
                relative_url: relative_url.to_owned(),
                revision: 7,
            };
            cache_root(Path::new("/cache"), &info)
        };
        assert_eq!(
            root("abc-123", "^/trunk").unwrap(),
            PathBuf::from("/cache/abc-123/%5E/trunk/r7")
        );
        assert!(root("abc-123", "/home/alice/data").is_err());
        assert!(root("abc-123", "^/../../../data").is_err());
        assert!(root("/data", "^/trunk").is_err());
        assert!(root("..", "^/trunk").is_err());
    }

    #[test]
    fn man_page_version_matches_cargo() {
        let man = include_str!("../man/fuse-svn.1");
        let expected = format!("\"fuse-svn {}\"", env!("CARGO_PKG_VERSION"));
        assert!(
            man.lines().next().is_some_and(|l| l.contains(&expected)),
            "update the .TH line of man/fuse-svn.1 to {expected}"
        );
    }

    /// Every option known to clap must be documented in the man page.
    #[test]
    fn man_page_documents_all_options() {
        let man = include_str!("../man/fuse-svn.1").replace("\\-", "-");
        let missing: Vec<String> = Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(|l| format!("--{l}")))
            .filter(|flag| !man.contains(flag.as_str()))
            .collect();
        assert!(missing.is_empty(), "undocumented in man page: {missing:?}");
    }
}
