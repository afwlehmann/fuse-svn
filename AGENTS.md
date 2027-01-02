# AGENTS.md

Read-only, lean FUSE filesystem for Subversion, in Rust. See `README.md` for behaviour.

## Commands (always inside the dev shell)

- `nix develop -c cargo test` — unit + integration tests (integration needs `svn`/`svnadmin`, provided by the shell)
- `nix develop -c cargo test --test mount -- --ignored` — runs the binary with real mounts. Ignored by default because mounting needs privileges (Linux: `/dev/fuse` and `fusermount3`, macOS: 27+); once requested, a failing mount is a failing test. Run it after changes to mounting, unmounting or the FUSE adapter.
- `nix develop -c cargo clippy --all-targets` and `nix develop -c cargo fmt`
- `nix flake check --no-build` — verify the flake; ask before the full `nix flake check`
- Pre-commit hooks come from git-hooks.nix (nixfmt, rustfmt, ripsecrets, convco); commits use Conventional Commits.

## Keep the Docs Current (mandatory)

Every change that affects behaviour, commands, options, defaults, platforms, limitations or architecture updates all affected documents **in the same PR**. Work is not done before that; don't defer it or wait to be asked.

| Document | Update when |
|---|---|
| `README.md` | commands, main options, Home Manager options, platforms, limitations or the development workflow change |
| `man/fuse-svn.1` | any command, option, default, environment variable or file location changes |
| `site/index.html` (website) | commands, mount options, defaults, installation, platforms, limitations or user-visible behaviour change |
| `AGENTS.md` | modules, invariants, CI, release process or decisions change |
| `docs/architecture.drawio.png` | components or their relations change (keep the embedded draw.io XML) |

- Before committing, search the documents for everything you changed or removed, and correct statements that are no longer true.
- Unit tests in `src/main.rs` fail if a command is missing from a document or an option from the man page. They can't tell whether the text is still accurate: that is your job.
- When adding a user-facing document, add it to this table and to those tests.

## Architecture (`src/`)

- `svn.rs` — `SvnBackend` trait + `SvnCli` (shells out to `svn`), XML parsers (pure, unit-tested).
- `tree.rs` — immutable inode tree built from `svn list`; inode = index + 1, root = 1.
- `content.rs` — `ContentStore`: per-directory fetch state machine, `Scan` and `plan()` (pure batching/escalation policy), cache on disk, handle table, usage `Stats`, `fetch_ahead` with `plan_fetch()` (pure, for the `fetch` command), `evict_idle`, `Reaper` thread.
- `cache.rs` — `MountCache`: locked cache directory `<cache_dir>/<id>/` (`lock`, `content/`, `state.json` while unused); `open` takes over an unused one of the same `Location` or creates one, `keep` leaves it to later mounts, `prune_unused` deletes expired ones and those of crashed mounts.
- `control.rs` — one Unix socket per mount (`<runtime_dir>/<id>.sock`, JSON lines): `ControlServer` in the mount, `discover`/`find_mount` and `RunningMount` (`fetch`, `prune`, `unmount`) for the CLI. `Stop` is what ends `main`'s wait.
- `cli.rs` — clap definitions of the subcommands `mount`, `list`, `stats`, `fetch`, `prune`, `erase`, `unmount` and rendering of their output (pure, unit-tested); part of the binary, not the library.
- `fs.rs` — `fuser::Filesystem` adapter (no logic beyond translation).
- `main.rs` — wires the subcommands together. Library crate is `fuse_svn` (`lib.rs`) so `tests/` can use it.

## Invariants

- The mounted revision is pinned; cached content is never invalidated, only evicted.
- A directory is `Uncached → Fetching → Cached → Evicting → Uncached`; only the claiming thread fetches or evicts, others wait on the condvar. The store's lock is never held while `svn` runs or while cached files are deleted.
- However a mount ends (signal, `umount`, `fusermount3 -u`), the process exits and removes its socket and saves the state of its cache: `Filesystem::destroy` wakes `main`.
- On macOS, an external `umount` occasionally hangs until the dead timeout of five minutes: fuser 0.23 polls the mount table and stops its NFS server as soon as the mount is gone from it, even if the kernel has yet to end its session. `fuse-svn unmount` and signals are not affected. Check this again when updating fuser. Don't shorten `deadtimeout` instead: macOS would then drop mounts during slow fetches.
- A recursive read takes few exports in any order of traversal, but at least one per directory too large to be grouped: each fetch of a `Scan` adds evidence, which multiplies how many uncached directories `plan()` may cover. Outside the common ancestor of the requests it covers at most as many as were fetched before. Don't make escalation depend on recognising a particular order.
- `max_batch_bytes` limits all that an escalated export transfers, including what is cached already. The batch window starts when a fetch ends and again whenever its content is used.
- Once `main` is told to stop, it calls `ContentStore::cancel` before dropping the session: running `svn` processes are killed and later ones refused, since both the session and the control server wait for requests in progress.
- `fetch` uses the same state machine and pins what it covers until it is done. The mount sends `Working` lines meanwhile: the client gives up only on silence or a closed connection, the mount (between exports) only if its client is gone.
- `unmount` is refused while files are open, because fuser would cut them off (forced unmount on macOS; lazy on Linux, but the process exits). It is answered by `main` after the cache is saved, so the answer means that the cleanup is complete.
- The CLI never accesses a path inside a mount or the mount point itself if it can avoid it (`locate`): fetches may block all session threads.
- Requests are handled concurrently by several session threads, so a slow fetch only holds up the reads that need it. Filesystem methods must not assume any order.
- All repository access goes through `SvnBackend`; tests count `export` calls via a wrapper.
- Eviction and `prune` never touch directories with open file handles, no matter how long they stay open. Idle time starts when the last handle is closed.
- A running mount holds the lock of its cache directory, which no other mount uses meanwhile. When it ends, the cache stays, described by `state.json` (location, idle time, last access per directory).
- `state.json` only exists while no mount uses the cache, and is removed before its content changes. An unlocked cache without it stems from a crash: never reuse it, delete it.
- Restored directories are checked for completeness (all files, type and size) before use. Idle time continues across mounts.
- The cache of a running mount is only changed by that mount (the CLI asks it over the control socket). Others may only delete unused caches, holding their lock.
- `prune` frees what has been idle for long enough, `erase` everything; both keep directories with open files and report files and bytes freed.
- Control sockets are accessible to the owning user only.

## Home Manager module

- `nix/home-manager-module.nix` (exported as `homeManagerModules.default`): typed options under `programs.fuse-svn`, one user service per mount; keep its options in sync with the CLI flags.
- `nix/home-manager-module-check.nix` is the flake check: it evaluates the module against stub Home Manager options (no Home Manager input needed), including the duplicate-mount-point assertion.

## Release & versioning

- The version lives only in `Cargo.toml`; `flake.nix` reads it. `man/fuse-svn.1` (`.TH` line) must match; a unit test enforces this and that every CLI option is documented.
- Releases are source-only: pushing tag `vX.Y.Z` (must equal the Cargo version) runs CI and creates a GitHub Release with generated notes. No binaries/artifacts are uploaded.

## CI (`.github/workflows/`)

- `ci.yml`: matrix linux (`docker run` of the `nixos/nix` image pinned by digest, executing `ci/run.sh`) + macos (Nix installed at job start, same script). Runs hooks incl. secret scan (`pre-commit run --all-files`), clippy, tests, tests with real mounts, `nix build`. For the mounts, the Linux container gets `/dev/fuse`, `CAP_SYS_ADMIN` and no AppArmor profile, but not `--privileged`; macOS runners older than 27 skip them with a warning annotation. Caching is GitHub-native `actions/cache` only (Nix closure via local file:// cache, Cargo).
- `release.yml`: described above; reuses `ci.yml` via `workflow_call`.
- `pages.yml`: deploys `site/` to https://afwlehmann.github.io/fuse-svn/ when it changes on `main`.

## Website (`site/`)

- Hand-written HTML and CSS: no framework, build step or third-party requests (enforced by the CSP). It must work without JavaScript, from 360px width, in light and dark.
- `site/architecture.png` is a symlink to the diagram in `docs/`, which is the only copy. If its size changes, adapt `width`/`height` in `index.html`.

## Decisions

- Hook manager: git-hooks.nix. CI: GitHub Actions, all commands through `nix develop -c` (see above).
- The CLI is subcommands only; there is no `fuse-svn <URL> <MOUNTPOINT>` compatibility form.
- Cache directories are per mount, not per URL and revision, so simultaneous mounts of the same location never interfere. They are reused by later mounts of the same location and revision, not across revisions.
- Logs go to stderr; stdout is reserved for command output (`--json`).
- macOS uses fuser's `experimental-macos-nfs` feature (macOS 27+), no macFUSE.
