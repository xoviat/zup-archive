//! # zup-archive
//!
//! A crate for the **`.zup`** archive format — a content-deduplicated,
//! dictionary-compressed directory archive — with an API modelled after the
//! [`zip`](https://crates.io/crates/zip) crate.
//!
//! The format and the packing pipeline were extracted from
//! [`embassy-rs/docserver`](https://github.com/embassy-rs/docserver), the
//! server behind <https://docs.embassy.dev>, which uses `.zup` archives to
//! store and serve rustdoc output.
//!
//! ## Format
//!
//! A `.zup` file is a flat byte stream of node payloads, optionally followed
//! by a shared zstd dictionary, terminated by a 44-byte superblock (see
//! [`layout`]):
//!
//! ```text
//! [ node data ... ][ dictionary ][ superblock (44 bytes) ]
//! ```
//!
//! Nodes form a tree: the superblock points at the root directory, directory
//! nodes list their children (`u8 name_len || name || child node`), and file
//! nodes hold either raw or zstd-compressed contents. Nodes with identical
//! contents are stored once and referenced many times (BLAKE3-keyed
//! deduplication), which is why no per-entry metadata besides flags and a
//! range exists.
//!
//! ## Reading
//!
//! ```no_run
//! let archive = zup::ZupArchive::open("docs.zup")?;
//! for name in archive.file_names() {
//!     println!("{name}");
//! }
//! let manifest = archive.read("flavors/stm32/Cargo.toml")?;
//! archive.extract("./docs-out")?;
//! # Ok::<(), zup::ZupError>(())
//! ```
//!
//! ## Writing
//!
//! Pack a directory with the fast compression path (memory mapping,
//! dictionary training, parallel compression, content deduplication):
//!
//! ```no_run
//! # fn main() -> Result<(), zup::ZupError> {
//! let stats = zup::pack_dir("./docs", "./docs.zup", &zup::PackOptions::default())?;
//! print!("{stats}");
//! # Ok(()) }
//! ```
//!
//! Or build an archive entry by entry, zip-style:
//!
//! ```no_run
//! # fn main() -> Result<(), zup::ZupError> {
//! let mut out = Vec::new();
//! let mut writer = zup::ZupWriter::new(&mut out);
//! writer.add_file("hello.txt", b"hello")?;
//! writer.start_file("nested/data.bin")?;
//! use std::io::Write;
//! writer.write_all(&[0u8; 512])?;
//! let (_sink, stats) = writer.finish()?;
//! # Ok(()) }
//! ```

mod blocking_map;
mod error;
mod file;
pub mod layout;
mod read;
mod write;

pub use error::{Result, ZupError};
pub use read::{ZupArchive, ZupFile};
pub use write::{Compression, PackOptions, PackStats, ZupWriter, pack_dir, pack_dir_to};
