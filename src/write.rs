//! Writing `.zup` archives.
//!
//! Two front-ends share one packing pipeline:
//!
//! * [`pack_dir`] / [`pack_dir_to`] — pack a directory tree, exactly like
//!   docserver's `zup` command. This is the *fast compression path*: files are
//!   memory-mapped, a shared zstd dictionary is trained on a random sample of
//!   the contents, every file is hashed (BLAKE3), compressed and deduplicated
//!   on a pool of worker threads, and results are handed to a single writer
//!   thread through a blocking slot map that applies backpressure.
//! * [`ZupWriter`] — a zip-style builder for archives assembled from
//!   in-memory entries; `finish()` runs the same pipeline.
//!
//! Ported from `embassy-rs/docserver`'s `src/common/zup/write.rs`.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rand::seq::SliceRandom;
use zstd::bulk::Compressor;
use zstd::dict::EncoderDictionary;

use crate::blocking_map::BlockingSlotMap;
use crate::error::{Result, ZupError};
use crate::file::{FileData, mmap_file};
use crate::layout::{self, FLAG_COMPRESSED, FLAG_DIR, MAGIC, MAX_NODE_LEN, VERSION};

type Hash = [u8; 32];

fn hash(data: &[u8]) -> Hash {
    *blake3::hash(data).as_bytes()
}

fn validate_node_len(len: usize) -> io::Result<()> {
    if len as u64 > MAX_NODE_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("node payload exceeds the {MAX_NODE_LEN}-byte format limit"),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Public configuration and statistics.
// ---------------------------------------------------------------------------

/// zstd compression settings for a pack operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compression {
    /// zstd level passed to the compressor (docserver default: 7).
    pub level: i32,
    /// Target size of the shared compression dictionary in bytes
    /// (docserver default: 163840).
    pub dict_size: usize,
    /// Maximum number of content bytes sampled for dictionary training
    /// (docserver default: 100000000).
    pub dict_train_size: usize,
}

impl Default for Compression {
    fn default() -> Self {
        Self {
            level: 7,
            dict_size: 163_840,
            dict_train_size: 100_000_000,
        }
    }
}

/// Options for a pack operation.
#[derive(Clone, Debug)]
pub struct PackOptions {
    /// `Some` compresses nodes with zstd (training a dictionary first);
    /// `None` stores every node raw, like docserver's `--no-compress`.
    pub compression: Option<Compression>,
    /// Number of worker threads that read, hash and compress files.
    pub threads: usize,
}

impl Default for PackOptions {
    fn default() -> Self {
        Self {
            compression: Some(Compression::default()),
            threads: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .max(1),
        }
    }
}

/// Counters collected while packing, mirroring docserver's pack statistics.
#[derive(Clone, Debug, Default)]
pub struct PackStats {
    /// Files written (after deduplication of paths, not content).
    pub total_files: u64,
    /// Directories written.
    pub total_dirs: u64,
    /// Nodes (files + directories) seen before content deduplication.
    pub nodes_before_dedup: u64,
    /// Unique nodes actually written.
    pub nodes_after_dedup: u64,
    /// Uncompressed bytes seen before content deduplication.
    pub uncompressed_bytes_before_dedup: u64,
    /// Uncompressed bytes of unique nodes.
    pub uncompressed_bytes_after_dedup: u64,
    /// Payload bytes written before content deduplication.
    pub compressed_bytes_before_dedup: u64,
    /// Payload bytes actually written.
    pub compressed_bytes_after_dedup: u64,
    /// Size of the dictionary embedded in the archive (0 if none).
    pub dict_bytes: u64,
    /// Set when dictionary training failed and compression fell back to
    /// plain zstd.
    pub dict_training_error: Option<String>,
    /// Wall-clock time spent packing.
    pub elapsed: Duration,
}

fn pct(before: u64, after: u64) -> f64 {
    if before == 0 {
        0.0
    } else {
        100.0 * (before - after) as f64 / before as f64
    }
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

impl fmt::Display for PackStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Statistics:")?;
        writeln!(f, "  Files: {}", self.total_files)?;
        writeln!(f, "  Directories: {}", self.total_dirs)?;
        writeln!(f, "  Total entries: {}", self.total_files + self.total_dirs)?;
        writeln!(f, "  Nodes before dedup: {}", self.nodes_before_dedup)?;
        writeln!(
            f,
            "        after dedup:  {} ({:.1}% reduction)",
            self.nodes_after_dedup,
            pct(self.nodes_before_dedup, self.nodes_after_dedup)
        )?;
        writeln!(
            f,
            "  Uncompressed bytes before dedup: {} ({:.1} MB)",
            self.uncompressed_bytes_before_dedup,
            mb(self.uncompressed_bytes_before_dedup)
        )?;
        writeln!(
            f,
            "                     after dedup:  {} ({:.1} MB, {:.1}% reduction)",
            self.uncompressed_bytes_after_dedup,
            mb(self.uncompressed_bytes_after_dedup),
            pct(
                self.uncompressed_bytes_before_dedup,
                self.uncompressed_bytes_after_dedup
            )
        )?;
        if self.compression_enabled() {
            writeln!(
                f,
                "  Compressed bytes   before dedup: {} ({:.1} MB)",
                self.compressed_bytes_before_dedup,
                mb(self.compressed_bytes_before_dedup)
            )?;
            writeln!(
                f,
                "                     after dedup:  {} ({:.1} MB, {:.1}% reduction)",
                self.compressed_bytes_after_dedup,
                mb(self.compressed_bytes_after_dedup),
                pct(
                    self.compressed_bytes_before_dedup,
                    self.compressed_bytes_after_dedup
                )
            )?;
            if self.uncompressed_bytes_after_dedup > 0 {
                writeln!(
                    f,
                    "  Overall compression ratio: {:.1}%",
                    100.0 * self.compressed_bytes_after_dedup as f64
                        / self.uncompressed_bytes_before_dedup as f64
                )?;
            }
        }
        if let Some(dict) = &self.dict_training_error {
            writeln!(f, "  Dictionary training failed: {dict}")?;
        }
        writeln!(f, "  Time elapsed: {:?}", self.elapsed)?;
        Ok(())
    }
}

impl PackStats {
    fn compression_enabled(&self) -> bool {
        self.compressed_bytes_before_dedup > 0 || self.dict_bytes > 0
    }
}

// ---------------------------------------------------------------------------
// In-memory filesystem tree.
// ---------------------------------------------------------------------------

pub(crate) enum Tree {
    Dir {
        children: Vec<(String, Tree)>,
    },
    File {
        /// Position of this file in the writer's depth-first traversal;
        /// assigned by [`assign_ids`] and used as the worker hand-off key.
        id: usize,
        src: FileSrc,
    },
}

#[derive(Clone)]
pub(crate) enum FileSrc {
    /// A file on disk, read lazily (memory-mapped when large enough).
    Fs { path: PathBuf, meta: fs::Metadata },
    /// An in-memory entry added through [`ZupWriter`].
    Mem(Arc<Vec<u8>>),
}

/// Walk the filesystem once, capturing the full tree and all file metadata.
/// Directory children are sorted immediately so the traversal order is stable.
fn build_tree(path: PathBuf) -> Result<Tree> {
    let metadata = fs::metadata(&path)?;
    if metadata.is_dir() {
        let mut children = Vec::new();
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let name = entry.file_name().into_string().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("entry name is not valid UTF-8: {}", entry.path().display()),
                )
            })?;
            let child_path = entry.path();

            if file_type.is_dir() {
                children.push((name, build_tree(child_path)?));
            } else if file_type.is_file() {
                let metadata = entry.metadata()?;
                children.push((
                    name,
                    Tree::File {
                        id: 0,
                        src: FileSrc::Fs {
                            path: child_path,
                            meta: metadata,
                        },
                    },
                ));
            }
            // Symlinks and other types are skipped, matching docserver.
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(Tree::Dir { children })
    } else if metadata.is_file() {
        Ok(Tree::File {
            id: 0,
            src: FileSrc::Fs {
                path,
                meta: metadata,
            },
        })
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "input is not a regular file or directory",
        )
        .into())
    }
}

fn sort_tree(tree: &mut Tree) {
    if let Tree::Dir { children } = tree {
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, child) in children.iter_mut() {
            sort_tree(child);
        }
    }
}

/// Numbers files in depth-first order. The writer visits files in exactly
/// this order, which is what makes the blocking hand-off deadlock-free.
fn assign_ids(tree: &mut Tree, next: &mut usize) {
    match tree {
        Tree::Dir { children } => {
            for (_, child) in children.iter_mut() {
                assign_ids(child, next);
            }
        }
        Tree::File { id, .. } => {
            *id = *next;
            *next += 1;
        }
    }
}

fn collect_files(tree: &Tree, out: &mut Vec<FileSrc>) {
    match tree {
        Tree::Dir { children } => {
            for (_, child) in children {
                collect_files(child, out);
            }
        }
        Tree::File { src, .. } => out.push(src.clone()),
    }
}

// ---------------------------------------------------------------------------
// Shared read cache populated during dictionary training.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FileCache {
    hash_cache: HashMap<usize, Hash>,
    file_cache: HashMap<Hash, FileData>,
}

impl FileCache {
    fn get(&self, id: usize) -> Option<(&[u8], Hash)> {
        let hash = self.hash_cache.get(&id)?;
        let buf = self.file_cache.get(hash)?;
        Some((buf.as_ref(), *hash))
    }
}

// ---------------------------------------------------------------------------
// Shared zstd compressor (one clone per worker thread).
// ---------------------------------------------------------------------------

enum CompressorInner {
    /// No usable dictionary: plain zstd frames, decodable standalone.
    Plain {
        level: i32,
        comp: Compressor<'static>,
    },
    Dict {
        // Field order matters: fields are dropped in declaration order, so
        // the compressor (which *borrows* the prepared dictionary) is dropped
        // before the `Arc` that owns it.
        comp: Compressor<'static>,
        enc: Arc<EncoderDictionary<'static>>,
        dict: Arc<Vec<u8>>,
        level: i32,
    },
}

pub(crate) struct WriterCompress(CompressorInner);

impl WriterCompress {
    fn plain(level: i32) -> Self {
        let comp = Compressor::new(level).expect("zstd compressor creation");
        Self(CompressorInner::Plain { level, comp })
    }

    fn from_dict(level: i32, dict: Vec<u8>) -> io::Result<Self> {
        // An empty dictionary cannot be trained (tiny inputs): fall back to
        // plain zstd instead of framing with an empty dictionary.
        if dict.is_empty() {
            return Ok(Self::plain(level));
        }

        let dict = Arc::new(dict);
        let enc = Arc::new(EncoderDictionary::copy(dict.as_slice(), level));

        // SAFETY: `enc` points into the Arc's heap allocation, which is owned
        // by this struct (and its clones), so the reference is valid for the
        // struct's lifetime. `Compressor` only borrows the dictionary handle;
        // the Arc keeps it alive exactly as long as the compressor.
        let enc_ref: &'static EncoderDictionary<'static> = unsafe { &*Arc::as_ptr(&enc) };
        let comp = Compressor::with_prepared_dictionary(enc_ref)?;

        Ok(Self(CompressorInner::Dict {
            comp,
            enc,
            dict,
            level,
        }))
    }

    fn compress(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        match &mut self.0 {
            CompressorInner::Plain { comp, .. } => comp.compress(data),
            CompressorInner::Dict { comp, .. } => comp.compress(data),
        }
    }

    /// Raw dictionary bytes to embed in the archive, if any.
    fn dict_bytes(&self) -> Option<&[u8]> {
        match &self.0 {
            CompressorInner::Plain { .. } => None,
            CompressorInner::Dict { dict, .. } => Some(dict.as_slice()),
        }
    }
}

impl Clone for WriterCompress {
    fn clone(&self) -> Self {
        match &self.0 {
            CompressorInner::Plain { level, .. } => Self::plain(*level),
            CompressorInner::Dict {
                enc, dict, level, ..
            } => {
                let enc = Arc::clone(enc);

                // SAFETY: see `from_dict` — the cloned Arc keeps the
                // dictionary allocation alive for as long as this clone.
                let enc_ref: &'static EncoderDictionary<'static> = unsafe { &*Arc::as_ptr(&enc) };
                let comp = Compressor::with_prepared_dictionary(enc_ref)
                    .expect("dictionary already validated");

                Self(CompressorInner::Dict {
                    comp,
                    enc,
                    dict: Arc::clone(dict),
                    level: *level,
                })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Dictionary training (runs on the calling thread before workers start).
// ---------------------------------------------------------------------------

/// Samples file contents (shuffled, deduplicated, capped at
/// `dict_train_size`) and trains a shared zstd dictionary. Populates `cache`
/// so workers can reuse the sampled data instead of re-mapping it.
fn train_dict(
    files: &[FileSrc],
    cfg: &Compression,
    cache: &mut FileCache,
) -> Result<(Vec<u8>, Option<String>)> {
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.shuffle(&mut rand::rng());

    // Start grabbing files, stop when we reach dict_train_size.
    let mut training_data = Vec::with_capacity(cfg.dict_train_size.min(1 << 20));
    let mut training_sizes = Vec::new();
    let mut total_len = 0usize;
    let mut vma_count: u32 = 0;

    for id in order {
        if total_len >= cfg.dict_train_size {
            break;
        }

        let file_data = match &files[id] {
            FileSrc::Fs { path, meta } => {
                // SAFETY: the packer only ever reads a static tree.
                unsafe { mmap_file(path, meta)? }
            }
            FileSrc::Mem(bytes) => FileData::Bytes(Arc::clone(bytes)),
        };
        let file_hash = hash(file_data.as_ref());

        cache.hash_cache.insert(id, file_hash);
        let Entry::Vacant(e) = cache.file_cache.entry(file_hash) else {
            // Duplicate content: already represented by an earlier sample.
            continue;
        };

        total_len += file_data.as_ref().len();
        training_sizes.push(file_data.as_ref().len());
        training_data.extend_from_slice(file_data.as_ref());

        if file_data.is_mapped() {
            vma_count += 1;
        }

        // Keep the number of live mappings bounded on very large trees.
        if file_data.is_mapped() && vma_count > 25_000 {
            e.insert(file_data.into_vec());
        } else {
            e.insert(file_data);
        }
    }

    let (dict, warning) = if training_data.len() < 100 {
        // Not enough data to train a dictionary.
        (Vec::new(), None)
    } else {
        match zstd::dict::from_continuous(&training_data, &training_sizes, cfg.dict_size) {
            Ok(dict) => (dict, None),
            Err(e) => (
                Vec::new(),
                Some(format!("{e}. Falling back to plain zstd.")),
            ),
        }
    };

    drop(training_data);
    drop(training_sizes);

    Ok((dict, warning))
}

// ---------------------------------------------------------------------------
// Worker / writer hand-off.
// ---------------------------------------------------------------------------

enum FileResult {
    Node {
        node: layout::Node,
        file_len: usize,
    },
    Data {
        hash: Hash,
        data: Vec<u8>,
        file_len: usize,
        is_compressed: bool,
    },
    Error(io::Error),
}

enum NodeType {
    File {
        hash: Hash,
        file_len: usize,
        is_compressed: bool,
    },
    Dir,
}

struct Writer<W: Write> {
    f: BufWriter<W>,
    hash_dedup: Arc<Mutex<HashMap<Hash, layout::Node>>>,
    offset: u64,
    comp: Option<WriterCompress>,
    stats: PackStats,
    /// Number of file ids already taken from the blocking map; ids are
    /// consumed in ascending order, which lets [`Writer::drain`] release
    /// workers if the writer fails early.
    removed: usize,
    total_files: usize,
}

impl<W: Write> Writer<W> {
    /// Recursively write the tree. No OS calls for files: all file data
    /// arrives from the workers through `blocking_map`.
    fn write_tree(
        &mut self,
        node: &Tree,
        blocking_map: &BlockingSlotMap<usize, FileResult>,
    ) -> Result<layout::Node> {
        match node {
            Tree::Dir { children } => {
                self.stats.total_dirs += 1;

                let mut buf = Vec::with_capacity(children.len() * 48);
                for (name, child) in children {
                    let node = self.write_tree(child, blocking_map)?;
                    let name_len = u8::try_from(name.len())
                        .map_err(|_| ZupError::invalid("entry name longer than 255 bytes"))?;

                    buf.push(name_len);
                    buf.extend_from_slice(name.as_bytes());
                    buf.extend_from_slice(&node.to_bytes());
                }

                let mut res = self.write_node(&buf, NodeType::Dir)?;
                res.flags |= FLAG_DIR;
                Ok(res)
            }
            Tree::File { id, .. } => {
                self.stats.total_files += 1;

                let result = blocking_map.remove(id);
                self.removed += 1;

                match result {
                    FileResult::Node { node, file_len } => {
                        self.stats.nodes_before_dedup += 1;
                        self.stats.uncompressed_bytes_before_dedup += file_len as u64;
                        self.stats.compressed_bytes_before_dedup += node.range.len;

                        Ok(node)
                    }
                    FileResult::Data {
                        hash,
                        data,
                        file_len,
                        is_compressed,
                    } => self.write_node(
                        &data,
                        NodeType::File {
                            hash,
                            file_len,
                            is_compressed,
                        },
                    ),
                    FileResult::Error(e) => Err(ZupError::Io(e)),
                }
            }
        }
    }

    fn write_node(&mut self, buf: &[u8], node_type: NodeType) -> Result<layout::Node> {
        validate_node_len(buf.len())?;
        let (hash, uncompressed_bytes, is_compressed) = match node_type {
            NodeType::Dir => (hash(buf), buf.len(), false),
            NodeType::File {
                hash,
                file_len,
                is_compressed,
            } => (hash, file_len, is_compressed),
        };
        validate_node_len(uncompressed_bytes)?;

        // Track stats before dedup
        self.stats.nodes_before_dedup += 1;
        self.stats.uncompressed_bytes_before_dedup += uncompressed_bytes as u64;

        let node = self.hash_dedup.lock().unwrap().get(&hash).copied();
        if let Some(node) = node {
            self.stats.compressed_bytes_before_dedup += node.range.len;
            return Ok(node);
        }

        // This is a new unique node
        self.stats.nodes_after_dedup += 1;
        self.stats.uncompressed_bytes_after_dedup += uncompressed_bytes as u64;

        let mut flags = 0;
        if is_compressed {
            flags |= FLAG_COMPRESSED;
        }

        self.stats.compressed_bytes_before_dedup += buf.len() as u64;
        self.stats.compressed_bytes_after_dedup += buf.len() as u64;

        let range = self.write_data(buf)?;
        let node = layout::Node { range, flags };
        self.hash_dedup.lock().unwrap().insert(hash, node);
        Ok(node)
    }

    fn write_data(&mut self, buf: &[u8]) -> io::Result<layout::Range> {
        validate_node_len(buf.len())?;
        self.f.write_all(buf)?;
        let res = layout::Range {
            offset: self.offset,
            len: buf.len() as _,
        };
        self.offset += res.len;
        Ok(res)
    }

    /// Removes every remaining file result so blocked workers can finish.
    /// Only used on the error path, after `write_tree` has stopped early.
    fn drain(&mut self, blocking_map: &BlockingSlotMap<usize, FileResult>) {
        while self.removed < self.total_files {
            let _ = blocking_map.remove(&self.removed);
            self.removed += 1;
        }
    }

    fn finish(mut self, root: layout::Node) -> Result<(W, PackStats)> {
        let dict_range = match self.comp.take() {
            Some(comp) => match comp.dict_bytes() {
                Some(dict) if !dict.is_empty() => Some(self.write_data(dict)?),
                _ => None,
            },
            None => None,
        };
        self.stats.dict_bytes = dict_range.map(|r| r.len).unwrap_or(0);

        let superblock = layout::Superblock {
            version: VERSION,
            magic: MAGIC,
            dict: dict_range,
            root,
        };

        self.f.write_all(&superblock.to_bytes())?;
        self.f.flush()?;
        let out = self
            .f
            .into_inner()
            .map_err(|e| ZupError::Io(e.into_error()))?;
        Ok((out, self.stats))
    }
}

// ---------------------------------------------------------------------------
// The packing pipeline.
// ---------------------------------------------------------------------------

fn join_workers(handles: Vec<JoinHandle<()>>) -> Result<()> {
    for handle in handles {
        handle.join().map_err(|_| ZupError::WorkerPanicked)?;
    }
    Ok(())
}

fn pack_tree<W: Write>(mut tree: Tree, out: W, options: &PackOptions) -> Result<(W, PackStats)> {
    let start = Instant::now();

    sort_tree(&mut tree);
    let mut next_id = 0;
    assign_ids(&mut tree, &mut next_id);
    let total_files = next_id;

    let work_items: Arc<Vec<FileSrc>> = {
        let mut files = Vec::new();
        collect_files(&tree, &mut files);
        Arc::new(files)
    };

    // Train the shared dictionary first; the cache it populates is reused by
    // the workers below.
    let mut cache = FileCache::default();
    let (dict, dict_warning) = match &options.compression {
        Some(cfg) => train_dict(&work_items, cfg, &mut cache)?,
        None => (Vec::new(), None),
    };
    let comp = options
        .compression
        .as_ref()
        .map(|cfg| WriterCompress::from_dict(cfg.level, dict))
        .transpose()?;

    let n_slots = options.threads.max(1);
    let node_index = Arc::new(AtomicUsize::new(0));
    let hash_dedup: Arc<Mutex<HashMap<Hash, layout::Node>>> =
        Arc::new(Mutex::new(HashMap::with_capacity(4096)));
    let cache = Arc::new(cache);
    let blocking_map = Arc::new(BlockingSlotMap::<usize, FileResult>::new(n_slots));

    // Spawn worker threads: they read, hash and compress, then hand the
    // result to the writer through `blocking_map`.
    let mut handles = Vec::with_capacity(n_slots);
    for slot in 0..n_slots {
        let work_items = Arc::clone(&work_items);
        let node_index = Arc::clone(&node_index);
        let hash_dedup = Arc::clone(&hash_dedup);
        let cache = Arc::clone(&cache);
        let blocking_map = Arc::clone(&blocking_map);
        let mut comp = comp.clone();

        let handle = std::thread::spawn(move || {
            let mut process = |file_data: &[u8], file_hash: Hash, id: usize| {
                let file_len = file_data.len();
                if let Err(e) = validate_node_len(file_len) {
                    blocking_map.insert(slot, id, FileResult::Error(e));
                    return;
                }

                // Check the global dedup table; needs a separate statement to
                // avoid holding the lock across `insert`.
                let node = hash_dedup.lock().unwrap().get(&file_hash).copied();
                if let Some(node) = node {
                    blocking_map.insert(slot, id, FileResult::Node { node, file_len });
                    return;
                }

                let (data, is_compressed) = if file_len > 64
                    && let Some(ref mut c) = comp
                    && let Ok(cdata) = c.compress(file_data)
                    && cdata.len() < file_len
                {
                    (cdata, true)
                } else {
                    (file_data.to_vec(), false)
                };

                blocking_map.insert(
                    slot,
                    id,
                    FileResult::Data {
                        hash: file_hash,
                        data,
                        file_len,
                        is_compressed,
                    },
                );
            };

            loop {
                let id = node_index.fetch_add(1, Ordering::Relaxed);
                let Some(src) = work_items.get(id) else {
                    break;
                };

                match src {
                    FileSrc::Fs { path, meta } => match cache.get(id) {
                        Some((buf, file_hash)) => process(buf, file_hash, id),
                        None => {
                            // SAFETY: the packer only ever reads a static tree.
                            let loaded = unsafe { mmap_file(path, meta) };
                            match loaded {
                                Ok(file_data) => {
                                    let file_hash = hash(file_data.as_ref());
                                    process(file_data.as_ref(), file_hash, id);
                                }
                                Err(e) => blocking_map.insert(slot, id, FileResult::Error(e)),
                            }
                        }
                    },
                    FileSrc::Mem(bytes) => {
                        let file_hash = match cache.get(id) {
                            Some((_, h)) => h,
                            None => hash(bytes),
                        };
                        process(bytes, file_hash, id);
                    }
                }
            }
        });
        handles.push(handle);
    }

    // The writer thread consumes file results in the same depth-first order
    // the ids were assigned in.
    let mut w = Writer {
        f: BufWriter::with_capacity(256 * 1024, out),
        comp,
        offset: 0,
        hash_dedup,
        stats: PackStats::default(),
        removed: 0,
        total_files,
    };

    let root = match w.write_tree(&tree, blocking_map.as_ref()) {
        Ok(root) => root,
        Err(e) => {
            // Let the workers drain instead of leaving them blocked.
            w.drain(blocking_map.as_ref());
            join_workers(handles)?;
            return Err(e);
        }
    };
    join_workers(handles)?;

    let (out, mut stats) = w.finish(root)?;
    stats.dict_training_error = dict_warning;
    stats.elapsed = start.elapsed();
    Ok((out, stats))
}

// ---------------------------------------------------------------------------
// Public packing API.
// ---------------------------------------------------------------------------

/// Packs the directory `input` into the file `output`, using docserver's
/// fast compression path.
///
/// Symlinks and special files are skipped. The output file is created
/// (truncating) and synced to disk before returning. `output` must be outside
/// `input` so that the archive cannot include itself.
///
/// ```no_run
/// # fn main() -> Result<(), zup::ZupError> {
/// let stats = zup::pack_dir("./docs", "./docs.zup", &zup::PackOptions::default())?;
/// print!("{stats}");
/// # Ok(()) }
/// ```
pub fn pack_dir<P: AsRef<Path>, Q: AsRef<Path>>(
    input: P,
    output: Q,
    options: &PackOptions,
) -> Result<PackStats> {
    let input = input.as_ref();
    let output = output.as_ref();
    if !fs::metadata(input)?.is_dir() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "input must be a directory").into(),
        );
    }
    ensure_output_outside_input(input, output)?;

    // Scan before creating the output as well, so even an unusual output
    // alias cannot become an input file during the scan.
    let tree = build_tree(input.to_path_buf())?;
    let file = fs::File::create(output)?;
    let (file, stats) = pack_tree(tree, file, options)?;
    file.sync_all()?;
    Ok(stats)
}

fn ensure_output_outside_input(input: &Path, output: &Path) -> Result<()> {
    let input = fs::canonicalize(input)?;
    let output = match fs::canonicalize(output) {
        Ok(path) => path,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let file_name = output.file_name().ok_or(e)?;
            let parent = output
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            fs::canonicalize(parent)?.join(file_name)
        }
        Err(e) => return Err(e.into()),
    };

    if output.starts_with(&input) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "output archive must be outside the input directory",
        )
        .into());
    }
    Ok(())
}

/// Like [`pack_dir`], but writes the archive to any [`Write`] sink and
/// returns it together with the statistics.
pub fn pack_dir_to<W: Write>(
    input: &Path,
    out: W,
    options: &PackOptions,
) -> Result<(W, PackStats)> {
    if !fs::metadata(input)?.is_dir() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "input must be a directory").into(),
        );
    }
    pack_dir_to_writer(input, out, options)
}

fn pack_dir_to_writer<W: Write>(
    input: &Path,
    out: W,
    options: &PackOptions,
) -> Result<(W, PackStats)> {
    let tree = build_tree(input.to_path_buf())?;
    pack_tree(tree, out, options)
}

// ---------------------------------------------------------------------------
// Zip-style in-memory builder.
// ---------------------------------------------------------------------------

/// Builds a `.zup` archive from in-memory entries, zip-style:
///
/// ```no_run
/// # fn main() -> Result<(), zup::ZupError> {
/// let mut out = Vec::new();
/// let mut writer = zup::ZupWriter::new(&mut out);
/// writer.add_file("hello.txt", b"hello world")?;
/// writer.add_directory("empty")?;
/// writer.start_file("nested/data.bin")?;
/// use std::io::Write;
/// writer.write_all(&[0u8; 1024])?;
/// let (_sink, stats) = writer.finish()?;
/// # Ok(()) }
/// ```
///
/// Entries are buffered until [`ZupWriter::finish`], which runs the same
/// parallel compression pipeline as [`pack_dir`].
pub struct ZupWriter<W: Write> {
    options: PackOptions,
    out: Option<W>,
    /// Children of the archive's root directory.
    root: Vec<(String, Tree)>,
    /// File currently accepting writes, if any.
    current: Option<(String, Vec<u8>)>,
}

impl<W: Write> ZupWriter<W> {
    /// Creates a writer with default [`PackOptions`].
    pub fn new(out: W) -> Self {
        Self::with_options(out, PackOptions::default())
    }

    /// Creates a writer with explicit options.
    pub fn with_options(out: W, options: PackOptions) -> Self {
        Self {
            options,
            out: Some(out),
            root: Vec::new(),
            current: None,
        }
    }

    /// Starts a new file entry at `name` (a `/`-separated path such as
    /// `"a/b.txt"`; missing parent directories are created automatically).
    ///
    /// Any file that was still being written is finished first.
    pub fn start_file(&mut self, name: &str) -> Result<()> {
        let name = validate_entry_name(name, false)?;
        self.finish_current()?;
        self.current = Some((name, Vec::new()));
        Ok(())
    }

    /// Adds a complete file entry.
    pub fn add_file(&mut self, name: &str, data: impl AsRef<[u8]>) -> Result<()> {
        self.start_file(name)?;
        let (_, buf) = self.current.as_mut().expect("just started");
        buf.extend_from_slice(data.as_ref());
        self.finish_current()
    }

    /// Adds an (possibly empty) directory entry. A trailing `/` is optional.
    pub fn add_directory(&mut self, name: &str) -> Result<()> {
        let name = validate_entry_name(name, true)?;
        self.finish_current()?;
        insert_node(
            &mut self.root,
            &name,
            Tree::Dir {
                children: Vec::new(),
            },
        )
    }

    /// Finishes the archive, running the packing pipeline and returning the
    /// sink plus statistics.
    pub fn finish(mut self) -> Result<(W, PackStats)> {
        self.finish_current()?;
        let out = self.out.take().expect("finish called once");
        let tree = Tree::Dir {
            children: std::mem::take(&mut self.root),
        };
        pack_tree(tree, out, &self.options)
    }

    fn finish_current(&mut self) -> Result<()> {
        if let Some((name, data)) = self.current.take() {
            insert_node(
                &mut self.root,
                &name,
                Tree::File {
                    id: 0,
                    src: FileSrc::Mem(Arc::new(data)),
                },
            )?;
        }
        Ok(())
    }
}

impl<W: Write> Write for ZupWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some((_, current)) = self.current.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no file started; call start_file first",
            ));
        };
        current.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Inserts `node` at the `/`-separated `path` inside `root`, creating
/// missing directories. Children stay sorted by name.
fn insert_node(root: &mut Vec<(String, Tree)>, path: &str, node: Tree) -> Result<()> {
    let mut components = path.split('/');
    let file_name = components
        .next_back()
        .expect("validated path has at least one component");

    // Create/enter intermediate directories.
    let mut children = root;
    for component in components {
        let pos = match children.binary_search_by(|(name, _)| name.as_str().cmp(component)) {
            Ok(pos) => pos,
            Err(pos) => {
                children.insert(
                    pos,
                    (
                        component.to_string(),
                        Tree::Dir {
                            children: Vec::new(),
                        },
                    ),
                );
                pos
            }
        };
        match &mut children[pos].1 {
            Tree::Dir {
                children: nested, ..
            } => children = nested,
            Tree::File { .. } => {
                return Err(ZupError::DuplicateEntry(format!(
                    "{component} is already a file"
                )));
            }
        }
    }

    match children.binary_search_by(|(name, _)| name.as_str().cmp(file_name)) {
        Ok(pos) => {
            // Directories are idempotent: adding a directory that already
            // exists (implicitly or explicitly) is a no-op.
            if matches!(
                (&children[pos].1, &node),
                (Tree::Dir { .. }, Tree::Dir { .. })
            ) {
                Ok(())
            } else {
                Err(ZupError::DuplicateEntry(format!(
                    "{file_name} already exists"
                )))
            }
        }
        Err(pos) => {
            children.insert(pos, (file_name.to_string(), node));
            Ok(())
        }
    }
}

/// Validates an entry name: non-empty, `/`-separated, no `.`/`..`/empty
/// components, at most 255 bytes per component (the format's `u8` length
/// prefix).
fn validate_entry_name(name: &str, allow_dir: bool) -> Result<String> {
    let name = if allow_dir {
        name.strip_suffix('/').unwrap_or(name)
    } else {
        name
    };

    if name.is_empty() {
        return Err(ZupError::invalid("entry name must not be empty"));
    }

    for component in name.split('/') {
        if component.is_empty() {
            return Err(ZupError::invalid("entry name has an empty component"));
        }
        if component == "." || component == ".." {
            return Err(ZupError::invalid(
                "entry name must not contain `.` or `..` components",
            ));
        }
        if component.len() > 255 {
            return Err(ZupError::invalid(
                "entry name component longer than 255 bytes",
            ));
        }
    }

    Ok(name.to_string())
}
