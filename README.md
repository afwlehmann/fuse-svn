# fuse-svn

[![CI](https://github.com/afwlehmann/fuse-svn/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/afwlehmann/fuse-svn/actions/workflows/ci.yml?query=branch%3Amain)

[Website](https://afwlehmann.github.io/fuse-svn/)

A lean, read-only FUSE filesystem for Subversion. The whole tree of a revision is visible
immediately (`ls -R`, `find`, `stat` cost one `svn list`); file content is fetched only when read,
a directory at a time, and freed again when idle.

```
fuse-svn mount [OPTIONS] <URL> <MOUNTPOINT>
fuse-svn mount --evict-after 5m https://svn.example.com/repo/trunk /mnt/trunk
```

Main options: `-r/--revision` (default HEAD), `--evict-after` (default `10m`, `0s` disables),
`--cache-dir`, `--username`, `--password-from-stdin`. See `man fuse-svn` for all of them.
Unmount with `fuse-svn unmount`, Ctrl-C, `fusermount3 -u` (Linux) or `umount` (macOS).

## Managing Running Mounts

```
fuse-svn list                         # running mounts
fuse-svn stats [DIR]                  # cache usage, hit rate, fetched bytes
fuse-svn fetch <PATH>                 # load everything at or below PATH into the cache
fuse-svn prune [DIR] [--idle 5m]      # free idle content (default: idle for --evict-after)
fuse-svn erase [DIR]                  # free all cached content
fuse-svn unmount <DIR>                # unmount and wait for the end of the mount
```

`DIR` is any path inside a mount. Without it, all mounts are covered, and `prune` and `erase` also
free caches left behind by earlier mounts. Both report the number of files and bytes freed. They are
safe at any time: directories with open files are kept, and everything else is fetched again when
next read. `list` and `stats` accept `--json`.

`fetch` prepares for working offline. Content is cached per directory, so a file stands for all
files directly in its directory. What is cached already is not fetched again, unless that
saves an export. **Fetched content is evicted like any other**: to keep it longer than 10 minutes
without use, mount with a longer `--evict-after`, or `0s` to keep it until you free it. Interrupting
`fetch` stops it after the current export; what has been fetched stays cached.

`unmount` cancels running fetches, keeps the cache for the next mount, and is refused while files
are open. Ctrl-C unmounts even then, and programs get errors for the files they still have open. A
working directory inside the mount doesn't prevent unmounting. On macOS, launchd immediately restarts
a mount managed by Home Manager.

## Architecture

![Architecture of fuse-svn](docs/architecture.drawio.png)

- **Pinned revision**: HEAD is resolved once and everything reads `URL@REV`, so cached content
  never needs invalidation.
- **Batching**: the first read in a directory runs one `svn export` for all its files. Fetches
  that follow each other within `--batch-window` (`grep -r`, `cp -r`) escalate step by step to
  exports of ever larger subtrees, whatever the order in which the directories are read. A few
  unrelated reads stay small. Concurrent readers share a fetch.
- **Eviction**: content is stored once, in the cache directory, and deleted once its directory has
  been idle for `--evict-after`. A directory with open files is never idle, however long they stay
  open; the time starts when the last one is closed. The tree stays browsable and the next read
  fetches again.
- **Reuse**: the cache stays on disk after unmounting. The next mount of the same location and
  revision takes it over, without what has been idle for too long. Every mount also deletes other
  unused caches once they have been idle for the `--evict-after` of their mount. Until then, or
  until `prune` or `erase`, they occupy disk space. Caches of crashed mounts are never reused.

## Platforms

- **Linux**: needs `fusermount3` (package `fuse3`).
- **macOS 27+**: uses `fuser`'s experimental NFS backend; no macFUSE or kernel extension.

## Home Manager

The flake exports a module that runs each mount as a user service (systemd on Linux, launchd on
macOS):

```nix
{
  imports = [ fuse-svn.homeManagerModules.default ];
  programs.fuse-svn = {
    enable = true;
    mounts.trunk = {
      url = "https://svn.example.com/repo/trunk";
      mountPoint = "/home/alice/svn/trunk";
      evictAfter = "5m";
      # passwordFile = "/run/user/1000/secrets/svn-password";
    };
  };
}
```

Per mount: `url`, `mountPoint`, `revision`, `evictAfter`, `batchWindow`, `maxBatchBytes`, `cacheDir`,
`username`, `passwordFile`, `displayName`, `trustServerCert`, `allowOther`.

On macOS, System Settings lists each agent under General, Login Items & Extensions by its
executable's file name. The module therefore installs the launcher as `displayName`
(default `fuse-svn Mount (<name>)`).

## Limitations

- Read-only; `svn:externals` are not followed.
- Files with a non-LF `svn:eol-style` can differ in size from the repository.
- A file larger than `--max-batch-bytes` is still fetched with its directory siblings.
- One export covers one subtree. If a directory has many subdirectories and is larger than
  `--max-batch-bytes`, a recursive read needs at least one export for each of them.
- While a read waits for a fetch, other accesses to the same mount wait, too.

## Development

Run every development command through the Nix dev shell by prefixing it with `nix develop -c`.
The shell provides the pinned toolchain, `svn`/`svnadmin` and the git hooks (installed on entry),
so local runs match CI.

```
nix develop -c cargo build
nix develop -c cargo test      # unit tests and integration tests (local svnadmin repo)
nix develop -c cargo test --test mount -- --ignored   # tests with real mounts
nix develop -c cargo clippy --all-targets
nix develop -c git commit      # hooks: formatting, secret scan, Conventional Commits
```

The tests with real mounts are ignored by default, because mounting needs privileges: `/dev/fuse` and
`fusermount3` on Linux, or macOS 27+. CI runs them on Linux.

`nix develop` alone opens an interactive shell.
