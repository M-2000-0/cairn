# cairn

[![CI](https://github.com/M-2000-0/cairn/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/M-2000-0/cairn/actions/workflows/ci.yml)

Rust · ~300 lines of library code · no dependencies, no `unsafe`

A crash-safe key-value store built on a checksummed write-ahead log.

**The failure it prevents:** a process that dies mid-write must never come back with a torn record, a silently lost acknowledged write, or an unreadable file. Most toy databases fail this; recovery here is defined as "the longest valid prefix," and that claim is tested against the log byte by byte.

## How it works

Every mutation is appended as:

```
u32 payload_len | u32 crc32(payload) | op | key_len | val_len | key | val
```

- `put`/`delete` append a frame and `fsync` before returning (configurable).
- Recovery replays frames until the first torn or corrupt one, then truncates the log there.
- `snapshot()` writes the map to `snapshot.tmp`, fsyncs, swaps it in, then truncates the WAL. A crash between swap and truncation replays idempotent puts/deletes, so recovery converges either way.

## Design notes

- **Torn and corrupt are different accidents.** A short body means the write never finished — normal after a crash — so recovery truncates and continues. A CRC mismatch or undecodable payload means bytes changed under us, so recovery stops there and reports `corrupt_frame`. The `OpenReport` tells the caller which happened, plus how many bytes were discarded.
- **CRC32 is ten lines of inline code** instead of a crate. The point of the repository is that you can read every byte that decides what survives a crash; a dependency would hide the argument. Same reason there is no `unsafe` anywhere.
- **The snapshot is written to a temp file, fsynced, then renamed.** After the rename but before the WAL truncation, replaying the old WAL is harmless because puts and deletes are idempotent against the snapshot state. Crash at any instant, and reopening converges.
- **`BTreeMap`, not `HashMap`.** Snapshot output is byte-deterministic, so two stores built from the same operations produce identical files, and diffs mean something.
- **Windows cannot rename over an existing file**, so `snapshot()` removes the old snapshot first; a crash in that window is covered by the temp-file check on open.

## Quickstart

```rust
use cairn::Store;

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

Status: passing — 6 tests on CI ([run history](https://github.com/M-2000-0/cairn/actions)).

---

Part of a ten-repo systems portfolio — [M-2000-0](https://github.com/M-2000-0). MIT licensed.
