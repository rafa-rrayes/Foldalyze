use jwalk::WalkDirGeneric;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A single node in the scanned tree.
/// Uses a flat vec of children (indices would be faster but the JSON shape is nicer this way).
#[derive(Debug, Serialize, Clone)]
pub struct Node {
    pub name: String,
    pub path: String,
    /// Total bytes: logical content size + metadata overhead estimate.
    pub size: u64,
    /// Raw logical size (for files) or sum of children logical sizes (for dirs).
    pub logical_size: u64,
    /// Metadata overhead included in `size`.
    pub overhead: u64,
    pub kind: NodeKind,
    /// Unix permission bits as octal string, e.g. "755". None on platforms without them.
    pub permissions: Option<String>,
    pub modified: Option<String>,
    /// Populated only for directories.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Node>,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    File,
    Dir,
    Symlink,
    Other, // sockets, fifos, block/char devices
}

/// A flat view of a single node: its own metadata plus how many direct children it has,
/// but *without* the (potentially huge) nested `children`. Borrows from the tree so we can
/// serialize one level on demand without cloning. This is what the frontend consumes — it
/// only ever draws one level at a time, so it never needs the whole tree.
#[derive(Debug, Serialize)]
pub struct ShallowNode<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub size: u64,
    pub logical_size: u64,
    pub overhead: u64,
    pub kind: NodeKind,
    pub permissions: Option<&'a str>,
    pub modified: Option<&'a str>,
    pub child_count: usize,
}

impl Node {
    /// Flat view of this node (no descendants), with its direct-child count.
    pub fn shallow(&self) -> ShallowNode<'_> {
        ShallowNode {
            name: &self.name,
            path: &self.path,
            size: self.size,
            logical_size: self.logical_size,
            overhead: self.overhead,
            kind: self.kind,
            permissions: self.permissions.as_deref(),
            modified: self.modified.as_deref(),
            child_count: self.children.len(),
        }
    }
}

/// Locate a node in the tree by its absolute path, descending only into the branch that
/// contains the target. Returns `None` if the path isn't part of the scan — which also makes
/// this inherently sandboxed: callers can only ever address nodes inside the scanned root.
pub fn find_node<'a>(root: &'a Node, target: &Path) -> Option<&'a Node> {
    let mut current = root;
    loop {
        if Path::new(&current.path) == target {
            return Some(current);
        }
        // At most one child can be a path-ancestor of the target (siblings have distinct
        // names, so none is a component-prefix of another). `starts_with` is component-wise,
        // which avoids the "/foo" vs "/foobar" string-prefix trap.
        let next = current
            .children
            .iter()
            .find(|c| target.starts_with(Path::new(&c.path)))?;
        current = next;
    }
}

#[derive(Debug, Serialize)]
pub struct ScanResult {
    pub root: Node,
    pub total_files: u64,
    pub total_dirs: u64,
    pub total_bytes: u64,
    pub scan_duration_ms: u128,
}

/// Per-entry metadata overhead estimate. Directory entries also cost something on disk
/// (inode + dirent), so we add a small fixed amount per entry on top of block-aligned size.
const PER_ENTRY_OVERHEAD: u64 = 256;

pub fn scan(root: &Path) -> std::io::Result<ScanResult> {
    let start = std::time::Instant::now();
    let mut file_count: u64 = 0;
    let mut dir_count: u64 = 0;

    // jwalk parallel walker — follow_links: false so we don't loop through symlinks,
    // but we still *record* symlinks as nodes (we just don't descend into them).
    let walker = WalkDirGeneric::<((), Option<Node>)>::new(root)
        .skip_hidden(false)
        .follow_links(false)
        .process_read_dir(|_depth, _path, _read_dir_state, children| {
            for entry_result in children.iter_mut() {
                if let Ok(entry) = entry_result {
                    let node = build_leaf_node(entry);
                    entry.client_state = node;
                }
            }
        });

    // Collect all entries with their computed leaf info, then assemble the tree.
    // We buffer because jwalk yields entries in arbitrary order across threads.
    let mut entries: Vec<(PathBuf, Option<Node>, bool)> = Vec::new();
    for entry in walker {
        match entry {
            Ok(e) => {
                let is_dir = e.file_type.is_dir();
                entries.push((e.path(), e.client_state, is_dir));
            }
            Err(_) => {
                // Silently skip unreadable entries — we still want a complete-as-possible view.
            }
        }
    }

    // Build a map of path -> Node so we can assemble parent/child relationships.
    use std::collections::HashMap;
    let mut nodes: HashMap<PathBuf, Node> = HashMap::with_capacity(entries.len());

    for (path, leaf, is_dir) in &entries {
        if let Some(mut n) = leaf.clone() {
            if *is_dir {
                dir_count += 1;
            } else if n.kind == NodeKind::File {
                file_count += 1;
            }
            // For directories we'll recompute size from children below; start at overhead only.
            if *is_dir {
                n.size = n.overhead;
                n.logical_size = 0;
            }
            nodes.insert(path.clone(), n);
        }
    }

    // Sort paths by depth descending so we attach children before their parents are finalized.
    let mut paths: Vec<PathBuf> = nodes.keys().cloned().collect();
    paths.sort_by_key(|p| std::cmp::Reverse(p.components().count()));

    // Attach each non-root node to its parent.
    let root_canonical = root.to_path_buf();
    for path in paths {
        if path == root_canonical {
            continue;
        }
        let Some(parent_path) = path.parent().map(|p| p.to_path_buf()) else {
            continue;
        };
        // Take the child out of the map, add its size to the parent, push it into parent's children.
        let Some(child) = nodes.remove(&path) else {
            continue;
        };
        let child_size = child.size;
        let child_logical = child.logical_size;
        if let Some(parent) = nodes.get_mut(&parent_path) {
            parent.size += child_size;
            parent.logical_size += child_logical;
            parent.children.push(child);
        }
        // If parent isn't in the map (e.g., we started scanning mid-tree), the node is dropped.
        // That shouldn't happen in practice because we always include the scan root.
    }

    let root_node = nodes.remove(&root_canonical).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "scan root not found in results")
    })?;

    let total_bytes = root_node.size;
    let duration = start.elapsed();

    Ok(ScanResult {
        root: root_node,
        total_files: file_count,
        total_dirs: dir_count,
        total_bytes,
        scan_duration_ms: duration.as_millis(),
    })
}

fn build_leaf_node(entry: &jwalk::DirEntry<((), Option<Node>)>) -> Option<Node> {
    let path = entry.path();
    let name = entry
        .file_name
        .to_string_lossy()
        .to_string();

    let file_type = entry.file_type;
    let kind = if file_type.is_symlink() {
        NodeKind::Symlink
    } else if file_type.is_dir() {
        NodeKind::Dir
    } else if file_type.is_file() {
        NodeKind::File
    } else {
        NodeKind::Other
    };

    // symlink_metadata so we describe the link itself, not its target (avoids loops + broken links).
    let metadata = std::fs::symlink_metadata(&path).ok();

    let (logical_size, on_disk_size) = match &metadata {
        Some(m) => {
            let logical = m.len();
            let on_disk = disk_usage(m);
            (logical, on_disk)
        }
        None => (0, 0),
    };

    // Overhead = (on-disk allocation - logical size) + per-entry inode/dirent cost.
    // Only count slack for files; for dirs the entries' own allocations are the real cost,
    // and those get summed from children.
    let overhead = match kind {
        NodeKind::File => on_disk_size.saturating_sub(logical_size) + PER_ENTRY_OVERHEAD,
        _ => PER_ENTRY_OVERHEAD,
    };

    let size = match kind {
        NodeKind::File => logical_size + overhead,
        NodeKind::Dir => overhead, // filled in by parent-rollup later
        _ => overhead,              // symlinks/sockets/etc. have ~0 content
    };

    let permissions = metadata.as_ref().and_then(permissions_string);
    let modified = metadata
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(format_time);

    Some(Node {
        name,
        path: path.to_string_lossy().to_string(),
        size,
        logical_size,
        overhead,
        kind,
        permissions,
        modified,
        children: Vec::new(),
    })
}

#[cfg(unix)]
fn disk_usage(m: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    // blocks are 512-byte units on Unix regardless of filesystem block size.
    m.blocks() * 512
}

#[cfg(not(unix))]
fn disk_usage(m: &std::fs::Metadata) -> u64 {
    // On non-Unix, approximate on-disk size by rounding logical size up to 4KB clusters.
    let logical = m.len();
    const CLUSTER: u64 = 4096;
    ((logical + CLUSTER - 1) / CLUSTER) * CLUSTER
}

#[cfg(unix)]
fn permissions_string(m: &std::fs::Metadata) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    Some(format!("{:o}", m.permissions().mode() & 0o7777))
}

#[cfg(not(unix))]
fn permissions_string(m: &std::fs::Metadata) -> Option<String> {
    if m.permissions().readonly() {
        Some("readonly".to_string())
    } else {
        Some("writable".to_string())
    }
}

fn format_time(t: SystemTime) -> Option<String> {
    let datetime: chrono::DateTime<chrono::Local> = t.into();
    Some(datetime.format("%Y-%m-%d %H:%M:%S").to_string())
}
