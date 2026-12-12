//! Error type for the crate.

use std::fmt;
use std::io;

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, ZupError>;

/// Errors produced while reading or writing `.zup` archives.
#[derive(Debug)]
pub enum ZupError {
    /// Underlying I/O error.
    Io(io::Error),
    /// The data is not a valid `.zup` archive.
    InvalidFormat(&'static str),
    /// The archive uses a feature this crate does not support.
    Unsupported(&'static str),
    /// No entry exists with the requested name.
    NotFound(String),
    /// The requested path component is a file, not a directory.
    NotADirectory(String),
    /// The requested entry is a directory, not a file.
    IsADirectory(String),
    /// A writer was asked to add an entry that already exists.
    DuplicateEntry(String),
    /// A worker thread panicked while packing.
    WorkerPanicked,
}

impl ZupError {
    pub(crate) fn invalid(msg: &'static str) -> Self {
        Self::InvalidFormat(msg)
    }
}

impl fmt::Display for ZupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::InvalidFormat(msg) => write!(f, "invalid zup archive: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported zup archive: {msg}"),
            Self::NotFound(path) => write!(f, "not found: {path}"),
            Self::NotADirectory(path) => write!(f, "is a file, not a directory: {path}"),
            Self::IsADirectory(path) => write!(f, "is a directory, not a file: {path}"),
            Self::DuplicateEntry(path) => write!(f, "duplicate entry: {path}"),
            Self::WorkerPanicked => write!(f, "packing worker thread panicked"),
        }
    }
}

impl std::error::Error for ZupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for ZupError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<ZupError> for io::Error {
    fn from(e: ZupError) -> Self {
        match e {
            ZupError::Io(e) => e,
            ZupError::NotFound(_) => io::Error::new(io::ErrorKind::NotFound, e.to_string()),
            ZupError::NotADirectory(_) => {
                io::Error::new(io::ErrorKind::NotADirectory, e.to_string())
            }
            ZupError::IsADirectory(_) => io::Error::new(io::ErrorKind::IsADirectory, e.to_string()),
            other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
        }
    }
}
