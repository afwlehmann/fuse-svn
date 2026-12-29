# AGENTS.md

Read-only, lean FUSE filesystem for Subversion, in Rust. See `README.md` for behaviour.

## Commands (always inside the dev shell)

- `nix develop -c cargo test` — unit + integration tests (integration needs `svn`/`svnadmin`, provided by the shell)
- `nix develop -c cargo clippy --all-targets` and `nix develop -c cargo fmt`
- `nix flake check --no-build` — verify the flake; ask before the full `nix flake check`
- Pre-commit hooks come from git-hooks.nix (nixfmt, rustfmt, ripsecrets, convco); commits use Conventional Commits.

## Architecture (`src/`)

- `svn.rs` — `SvnBackend` trait + `SvnCli` (shells out to `svn`), XML parsers (pure, unit-tested).
- `tree.rs` — immutable inode tree built from `svn list`; inode = index + 1, root = 1.
- `content.rs` — `ContentStore`: per-directory fetch state machine, `plan()` (pure batching/escalation policy), cache on disk, handle table, `evict_idle`, `Reaper` thread.
- `fs.rs` — `fuser::Filesystem` adapter (no logic beyond translation).
- `main.rs` — CLI wiring. Library crate is `fuse_svn` (`lib.rs`) so `tests/` can use it.

## Invariants

- The mounted revision is pinned; cached content is never invalidated, only evicted.
- A directory is `Uncached → Fetching → Cached`; only the claiming thread fetches, others wait on the condvar.
- All repository access goes through `SvnBackend`; tests count `export` calls via a wrapper.
- Eviction never touches directories with open file handles.

## Home Manager module

- `nix/home-manager-module.nix` (exported as `homeManagerModules.default`): typed options under `programs.fuse-svn`, one user service per mount; keep its options in sync with the CLI flags.
- `nix/home-manager-module-check.nix` is the flake check: it evaluates the module against stub Home Manager options (no Home Manager input needed), including the duplicate-mount-point assertion.

## Release & versioning

- The version lives only in `Cargo.toml`; `flake.nix` reads it. `man/fuse-svn.1` (`.TH` line) must match; a unit test enforces this and that every CLI option is documented.
- Releases are source-only: pushing tag `vX.Y.Z` (must equal the Cargo version) runs CI and creates a GitHub Release with generated notes. No binaries/artifacts are uploaded.

## CI (`.github/workflows/`)

- `ci.yml`: matrix linux (job container `nixos/nix` pinned by digest) + macos (Nix installed at job start). Runs hooks incl. secret scan (`pre-commit run --all-files`), clippy, tests, `nix build`. Caching is GitHub-native `actions/cache` only (Nix closure via local file:// cache, Cargo).
- `release.yml`: described above; reuses `ci.yml` via `workflow_call`.

## Decisions

- Hook manager: git-hooks.nix. No CI configured.
- macOS uses fuser's `experimental-macos-nfs` feature (macOS 27+), no macFUSE.
