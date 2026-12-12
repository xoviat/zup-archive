//! Round-trip and validation tests for the zup archive crate.

use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use tempfile::TempDir;
use zup::{
    Compression, PackOptions, ReadLimits, ZupArchive, ZupError, ZupWriter, pack_dir, pack_dir_to,
};

fn text_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// Builds a sample tree:
///
/// ```text
/// root/
///   a.txt            "hello zup"
///   big.txt          100 KB of compressible text
///   dir/
///     b.txt          "hello zup"   (duplicate content -> dedup)
///     d.txt          short text
///     e.txt          short text
///     deep/c.bin     binary data
///   empty/           (empty directory)
///   empty-file       (empty file)
///   h.txt            short text
///   sub/
///     f.txt          short text
///     g.txt          short text
/// ```
///
/// Ten files total so that dictionary training (which needs at least seven
/// samples for zstd's FASTCOVER) has enough input.
fn make_sample_tree(root: &Path) {
    text_file(&root.join("a.txt"), "hello zup");
    text_file(&root.join("dir/b.txt"), "hello zup");
    text_file(&root.join("dir/deep/c.bin"), &"0123456789abcdef".repeat(64));
    fs::create_dir_all(root.join("empty")).unwrap();
    fs::write(root.join("empty-file"), b"").unwrap();
    text_file(&root.join("dir/d.txt"), "lorem ipsum dolor sit amet");
    text_file(&root.join("dir/e.txt"), "consectetur adipiscing elit");
    text_file(&root.join("h.txt"), "sed do eiusmod tempor");
    text_file(&root.join("sub/f.txt"), "incididunt ut labore");
    text_file(&root.join("sub/g.txt"), "et dolore magna aliqua");
    text_file(
        &root.join("big.txt"),
        &"the quick brown fox jumps over the lazy dog. ".repeat(2000),
    );
}

/// Collects `(relative path, contents)` for every file and
/// `(relative path, None)` for every directory, sorted by path.
fn collect_tree(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    fn walk(dir: &Path, prefix: &str, out: &mut Vec<(String, Option<Vec<u8>>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("{prefix}{name}");
            if entry.file_type().unwrap().is_dir() {
                out.push((format!("{rel}/"), None));
                walk(&entry.path(), &format!("{rel}/"), out);
            } else {
                out.push((rel, Some(fs::read(entry.path()).unwrap())));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, "", &mut out);
    out.sort();
    out
}

#[test]
fn builder_roundtrip() -> Result<(), ZupError> {
    let mut out = Vec::new();
    let stats = {
        let mut w = ZupWriter::new(&mut out);
        w.add_file("a.txt", b"hello")?;
        w.add_file("dir/b.txt", b"hello")?; // duplicate content
        w.add_directory("empty")?;
        w.start_file("dir/big.bin")?;
        w.write_all(&vec![b'x'; 100_000])?;
        w.add_file("empty-file", b"")?;
        let (_sink, stats) = w.finish()?;
        stats
    };

    assert_eq!(stats.total_files, 4);
    // root + "dir" + "empty"
    assert_eq!(stats.total_dirs, 3);
    // "dir/b.txt" and "empty-file" are content duplicates
    assert!(stats.nodes_after_dedup < stats.nodes_before_dedup);
    // zstd's FASTCOVER needs at least seven samples, so a three-sample
    // archive cannot train a dictionary; the writer falls back to plain
    // zstd and records the reason.
    assert!(stats.dict_training_error.is_some());

    let archive = ZupArchive::new(Cursor::new(&out)).unwrap();
    let names: Vec<&str> = archive.file_names().collect();
    assert_eq!(
        names,
        vec![
            "a.txt",
            "dir/",
            "dir/b.txt",
            "dir/big.bin",
            "empty/",
            "empty-file",
        ]
    );
    assert_eq!(archive.len(), 6);

    assert_eq!(archive.read("a.txt").unwrap(), b"hello");
    // Deduplicated file shares the same node.
    assert_eq!(archive.read("dir/b.txt").unwrap(), b"hello");
    assert_eq!(archive.read("empty-file").unwrap(), b"");

    let mut big = archive.by_name("dir/big.bin").unwrap();
    assert!(big.is_file());
    // Compressed entries do not store their uncompressed size.
    assert_eq!(big.size(), None);
    assert!(big.compressed_size() < 100_000);
    let mut data = Vec::new();
    big.read_to_end(&mut data)?;
    assert_eq!(data.len(), 100_000);
    // ... and after reading through this handle, the cached size is known.
    assert_eq!(big.size(), Some(100_000));

    assert!(archive.by_name("empty").unwrap().is_dir());
    assert!(matches!(
        archive.by_name("missing"),
        Err(ZupError::NotFound(_))
    ));
    assert!(matches!(
        archive.by_name("a.txt/"),
        Err(ZupError::NotFound(_))
    ));

    // `read` on a directory is an error.
    assert!(matches!(
        archive.read("empty"),
        Err(ZupError::IsADirectory(_))
    ));
    // ... but the trailing slash form resolves to the directory itself.
    assert!(archive.by_name("empty/").unwrap().is_dir());

    Ok(())
}

#[test]
fn pack_dir_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("out.zup");
    let extracted = tmp.path().join("extracted");
    make_sample_tree(&src);

    let stats = pack_dir(&src, &dst, &PackOptions::default()).unwrap();
    assert_eq!(stats.total_files, 10);
    // root + dir + dir/deep + empty + sub
    assert_eq!(stats.total_dirs, 5);
    assert!(stats.dict_bytes > 0, "dictionary should be trained");
    assert!(stats.dict_training_error.is_none());
    assert!(stats.nodes_after_dedup < stats.nodes_before_dedup);

    let archive = ZupArchive::open(&dst).unwrap();
    let names: Vec<&str> = archive.file_names().collect();
    assert_eq!(
        names,
        vec![
            "a.txt",
            "big.txt",
            "dir/",
            "dir/b.txt",
            "dir/d.txt",
            "dir/deep/",
            "dir/deep/c.bin",
            "dir/e.txt",
            "empty/",
            "empty-file",
            "h.txt",
            "sub/",
            "sub/f.txt",
            "sub/g.txt",
        ]
    );
    assert_eq!(
        archive.read("big.txt").unwrap(),
        fs::read(src.join("big.txt")).unwrap()
    );
    assert_eq!(
        archive.read("dir/deep/c.bin").unwrap(),
        fs::read(src.join("dir/deep/c.bin")).unwrap()
    );
    // Duplicate content is deduplicated to a single node.
    assert_eq!(
        archive.by_name("a.txt").unwrap().compressed_size(),
        archive.by_name("dir/b.txt").unwrap().compressed_size()
    );

    archive.extract(&extracted).unwrap();
    assert_eq!(collect_tree(&extracted), collect_tree(&src));
}

#[test]
fn pack_dir_rejects_output_inside_input() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    text_file(&src.join("a.txt"), "contents");
    fs::create_dir(src.join("nested")).unwrap();

    for output in [src.join("out.zup"), src.join("nested/out.zup")] {
        let err = pack_dir(&src, &output, &PackOptions::default()).unwrap_err();
        assert!(
            matches!(
                &err,
                ZupError::Io(e) if e.kind() == std::io::ErrorKind::InvalidInput
            ),
            "{err}"
        );
        assert!(!output.exists(), "rejected output was created");
    }

    // A sibling output remains valid and contains only the real input file.
    let output = tmp.path().join("out.zup");
    pack_dir(&src, &output, &PackOptions::default()).unwrap();
    let archive = ZupArchive::open(output).unwrap();
    assert_eq!(
        archive.file_names().collect::<Vec<_>>(),
        vec!["a.txt", "nested/"]
    );
}

#[cfg(unix)]
#[test]
fn pack_dir_rejects_non_utf8_names() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(
        src.join(OsString::from_vec(vec![b'f', 0x80])),
        b"not representable in the archive format",
    )
    .unwrap();

    let err = pack_dir_to(&src, Vec::new(), &PackOptions::default()).unwrap_err();
    assert!(
        matches!(
            &err,
            ZupError::Io(e) if e.kind() == std::io::ErrorKind::InvalidInput
        ),
        "{err}"
    );
    assert!(err.to_string().contains("UTF-8"), "{err}");
}

#[test]
fn pack_dir_without_compression() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let dst = tmp.path().join("out.zup");
    make_sample_tree(&src);

    let options = PackOptions {
        compression: None,
        ..PackOptions::default()
    };
    pack_dir(&src, &dst, &options).unwrap();

    let archive = ZupArchive::open(&dst).unwrap();
    for name in ["a.txt", "dir/b.txt", "dir/deep/c.bin", "big.txt"] {
        let entry = archive.by_name(name).unwrap();
        assert_eq!(entry.size(), Some(entry.compressed_size()), "stored raw");
        assert_eq!(
            entry.read().unwrap(),
            fs::read(src.join(name)).unwrap(),
            "{name}"
        );
    }
    assert_eq!(archive.read("empty-file").unwrap(), b"");
}

#[test]
fn compression_stats_reflect_the_configuration() {
    let options = PackOptions {
        compression: None,
        threads: 1,
    };
    let mut writer = ZupWriter::with_options(Vec::new(), options);
    writer.add_file("raw.txt", b"raw contents").unwrap();
    let (_, stats) = writer.finish().unwrap();
    assert!(!stats.compression_enabled);
    let display = stats.to_string();
    assert!(!display.contains("Compressed bytes"), "{display}");
    assert!(!display.contains("compression ratio"), "{display}");

    // Even an empty archive reports compression as enabled when requested;
    // output byte counts do not determine the configuration.
    let writer = ZupWriter::with_options(
        Vec::new(),
        PackOptions {
            threads: 1,
            ..PackOptions::default()
        },
    );
    let (_, stats) = writer.finish().unwrap();
    assert!(stats.compression_enabled);
    assert!(stats.to_string().contains("Compressed bytes"));
}

#[test]
fn thread_count_variants() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    make_sample_tree(&src);

    for threads in [1usize, 2, 8, 64] {
        let options = PackOptions {
            threads,
            ..PackOptions::default()
        };
        let mut out = Vec::new();
        let (_, stats) = pack_dir_to(&src, &mut out, &options).unwrap();
        assert_eq!(stats.total_files, 10, "threads={threads}");

        let archive = ZupArchive::new(Cursor::new(&out)).unwrap();
        assert_eq!(
            archive.read("big.txt").unwrap(),
            fs::read(src.join("big.txt")).unwrap(),
            "threads={threads}"
        );
    }
}

#[test]
fn compressed_without_dictionary() {
    // A single 90-byte file: dictionary training has <100 bytes of sample
    // data, so the writer falls back to plain zstd frames with no dictionary
    // embedded in the superblock. The reader must still decode them.
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("f.txt"), vec![b'a'; 90]).unwrap();

    let dst = tmp.path().join("out.zup");
    let stats = pack_dir(&src, &dst, &PackOptions::default()).unwrap();
    assert_eq!(stats.dict_bytes, 0);

    let archive = ZupArchive::open(&dst).unwrap();
    assert_eq!(archive.read("f.txt").unwrap(), vec![b'a'; 90]);
}

#[test]
fn dictionary_training_does_not_exceed_its_sample_budget() {
    let options = PackOptions {
        compression: Some(Compression {
            dict_train_size: 1,
            ..Compression::default()
        }),
        threads: 1,
    };
    let mut writer = ZupWriter::with_options(Vec::new(), options);
    writer
        .add_file("large-sample.txt", vec![b'a'; 1000])
        .unwrap();
    let (bytes, stats) = writer.finish().unwrap();

    // The whole sample is larger than the one-byte budget, so it must be
    // skipped rather than passed to zstd and failing FASTCOVER training.
    assert_eq!(stats.dict_bytes, 0);
    assert_eq!(stats.dict_training_error, None);
    let archive = ZupArchive::new(Cursor::new(bytes)).unwrap();
    assert_eq!(archive.read("large-sample.txt").unwrap(), vec![b'a'; 1000]);
}

#[test]
fn rejects_garbage() {
    assert!(matches!(
        ZupArchive::new(Cursor::new(Vec::<u8>::new())),
        Err(ZupError::InvalidFormat(_))
    ));
    assert!(matches!(
        ZupArchive::new(Cursor::new(vec![b'x'; 44])),
        Err(ZupError::InvalidFormat(_))
    ));
    // Valid magic, wrong version.
    let mut buf = vec![0u8; 44];
    buf[40..44].copy_from_slice(&zup::layout::MAGIC.to_le_bytes());
    buf[36..40].copy_from_slice(&99u32.to_le_bytes());
    assert!(matches!(
        ZupArchive::new(Cursor::new(buf)),
        Err(ZupError::Unsupported(_))
    ));
}

#[test]
fn reader_limits_reject_oversized_decompressed_nodes() {
    use zup::layout::{self, MAGIC, VERSION};

    let compressed = zstd::bulk::Compressor::new(1)
        .unwrap()
        .compress(&vec![0; 4096])
        .unwrap();
    let root = layout::Node {
        flags: layout::FLAG_DIR | layout::FLAG_COMPRESSED,
        range: layout::Range {
            offset: 0,
            len: compressed.len() as u64,
        },
    };
    let mut bytes = compressed;
    bytes.extend_from_slice(
        &layout::Superblock {
            dict: None,
            root,
            version: VERSION,
            magic: MAGIC,
        }
        .to_bytes(),
    );

    let result = ZupArchive::new_with_limits(
        Cursor::new(bytes),
        ReadLimits {
            max_node_len: 64,
            ..ReadLimits::default()
        },
    );
    assert!(
        matches!(
            result,
            Err(ZupError::InvalidFormat("decompressed node too large"))
        ),
        "compressed directory exceeded the configured limit"
    );
}

#[test]
fn reader_limits_reject_excessive_entries() {
    use zup::layout::{self, MAGIC, VERSION};

    let child = layout::Node {
        flags: 0,
        range: layout::Range { offset: 0, len: 0 },
    };
    let mut payload = Vec::new();
    for name in ["a", "b"] {
        payload.push(1);
        payload.extend_from_slice(name.as_bytes());
        payload.extend_from_slice(&child.to_bytes());
    }
    let root = layout::Node {
        flags: layout::FLAG_DIR,
        range: layout::Range {
            offset: 0,
            len: payload.len() as u64,
        },
    };
    let mut bytes = payload;
    bytes.extend_from_slice(
        &layout::Superblock {
            dict: None,
            root,
            version: VERSION,
            magic: MAGIC,
        }
        .to_bytes(),
    );

    let result = ZupArchive::new_with_limits(
        Cursor::new(bytes),
        ReadLimits {
            max_entries: 1,
            ..ReadLimits::default()
        },
    );
    assert!(matches!(
        result,
        Err(ZupError::InvalidFormat("archive exceeds the entry limit"))
    ));
}

#[test]
fn reader_limits_reject_excessive_depth() {
    use zup::layout::{self, MAGIC, VERSION};

    let root = layout::Node {
        flags: layout::FLAG_DIR,
        range: layout::Range { offset: 0, len: 22 },
    };
    let mut bytes = vec![1, b'a'];
    bytes.extend_from_slice(&root.to_bytes());
    bytes.extend_from_slice(
        &layout::Superblock {
            dict: None,
            root,
            version: VERSION,
            magic: MAGIC,
        }
        .to_bytes(),
    );

    let result = ZupArchive::new_with_limits(
        Cursor::new(bytes),
        ReadLimits {
            max_depth: 4,
            ..ReadLimits::default()
        },
    );
    assert!(matches!(
        result,
        Err(ZupError::InvalidFormat(
            "directory nesting too deep (possible cycle)"
        ))
    ));
}

#[test]
fn rejects_unsafe_and_duplicate_names() {
    let mut w = ZupWriter::new(Vec::new());
    assert!(w.start_file("../evil").is_err());
    assert!(w.start_file("/absolute").is_err());
    assert!(w.start_file("a//b").is_err());
    assert!(w.start_file("a/./b").is_err());
    assert!(w.start_file("").is_err());
    assert!(w.start_file(&format!("{}/f", "x".repeat(256))).is_err());

    w.add_file("dup.txt", b"one").unwrap();
    assert!(matches!(
        w.add_file("dup.txt", b"two"),
        Err(ZupError::DuplicateEntry(_))
    ));
    w.add_file("dir/file", b"data").unwrap();
    // "dir" already exists as a directory: fine (idempotent).
    w.add_directory("dir").unwrap();
    // ... but it cannot become a file.
    assert!(matches!(
        w.add_file("dir", b"data"),
        Err(ZupError::DuplicateEntry(_))
    ));
}

#[test]
fn extract_rejects_path_traversal() {
    // Hand-build a minimal archive whose root lists an entry "../evil",
    // using only the public format structures.
    use zup::layout::{self, MAGIC, VERSION};

    let payload = b"pwned";
    let file_node = layout::Node {
        flags: 0,
        range: layout::Range {
            offset: 0,
            len: payload.len() as u64,
        },
    };
    let mut dir_buf = Vec::new();
    dir_buf.push(b"../evil".len() as u8);
    dir_buf.extend_from_slice(b"../evil");
    dir_buf.extend_from_slice(&file_node.to_bytes());

    let mut file = Vec::new();
    file.extend_from_slice(payload);
    let dir_range = layout::Range {
        offset: file.len() as u64,
        len: dir_buf.len() as u64,
    };
    file.extend_from_slice(&dir_buf);
    let root = layout::Node {
        flags: layout::FLAG_DIR,
        range: dir_range,
    };
    let superblock = layout::Superblock {
        dict: None,
        root,
        version: VERSION,
        magic: MAGIC,
    };
    file.extend_from_slice(&superblock.to_bytes());

    let archive = ZupArchive::new(Cursor::new(file)).unwrap();
    assert_eq!(archive.file_names().collect::<Vec<_>>(), vec!["../evil"]);

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("dest");
    let err = archive.extract(&dest).unwrap_err();
    assert!(matches!(err, ZupError::InvalidFormat(_)), "{err}");
    // Nothing was written, including the destination root itself.
    assert!(!tmp.path().join("evil").exists());
    assert!(!dest.exists());
}

#[test]
fn extract_creates_destination_for_empty_archive() {
    let writer = ZupWriter::new(Vec::new());
    let (bytes, _) = writer.finish().unwrap();
    let archive = ZupArchive::new(Cursor::new(bytes)).unwrap();

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("missing/parents/empty-output");
    archive.extract(&dest).unwrap();
    assert!(dest.is_dir());
    assert_eq!(fs::read_dir(dest).unwrap().count(), 0);
}

#[test]
fn extract_rejects_an_existing_destination() {
    let mut writer = ZupWriter::new(Vec::new());
    writer.add_file("new.txt", b"archive").unwrap();
    let (bytes, _) = writer.finish().unwrap();
    let archive = ZupArchive::new(Cursor::new(bytes)).unwrap();

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("dest");
    fs::create_dir(&dest).unwrap();
    fs::write(dest.join("existing.txt"), b"keep").unwrap();

    let err = archive.extract(&dest).unwrap_err();
    assert!(
        matches!(&err, ZupError::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists),
        "{err}"
    );
    assert_eq!(fs::read(dest.join("existing.txt")).unwrap(), b"keep");
    assert!(!dest.join("new.txt").exists());
}

#[cfg(unix)]
#[test]
fn extract_rejects_a_symlink_destination() {
    use std::os::unix::fs::symlink;

    let mut writer = ZupWriter::new(Vec::new());
    writer.add_file("escaped.txt", b"archive").unwrap();
    let (bytes, _) = writer.finish().unwrap();
    let archive = ZupArchive::new(Cursor::new(bytes)).unwrap();

    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside");
    let dest = tmp.path().join("dest");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, &dest).unwrap();

    let err = archive.extract(&dest).unwrap_err();
    assert!(
        matches!(&err, ZupError::Io(e) if e.kind() == std::io::ErrorKind::AlreadyExists),
        "{err}"
    );
    assert!(!outside.join("escaped.txt").exists());
}

#[test]
fn stored_sizes_are_exact() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    text_file(&src.join("small.txt"), "12345");

    // Stored (uncompressed) entries report their size without reading.
    let options = PackOptions {
        compression: None,
        ..PackOptions::default()
    };
    let mut out = Vec::new();
    pack_dir_to(&src, &mut out, &options).unwrap();
    let archive = ZupArchive::new(Cursor::new(out)).unwrap();
    assert_eq!(archive.by_name("small.txt").unwrap().size(), Some(5));
}

#[test]
fn writer_rejects_nodes_over_the_reader_limit() {
    let options = PackOptions {
        compression: None,
        threads: 1,
    };
    let mut writer = ZupWriter::with_options(Vec::new(), options);
    writer
        .add_file("too-big.bin", vec![0; 100_000_001])
        .unwrap();

    let err = match writer.finish() {
        Ok(_) => panic!("an oversized node was packed successfully"),
        Err(err) => err,
    };
    assert!(
        matches!(
            &err,
            ZupError::Io(e) if e.kind() == std::io::ErrorKind::InvalidInput
        ),
        "{err}"
    );
}

#[test]
fn compression_config_roundtrip() {
    // Different levels and dictionary sizes must all produce readable output.
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    make_sample_tree(&src);

    for level in [1, 9] {
        let options = PackOptions {
            compression: Some(Compression {
                level,
                ..Compression::default()
            }),
            ..PackOptions::default()
        };
        let mut out = Vec::new();
        pack_dir_to(&src, &mut out, &options).unwrap();
        let archive = ZupArchive::new(Cursor::new(out)).unwrap();
        assert_eq!(
            archive.read("big.txt").unwrap(),
            fs::read(src.join("big.txt")).unwrap(),
            "level={level}"
        );
    }
}
