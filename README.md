# cairn

[![CI](https://github.com/M-2000-0/cairn/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/M-2000-0/cairn/actions/workflows/ci.yml)

Rust · ~250 lines of library code · zero dependencies · no `unsafe`

`cairn` is a small embedded key-value store that survives being killed at any
instant. Every mutation reaches a checksummed write-ahead log before the call
returns, and reopening a store that died mid-write hands back the longest prefix
of writes that actually completed: no half-written record, and no value that was
reported as saved but quietly vanished.

## Scope (30-second read)

| | |
|---|---|
| **Guarantees** | A mutation is reported as saved only after its frame is appended and `sync_data` completes (default durable mode). Recovery returns the longest valid frame prefix; torn tails are discarded, and checksum/decode failures stop replay at the last trusted boundary (`OpenReport` makes this explicit). |
| **Assumes** | Single process, single writer, one store directory. Filesystem honors append ordering and atomic rename semantics as used by the snapshot protocol; durability depends on the underlying storage honoring fsync. |
| **Non-goals** | No multi-process concurrency, replication, transactions, compression, bloom filters, or repair of genuinely corrupted bytes. CRC-32 detects accidental corruption/torn writes; it is not a cryptographic integrity guarantee. |

## How a write reaches disk

Each mutation is one frame:

```
+-------------+----------------+------------------------------------------+
| payload_len | crc32(payload) | payload                                   |
| u32 (LE)    | u32 (LE)       | u8 op | u16 key_len | u32 val_len | k | v |
+-------------+----------------+------------------------------------------+
```

`op` is `1` for put and `2` for delete, and `payload_len` counts the payload
only — the two leading words are the fixed 8-byte header. Everything is
little-endian.

A put or delete is a single `write_all` of one frame followed by `sync_data`
(the sync is on by default; `set_durable(false)` trades it away). A crash can
therefore only ever find a frame fully present or partly present, so recovery
walks frames from the start and stops at the first one it cannot trust.

## Picking apart the two failure modes

The reason recovery stopped is worth knowing, so `Store::open` returns it in an
`OpenReport`:

- **Torn** — the header is there but the body is short. That is the ordinary
  signature of a crash mid-write, so recovery drops the partial frame and keeps
  the rest. `corrupt_frame` is `false`.
- **Corrupt** — the length is nonsensical, the checksum fails, or the payload
  will not decode. Bytes changed underneath the store, so recovery stops there
  rather than guess. `corrupt_frame` is `true`.

In both cases the file is trimmed back to the last good frame boundary and
`truncated_bytes` reports how much was discarded. A frame whose payload would
exceed `MAX_PAYLOAD` (64 MiB) is refused at the writer, so an oversized `put`
fails loudly at the call site instead of poisoning the log on the next open.

## Compaction

`snapshot()` writes the map to `snapshot.tmp`, fsyncs it, renames it over
`snapshot`, and only then truncates the log. The ordering is the whole trick: a
crash after the rename but before the truncation merely replays WAL records that
are idempotent puts and deletes against the snapshot, so reopening converges to
one state either way. If the rename never happened, the complete temp file is
adopted on the next open.

The map is a `BTreeMap`, not a `HashMap`, so snapshot bytes are deterministic:
two stores fed the same operations produce byte-identical files.

## What it deliberately is not

One process, one writer, one directory per store. No compression, no bloom
filters, no replication, and no attempt to repair genuinely corrupted bytes —
recovery preserves a prefix, it does not perform miracles. Because Windows
cannot rename onto an existing file, the snapshot path removes the old file
first; the temp-file check on open covers that window. CRC-32 is a few lines of
inline code instead of a crate, on purpose: the entire point is that every byte
deciding what survives a crash fits in one read.

## Using it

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

## Testing the durability claim

```sh
cargo test
```

Eight tests, no fixtures on disk. The heavy one writes a log and then reopens it
truncated at *every* byte offset, checking the recovered map, the reported
truncation length, and the final file size each time — the crash-safety promise
swept across the whole file rather than a few hand-picked points. The rest
flip a payload byte to force the corrupt path, round-trip a snapshot through
compaction, push a value past the payload limit and require a clean error
instead of data loss, and exercise zero-length keys and values.

Proof artifacts: [CI runs](https://github.com/M-2000-0/cairn/actions/workflows/ci.yml) · [tests](https://github.com/M-2000-0/cairn/tree/main/tests) · [src](https://github.com/M-2000-0/cairn/tree/main/src).

## License

MIT — see [LICENSE](LICENSE).
