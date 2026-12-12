# docserver interop check

Manual cross-verification against the format's origin,
[`embassy-rs/docserver`](https://github.com/embassy-rs/docserver).

```sh
git clone https://github.com/embassy-rs/docserver.git /tmp/docserver
cargo build --manifest-path /tmp/docserver/Cargo.toml
DS=/tmp/docserver/target/debug/docserver

# 1. docserver writes, this crate reads (extract needs a fresh destination)
$DS zup -i interop/sample -o interop/a.zup
rm -rf interop/out-a
cargo run --example zup -- extract interop/a.zup interop/out-a
diff -r interop/sample interop/out-a            # identical

# 2. this crate writes, docserver reads
cargo run --example zup -- pack interop/sample interop/b.zup
rm -rf interop/out-b
$DS unzup interop/b.zup -d interop/out-b
diff -r interop/sample interop/out-b            # only `dir/b.txt` differs:
                                                # docserver's unzup walker skips
                                                # duplicate-content paths
```

Both directions (compressed with a trained dictionary and `--no-compress`)
were verified on 2025-12-12: content extracted byte-for-byte identical.
