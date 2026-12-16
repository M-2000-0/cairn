//! cairn: a single-process, crash-safe key-value store.
//!
//! Frame format (little-endian):
//!
//! ```text
//! u32 payload_len | u32 crc32(payload) | payload
//! payload: u8 op (1=put, 2=delete) | u16 key_len | u32 val_len | key | val
//! ```
//!
//! Recovery stops at the first frame that is torn (header present, body
//! incomplete) or corrupt (CRC mismatch or undecodable payload), then
//! truncates the log to the last valid byte. That makes every byte offset
//! in the log a safe crash point: reopening always yields the longest
//! valid prefix of acknowledged records.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const HEADER: usize = 8;
const OP_PUT: u8 = 1;
const OP_DEL: u8 = 2;
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;
const SNAP_MAGIC: &[u8] = b"CAIRN1\n";

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[derive(Debug, Default, Clone, Copy)]
pub struct OpenReport {
    /// Records replayed from the WAL after the snapshot was loaded.
    pub records_replayed: u64,
    /// Bytes discarded from the tail of the WAL (torn or corrupt).
    pub truncated_bytes: u64,
    /// True when recovery stopped on a checksum or format error,
    /// false when it stopped on a clean but incomplete tail.
    pub corrupt_frame: bool,
    /// Number of live keys loaded from the snapshot file.
    pub snapshot_entries: usize,
}

pub struct Store {
    dir: PathBuf,
    wal: File,
    map: BTreeMap<Vec<u8>, Vec<u8>>,
    durable: bool,
    records: u64,
}

impl Store {
    pub fn open<P: AsRef<Path>>(dir: P) -> io::Result<(Store, OpenReport)> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        let mut report = OpenReport::default();
        let mut map = BTreeMap::new();

        let snap = dir.join("snapshot");
        let tmp = dir.join("snapshot.tmp");
        // A crash between writing snapshot.tmp and renaming it leaves a
        // complete, fsynced temp file. Prefer it over a missing snapshot.
        if tmp.exists() && !snap.exists() {
            fs::rename(&tmp, &snap)?;
        }
        if snap.exists() {
            let bytes = fs::read(&snap)?;
            decode_snapshot(&bytes, &mut map)?;
            report.snapshot_entries = map.len();
        }

        let wal_path = dir.join("wal.log");
        let data = if wal_path.exists() {
            fs::read(&wal_path)?
        } else {
            Vec::new()
        };
        let (valid, corrupt, records) = replay(&data, &mut map);
        report.records_replayed = records;
        report.corrupt_frame = corrupt;
        report.truncated_bytes = (data.len() - valid) as u64;

        let mut wal = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&wal_path)?;
        if valid < data.len() {
            wal.set_len(valid as u64)?;
        }
        wal.seek(SeekFrom::End(0))?;

        Ok((
            Store {
                dir,
                wal,
                map,
                durable: true,
                records,
            },
            report,
        ))
    }

    /// Fsync every write (default). Disabling trades durability for speed.
    pub fn set_durable(&mut self, durable: bool) {
        self.durable = durable;
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        self.append(OP_PUT, key, value)?;
        self.map.insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    pub fn delete(&mut self, key: &[u8]) -> io::Result<()> {
        self.append(OP_DEL, key, &[])?;
        self.map.remove(key);
        Ok(())
    }

    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.map.get(key).map(|v| v.as_slice())
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn records_written(&self) -> u64 {
        self.records
    }

    /// Write the current map to a snapshot, fsync it, swap it in, then
    /// truncate the WAL. A crash before the swap leaves the WAL intact;
    /// a crash after it replays WAL records that are idempotent puts and
    /// deletes, so recovery converges either way.
    pub fn snapshot(&mut self) -> io::Result<()> {
        let tmp = self.dir.join("snapshot.tmp");
        let snap = self.dir.join("snapshot");
        {
            let mut file = File::create(&tmp)?;
            file.write_all(SNAP_MAGIC)?;
            for (key, value) in &self.map {
                file.write_all(&(key.len() as u32).to_le_bytes())?;
                file.write_all(&(value.len() as u32).to_le_bytes())?;
                file.write_all(key)?;
                file.write_all(value)?;
            }
            file.flush()?;
            file.sync_all()?;
        }
        // Windows rename does not replace an existing file.
        if snap.exists() {
            fs::remove_file(&snap)?;
        }
        fs::rename(&tmp, &snap)?;
        self.wal.set_len(0)?;
        self.wal.seek(SeekFrom::Start(0))?;
        self.wal.sync_all()?;
        self.records = 0;
        Ok(())
    }

    fn append(&mut self, op: u8, key: &[u8], value: &[u8]) -> io::Result<()> {
        if key.len() > u16::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "key too long"));
        }
        // `replay` rejects any frame whose payload exceeds MAX_PAYLOAD as
        // corrupt, so refusing it here keeps an acknowledged write from being
        // silently dropped (and the whole log declared corrupt) on reopen.
        // This also bounds the u32 length prefix written below.
        if 7 + key.len() + value.len() > MAX_PAYLOAD {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "record too long"));
        }
        let mut payload = Vec::with_capacity(7 + key.len() + value.len());
        payload.push(op);
        payload.extend_from_slice(&(key.len() as u16).to_le_bytes());
        payload.extend_from_slice(&(value.len() as u32).to_le_bytes());
        payload.extend_from_slice(key);
        payload.extend_from_slice(value);

        let mut frame = Vec::with_capacity(HEADER + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&crc32(&payload).to_le_bytes());
        frame.extend_from_slice(&payload);

        self.wal.write_all(&frame)?;
        self.wal.flush()?;
        if self.durable {
            self.wal.sync_data()?;
        }
        self.records += 1;
        Ok(())
    }
}

fn decode_snapshot(bytes: &[u8], map: &mut BTreeMap<Vec<u8>, Vec<u8>>) -> io::Result<()> {
    if !bytes.starts_with(SNAP_MAGIC) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bad snapshot magic",
        ));
    }
    let mut pos = SNAP_MAGIC.len();
    while pos < bytes.len() {
        if pos + 8 > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "torn snapshot entry",
            ));
        }
        let klen =
            u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let vlen = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if pos + klen + vlen > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "torn snapshot entry",
            ));
        }
        let key = bytes[pos..pos + klen].to_vec();
        pos += klen;
        let value = bytes[pos..pos + vlen].to_vec();
        pos += vlen;
        map.insert(key, value);
    }
    Ok(())
}

/// Returns (valid_bytes, corrupt, records_applied).
fn replay(data: &[u8], map: &mut BTreeMap<Vec<u8>, Vec<u8>>) -> (usize, bool, u64) {
    let mut pos = 0usize;
    let mut records = 0u64;

    while pos + HEADER <= data.len() {
        let len = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
            as usize;
        let want_crc =
            u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
        let start = pos + HEADER;

        if len == 0 || len > MAX_PAYLOAD {
            return (pos, true, records);
        }
        if start + len > data.len() {
            // Torn tail: the frame was never fully written.
            break;
        }
        let payload = &data[start..start + len];
        if crc32(payload) != want_crc {
            return (pos, true, records);
        }
        match decode_payload(payload) {
            Some((op, key, value)) => {
                if op == OP_DEL {
                    map.remove(&key);
                } else {
                    map.insert(key, value);
                }
                records += 1;
            }
            None => return (pos, true, records),
        }
        pos = start + len;
    }
    (pos, false, records)
}

fn decode_payload(payload: &[u8]) -> Option<(u8, Vec<u8>, Vec<u8>)> {
    if payload.len() < 7 {
        return None;
    }
    let op = payload[0];
    let klen = u16::from_le_bytes([payload[1], payload[2]]) as usize;
    let vlen =
        u32::from_le_bytes([payload[3], payload[4], payload[5], payload[6]]) as usize;
    if payload.len() != 7 + klen + vlen {
        return None;
    }
    if op == OP_DEL && vlen != 0 {
        return None;
    }
    if op != OP_PUT && op != OP_DEL {
        return None;
    }
    let key = payload[7..7 + klen].to_vec();
    let value = payload[7 + klen..].to_vec();
    Some((op, key, value))
}
