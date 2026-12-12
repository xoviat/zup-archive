//! Owned file access utilities used by the packer's compression path.

use std::path::Path;
use std::sync::Arc;
use std::{fs, io};

/// Represents file data that a packing worker operates on.
pub(crate) enum FileData {
    /// Data already owned by an in-memory archive entry (cheap to share).
    Bytes(Arc<Vec<u8>>),
    /// Owned heap copy of file data.
    Vec(Vec<u8>),
}

impl AsRef<[u8]> for FileData {
    fn as_ref(&self) -> &[u8] {
        match self {
            FileData::Bytes(bytes) => bytes.as_slice(),
            FileData::Vec(v) => v.as_slice(),
        }
    }
}

/// Reads a source file into owned memory.
///
/// Owned reads avoid the undefined-behavior risks of retaining a file-backed
/// mapping while another process modifies or truncates the source file.
pub(crate) fn read_file(path: &Path) -> io::Result<FileData> {
    fs::read(path).map(FileData::Vec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_files_are_read_into_owned_memory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = tmp.path().join("source.bin");
        fs::write(&path, vec![b'x'; 20_000]).unwrap();

        let data = read_file(&path).unwrap();
        assert!(matches!(data, FileData::Vec(_)));
        assert_eq!(data.as_ref(), vec![b'x'; 20_000]);
    }
}
