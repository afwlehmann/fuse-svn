# fuse-svn

A lean, read-only FUSE filesystem for Subversion.

The complete recursive tree of a revision is visible immediately (`ls -R`, `find`, `stat`
cost one `svn list`), but file *content* is only fetched when something reads it.

```
fuse-svn [OPTIONS] <URL> <MOUNTPOINT>
fuse-svn https://svn.example.com/repo/trunk /mnt/trunk --evict-after 5m
```

| Option | Default | Meaning |
|---|---|---|
| `-r, --revision N` | HEAD at mount | Revision to mount. The view never changes while mounted. |
| `--evict-after DUR` | `10m` | Free cached content of directories idle this long (`0s` disables). |
| `--batch-window DUR` | `2s` | Directory fetches closer together than this count as a recursive scan. |
| `--max-batch-bytes N` | 256 MiB | Largest subtree fetched in one go for a recursive scan. |
| `--cache-dir DIR` | `~/.cache/fuse-svn` | Where fetched content lives (`FUSE_SVN_CACHE_DIR`). |
| `--username`, `--password-from-stdin`, `--trust-server-cert` | | Passed to `svn` (always `--non-interactive`). |

Log level via `RUST_LOG` (default `info`). Unmount with Ctrl-C (or `umount`/`fusermount -u`).

## How it works

- **Pinned revision**: HEAD is resolved once; everything reads `URL@REV`, so cached content
  is immutable and never needs invalidation.
- **Metadata**: `svn list -R --xml` plus `svn propget -R` (`svn:executable`, `svn:special`)
  build an in-memory tree. No content is transferred.
- **Batching**: the first read of any file runs *one* `svn export --depth files` for its whole
  directory. If the next fetch hits a sibling or child directory within `--batch-window`
  (what `grep -r`, `cp -r`, `rsync` do), the fetch is escalated to the whole neighbourhood as
  a single `svn export --depth infinity`. Concurrent readers of one directory wait for the
  same fetch.
- **Cache and eviction**: content is stored once, in the cache directory (the mount itself
  holds no data). Directories without open files that were not accessed for `--evict-after`
  are deleted from the cache; metadata stays, so the tree remains browsable and the next read
  re-fetches. The cache of a mount is wiped on start and removed on clean unmount.

## Platforms

- **Linux**: needs `fusermount3` (package `fuse3`).
- **macOS 27+**: uses `fuser`'s experimental NFS backend, so neither macFUSE nor a kernel
  extension is needed. (Older macOS: not supported by this build.)

## Limitations

- Read-only.
- `svn export` applies `svn:eol-style`; for non-LF styles the file size on disk can differ
  from the repository size. Keyword expansion is disabled to keep sizes exact.
- `svn:externals` are not followed.
- A file larger than `--max-batch-bytes` is still fetched together with its directory siblings.

## Development

```
nix develop            # rust toolchain, svn, hooks
cargo test             # unit tests + integration tests against a local svnadmin repo
cargo clippy --all-targets
```

Integration tests (`tests/store.rs`) count `svn export` calls to verify that listing costs no
content fetches, that files of one directory share one fetch, that recursive scans are
batched, and that idle directories are evicted.
