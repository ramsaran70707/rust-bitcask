# EmberKV

A **Bitcask-style log-structured key-value store** in Rust, with **zero dependencies**. Writes are append-only, reads take a single disk seek, a CRC protects every record, it recovers automatically from crashes, and online compaction reclaims space.

```rust
use emberkv::Store;

let mut db = Store::open("data")?;
db.set("user:1", "Ada")?;
db.set("user:1", "Grace")?;          // appended, not overwritten in place
assert_eq!(db.get("user:1")?, Some(b"Grace".to_vec()));
db.remove("user:1")?;                // writes a tombstone
db.compact()?;                       // rewrites live data, drops the rest
```

## How it works

```
             ┌──────────── in memory ────────────┐
  get(k) ──► │ keydir: HashMap<key, (seg, off, len)> │ ──► one pread() ──► value
             └────────────────────────────────────┘
  set(k,v) ──► append record to active segment ──► update keydir

  disk:  0000000000.seg  0000000001.seg  …  0000000007.seg (active, append-only)
```

The design follows the [Bitcask paper](https://riak.com/assets/bitcask-intro.pdf) used by Riak:

| Concern | Approach |
|---|---|
| **Writes** | Sequential appends only, which is the fastest pattern for both SSDs and spinning disks |
| **Reads** | The in-memory keydir gives the exact segment, offset and length, so a read is one `pread`, with no index lookups on disk |
| **Deletes** | Tombstone records (`vlen = u32::MAX`) |
| **Integrity** | Each record is `crc32 · seq · klen · vlen · key · value`. CRC-32 is implemented from scratch, with its lookup table computed at **compile time** via `const` evaluation |
| **Crash recovery** | On open, segments are replayed to rebuild the keydir. A torn record at the tail of the last segment fails its CRC and is truncated, while corruption anywhere else is reported as an error rather than silently skipped |
| **Segment rolling** | A new segment starts at a configurable size |
| **Compaction** | Live records are rewritten into fresh segments with higher ids, then the old ones are deleted. A crash mid-compaction is safe because replay order still resolves to the newest value |
| **Space accounting** | `dead_bytes` tracks reclaimable space and is recomputed correctly on reopen |

## CLI

```bash
cargo build --release
alias ekv=./target/release/ekv

ekv set user:1 Ada
ekv get user:1          # Ada
ekv scan user:          # prefix scan, sorted
ekv stats               # keys, segments, disk usage, reclaimable %
ekv compact
ekv bench 200000        # throughput benchmark
ekv shell               # interactive mode
```

Use `--dir <path>` or `$EKV_DIR` to choose the data directory.

**Benchmark** (2-core cloud VM, 100-byte values, release build):

```
200000 writes:        ~610,000 ops/s
200000 random reads:  ~660,000 ops/s
```

## Tests

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

- **Unit tests**: CRC-32 against published test vectors; record round-trips; *every single-bit flip* and *every truncation point* of a record is detected as corrupt
- **Integration tests**: overwrite and delete semantics, binary keys, persistence across reopen, reads spanning many segments, compaction (space reclaimed, data intact, survives reopen), torn-write recovery followed by further writes, and dead-byte accounting

## Limitations and next steps

- The keydir must fit in RAM, which is the fundamental Bitcask trade-off. Hint files would speed up startup for large datasets.
- Unix-only for now (uses positional reads from `std::os::unix::fs::FileExt`); Windows would use `seek_read`.
- Single-writer, so it isn't `Sync`. A `RwLock` wrapper or a lock-free reader pool would allow concurrent readers.
- No range index. `scan_prefix` sorts the keydir; an LSM-tree or B-tree would make ordered scans cheap.

## License

MIT
