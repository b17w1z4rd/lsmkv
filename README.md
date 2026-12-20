# lsmkv

A log-structured merge-tree (LSM) storage engine written in Rust with **zero dependencies**. It has the same overall design as LevelDB and RocksDB, scaled down so the whole engine reads in an afternoon.

```
 put/delete ──► WAL (crc-framed, fsync optional) ──► memtable (BTreeMap)
                                                         │ full
                                                         ▼
                                                L0 SSTables (overlapping, newest first)
                                                         │ L0 ≥ trigger
                                                         ▼  k-way merge, drop tombstones
                                                L1 SSTables (non-overlapping, sorted)
 get ──► memtable ──► L0 (bloom → index → block) ──► L1 (binary search by range)
```

## Features

- **Write-ahead log** with CRC-32 framing. A torn or corrupt tail after a crash is detected and truncated, so recovery always yields a clean prefix of the acknowledged writes.
- **SSTables** made of ~4 KB data blocks, a sparse block index, a per-table **bloom filter** (Kirsch–Mitzenmacher double hashing) and a fixed footer with a magic number. Every block is checksummed and verified on read.
- **Leveled compaction**: L0 plus the overlapping L1 tables are streamed through a heap-based **k-way merge iterator**. Newest version wins, tombstones are dropped at the bottom level, and output is split at `target_file_size`.
- **Atomic manifest**: the list of live tables is rewritten with write-temp → fsync → rename → fsync(dir). Obsolete and orphaned files are only deleted once the new manifest is durable.
- **Range scans** merge the memtable and every level in key order.
- Only the index and bloom filter of each table are held in memory. Data blocks are read with `pread`.

## Usage

```rust
use lsmkv::{Db, Options};

let mut db = Db::open("./data", Options::default())?;
db.put(b"user:42", b"shashank")?;
assert_eq!(db.get(b"user:42")?, Some(b"shashank".to_vec()));
db.delete(b"user:42")?;
for (k, v) in db.scan(b"user:", b"user;")? { /* ... */ }
db.close()?;
```

CLI:

```bash
cargo run --release --bin lsmkv -- ./data put hello world
cargo run --release --bin lsmkv -- ./data get hello
cargo run --release --bin lsmkv -- ./data scan a z
cargo run --release --bin lsmkv -- ./data bench 200000
```

Sample `bench` run (2-core cloud VM, 100-byte values, random insert order, no fsync per write):

```
writes: 200000 in 529ms (377,855 ops/s)
reads : 200000 in 1.92s (103,926 ops/s), 200000 hits
```

## Testing

```bash
cargo test
```

- **Model-based test**: 18,000 random puts and deletes are mirrored into a `BTreeMap`. Every key and a full scan are checked after flushes, compactions, clean reopens, and simulated crashes where the process drops without flushing.
- Torn-WAL recovery, block corruption detection, range-scan bounds with interleaved tombstones.
- Unit tests for CRC-32 (known vector), record codec, bloom false-positive rate and the merge iterator.

## File formats

```
WAL frame : crc32 u32 | len u32 | key_len u32 | val_len u32 (u32::MAX = tombstone) | key | val
SSTable   : [block]* | index | bloom | footer(index_off, index_len, bloom_off, bloom_len, entries, MAGIC)
index     : count u32 | (first_key_len u32, first_key, offset u64, len u32, crc32 u32)*
MANIFEST  : "next N" / "L0 id" / "L1 id" lines
```

## Limitations and next steps

- Single-writer (`&mut self`) API, so callers wrap it in a `Mutex` for concurrency. A next step would be an immutable memtable plus a background flush thread.
- Two levels only. Generalising to N levels with size ratios is mostly bookkeeping in `compact`.
- No block cache and no prefix compression of keys inside blocks.

## License

MIT
