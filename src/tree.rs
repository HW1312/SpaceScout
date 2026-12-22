use std::path::PathBuf;

pub const DIR: u8 = 1;
/// Some entries could not be read (usually access denied).
pub const ERROR: u8 = 2;
/// Cloud placeholder (OneDrive etc.) whose content is not on the local disk.
pub const CLOUD: u8 = 4;
pub const DELETED: u8 = 8;
/// Another hardlink to this file was already counted, so this one adds 0 bytes.
pub const HARDLINK: u8 = 16;

pub const NONE: u32 = u32::MAX;

/// One file or directory. Children of a node are stored contiguously, sorted by size
/// (largest first) at build time, so a node only needs `first_child` + `child_count`.
pub struct Node {
    pub name: Box<str>,
    pub size: u64,
    /// Number of files in this subtree (1 for a file).
    pub files: u64,
    /// Unix seconds; for directories the newest change anywhere in the subtree.
    pub modified: i64,
    pub parent: u32,
    pub first_child: u32,
    pub child_count: u32,
    pub flags: u8,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.flags & DIR != 0
    }

    pub fn is_deleted(&self) -> bool {
        self.flags & DELETED != 0
    }

    pub fn has_children(&self) -> bool {
        self.first_child != NONE && self.child_count > 0
    }
}

pub struct Tree {
    pub nodes: Vec<Node>,
}

impl Tree {
    pub const ROOT: u32 = 0;

    pub fn get(&self, id: u32) -> &Node {
        &self.nodes[id as usize]
    }

    pub fn children(&self, id: u32) -> impl Iterator<Item = u32> + '_ {
        let n = self.get(id);
        let range = if n.first_child == NONE {
            0..0
        } else {
            n.first_child..n.first_child + n.child_count
        };
        range.filter(move |&c| !self.get(c).is_deleted())
    }

    /// The root node's name holds the full scanned path, so joining names upwards yields the path.
    pub fn path(&self, id: u32) -> PathBuf {
        let mut parts = Vec::new();
        let mut cur = id;
        while cur != NONE {
            parts.push(&*self.get(cur).name);
            cur = self.get(cur).parent;
        }
        let mut path = PathBuf::from(parts.pop().unwrap_or_default());
        for part in parts.iter().rev() {
            path.push(part);
        }
        path
    }

    pub fn is_within(&self, id: u32, ancestor: u32) -> bool {
        let mut cur = id;
        while cur != NONE {
            if cur == ancestor {
                return true;
            }
            cur = self.get(cur).parent;
        }
        false
    }

    /// True if the node or any folder above it was deleted.
    pub fn is_gone(&self, id: u32) -> bool {
        let mut cur = id;
        while cur != NONE {
            if self.get(cur).is_deleted() {
                return true;
            }
            cur = self.get(cur).parent;
        }
        false
    }

    /// Changes one file's size and keeps all ancestor totals consistent.
    pub fn set_size(&mut self, id: u32, size: u64) {
        let old = self.nodes[id as usize].size;
        let mut cur = id;
        while cur != NONE {
            let n = &mut self.nodes[cur as usize];
            n.size = n.size - old + size;
            cur = n.parent;
        }
    }

    /// Shifts size and file count of a node and everything above it, e.g. while it is being deleted.
    pub fn adjust(&mut self, id: u32, remove: (u64, u64), add: (u64, u64)) {
        let mut cur = id;
        while cur != NONE {
            let n = &mut self.nodes[cur as usize];
            n.size = (n.size + add.0).saturating_sub(remove.0);
            n.files = (n.files + add.1).saturating_sub(remove.1);
            cur = n.parent;
        }
    }

    /// The node and everything below it that was not deleted yet.
    pub fn subtree(&self, id: u32) -> Vec<u32> {
        let mut out = Vec::new();
        if !self.get(id).is_deleted() {
            out.push(id);
        }
        let mut next = 0;
        while next < out.len() {
            out.extend(self.children(out[next]));
            next += 1;
        }
        out
    }

    pub fn mark_deleted(&mut self, id: u32) {
        let (size, files, mut parent) = {
            let n = self.get(id);
            (n.size, n.files, n.parent)
        };
        for n in self.subtree(id) {
            self.nodes[n as usize].flags |= DELETED;
        }
        while parent != NONE {
            let p = &mut self.nodes[parent as usize];
            p.size = p.size.saturating_sub(size);
            p.files = p.files.saturating_sub(files);
            parent = p.parent;
        }
    }
}
