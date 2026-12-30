use cairn::Store;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

fn tempdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "cairn-adv-{}-{}-{}",
        name,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Small deterministic PRNG (xorshift64*) so failures are reproducible.
fn xs64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545F4914F6CDD1D)
}

fn model_from_store(store: &Store, keys: &[Vec<u8>]) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut m = BTreeMap::new();
    for k in keys {
        if let Some(v) = store.get(k) {
            m.insert(k.clone(), v.to_vec());
        }
    }
    m
}

#[test]
fn bit_flips_are_detected_without_phantom_records() {
    let dir = tempdir("bitflip");
    let (mut store, _) = Store::open(&dir).unwrap();
    store.put(b"a", b"one").unwrap();
    store.put(b"b", b"two").unwrap();
    store.put(b"c", b"three").unwrap();
    drop(store);

    let original = fs::read(dir.join("wal.log")).unwrap();
    // Flip one bit at every byte position. Recovery must never panic and must
    // never return a value that was not part of the valid prefix.
    for i in 0..original.len() {
        for bit in 0..8u8 {
            let mut corrupt = original.clone();
            corrupt[i] ^= 1u8 << bit;
            let case = dir.join(format!("case-{}-{}", i, bit));
            fs::create_dir_all(&case).unwrap();
            fs::write(case.join("wal.log"), &corrupt).unwrap();

            let (store, report) = Store::open(&case).unwrap();
            // Only the original three keys may exist.
            for (k, v) in [(b"a".as_slice(), b"one".as_slice()), (b"b".as_slice(), b"two".as_slice()), (b"c".as_slice(), b"three".as_slice())] {
                if let Some(got) = store.get(k) {
                    assert_eq!(got, v, "corrupted value at byte {} bit {}", i, bit);
                }
            }
            // Never expose unknown keys.
            assert!(store.len() <= 3);
            // If bytes were discarded or state changed, file should be truncated to valid boundary.
            let on_disk = fs::metadata(case.join("wal.log")).unwrap().len();
            assert!(on_disk <= original.len() as u64);
            // Truncated bytes must be consistent with file size.
            assert_eq!(report.truncated_bytes, original.len() as u64 - on_disk);
        }
    }
}

#[test]
fn compaction_crash_cases_converge() {
    let dir = tempdir("compact-crash");
    let (mut store, _) = Store::open(&dir).unwrap();
    for i in 0..50 {
        store.put(format!("k{:02}", i).as_bytes(), b"old").unwrap();
    }
    store.snapshot().unwrap();
    for i in 25..60 {
        store.put(format!("k{:02}", i).as_bytes(), b"new").unwrap();
    }
    // Capture post-snapshot WAL (contains idempotent updates) before simulating crashes.
    let wal = fs::read(dir.join("wal.log")).unwrap();
    let snap = fs::read(dir.join("snapshot")).unwrap();
    drop(store);

    // Case 1: complete temp snapshot left behind, no active snapshot, WAL intact.
    let case1 = dir.join("case1");
    fs::create_dir_all(&case1).unwrap();
    fs::write(case1.join("snapshot.tmp"), &snap).unwrap();
    fs::write(case1.join("wal.log"), &wal).unwrap();
    let (s1, r1) = Store::open(&case1).unwrap();
    assert_eq!(s1.get(b"k00"), Some(b"old".as_slice()));
    assert_eq!(s1.get(b"k30"), Some(b"new".as_slice()));
    assert_eq!(s1.get(b"k59"), Some(b"new".as_slice()));
    assert_eq!(s1.len(), 60);
    assert!(r1.snapshot_entries >= 50);

    // Case 2: snapshot committed, WAL still contains records that must be replayed idempotently.
    let case2 = dir.join("case2");
    fs::create_dir_all(&case2).unwrap();
    fs::write(case2.join("snapshot"), &snap).unwrap();
    fs::write(case2.join("wal.log"), &wal).unwrap();
    let (s2, _r2) = Store::open(&case2).unwrap();
    assert_eq!(s2.get(b"k00"), Some(b"old".as_slice()));
    assert_eq!(s2.get(b"k30"), Some(b"new".as_slice()));
    assert_eq!(s2.get(b"k59"), Some(b"new".as_slice()));
    assert_eq!(s2.len(), 60);

    // Case 3: snapshot committed and WAL truncated (normal post-compaction state).
    let case3 = dir.join("case3");
    fs::create_dir_all(&case3).unwrap();
    fs::write(case3.join("snapshot"), &snap).unwrap();
    fs::write(case3.join("wal.log"), &[]).unwrap();
    let (s3, r3) = Store::open(&case3).unwrap();
    assert_eq!(s3.get(b"k00"), Some(b"old".as_slice()));
    assert_eq!(s3.get(b"k49"), Some(b"old".as_slice()));
    assert_eq!(s3.get(b"k50"), None); // post-snapshot writes were only in WAL
    assert_eq!(r3.records_replayed, 0);
    assert_eq!(s3.len(), 50);
}

#[test]
fn differential_random_ops_match_model() {
    let dir = tempdir("diff");
    let (mut store, _) = Store::open(&dir).unwrap();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut keys: Vec<Vec<u8>> = (0..32).map(|i| format!("k{:02}", i).into_bytes()).collect();
    let mut rng: u64 = 0xC0FFEE1234u64;

    for step in 0..400u32 {
        let op = xs64(&mut rng) % 5;
        let key = keys[(xs64(&mut rng) as usize) % keys.len()].clone();
        match op {
            0 | 1 | 2 => {
                let val = format!("v-{}-{}", step, xs64(&mut rng)).into_bytes();
                store.put(&key, &val).unwrap();
                model.insert(key.clone(), val);
            }
            3 => {
                store.delete(&key).unwrap();
                model.remove(&key);
            }
            _ => {
                store.snapshot().unwrap();
            }
        }

        // Invariant: every model key matches store, and no extra keys are visible.
        for (k, v) in &model {
            assert_eq!(store.get(k), Some(v.as_slice()), "step {}", step);
        }
        let store_view = model_from_store(&store, &keys);
        assert_eq!(store_view, model, "step {}", step);

        // Periodic reopen/crash-safety check.
        if step % 50 == 0 {
            drop(store);
            let (reopened, report) = Store::open(&dir).unwrap();
            assert!(!report.corrupt_frame, "unexpected corruption at step {}", step);
            for (k, v) in &model {
                assert_eq!(reopened.get(k), Some(v.as_slice()), "reopen step {}", step);
            }
            store = reopened;
        }
    }
}

#[test]
fn trailing_garbage_never_creates_phantom_records() {
    let dir = tempdir("garbage");
    let (mut store, _) = Store::open(&dir).unwrap();
    store.put(b"a", b"1").unwrap();
    store.put(b"b", b"2").unwrap();
    drop(store);

    let original = fs::read(dir.join("wal.log")).unwrap();
    for tail in [vec![0u8], vec![0xFF], vec![1, 2, 3, 4, 5], vec![0u8; 64]] {
        let case = dir.join(format!("tail-{}", tail.len()));
        fs::create_dir_all(&case).unwrap();
        let mut bytes = original.clone();
        bytes.extend_from_slice(&tail);
        fs::write(case.join("wal.log"), &bytes).unwrap();

        let (store, report) = Store::open(&case).unwrap();
        assert_eq!(store.get(b"a"), Some(b"1".as_slice()));
        assert_eq!(store.get(b"b"), Some(b"2".as_slice()));
        assert_eq!(store.len(), 2);
        assert!(report.truncated_bytes > 0);
        // File should be trimmed back to valid prefix.
        assert_eq!(fs::metadata(case.join("wal.log")).unwrap().len() as usize, original.len());
    }
}
