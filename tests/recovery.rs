use cairn::Store;
use std::fs;
use std::path::PathBuf;

type Entries = Vec<(Vec<u8>, Vec<u8>)>;

fn tempdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cairn-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes `n` puts and records the WAL length after each one, so tests can
/// compute the exact expected state for any truncation offset without
/// duplicating the frame encoder.
fn build(name: &str, n: usize) -> (PathBuf, Vec<u64>, Entries) {
    let dir = tempdir(name);
    let (mut store, _) = Store::open(&dir).unwrap();
    let mut ends = Vec::new();
    let mut ops = Vec::new();
    for i in 0..n {
        let key = format!("key-{:03}", i).into_bytes();
        let value = format!("value-{:03}", i).into_bytes();
        store.put(&key, &value).unwrap();
        ends.push(fs::metadata(dir.join("wal.log")).unwrap().len());
        ops.push((key, value));
    }
    drop(store);
    (dir, ends, ops)
}

fn expected_after(ends: &[u64], cut: u64) -> usize {
    ends.iter().filter(|&&end| end <= cut).count()
}

#[test]
fn put_get_and_reopen() {
    let dir = tempdir("basic");
    {
        let (mut store, _) = Store::open(&dir).unwrap();
        store.put(b"a", b"1").unwrap();
        store.put(b"b", b"2").unwrap();
        assert_eq!(store.get(b"a"), Some(b"1".as_slice()));
        assert_eq!(store.len(), 2);
    }
    let (store, report) = Store::open(&dir).unwrap();
    assert_eq!(store.get(b"a"), Some(b"1".as_slice()));
    assert_eq!(store.get(b"b"), Some(b"2".as_slice()));
    assert_eq!(report.records_replayed, 2);
    assert_eq!(report.truncated_bytes, 0);
    assert!(!report.corrupt_frame);
}

#[test]
fn deletes_persist_across_reopen() {
    let dir = tempdir("delete");
    {
        let (mut store, _) = Store::open(&dir).unwrap();
        store.put(b"a", b"1").unwrap();
        store.put(b"b", b"2").unwrap();
        store.delete(b"a").unwrap();
    }
    let (store, _) = Store::open(&dir).unwrap();
    assert_eq!(store.get(b"a"), None);
    assert_eq!(store.get(b"b"), Some(b"2".as_slice()));
    assert_eq!(store.len(), 1);
}

/// The core durability claim: cutting the log at *every* byte offset
/// recovers a clean prefix, never an error and never a partial record.
#[test]
fn every_byte_offset_is_a_safe_crash_point() {
    let (dir, ends, ops) = build("truncate", 20);
    let full = fs::read(dir.join("wal.log")).unwrap();
    assert!(full.len() > 100, "log too small to be meaningful");

    for cut in 0..=full.len() {
        let case = dir.join(format!("case-{:05}", cut));
        fs::create_dir_all(&case).unwrap();
        fs::write(case.join("wal.log"), &full[..cut]).unwrap();

        let (store, report) = Store::open(&case).unwrap();
        let expected = expected_after(&ends, cut as u64);

        assert_eq!(store.len(), expected, "cut={} expected={}", cut, expected);
        for (key, value) in ops.iter().take(expected) {
            assert_eq!(
                store.get(key),
                Some(value.as_slice()),
                "cut={} key={:?}",
                cut,
                key
            );
        }
        for (key, _) in ops.iter().skip(expected) {
            assert_eq!(store.get(key), None, "cut={} leaked key {:?}", cut, key);
        }
        let valid = if expected == 0 { 0 } else { ends[expected - 1] };
        assert_eq!(
            report.truncated_bytes,
            cut as u64 - valid,
            "cut={} truncated_bytes",
            cut
        );
        assert_eq!(fs::metadata(case.join("wal.log")).unwrap().len(), valid);
    }
}

#[test]
fn corrupt_frame_stops_recovery_at_last_good_boundary() {
    let (dir, ends, ops) = build("flip", 6);
    let mut bytes = fs::read(dir.join("wal.log")).unwrap();

    // Flip a byte inside the payload of the third frame.
    let frame_start = ends[1];
    let flip_at = (frame_start + 8 + 1) as usize;
    bytes[flip_at] ^= 0xFF;
    fs::write(dir.join("wal.log"), &bytes).unwrap();

    let (store, report) = Store::open(&dir).unwrap();
    assert!(report.corrupt_frame);
    assert_eq!(store.len(), 2);
    assert_eq!(store.get(&ops[0].0), Some(ops[0].1.as_slice()));
    assert_eq!(store.get(&ops[1].0), Some(ops[1].1.as_slice()));
    assert_eq!(store.get(&ops[2].0), None);
    assert_eq!(fs::metadata(dir.join("wal.log")).unwrap().len(), ends[1]);
}

#[test]
fn snapshot_compacts_the_log_and_survives_reopen() {
    let dir = tempdir("snapshot");
    {
        let (mut store, _) = Store::open(&dir).unwrap();
        for i in 0..100 {
            store
                .put(format!("k{:03}", i).as_bytes(), b"old")
                .unwrap();
        }
        store.snapshot().unwrap();
        assert_eq!(fs::metadata(dir.join("wal.log")).unwrap().len(), 0);
        for i in 100..110 {
            store
                .put(format!("k{:03}", i).as_bytes(), b"new")
                .unwrap();
        }
    }
    let (store, report) = Store::open(&dir).unwrap();
    assert_eq!(store.len(), 110);
    assert_eq!(report.snapshot_entries, 100);
    assert_eq!(report.records_replayed, 10);
    assert_eq!(store.get(b"k000"), Some(b"old".as_slice()));
    assert_eq!(store.get(b"k105"), Some(b"new".as_slice()));
}

/// A `put` whose frame would exceed the reader's payload limit must be
/// rejected up front. If the writer accepts it, the frame is acknowledged,
/// then `replay` sees `payload_len > MAX_PAYLOAD`, declares the log corrupt
/// and truncates it — a silently discarded write, the exact failure the
/// store exists to prevent.
#[test]
fn oversized_value_is_rejected_not_silently_lost() {
    let dir = tempdir("oversize");
    let (mut store, _) = Store::open(&dir).unwrap();
    store.put(b"ok", b"1").unwrap();

    let huge = vec![0u8; 64 * 1024 * 1024];
    let err = store
        .put(b"big", &huge)
        .expect_err("a value past MAX_PAYLOAD must be rejected, not written");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(store.get(b"big"), None);
    drop(store);

    let (store, report) = Store::open(&dir).unwrap();
    assert!(!report.corrupt_frame, "an earlier good write was reported corrupt");
    assert_eq!(store.get(b"ok"), Some(b"1".as_slice()));
    assert_eq!(store.get(b"big"), None);
}

/// Zero-length keys and values are legal on the wire and must survive both
/// the WAL and a snapshot/compaction round-trip.
#[test]
fn empty_key_and_value_round_trip() {
    let dir = tempdir("empty");
    {
        let (mut store, _) = Store::open(&dir).unwrap();
        store.put(b"", b"empty-key").unwrap();
        store.put(b"empty-value", b"").unwrap();
        store.put(b"both", b"v").unwrap();
        store.delete(b"both").unwrap();
        store.snapshot().unwrap();
    }
    let (store, report) = Store::open(&dir).unwrap();
    assert_eq!(report.snapshot_entries, 2);
    assert_eq!(store.get(b""), Some(b"empty-key".as_slice()));
    assert_eq!(store.get(b"empty-value"), Some(b"".as_slice()));
    assert_eq!(store.get(b"both"), None);
}

#[test]
fn snapshot_overwrites_previous_snapshot_on_windows() {
    let dir = tempdir("resnapshot");
    let (mut store, _) = Store::open(&dir).unwrap();
    store.put(b"a", b"1").unwrap();
    store.snapshot().unwrap();
    store.put(b"a", b"2").unwrap();
    store.put(b"b", b"3").unwrap();
    store.snapshot().unwrap();
    drop(store);

    let (store, _) = Store::open(&dir).unwrap();
    assert_eq!(store.get(b"a"), Some(b"2".as_slice()));
    assert_eq!(store.get(b"b"), Some(b"3".as_slice()));
}
