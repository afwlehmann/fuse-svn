mod cli;

use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::Parser;
use fuser::{Config, MountOption, Session};

use cli::{CacheTarget, Cli, Command, MountArgs};
use fuse_svn::cache::{self, Location, MountCache};
use fuse_svn::content::{ContentStore, Reaper, Settings};
use fuse_svn::control::{self, ControlServer, MountInfo, MountStatus, RunningMount, Stop};
use fuse_svn::fs;
use fuse_svn::svn::{Credentials, SvnBackend, SvnCli};
use fuse_svn::tree::Tree;

/// How many requests are handled at once. Most are quick, but those that wait for a fetch occupy
/// a thread for as long as it takes.
const SESSION_THREADS: usize = 16;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().command {
        Command::Mount(args) => mount(args),
        Command::List { json } => show(None, json, cli::render_list),
        Command::Stats { dir, json } => show(dir.as_deref(), json, cli::render_stats),
        Command::Fetch { path } => fetch(&path),
        Command::Prune { target, idle } => free(target, idle),
        Command::Erase { target } => free(target, Some(Duration::ZERO)),
        Command::Unmount { dir } => unmount(&dir),
    }
}

fn default_cache_dir() -> PathBuf {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    var("FUSE_SVN_CACHE_DIR").map_or_else(
        || {
            var("XDG_CACHE_HOME")
                .map(PathBuf::from)
                .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".cache")))
                .unwrap_or_else(std::env::temp_dir)
                .join("fuse-svn")
        },
        PathBuf::from,
    )
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn mount(args: MountArgs) -> Result<()> {
    // Once mounted, resolving the path would go through the mount itself.
    let mountpoint = args
        .mountpoint
        .canonicalize()
        .with_context(|| format!("cannot mount on {}", args.mountpoint.display()))?;
    let cache_dir = std::path::absolute(args.cache_dir.unwrap_or_else(default_cache_dir))?;

    let password = if args.password_from_stdin {
        let mut line = String::new();
        std::io::stdin().lock().read_to_string(&mut line)?;
        Some(line.lines().next().unwrap_or_default().to_owned())
    } else {
        None
    };
    let credentials = Credentials {
        username: args.username,
        password,
    };
    let backend = SvnCli::new(credentials, args.trust_server_cert);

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
    let tree = Arc::new(Tree::build(&entries, &specials, SystemTime::now()));
    tracing::info!("{} entries", entries.len());

    // From here on a signal must not kill the process, or the cache could not be reused.
    let (stop, stopped) = mpsc::channel();
    let ended = stop.clone();
    ctrlc::set_handler(move || {
        let _ = stop.send(Stop::Ended);
    })?;

    let location = Location {
        uuid: info.uuid,
        relative_url: info.relative_url,
        revision: info.revision,
    };
    // Before pruning, which might delete the cache as a whole.
    let (cache, saved_dirs) = MountCache::open(&cache_dir, &location)?;
    match cache::prune_unused(&cache_dir, None) {
        Ok(removed) if removed.caches > 0 => tracing::info!("{}", cli::render_removed(&removed)),
        Ok(_) => {}
        Err(e) => tracing::warn!("cannot prune unused caches: {e:#}"),
    }
    let settings = Settings {
        batch_window: args.batch_window,
        max_batch_bytes: args.max_batch_bytes,
        evict_after: args.evict_after,
    };
    let store = Arc::new(ContentStore::new(
        backend,
        tree,
        url.clone(),
        info.revision,
        cache.content_dir(),
        settings,
    )?);
    store.restore(&saved_dirs);
    let reused = store.stats();
    if reused.files_cached > 0 {
        tracing::info!("reusing {} cached files", reused.files_cached);
    }

    let mut config = Config::default();
    config.n_threads = Some(SESSION_THREADS);
    config.mount_options = vec![
        MountOption::RO,
        MountOption::FSName("fuse-svn".to_owned()),
        MountOption::AutoUnmount,
    ];
    if args.allow_other {
        config.acl = fuser::SessionACL::All;
    }
    let mount_info = MountInfo {
        id: cache.id().to_owned(),
        pid: std::process::id(),
        url,
        revision: info.revision,
        mountpoint,
        cache_dir: cache.content_dir(),
        started_at: unix_now(),
    };
    let result = serve(
        &store,
        mount_info,
        &config,
        args.evict_after,
        ended,
        &stopped,
    );

    // Nothing uses the store any more. Also after a failed mount, which may have reused a cache.
    let saved_dirs = store.saved_dirs();
    if saved_dirs.is_empty() {
        drop(cache);
    } else if let Err(e) = cache.keep(location, args.evict_after, saved_dirs) {
        tracing::warn!("{e:#}");
    }
    let stop = result?;
    for stop in std::iter::once(stop).chain(stopped.try_iter()) {
        if let Stop::Requested(request) = stop {
            request.finish();
        }
    }
    Ok(())
}

/// Mounts the filesystem and serves it until it is unmounted or told to stop. When this returns,
/// the mount and its socket are gone.
fn serve<B: SvnBackend + 'static>(
    store: &Arc<ContentStore<B>>,
    info: MountInfo,
    config: &Config,
    evict_after: Duration,
    stop: mpsc::Sender<Stop>,
    stopped: &mpsc::Receiver<Stop>,
) -> Result<Stop> {
    // Locals are dropped in reverse order of declaration: session, control server, reaper.
    let _reaper = (!evict_after.is_zero()).then(|| Reaper::spawn(Arc::clone(store), evict_after));
    let _control;

    let mountpoint = info.mountpoint.clone();
    let filesystem = fs::SvnFs::new(Arc::clone(store), stop.clone());
    let _session = Session::new(filesystem, &mountpoint, config)
        .with_context(|| format!("cannot mount on {}", mountpoint.display()))?
        .spawn()?;
    tracing::info!(
        "mounted on {}; press Ctrl-C to unmount",
        mountpoint.display()
    );

    _control = control::runtime_dir()
        .and_then(|dir| ControlServer::start(&dir, info, Arc::clone(store), stop))
        .inspect_err(|e| {
            tracing::warn!("other fuse-svn commands will not see this mount: {e:#}");
        })
        .ok();

    let stop = stopped.recv().context("signal handler vanished")?;
    // The session ends only after the request that it is working on, which may wait for a fetch.
    store.cancel();
    Ok(stop)
}

/// The running mounts, or only the one containing `dir`.
fn select_mounts(dir: Option<&Path>) -> Result<Vec<RunningMount>> {
    match dir {
        None => control::discover(&control::runtime_dir()?),
        Some(dir) => Ok(vec![locate(dir)?.0]),
    }
}

/// The running mount containing `path`, and the rest of `path` relative to its mount point.
///
/// Resolving a path inside a mount, or a mount point, counts as an access there, which would keep
/// directories from being idle, and may hang while the mount is fetching. So links are resolved one
/// by one and only up to the mount point, unless the rest of the path contains `..`.
fn locate(path: &Path) -> Result<(RunningMount, PathBuf)> {
    let mounts = control::discover(&control::runtime_dir()?)?;
    let find = |path: &Path| {
        let mount = control::find_mount(&mounts, path)?;
        let inside = path.strip_prefix(&mount.status.info.mountpoint).ok()?;
        Some((mount.clone(), inside.to_owned()))
    };
    let is_plain = |path: &Path| !path.components().any(|c| c == Component::ParentDir);
    let absolute = std::path::absolute(path)?;
    let resolve = || {
        let mut resolved = PathBuf::new();
        let mut rest = absolute.components();
        while let Some(component) = rest.next() {
            if component == Component::ParentDir {
                resolved.pop();
            } else {
                resolved.push(component);
            }
            if is_plain(rest.as_path())
                && let Some((mount, inside)) = find(&resolved)
            {
                return Some((mount, inside.components().chain(rest).collect()));
            }
            resolved = resolved.canonicalize().ok()?;
        }
        find(&resolved)
    };
    is_plain(&absolute)
        .then(|| find(&absolute))
        .flatten()
        .or_else(resolve)
        .with_context(|| format!("{} is not inside a running mount", path.display()))
}

fn show(
    dir: Option<&Path>,
    json: bool,
    render: impl Fn(&[&MountStatus], u64) -> String,
) -> Result<()> {
    let mounts = select_mounts(dir)?;
    let statuses: Vec<&MountStatus> = mounts.iter().map(|m| &m.status).collect();
    let output = if json {
        serde_json::to_string_pretty(&statuses)?
    } else {
        render(&statuses, unix_now())
    };
    println!("{output}");
    Ok(())
}

/// Has the mount load everything at or below `path` into its cache.
fn fetch(path: &Path) -> Result<()> {
    let (mount, inside) = locate(path)?;
    let fetched = mount.fetch(&inside)?;
    // Joining an empty path would append a slash.
    let dir: PathBuf = (mount.status.info.mountpoint.components())
        .chain(Path::new(&fetched.dir).components())
        .collect();
    println!("{}: {}", dir.display(), cli::render_fetched(&fetched));
    Ok(())
}

fn unmount(dir: &Path) -> Result<()> {
    let (mount, _) = locate(dir)?;
    mount.unmount()?;
    println!("{}: unmounted", mount.status.info.mountpoint.display());
    Ok(())
}

/// Frees content that is idle for `idle`, by default for the idle time of each mount.
fn free(target: CacheTarget, idle: Option<Duration>) -> Result<()> {
    let mounts = select_mounts(target.dir.as_deref())?;
    let failed = mounts
        .iter()
        .filter(|m| {
            let mountpoint = m.status.info.mountpoint.display();
            match m.prune(idle) {
                Ok(evicted) => println!("{mountpoint}: {}", cli::render_evicted(&evicted)),
                Err(e) => {
                    eprintln!("{e:#}");
                    return true;
                }
            }
            false
        })
        .count();
    if target.dir.is_none() {
        let cache_dir = target.cache_dir.unwrap_or_else(default_cache_dir);
        let removed = cache::prune_unused(&cache_dir, idle)?;
        println!("{}", cli::render_removed(&removed));
    }
    if failed > 0 {
        bail!("failed for {failed} of {} mounts", mounts.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::{Command, CommandFactory};

    #[test]
    fn man_page_version_matches_cargo() {
        let man = include_str!("../man/fuse-svn.1");
        let expected = format!("\"fuse-svn {}\"", env!("CARGO_PKG_VERSION"));
        assert!(
            man.lines().next().is_some_and(|l| l.contains(&expected)),
            "update the .TH line of man/fuse-svn.1 to {expected}"
        );
    }

    /// Full names (`fuse-svn list`) of all commands below `cmd`, and the options of each.
    fn documented_names(cmd: &Command, name: &str) -> Vec<String> {
        let options = cmd
            .get_arguments()
            .filter_map(|a| a.get_long().map(|l| format!("--{l}")));
        let subcommands = cmd.get_subcommands().flat_map(|sub| {
            let sub_name = format!("{name} {}", sub.get_name());
            documented_names(sub, &sub_name)
        });
        std::iter::once(name.to_owned())
            .chain(options)
            .chain(subcommands)
            .collect()
    }

    /// Every subcommand and option known to clap must be documented in the man page.
    #[test]
    fn man_page_documents_all_commands_and_options() {
        let man = include_str!("../man/fuse-svn.1").replace("\\-", "-");
        let missing: Vec<String> = documented_names(&Cli::command(), "fuse-svn")
            .into_iter()
            .filter(|name| !man.contains(name.as_str()))
            .collect();
        assert!(missing.is_empty(), "undocumented in man page: {missing:?}");
    }

    /// The overview documents need not list every option, but must show every command.
    #[test]
    fn overview_documents_show_all_commands() {
        let documents = [
            ("README.md", include_str!("../README.md")),
            ("site/index.html", include_str!("../site/index.html")),
        ];
        let missing: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|sub| format!("fuse-svn {}", sub.get_name()))
            .flat_map(|name| {
                documents
                    .iter()
                    .filter(|(_, text)| !text.contains(&name))
                    .map(|(document, _)| format!("{name} in {document}"))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert!(missing.is_empty(), "undocumented: {missing:?}");
    }
}
