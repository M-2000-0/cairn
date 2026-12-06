use cairn::Store;
use std::fs;
use std::path::PathBuf;

fn tempdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cairn-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes `n` puts and records the WAL length after each one, so tests can
/// compute the exact expected state for any truncation offset without
/// duplicating the frame encoder.
fn build(name: &str, n: usize) -> (PathBuf, Vec<u64>, Vec<(Vec<u8>, Vec<u8>)>) {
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
