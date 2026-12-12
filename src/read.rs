//! Reading `.zup` archives.
//!
//! [`ZupArchive`] is the entry point, modelled after `zip::ZipArchive`:
//!
//! ```no_run
//! let archive = zup::ZupArchive::open("docs.zup")?;
//! for name in archive.file_names() {
//!     println!("{name}");
//! }
//! let data = archive.read("flavors/Cargo.toml")?;
//! # Ok::<(), zup::ZupError>(())
//! ```
//!
//! Internally this is a port of `embassy-rs/docserver`'s
//! `src/common/zup/read.rs`, widened to work over any `Read + Seek` source
//! and shaped like the `zip` crate's API.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use zstd::Decoder;
use zstd::dict::DecoderDictionary;

use crate::error::{Result, ZupError};
use crate::layout::{self, FLAG_COMPRESSED, FLAG_DIR, MAX_NODE_LEN, Superblock};

/// Resource limits applied while indexing and decoding an archive.
///
/// The defaults are also the writer's output limits. Use
/// [`ZupArchive::new_with_limits`] or [`ZupArchive::open_with_limits`] to
/// accommodate archives with different requirements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadLimits {
    /// Maximum stored or decompressed payload size of one node, in bytes.
    /// This also limits the embedded dictionary.
    pub max_node_len: u64,
    /// Maximum number of file and directory entries, excluding the root.
    pub max_entries: usize,
    /// Maximum directory nesting depth below the root.
    pub max_depth: usize,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            max_node_len: MAX_NODE_LEN,
            max_entries: 1_000_000,
            max_depth: 1024,
        }
    }
}

/// A `.zup` archive.
///
/// The archive is indexed eagerly on open (equivalent to reading zip's
/// central directory): every directory node is parsed once to build the list
/// of entries.
///
/// All lookup methods take `&self`; the underlying reader is kept behind a
/// `RefCell`, so a single `ZupArchive` is meant to be used from one thread at
/// a time (open a second archive for concurrent readers).
pub struct ZupArchive<R: Read + Seek> {
    reader: RefCell<R>,
    dict: Option<DecoderDictionary<'static>>,
    root: layout::Node,
    file_len: u64,
    limits: ReadLimits,
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
}

#[derive(Clone, Debug)]
struct Entry {
    name: String,
    node: layout::Node,
    is_dir: bool,
}

impl ZupArchive<fs::File> {
    /// Opens a `.zup` archive from the file system with default
    /// [`ReadLimits`].
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        Self::new(fs::File::open(path)?)
    }

    /// Opens a `.zup` archive from the file system with explicit resource
    /// limits.
    pub fn open_with_limits<P: AsRef<Path>>(path: P, limits: ReadLimits) -> Result<Self> {
        Self::new_with_limits(fs::File::open(path)?, limits)
    }
}

impl<R: Read + Seek> ZupArchive<R> {
    /// Reads an archive from `reader` with default [`ReadLimits`].
    pub fn new(reader: R) -> Result<Self> {
        Self::new_with_limits(reader, ReadLimits::default())
    }

    /// Reads an archive from `reader` with explicit resource limits.
    ///
    /// The superblock is read from the end of the stream, the shared
    /// decompression dictionary (if any) is loaded, and the entry index is
    /// built by walking the directory tree.
    pub fn new_with_limits(mut reader: R, limits: ReadLimits) -> Result<Self> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        if file_len < Superblock::LEN as u64 {
            return Err(ZupError::invalid("file too small to contain a superblock"));
        }

        reader.seek(SeekFrom::Start(file_len - Superblock::LEN as u64))?;
        let mut buf = [0u8; Superblock::LEN];
        reader.read_exact(&mut buf)?;

        let superblock = Superblock::from_bytes(buf);
        if superblock.magic != layout::MAGIC {
            return Err(ZupError::invalid("bad magic (not a zup file)"));
        }
        if superblock.version > layout::VERSION {
            return Err(ZupError::Unsupported(
                "archive was written by a newer zup version",
            ));
        }

        let mut archive = Self {
            reader: RefCell::new(reader),
            dict: None,
            root: superblock.root,
            file_len,
            limits,
            entries: Vec::new(),
            index: HashMap::new(),
        };

        if let Some(dict_range) = superblock.dict {
            let dict_data = archive.read_range(dict_range)?;
            archive.dict = Some(DecoderDictionary::copy(&dict_data));
        }

        if archive.root.flags & FLAG_DIR == 0 {
            return Err(ZupError::invalid("root node is not a directory"));
        }

        let mut entries = Vec::new();
        let mut index = HashMap::new();
        archive.walk(archive.root, "", 0, &mut entries, &mut index)?;
        archive.entries = entries;
        archive.index = index;

        Ok(archive)
    }

    /// Consumes the archive, returning the underlying reader.
    pub fn into_inner(self) -> R {
        self.reader.into_inner()
    }

    /// Number of entries (files *and* directories; the top-level directory
    /// itself is not an entry).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if the archive holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over all entry names in archive order.
    ///
    /// Directory names end with `/`, matching `zip`'s convention.
    pub fn file_names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }

    /// Iterates over all entries, zip-style.
    pub fn entries(&self) -> impl Iterator<Item = ZupFile<'_, R>> {
        (0..self.entries.len()).map(|i| self.by_index(i).expect("index in range"))
    }

    /// Returns the index of the entry called `name`, if present.
    ///
    /// Directories may be looked up with or without their trailing `/`.
    pub fn index_of_name(&self, name: &str) -> Option<usize> {
        self.index
            .get(name)
            .or_else(|| self.index.get(&format!("{name}/")))
            .copied()
    }

    /// Returns the entry called `name`.
    pub fn by_name(&self, name: &str) -> Result<ZupFile<'_, R>> {
        let idx = self
            .index_of_name(name)
            .ok_or_else(|| ZupError::NotFound(name.to_string()))?;
        Ok(self.by_index(idx).expect("index in range"))
    }

    /// Returns the entry at `index` (see [`ZupArchive::len`]).
    pub fn by_index(&self, index: usize) -> Result<ZupFile<'_, R>> {
        self.entries
            .get(index)
            .ok_or_else(|| ZupError::invalid("entry index out of range"))?;
        Ok(ZupFile {
            archive: self,
            index,
            data: RefCell::new(None),
            pos: Cell::new(0),
        })
    }

    /// Reads the full contents of the file entry called `name`.
    pub fn read(&self, name: &str) -> Result<Vec<u8>> {
        let file = self.by_name(name)?;
        if file.is_dir() {
            return Err(ZupError::IsADirectory(name.to_string()));
        }
        file.read()
    }

    /// Extracts every entry into `directory`.
    ///
    /// The directory and any missing parents are created, but `directory`
    /// itself must not already exist. This prevents extraction through
    /// pre-existing symlinks. Entry names are all validated before any output
    /// is created so that absolute paths and `..` components cannot escape
    /// `directory`.
    pub fn extract<P: AsRef<Path>>(&self, directory: P) -> Result<()> {
        let directory = directory.as_ref();
        for entry in &self.entries {
            validate_entry_path(entry)?;
        }

        if let Some(parent) = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        // Unlike create_dir_all, create_dir fails if the destination already
        // exists, including when it is a symlink.
        fs::create_dir(directory)?;

        for (idx, entry) in self.entries.iter().enumerate() {
            let rel_path = validate_entry_path(entry)?;
            let dest = directory.join(rel_path);
            if entry.is_dir {
                fs::create_dir_all(&dest)?;
            } else {
                if let Some(parent) = rel_path.parent() {
                    fs::create_dir_all(directory.join(parent))?;
                }
                fs::write(&dest, self.load_entry_by_idx(idx)?)?;
            }
        }
        Ok(())
    }

    /// Reads the full contents of the entry at `index`.
    fn load_entry_by_idx(&self, index: usize) -> Result<Vec<u8>> {
        let entry = &self.entries[index];
        if entry.is_dir {
            return Err(ZupError::IsADirectory(entry.name.clone()));
        }
        self.decode(entry.node)
    }

    fn walk(
        &self,
        node: layout::Node,
        prefix: &str,
        depth: usize,
        entries: &mut Vec<Entry>,
        index: &mut HashMap<String, usize>,
    ) -> Result<()> {
        if depth > self.limits.max_depth {
            return Err(ZupError::invalid(
                "directory nesting too deep (possible cycle)",
            ));
        }

        let payload = self.decode(node)?;
        let data = ByteReader::new(&payload);

        while !data.eof() {
            let name_bytes = data.read_slice_len8()?;
            let name = std::str::from_utf8(name_bytes)
                .map_err(|_| ZupError::invalid("invalid UTF-8 in entry name"))?;
            if name.is_empty() {
                return Err(ZupError::invalid("entry with empty name"));
            }
            let child = layout::Node::from_bytes(data.read()?);
            let is_dir = child.flags & FLAG_DIR != 0;

            let mut full = String::with_capacity(prefix.len() + name.len() + 1);
            full.push_str(prefix);
            full.push_str(name);
            if is_dir {
                full.push('/');
            }
            if entries.len() >= self.limits.max_entries {
                return Err(ZupError::invalid("archive exceeds the entry limit"));
            }

            index.insert(full.clone(), entries.len());
            entries.push(Entry {
                name: full.clone(),
                node: child,
                is_dir,
            });

            if is_dir {
                self.walk(child, &full, depth + 1, entries, index)?;
            }
        }

        Ok(())
    }

    fn decode(&self, node: layout::Node) -> Result<Vec<u8>> {
        let data = self.read_range(node.range)?;
        if node.flags & FLAG_COMPRESSED == 0 {
            return Ok(data);
        }

        let mut out = Vec::new();
        // Read one byte beyond the limit so oversized output is detected
        // without allowing an unbounded decompression allocation.
        let decode_limit = self.limits.max_node_len.saturating_add(1);
        match &self.dict {
            Some(dict) => {
                Decoder::with_prepared_dictionary(&data[..], dict)?
                    .take(decode_limit)
                    .read_to_end(&mut out)?;
            }
            // The archive carries no dictionary, so its frames were written
            // without one (the writer falls back to plain zstd when dictionary
            // training produces nothing) and decompress standalone.
            None => {
                Decoder::new(&data[..])?
                    .take(decode_limit)
                    .read_to_end(&mut out)?;
            }
        }
        if out.len() as u64 > self.limits.max_node_len {
            return Err(ZupError::invalid("decompressed node too large"));
        }
        Ok(out)
    }

    fn read_range(&self, r: layout::Range) -> Result<Vec<u8>> {
        if r.len > self.limits.max_node_len {
            return Err(ZupError::invalid("node range too large"));
        }
        if r.offset.saturating_add(r.len) > self.file_len {
            return Err(ZupError::invalid("node range out of bounds"));
        }

        let len = usize::try_from(r.len)
            .map_err(|_| ZupError::invalid("node range too large for this platform"))?;
        let mut buffer = vec![0u8; len];
        let mut reader = self.reader.borrow_mut();
        reader.seek(SeekFrom::Start(r.offset))?;
        reader.read_exact(&mut buffer)?;
        Ok(buffer)
    }
}

fn validate_entry_path(entry: &Entry) -> Result<&Path> {
    let rel = entry.name.strip_suffix('/').unwrap_or(&entry.name);
    let rel_path = Path::new(rel);
    if rel.is_empty() {
        return Err(ZupError::invalid("entry with empty name"));
    }
    for component in rel_path.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err(ZupError::invalid(
                "entry name contains an unsafe path component",
            ));
        }
    }
    Ok(rel_path)
}

/// A single entry (file or directory) inside a [`ZupArchive`].
///
/// Implements [`Read`]: the entry's contents are decompressed on first use
/// and cached for the lifetime of the handle.
pub struct ZupFile<'a, R: Read + Seek> {
    archive: &'a ZupArchive<R>,
    index: usize,
    data: RefCell<Option<Vec<u8>>>,
    pos: Cell<u64>,
}

impl<'a, R: Read + Seek> ZupFile<'a, R> {
    /// Full entry name; directory names end with `/`.
    pub fn name(&self) -> &'a str {
        &self.archive.entries[self.index].name
    }

    /// Byte range of the entry payload inside the archive (compressed size
    /// for compressed entries, exact size otherwise).
    pub fn compressed_size(&self) -> u64 {
        self.archive.entries[self.index].node.range.len
    }

    /// Uncompressed size of the entry.
    ///
    /// The `.zup` format does not store uncompressed sizes, so this is
    /// `None` for compressed entries until they have been read once.
    pub fn size(&self) -> Option<u64> {
        let entry = &self.archive.entries[self.index];
        if entry.node.flags & FLAG_COMPRESSED == 0 {
            Some(entry.node.range.len)
        } else {
            self.data.borrow().as_ref().map(|d| d.len() as u64)
        }
    }

    /// Returns `true` if this entry is a directory.
    pub fn is_dir(&self) -> bool {
        self.archive.entries[self.index].is_dir
    }

    /// Returns `true` if this entry is a file.
    pub fn is_file(&self) -> bool {
        !self.is_dir()
    }

    /// Reads the entry's full contents (decompressing if needed).
    ///
    /// Reading a directory entry returns [`ZupError::IsADirectory`].
    pub fn read(&self) -> Result<Vec<u8>> {
        if self.is_dir() {
            return Err(ZupError::IsADirectory(self.name().to_string()));
        }
        self.with_data(|data| data.to_vec())
    }

    fn with_data<T>(&self, f: impl FnOnce(&[u8]) -> T) -> Result<T> {
        let mut cell = self.data.borrow_mut();
        if cell.is_none() {
            *cell = Some(self.archive.load_entry_by_idx(self.index)?);
        }
        Ok(f(cell.as_deref().unwrap()))
    }
}

impl<R: Read + Seek> Read for ZupFile<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.is_dir() {
            return Err(ZupError::IsADirectory(self.name().to_string()).into());
        }
        let mut cell = self.data.borrow_mut();
        if cell.is_none() {
            *cell = Some(self.archive.load_entry_by_idx(self.index)?);
        }
        let data = cell.as_deref().unwrap();
        let pos = self.pos.get() as usize;
        let n = data.get(pos..).unwrap_or_default().read(buf)?;
        self.pos.set((pos + n) as u64);
        Ok(n)
    }
}

// ---------------------------------------------------------------------------
// Little-endian payload reader for directory listings.
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
struct ReadError;

impl From<ReadError> for ZupError {
    fn from(_: ReadError) -> Self {
        ZupError::invalid("truncated directory listing")
    }
}

struct ByteReader<'a> {
    data: Cell<&'a [u8]>,
}

impl<'a> ByteReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data: Cell::new(data),
        }
    }

    fn eof(&self) -> bool {
        self.data.get().is_empty()
    }

    fn read<const N: usize>(&self) -> std::result::Result<[u8; N], ReadError> {
        let n = self.data.get().get(0..N).ok_or(ReadError)?;
        self.data.set(&self.data.get()[N..]);
        Ok(n.try_into().unwrap())
    }

    fn read_u8(&self) -> std::result::Result<u8, ReadError> {
        Ok(u8::from_le_bytes(self.read()?))
    }

    fn read_slice(&self, len: usize) -> std::result::Result<&[u8], ReadError> {
        let res = self.data.get().get(0..len).ok_or(ReadError)?;
        self.data.set(&self.data.get()[len..]);
        Ok(res)
    }

    fn read_slice_len8(&self) -> std::result::Result<&[u8], ReadError> {
        let len = self.read_u8()? as usize;
        self.read_slice(len)
    }
}
