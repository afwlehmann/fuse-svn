//! FUSE adapter: translates kernel requests into tree lookups and content-store calls.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::Duration;

use fuser::{
    AccessFlags, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation,
    INodeNo, LockOwner, OpenAccMode, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, Request,
};

use crate::content::ContentStore;
use crate::control::Stop;
use crate::svn::SvnBackend;
use crate::tree::{Ino, Node, NodeKind};

/// The mounted revision never changes, so the kernel may cache metadata for a long time.
const TTL: Duration = Duration::from_secs(3600);

pub struct SvnFs<B> {
    store: Arc<ContentStore<B>>,
    /// Told when the session ends, no matter who unmounted the filesystem.
    ended: Sender<Stop>,
    uid: u32,
    gid: u32,
}

impl<B: SvnBackend> SvnFs<B> {
    pub fn new(store: Arc<ContentStore<B>>, ended: Sender<Stop>) -> Self {
        // SAFETY: getuid/getgid are always successful and have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        SvnFs {
            store,
            ended,
            uid,
            gid,
        }
    }

    fn attr(&self, ino: Ino, node: &Node) -> FileAttr {
        let (kind, perm, nlink) = match node.kind {
            NodeKind::Dir => (FileType::Directory, 0o555, 2),
            NodeKind::File if node.executable => (FileType::RegularFile, 0o555, 1),
            NodeKind::File => (FileType::RegularFile, 0o444, 1),
            NodeKind::Symlink => (FileType::Symlink, 0o777, 1),
        };
        FileAttr {
            ino: INodeNo(ino),
            size: node.size,
            blocks: node.size.div_ceil(512),
            atime: node.mtime,
            mtime: node.mtime,
            ctime: node.mtime,
            crtime: node.mtime,
            kind,
            perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

fn errno(e: &anyhow::Error) -> Errno {
    tracing::error!("{e:#}");
    Errno::EIO
}

impl<B: SvnBackend + 'static> Filesystem for SvnFs<B> {
    fn destroy(&self) {
        let _ = self.ended.send(Stop::Ended);
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let tree = self.store.tree();
        let found = name
            .to_str()
            .and_then(|n| tree.lookup(parent.0, n))
            .and_then(|ino| tree.get(ino).map(|node| (ino, node)));
        match found {
            Some((ino, node)) => {
                self.store.touch(parent.0);
                reply.entry(&TTL, &self.attr(ino, node), Generation(0));
            }
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.store.tree().get(ino.0) {
            Some(node) => reply.attr(&TTL, &self.attr(ino.0, node)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn access(&self, _req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        match self.store.tree().get(ino.0) {
            None => reply.error(Errno::ENOENT),
            Some(_) if mask.contains(AccessFlags::W_OK) => reply.error(Errno::EROFS),
            Some(node)
                if mask.contains(AccessFlags::X_OK)
                    && node.kind == NodeKind::File
                    && !node.executable =>
            {
                reply.error(Errno::EACCES);
            }
            Some(_) => reply.ok(),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.store.tree().get(ino.0) {
            Some(n) if n.kind == NodeKind::Symlink => match self.store.read_link(ino.0) {
                Ok(target) => reply.data(target.as_os_str().as_bytes()),
                Err(e) => reply.error(errno(&e)),
            },
            Some(_) => reply.error(Errno::EINVAL),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        match self.store.tree().get(ino.0).map(|n| n.kind) {
            None => reply.error(Errno::ENOENT),
            Some(NodeKind::Dir) => reply.error(Errno::EISDIR),
            Some(NodeKind::Symlink) => reply.error(Errno::EINVAL),
            Some(NodeKind::File) if flags.acc_mode() != OpenAccMode::O_RDONLY => {
                reply.error(Errno::EROFS);
            }
            Some(NodeKind::File) => match self.store.open(ino.0) {
                // Content of a pinned revision is immutable: let the kernel keep its cache.
                Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE),
                Err(e) => reply.error(errno(&e)),
            },
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.store.read(fh.0, offset, size as usize) {
            Ok(data) => reply.data(&data),
            Err(e) => {
                tracing::error!("read failed: {e}");
                reply.error(Errno::EIO);
            }
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.store.release(ino.0, fh.0);
        reply.ok();
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let tree = self.store.tree();
        let Some(dir) = tree.get(ino.0).filter(|n| n.kind == NodeKind::Dir) else {
            return reply.error(if tree.get(ino.0).is_some() {
                Errno::ENOTDIR
            } else {
                Errno::ENOENT
            });
        };
        self.store.touch(ino.0);
        let dots = [
            (ino.0, FileType::Directory, "."),
            (dir.parent, FileType::Directory, ".."),
        ];
        let children = dir.children.iter().filter_map(|(name, child)| {
            tree.get(*child).map(|n| {
                let kind = match n.kind {
                    NodeKind::Dir => FileType::Directory,
                    NodeKind::File => FileType::RegularFile,
                    NodeKind::Symlink => FileType::Symlink,
                };
                (*child, kind, name.as_str())
            })
        });
        let skip = usize::try_from(offset).unwrap_or(usize::MAX);
        for (i, (child, kind, name)) in dots.into_iter().chain(children).enumerate().skip(skip) {
            if reply.add(INodeNo(child), i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}
