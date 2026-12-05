# keep

[![CI](https://github.com/M-2000-0/keep/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/M-2000-0/keep/actions/workflows/ci.yml)

A crash-safe key-value store built on a checksummed write-ahead log, in ~400 lines of dependency-free Rust.

**The failure it prevents:** a process that dies mid-write must never come back with a torn record, a silently lost acknowledged write, or an unreadable file. Most toy databases fail this; recovery here is defined as "the longest valid prefix," and that claim is tested against the log byte by byte.

## How it works

Every mutation is appended as:

```
u32 payload_len | u32 crc32(payload) | op | key_len | val_len | key | val
```

- `put`/`delete` append a frame and `fsync` before returning (configurable).
- Recovery replays frames until the first torn or corrupt one, then truncates the log there.
- `snapshot()` writes the map to `snapshot.tmp`, fsyncs, swaps it in, then truncates the WAL. A crash between swap and truncation replays idempotent puts/deletes, so recovery converges either way.

## Quickstart

```rust
use keep::Store;

fn main() -> std::io::Result<()> {
    let (mut db, report) = Store::open("data/")?;
    db.put(b"user:1", b"patricio")?;
    assert_eq!(db.get(b"user:1"), Some(b"patricio".as_slice()));
    println!("replayed {} records", report.records_replayed);
    Ok(())
}
```

## Tests

```sh
cargo test
```

The main test cuts the WAL at **every byte offset** and asserts that reopening succeeds, returns exactly the records that were fully written before the cut, and truncates the file to the last good frame boundary. A second test flips a payload byte and asserts recovery stops at the previous record. There is also a snapshot/compaction round-trip.

## Scope and non-goals

Single process, single writer, one file per store. No compression, no bloom filters, no replication. Those are the next commits, not this one.

Status: passing — 6 tests on CI ([run history](https://github.com/M-2000-0/keep/actions)).

---

Part of a ten-repo systems portfolio — [M-2000-0](https://github.com/M-2000-0). MIT licensed.
