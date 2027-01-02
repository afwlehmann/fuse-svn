//! Immutable in-memory metadata tree of the mounted revision.
//!
//! Inode numbers are `index + 1`, with the root at inode 1 (FUSE's `ROOT`).

use std::collections::HashMap;
use std::time::SystemTime;

use crate::svn::{EntryKind, ListEntry, SpecialPaths};

pub type Ino = u64;
pub const ROOT: Ino = 1;

/// Length of the `link ` prefix of the content of an `svn:special` symlink file.
pub const SYMLINK_PREFIX: &str = "link ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Dir,
    File,
    Symlink,
}

#[derive(Debug, Clone)]
pub struct Node {
    pub name: String,
    pub parent: Ino,
    pub kind: NodeKind,
    /// File size in bytes; for symlinks the length of the target.
    pub size: u64,
    pub mtime: SystemTime,
    pub executable: bool,
    /// Children sorted by name (directories only).
    pub children: Vec<(String, Ino)>,
}

#[derive(Debug, Clone)]
pub struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    pub fn build(entries: &[ListEntry], specials: &SpecialPaths, root_mtime: SystemTime) -> Tree {
        let mut tree = Tree {
            nodes: vec![Node {
                name: String::new(),
                parent: ROOT,
                kind: NodeKind::Dir,
                size: 0,
                mtime: root_mtime,
                executable: false,
                children: Vec::new(),
            }],
        };
        let mut by_path: HashMap<String, Ino> = HashMap::from([(String::new(), ROOT)]);
        let mut sorted: Vec<&ListEntry> = entries.iter().collect();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        for e in sorted {
            if by_path.contains_key(&e.path) {
                continue;
            }
            let parent = tree.ensure_dirs(&mut by_path, parent_of(&e.path), e.mtime);
            let kind = match e.kind {
                EntryKind::Dir => NodeKind::Dir,
                EntryKind::File if specials.special.contains(&e.path) => NodeKind::Symlink,
                EntryKind::File => NodeKind::File,
            };
            let size = match kind {
                NodeKind::Symlink => e.size.saturating_sub(SYMLINK_PREFIX.len() as u64),
                _ => e.size,
            };
            let ino = tree.push(Node {
                name: base_name(&e.path).to_owned(),
                parent,
                kind,
                size,
                mtime: e.mtime,
                executable: specials.executable.contains(&e.path),
                children: Vec::new(),
            });
            by_path.insert(e.path.clone(), ino);
        }
        for node in &mut tree.nodes {
            node.children.sort();
        }
        tree
    }

    fn push(&mut self, node: Node) -> Ino {
        let parent = node.parent;
        let name = node.name.clone();
        self.nodes.push(node);
        let ino = self.nodes.len() as Ino;
        self.nodes[(parent - 1) as usize].children.push((name, ino));
        ino
    }

    /// Returns the inode of directory `path`, creating missing ancestors.
    fn ensure_dirs(
        &mut self,
        by_path: &mut HashMap<String, Ino>,
        path: &str,
        mtime: SystemTime,
    ) -> Ino {
        if let Some(&ino) = by_path.get(path) {
            return ino;
        }
        let parent = self.ensure_dirs(by_path, parent_of(path), mtime);
        let ino = self.push(Node {
            name: base_name(path).to_owned(),
            parent,
            kind: NodeKind::Dir,
            size: 0,
            mtime,
            executable: false,
            children: Vec::new(),
        });
        by_path.insert(path.to_owned(), ino);
        ino
    }

    pub fn get(&self, ino: Ino) -> Option<&Node> {
        ino.checked_sub(1)
            .and_then(|i| self.nodes.get(usize::try_from(i).ok()?))
    }

    pub fn lookup(&self, parent: Ino, name: &str) -> Option<Ino> {
        let children = &self.get(parent)?.children;
        children
            .binary_search_by(|(n, _)| n.as_str().cmp(name))
            .ok()
            .map(|i| children[i].1)
    }

    /// The directory at `path`, the inverse of [`Tree::path`].
    pub fn find_dir(&self, path: &str) -> Option<Ino> {
        path.split('/')
            .filter(|name| !name.is_empty())
            .try_fold(ROOT, |dir, name| self.lookup(dir, name))
            .filter(|ino| self.get(*ino).is_some_and(|n| n.kind == NodeKind::Dir))
    }

    /// Path of `ino` relative to the mount root, `""` for the root itself.
    pub fn path(&self, ino: Ino) -> String {
        let mut parts = Vec::new();
        let mut cur = ino;
        while cur != ROOT {
            let Some(node) = self.get(cur) else { break };
            parts.push(node.name.as_str());
            cur = node.parent;
        }
        parts.reverse();
        parts.join("/")
    }

    /// `dir` and all directories below it, parents before children.
    pub fn subtree_dirs(&self, dir: Ino) -> Vec<Ino> {
        let mut out = vec![dir];
        let mut i = 0;
        while i < out.len() {
            out.extend(self.dirs_in(out[i]));
            i += 1;
        }
        out
    }

    /// Directories directly inside `dir`.
    pub fn dirs_in(&self, dir: Ino) -> impl Iterator<Item = Ino> + '_ {
        self.get(dir)
            .into_iter()
            .flat_map(|n| &n.children)
            .map(|(_, c)| *c)
            .filter(|c| self.get(*c).is_some_and(|n| n.kind == NodeKind::Dir))
    }

    /// `ino` and the directories above it, up to the root.
    pub fn ancestors(&self, ino: Ino) -> impl Iterator<Item = Ino> + '_ {
        std::iter::successors(Some(ino), |i| {
            (*i != ROOT).then(|| self.get(*i).map_or(ROOT, |n| n.parent))
        })
    }

    /// Non-directory children of `dir`.
    pub fn files_in(&self, dir: Ino) -> Vec<Ino> {
        self.get(dir)
            .map(|n| {
                n.children
                    .iter()
                    .filter(|(_, c)| self.get(*c).is_some_and(|n| n.kind != NodeKind::Dir))
                    .map(|(_, c)| *c)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Total size of the files directly inside `dir`.
    pub fn dir_bytes(&self, dir: Ino) -> u64 {
        self.files_in(dir)
            .into_iter()
            .filter_map(|i| self.get(i))
            .map(|n| n.size)
            .sum()
    }
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

fn base_name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, n)| n)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    pub fn entry(path: &str, kind: EntryKind, size: u64) -> ListEntry {
        ListEntry {
            path: path.into(),
            kind,
            size,
            mtime: UNIX_EPOCH,
        }
    }

    pub fn sample() -> Tree {
        let entries = vec![
            entry("src/main.c", EntryKind::File, 10),
            entry("src", EntryKind::Dir, 0),
            entry("src/lib", EntryKind::Dir, 0),
            entry("src/lib/a.c", EntryKind::File, 5),
            entry("run.sh", EntryKind::File, 7),
            entry("link", EntryKind::File, 9),
        ];
        let specials = SpecialPaths {
            executable: ["run.sh".to_owned()].into(),
            special: ["link".to_owned()].into(),
        };
        Tree::build(&entries, &specials, UNIX_EPOCH)
    }

    #[test]
    fn builds_and_looks_up() {
        let t = sample();
        let src = t.lookup(ROOT, "src").unwrap();
        let lib = t.lookup(src, "lib").unwrap();
        let a = t.lookup(lib, "a.c").unwrap();
        assert_eq!(t.path(a), "src/lib/a.c");
        assert_eq!(t.path(ROOT), "");
        assert_eq!(t.find_dir(""), Some(ROOT));
        assert_eq!(t.find_dir("src/lib"), Some(lib));
        assert_eq!(t.find_dir("src/lib/a.c"), None);
        assert!(t.lookup(ROOT, "missing").is_none());
        assert!(t.get(t.lookup(ROOT, "run.sh").unwrap()).unwrap().executable);
    }

    #[test]
    fn symlink_size_excludes_prefix() {
        let t = sample();
        let n = t.get(t.lookup(ROOT, "link").unwrap()).unwrap();
        assert_eq!(n.kind, NodeKind::Symlink);
        assert_eq!(n.size, 4);
    }

    #[test]
    fn subtree_and_files() {
        let t = sample();
        let src = t.lookup(ROOT, "src").unwrap();
        assert_eq!(t.subtree_dirs(src).len(), 2);
        assert_eq!(t.subtree_dirs(ROOT).len(), 3);
        assert_eq!(t.files_in(src).len(), 1);
        // run.sh (7) + symlink target length (9 - "link ".len())
        assert_eq!(t.dir_bytes(ROOT), 11);
    }

    #[test]
    fn creates_missing_parents() {
        let t = Tree::build(
            &[entry("x/y/z.txt", EntryKind::File, 1)],
            &SpecialPaths::default(),
            UNIX_EPOCH,
        );
        assert!(t.lookup(t.lookup(ROOT, "x").unwrap(), "y").is_some());
    }
}
