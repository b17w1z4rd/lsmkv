//! Write-ahead log. Each frame is `[crc32][len][record]`. On replay a torn
//! or corrupt tail (from a crash mid-write) is detected by length/CRC and
//! truncated, so recovery always yields a clean prefix of acknowledged writes.

use crate::codec::{crc32, decode_record, encode_record, get_u32, put_u32};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub struct Wal {
    path: PathBuf,
    file: File,
    sync: bool,
    bytes: u64,
}

pub type Replayed = Vec<(Vec<u8>, Option<Vec<u8>>)>;

impl Wal {
    /// Opens (or creates) the log and returns the records it contains.
    pub fn open(path: &Path, sync: bool) -> io::Result<(Self, Replayed)> {
        let mut data = Vec::new();
        if path.exists() {
            File::open(path)?.read_to_end(&mut data)?;
        }
        let mut records = Vec::new();
        let mut off = 0usize;
        while off + 8 <= data.len() {
            let crc = get_u32(&data, off);
            let len = get_u32(&data, off + 4) as usize;
            let start = off + 8;
            let Some(end) = start.checked_add(len) else {
                break;
            };
            if end > data.len() || crc32(&data[start..end]) != crc {
                break; // torn or corrupt tail
            }
            match decode_record(&data[start..end], 0) {
                Some((k, v, _)) => records.push((k.to_vec(), v.map(|v| v.to_vec()))),
                None => break,
            }
            off = end;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(false)
            .write(true)
            .truncate(false)
            .open(path)?;
        if (off as u64) < data.len() as u64 {
            file.set_len(off as u64)?; // drop the garbage tail
        }
        let mut wal = Wal {
            path: path.to_path_buf(),
            file,
            sync,
            bytes: off as u64,
        };
        wal.seek_end()?;
        Ok((wal, records))
    }

    fn seek_end(&mut self) -> io::Result<()> {
        use std::io::Seek;
        self.file.seek(io::SeekFrom::End(0))?;
        Ok(())
    }

    pub fn append(&mut self, key: &[u8], value: Option<&[u8]>) -> io::Result<()> {
        let mut rec = Vec::with_capacity(key.len() + value.map_or(0, |v| v.len()) + 8);
        encode_record(&mut rec, key, value);
        let mut frame = Vec::with_capacity(rec.len() + 8);
        put_u32(&mut frame, crc32(&rec));
        put_u32(&mut frame, rec.len() as u32);
        frame.extend_from_slice(&rec);
        self.file.write_all(&frame)?;
        if self.sync {
            self.file.sync_data()?;
        }
        self.bytes += frame.len() as u64;
        Ok(())
    }

    /// Discards all records (called after the memtable is flushed to an SSTable).
    pub fn reset(&mut self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.sync_all()?;
        self.seek_end()?;
        self.bytes = 0;
        Ok(())
    }

    pub fn len_bytes(&self) -> u64 {
        self.bytes
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}
