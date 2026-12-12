//! File access utilities used by the packer's fast compression path.
//!
//! Ported from `embassy-rs/docserver`'s `src/common/file.rs`.

use std::fs::Metadata;
use std::path::Path;
use std::sync::Arc;
use std::{fs, io};

/// Represents file data that a packing worker operates on.
pub(crate) enum FileData {
    /// Data already owned by an in-memory archive entry (cheap to share).
    Bytes(Arc<Vec<u8>>),
    /// Owned heap copy of file data.
    Vec(Vec<u8>),
    /// Memory-mapped file data.
    Mmap(memmap2::Mmap),
}

impl FileData {
    #[inline]
    pub const fn is_mapped(&self) -> bool {
        matches!(self, Self::Mmap(_))
    }

    #[inline]
    pub fn into_vec(self) -> Self {
        Self::Vec(match self {
            Self::Bytes(bytes) => bytes.as_ref().clone(),
            Self::Vec(vec) => vec,
            Self::Mmap(mmap) => mmap.as_ref().to_vec(),
        })
    }
}

impl AsRef<[u8]> for FileData {
    fn as_ref(&self) -> &[u8] {
        match self {
            FileData::Bytes(bytes) => bytes.as_slice(),
            FileData::Vec(v) => v.as_slice(),
            FileData::Mmap(m) => m.as_ref(),
        }
    }
}

// SAFETY: mmap is safe as long as the file is not truncated concurrently.
// For a packer reading a static tree this is a reasonable assumption.
pub(crate) unsafe fn mmap_file(path: &Path, meta: &Metadata) -> io::Result<FileData> {
    if meta.len() > 16 * 1024
        && let Ok(file) = fs::File::open(path)
        && let Ok(mmap) = unsafe { memmap2::Mmap::map(&file) }
    {
        #[cfg(unix)]
        let _ = mmap.advise(memmap2::Advice::Sequential);

        Ok(FileData::Mmap(mmap))
    } else {
        Ok(FileData::Vec(fs::read(path)?))
    }
}
