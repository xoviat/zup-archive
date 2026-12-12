# zup-archive

A Rust crate for the **`.zup` archive format** — a content-deduplicated,
dictionary-compressed directory archive — with an API modelled after the
[`zip`](https://crates.io/crates/zip) crate.

The format and the packing pipeline were extracted from
[`embassy-rs/docserver`](https://github.com/embassy-rs/docserver), the server
behind <https://docs.embassy.dev>, which stores rustdoc output in `.zup`
archives. Its shared zstd dictionary training, parallel compression workers
and BLAKE3-keyed content deduplication are preserved here. Source files are
read into owned buffers rather than retained as memory maps, avoiding the
soundness hazards of concurrent file modification.

> **Provenance:** `src/layout.rs`, `src/blocking_map.rs`, and the core of
> `src/read.rs` / `src/write.rs` are ports of `embassy-rs/docserver`
> (`src/common/zup/*` and `src/common/blocking_map.rs`), used under the
> Embassy project's dual MIT/Apache-2.0 license.

## Format

A `.zup` file is a flat byte stream of node payloads, optionally followed by
a shared zstd dictionary, terminated by a 44-byte superblock:

```text
[ node data ... ][ dictionary ][ superblock (44 bytes) ]
```

* The **superblock** lives at `file_size - 44`: magic `"Zup!"`, version,
  a range pointing at the (optional) dictionary, and the root node.
* The archive is a **tree of nodes**. A *directory node* payload is a list of
  `u8 name_len || name (UTF-8) || 20-byte child node` records; a *file node*
  payload is the file contents, stored raw or zstd-compressed with the shared
  dictionary (`FLAG_COMPRESSED`), and directories are marked `FLAG_DIR`.
* **Content deduplication:** nodes are keyed by BLAKE3 hash while writing, so
  identical files/directories are stored once and referenced from every path
  that contains them. That is also why no per-entry metadata (sizes, CRCs,
  timestamps) exists in the format.
* All integers are little-endian. Names are UTF-8, `/`-separated, at most
  255 bytes per component.

## Reading

```rust
let archive = zup::ZupArchive::open("docs.zup")?;

for name in archive.file_names() {
    println!("{name}");          // directories end with '/'
}

let manifest = archive.read("flavors/stm32/Cargo.toml")?;

let entry = archive.by_name("big.html")?;
println!("compressed: {} bytes", entry.compressed_size());

archive.extract("./docs-out")?;  // fresh destination, path-traversal safe
```

`ZupArchive` works over any `Read + Seek` source (`ZupArchive::new`),
implements the zip-style `by_name` / `by_index` / `file_names` / `entries`
accessors, and `ZupFile` implements `io::Read`. Default resource limits cap
stored and decompressed node payloads at 100,000,000 bytes, archives at one
million entries, and directory nesting at 1024 levels. Use
`ZupArchive::open_with_limits` or `ZupArchive::new_with_limits` with a custom
`ReadLimits` when different bounds are required.

`extract` validates every entry before writing and requires a fresh
destination directory. Missing parents are created, but an existing
destination (including a symlink) is rejected.

Because the format does not store uncompressed sizes, `ZupFile::size()`
returns `None` for compressed entries until they have been read through that
handle (`compressed_size()` is always known).

## Writing

Pack a directory with the fast compression path:

```rust
let stats = zup::pack_dir("./docs", "./docs.zup", &zup::PackOptions::default())?;
print!("{stats}");
```

Or build an archive entry by entry, zip-style:

```rust
let mut out = Vec::new();
let mut writer = zup::ZupWriter::new(&mut out);
writer.add_file("hello.txt", b"hello")?;
writer.start_file("nested/data.bin")?;
std::io::Write::write_all(&mut writer, &[0u8; 1024])?;
let (_sink, stats) = writer.finish()?;
```

### The fast compression path

`pack_dir` (and `ZupWriter::finish`) reproduce docserver's packer:

1. Walk the directory tree **once**, capturing file paths; children are
   sorted so the traversal order is stable.
2. If compression is enabled, shuffle the file list and read whole samples
   without exceeding `dict_train_size` bytes (deduplicating as it goes and
   skipping samples that do not fit), then train a shared zstd dictionary with
   `zstd::dict::from_continuous`.
3. Spawn `threads` workers. Each worker loads a file (from the training cache
   or by reading it fresh), hashes it with BLAKE3, checks the global dedup
   table, compresses it with a clone of the shared prepared dictionary, and
   hands the result to the writer through a blocking slot map — one file in
   flight per worker, so memory stays bounded and the writer is never starved.
4. The writer walks the tree in the same order the file ids were assigned,
   writes node payloads, deduplicates by hash, appends the dictionary and the
   superblock.

Files are compressed only when that shrinks them (`> 64` bytes and
`compressed < original`); compression failures fall back to storing the data.

### Configuration

```rust
let options = zup::PackOptions {
    compression: Some(zup::Compression {
        level: 7,               // zstd level
        dict_size: 163_840,     // target dictionary size
        dict_train_size: 100_000_000, // max bytes sampled for training
    }),
    threads: 8,                 // compression workers
};
```

`compression: None` stores every node raw (docserver's `--no-compress`).

## Example CLI

```text
cargo run --example zup -- pack <dir> <out.zup> [--no-compress]
cargo run --example zup -- list <archive.zup>
cargo run --example zup -- extract <archive.zup> <dest-dir>
```

## Interop with embassy-rs/docserver

Archives written by docserver are read by this crate and vice versa
(`docserver zup` / `docserver unzup`). Deliberate divergences from
docserver's implementation, all bug fixes or hardening:

* The reader validates magic, version, node bounds and UTF-8 names, and caps
  directory nesting depth (docserver would stack-overflow on a cyclic
  archive).
* When dictionary training produces nothing (fewer than seven samples —
  zstd's FASTCOVER requirement — or under 100 bytes of input), the writer
  falls back to **plain zstd frames** and records the reason in
  `PackStats::dict_training_error`; docserver frames them with an empty
  dictionary and then fails to read them back itself.
* Worker failures are propagated as errors instead of panicking, and the
  writer drains the workers on the error path instead of deadlocking.
* `extract` writes every path (docserver's `unzup` skips entries whose
  content was already visited, dropping duplicate-content files) and rejects
  absolute paths and `..` components.

## License

Licensed under either of

* Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  <https://www.apache.org/licenses/LICENSE-2.0>)
* MIT License ([LICENSE-MIT](LICENSE-MIT) or
  <https://opensource.org/licenses/MIT>)

at your option.
