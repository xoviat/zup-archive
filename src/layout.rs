//! On-disk layout of the `.zup` archive format.
//!
//! A `.zup` file is a flat sequence of *nodes* followed by an optional
//! compression dictionary and a fixed-size superblock at the very end of the
//! file:
//!
//! ```text
//! [ node data ... ][ dictionary ][ superblock (44 bytes) ]
//! ```
//!
//! Every node is referenced by a [`Range`] (byte offset + length) stored in its
//! parent, so the archive is a tree:
//!
//! * The **superblock** sits at `file_size - 44` and points at the root node
//!   and (optionally) at the zstd dictionary used to compress nodes.
//! * A **directory node**'s payload is a flat list of
//!   `u8 name_len || name (UTF-8) || 20-byte child node` records.
//! * A **file node**'s payload is the file contents, either stored raw or
//!   zstd-compressed (see [`FLAG_COMPRESSED`]).
//!
//! Nodes with identical content are written once and referenced multiple
//! times (content-addressed deduplication keyed by BLAKE3 hash), which is why
//! the format stores no per-entry metadata other than flags and a range.
//!
//! All integers are little-endian.
//!
//! This module is a faithful port of `embassy-rs/docserver`'s
//! `src/common/zup/layout.rs`.

/// Maximum payload size supported by the default reader and writer.
pub(crate) const MAX_NODE_LEN: u64 = 100_000_000;

/// Node flag: the node's range holds zstd-compressed data.
pub const FLAG_COMPRESSED: u32 = 1;
/// Node flag: the node is a directory (its payload is a child listing).
pub const FLAG_DIR: u32 = 2;

/// A byte range inside the archive file.
#[derive(PartialEq, Eq, Clone, Copy, Debug, Hash)]
pub struct Range {
    /// Offset from the start of the file.
    pub offset: u64,
    /// Length of the range in bytes.
    pub len: u64,
}

impl Range {
    /// Serialized size of a [`Range`] in bytes.
    pub const LEN: usize = 16;

    /// Decodes a [`Range`] from its little-endian byte representation.
    pub fn from_bytes(b: [u8; Self::LEN]) -> Self {
        let offset = u64::from_le_bytes(b[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(b[8..16].try_into().unwrap());
        Self { len, offset }
    }

    /// Encodes a [`Range`] to its little-endian byte representation.
    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut res = [0; Self::LEN];
        res[0..8].copy_from_slice(&self.offset.to_le_bytes());
        res[8..16].copy_from_slice(&self.len.to_le_bytes());
        res
    }
}

/// A node reference: flags plus the byte range holding the node's payload.
#[derive(PartialEq, Eq, Clone, Copy, Debug, Hash)]
pub struct Node {
    /// Bitwise OR of [`FLAG_COMPRESSED`] / [`FLAG_DIR`].
    pub flags: u32,
    /// Location of the node payload inside the archive.
    pub range: Range,
}

impl Node {
    /// Serialized size of a [`Node`] in bytes.
    pub const LEN: usize = 20;

    /// Decodes a [`Node`] from its little-endian byte representation.
    pub fn from_bytes(b: [u8; Self::LEN]) -> Self {
        let flags = u32::from_le_bytes(b[0..4].try_into().unwrap());
        let range = Range::from_bytes(b[4..20].try_into().unwrap());
        Self { flags, range }
    }

    /// Encodes a [`Node`] to its little-endian byte representation.
    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut res = [0; Self::LEN];
        res[0..4].copy_from_slice(&self.flags.to_le_bytes());
        res[4..20].copy_from_slice(&self.range.to_bytes());
        res
    }
}

/// File magic: ASCII `"Zup!"` in little-endian (`0x2170755a`).
pub const MAGIC: u32 = 0x2170755a;
/// Format version understood by this crate.
pub const VERSION: u32 = 1;

/// The fixed-size trailer that terminates every `.zup` file.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct Superblock {
    /// Range of the shared zstd dictionary, if one was used.
    pub dict: Option<Range>,
    /// Reference to the root (top-level directory) node.
    pub root: Node,
    /// Format version (see [`VERSION`]).
    pub version: u32,
    /// File magic (see [`MAGIC`]).
    pub magic: u32,
}

impl Superblock {
    /// Serialized size of a [`Superblock`] in bytes.
    pub const LEN: usize = 44;

    /// Decodes a superblock from its little-endian byte representation.
    pub fn from_bytes(b: [u8; Self::LEN]) -> Self {
        let dict = Range::from_bytes(b[0..16].try_into().unwrap());
        let root = Node::from_bytes(b[16..36].try_into().unwrap());
        let version = u32::from_le_bytes(b[36..40].try_into().unwrap());
        let magic = u32::from_le_bytes(b[40..44].try_into().unwrap());
        Self {
            dict: if dict.len == 0 { None } else { Some(dict) },
            root,
            version,
            magic,
        }
    }

    /// Encodes a superblock to its little-endian byte representation.
    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut res = [0; Self::LEN];
        res[0..16].copy_from_slice(&self.dict.unwrap_or(Range { offset: 0, len: 0 }).to_bytes());
        res[16..36].copy_from_slice(&self.root.to_bytes());
        res[36..40].copy_from_slice(&self.version.to_le_bytes());
        res[40..44].copy_from_slice(&self.magic.to_le_bytes());
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_range() {
        let r = Range {
            offset: 0x0102_0304_0506_0708,
            len: 0x1122_3344_5566_7788,
        };
        assert_eq!(Range::from_bytes(r.to_bytes()), r);
    }

    #[test]
    fn roundtrip_superblock() {
        let sb = Superblock {
            dict: Some(Range { offset: 4, len: 16 }),
            root: Node {
                flags: FLAG_DIR,
                range: Range {
                    offset: 100,
                    len: 200,
                },
            },
            version: VERSION,
            magic: MAGIC,
        };
        assert_eq!(Superblock::from_bytes(sb.to_bytes()), sb);

        let sb_none = Superblock { dict: None, ..sb };
        assert_eq!(Superblock::from_bytes(sb_none.to_bytes()), sb_none);
    }

    #[test]
    fn magic_is_zup_bang() {
        assert_eq!(&MAGIC.to_le_bytes(), b"Zup!");
    }
}
