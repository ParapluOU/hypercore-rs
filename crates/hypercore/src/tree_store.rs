//! The Merkle tree on a [`Store`], in pages, so an append writes what it touched.
//!
//! The tree used to be persisted as one blob: a codec that wrote every node it
//! held — about `2 × length` of them at 48 bytes each — and both
//! [`Hypercore::persist`](crate::Hypercore::persist) and
//! [`Replica::persist`](crate::Replica::persist) are called on every append. So
//! appending one block wrote `O(length)` bytes, and writing a log of `n` blocks
//! one at a time cost `O(n²)`: at two thousand blocks, ~192 KB rewritten per
//! block for a block of a few dozen bytes.
//!
//! Appending a block touches the new leaf and the `O(log n)` parents that roll up
//! over it, and their flat indices cluster near `2 × length` — so if nodes are
//! stored in pages by index, one append dirties one or two pages. That is what
//! this does: a page is [`NODES_PER_PAGE`] consecutive node indices, written only
//! when a node in it changed, and the tree itself says which those were
//! ([`MerkleTree::changed_nodes`] / [`dropped_nodes`](MerkleTree::dropped_nodes)).
//!
//! **Toward upstream, not away from it.** Upstream keeps its tree in a file of
//! fixed-size node records addressed by node index and writes the few a change
//! touches; the blob was our divergence, and this removes it. What stays
//! different is the shape storage takes: our [`Store`] is a `u64 -> bytes` map
//! with no seeking, so a "page" of nodes stands in for a byte offset in a file.
//! See ADR-0059.
//!
//! **Pages are the only form.** The paged form is announced by its own key
//! rather than by a version inside the metadata record, whose decoder rejects
//! trailing bytes; a store with no marker was never persisted. The whole-tree
//! blob is gone, and with it the fallback that opened one — stores in the older
//! whole-tree format can no longer be opened (ADR-0060).

use merkle::{Hash, MerkleTree, Node};
use storage::Store;

/// Node indices per page. Sixty-four nodes is 3 KB a page: small enough that an
/// append rewrites little, large enough that opening a long log is a few hundred
/// reads rather than thousands.
pub(crate) const NODES_PER_PAGE: u64 = 64;

/// Bytes of one persisted node: `[index u64][size u64][hash 32B]`.
const NODE_BYTES: usize = 48;

/// Announces the paged form and holds `[length u64][pages u64]`. Its absence
/// means a store that was never persisted.
pub(crate) const KEY_TREE_PAGED: u64 = u64::MAX - 4;

/// Page `p` lives at `KEY_TREE_PAGE_TOP - p`. Block bytes occupy keys
/// `0..length` and grow upward; these descend from just under the reserved
/// metadata keys, so a collision would need a core of ~1.8e19 blocks.
const KEY_TREE_PAGE_TOP: u64 = u64::MAX - 16;

pub(crate) fn page_key(page: u64) -> u64 {
    KEY_TREE_PAGE_TOP - page
}

fn page_of(index: u64) -> u64 {
    index / NODES_PER_PAGE
}

fn encode_page(nodes: &[Node]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + nodes.len() * NODE_BYTES);
    out.extend_from_slice(&(nodes.len() as u64).to_le_bytes());
    for node in nodes {
        out.extend_from_slice(&node.index.to_le_bytes());
        out.extend_from_slice(&node.size.to_le_bytes());
        out.extend_from_slice(&node.hash);
    }
    out
}

fn decode_page(bytes: &[u8]) -> Option<Vec<Node>> {
    if bytes.len() < 8 {
        return None;
    }
    let count = u64::from_le_bytes(bytes[0..8].try_into().ok()?) as usize;
    if bytes.len() != 8 + count * NODE_BYTES {
        return None; // short or trailing bytes
    }
    let mut nodes = Vec::with_capacity(count);
    for i in 0..count {
        let at = 8 + i * NODE_BYTES;
        let index = u64::from_le_bytes(bytes[at..at + 8].try_into().ok()?);
        let size = u64::from_le_bytes(bytes[at + 8..at + 16].try_into().ok()?);
        let mut hash: Hash = [0u8; 32];
        hash.copy_from_slice(&bytes[at + 16..at + NODE_BYTES]);
        nodes.push(Node { index, hash, size });
    }
    Some(nodes)
}

/// Write the pages the tree's changes touched, and the marker. Clears the tree's
/// record of what changed, so the next call writes only what moved after this
/// one.
pub(crate) fn write<S: Store>(store: &mut S, tree: &mut MerkleTree) -> Result<(), S::Error> {
    // Which pages a node that changed or went away belongs to. A tree just built
    // reports every node as changed — so the first call after one is built writes
    // all of its pages, which is what a recovery relies on.
    let mut pages: std::collections::BTreeSet<u64> = tree.changed_nodes().map(page_of).collect();
    pages.extend(tree.dropped_nodes().map(page_of));

    // A truncate can leave pages above the tree's new extent still holding nodes.
    // Those nodes went through `drop_node`, so they are in `dropped_nodes` and
    // their pages are in the set above; nothing else can hold a node the tree
    // does not.
    for page in pages {
        let nodes: Vec<Node> = (page * NODES_PER_PAGE..(page + 1) * NODES_PER_PAGE).filter_map(|index| tree.node(index)).collect();
        if nodes.is_empty() {
            store.delete(page_key(page))?;
        } else {
            store.put(page_key(page), &encode_page(&nodes))?;
        }
    }

    let count = tree.highest_node().map(|index| page_of(index) + 1).unwrap_or(0);
    let mut marker = Vec::with_capacity(16);
    marker.extend_from_slice(&tree.len().to_le_bytes());
    marker.extend_from_slice(&count.to_le_bytes());
    store.put(KEY_TREE_PAGED, &marker)?;

    tree.forget_changes();
    Ok(())
}

/// Delete the tree: every page the marker accounts for, and the marker. For
/// [`Hypercore::purge`](crate::Hypercore::purge), which took the whole-tree blob
/// away and must take the pages away in its stead.
pub(crate) fn purge<S: Store>(store: &mut S) -> Result<(), S::Error> {
    let Some(marker) = store.get(KEY_TREE_PAGED)? else {
        return Ok(());
    };
    // A marker of any other length is the corruption [`read`] reports: the page
    // count cannot be read, so the pages cannot be enumerated and are left where
    // they are. The marker still goes, which is what makes the tree logically
    // absent — physical reclamation is the backend's job either way.
    if marker.len() == 16 {
        let pages = u64::from_le_bytes(marker[8..16].try_into().expect("16 bytes"));
        for page in 0..pages {
            store.delete(page_key(page))?;
        }
    }
    store.delete(KEY_TREE_PAGED)
}

/// What a store had to say about its tree.
pub(crate) enum Stored {
    /// The tree, read from its pages.
    Tree(MerkleTree),
    /// There is no tree here: the store was never persisted.
    Nothing,
    /// A marker or a page that cannot be read.
    Corrupt,
}

/// The tree from its pages.
pub(crate) fn read<S: Store>(store: &S) -> Result<Stored, S::Error> {
    let Some(marker) = store.get(KEY_TREE_PAGED)? else {
        return Ok(Stored::Nothing);
    };
    if marker.len() != 16 {
        return Ok(Stored::Corrupt);
    }
    let length = u64::from_le_bytes(marker[0..8].try_into().expect("16 bytes"));
    let pages = u64::from_le_bytes(marker[8..16].try_into().expect("16 bytes"));

    let mut nodes = Vec::new();
    for page in 0..pages {
        let Some(bytes) = store.get(page_key(page))? else {
            continue; // a page with nothing in it was deleted rather than written
        };
        let Some(mut found) = decode_page(&bytes) else {
            return Ok(Stored::Corrupt);
        };
        nodes.append(&mut found);
    }

    let mut tree = MerkleTree::from_parts(length, nodes);
    // The store already holds these, so the next persist should write only what
    // changes after now.
    tree.forget_changes();
    Ok(Stored::Tree(tree))
}
