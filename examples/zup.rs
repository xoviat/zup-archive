//! A minimal `zup` command-line tool built on this crate.
//!
//! ```text
//! cargo run --example zup -- pack <dir> <out.zup> [--no-compress]
//! cargo run --example zup -- list <archive.zup>
//! cargo run --example zup -- extract <archive.zup> <dest-dir>
//! ```

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use zup::{PackOptions, ZupArchive, pack_dir};

fn usage() -> &'static str {
    "usage:\n\
     \x20 zup pack <dir> <out.zup> [--no-compress]\n\
     \x20 zup list <archive.zup>\n\
     \x20 zup extract <archive.zup> <dest-dir>"
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("pack") => pack_cmd(&args[1..]),
        Some("list") => list_cmd(&args[1..]),
        Some("extract") => extract_cmd(&args[1..]),
        _ => Err(format!("{}\n\n{}", usage(), "unknown command")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn pack_cmd(args: &[String]) -> Result<(), String> {
    let mut no_compress = false;
    let mut positional = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--no-compress" => no_compress = true,
            other => positional.push(other),
        }
    }
    let [input, output] = positional.as_slice() else {
        return Err(format!("pack: expected <dir> <out.zup>\n{}", usage()));
    };

    let mut options = PackOptions::default();
    if no_compress {
        options.compression = None;
    }

    let stats = pack_dir(PathBuf::from(input), PathBuf::from(output), &options)
        .map_err(|e| e.to_string())?;
    print!("{stats}");
    Ok(())
}

fn list_cmd(args: &[String]) -> Result<(), String> {
    let [archive] = args else {
        return Err(format!("list: expected <archive.zup>\n{}", usage()));
    };

    let archive = ZupArchive::open(archive).map_err(|e| e.to_string())?;
    for entry in archive.entries() {
        let kind = if entry.is_dir() { "DIR " } else { "FILE" };
        let size = entry
            .size()
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{}*", entry.compressed_size()));
        println!("{kind} {:>12}  {}", size, entry.name());
    }
    println!("{} entries", archive.len());
    Ok(())
}

fn extract_cmd(args: &[String]) -> Result<(), String> {
    let [archive, dest] = args else {
        return Err(format!(
            "extract: expected <archive.zup> <dest-dir>\n{}",
            usage()
        ));
    };

    let archive = ZupArchive::open(archive).map_err(|e| e.to_string())?;
    archive
        .extract(PathBuf::from(dest))
        .map_err(|e| e.to_string())?;
    println!("extracted {} entries to {dest}", archive.len());
    Ok(())
}
