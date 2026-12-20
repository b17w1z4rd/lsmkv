//! Immutable sorted string tables.
//!
//! ```text
//! +-----------+-----------+-----+-------+-------+--------+
//! | block 0   | block 1   | ... | index | bloom | footer |
//! +-----------+-----------+-----+-------+-------+--------+
//! block  : records (see codec::encode_record), ~block_size bytes
//! index  : count, then per block: first_key_len, first_key, offset, len, crc32
//! footer : index_off, index_len, bloom_off, bloom_len, entries, magic (6 x u64)
//! ```
//!
//! Only the index and bloom filter live in memory; data blocks are read on
//! demand with positional reads and verified against their CRC.

use crate::bloom::Bloom;
use crate::codec::*;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

const MAGIC: u64 = 0x4C53_4D4B_5653_5354; // "LSMKVSST"
const FOOTER_LEN: usize = 48;

#[derive(Debug, Clone)]
struct BlockHandle {
    first_key: Vec<u8>,
    offset: u64,
    len: u32,
    crc: u32,
}

pub struct SsTable {
    pub id: u64,
    path: PathBuf,
    file: File,
    index: Vec<BlockHandle>,
    bloom: Bloom,
    pub entries: u64,
    pub min_key: Vec<u8>,
    pub max_key: Vec<u8>,
    pub file_size: u64,
}

fn corrupt(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

pub struct SsTableBuilder {
    w: BufWriter<File>,
    path: PathBuf,
    block: Vec<u8>,
    block_first: Option<Vec<u8>>,
    block_size: usize,
    index: Vec<BlockHandle>,
    keys: Vec<Vec<u8>>,
    offset: u64,
    last_key: Option<Vec<u8>>,
    bloom_fp: f64,
}

impl SsTableBuilder {
    pub fn create(path: &Path, block_size: usize, bloom_fp: f64) -> io::Result<Self> {
        Ok(SsTableBuilder {
            w: BufWriter::new(File::create(path)?),
            path: path.to_path_buf(),
            block: Vec::with_capacity(block_size * 2),
            block_first: None,
            block_size,
            index: Vec::new(),
            keys: Vec::new(),
            offset: 0,
            last_key: None,
            bloom_fp,
        })
    }

    /// Keys must be added in strictly increasing order.
    pub fn add(&mut self, key: &[u8], value: Option<&[u8]>) -> io::Result<()> {
        if let Some(last) = &self.last_key {
            assert!(
                key > last.as_slice(),
                "sstable keys must be strictly increasing"
            );
        }
        if self.block_first.is_none() {
            self.block_first = Some(key.to_vec());
        }
        encode_record(&mut self.block, key, value);
        self.keys.push(key.to_vec());
        self.last_key = Some(key.to_vec());
        if self.block.len() >= self.block_size {
            self.finish_block()?;
        }
        Ok(())
    }

    pub fn estimated_size(&self) -> u64 {
        self.offset + self.block.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    fn finish_block(&mut self) -> io::Result<()> {
        if self.block.is_empty() {
            return Ok(());
        }
        self.w.write_all(&self.block)?;
        self.index.push(BlockHandle {
            first_key: self.block_first.take().unwrap(),
            offset: self.offset,
            len: self.block.len() as u32,
            crc: crc32(&self.block),
        });
        self.offset += self.block.len() as u64;
        self.block.clear();
        Ok(())
    }

    pub fn finish(mut self, id: u64) -> io::Result<SsTable> {
        self.finish_block()?;
        let mut bloom = Bloom::new(self.keys.len(), self.bloom_fp);
        for k in &self.keys {
            bloom.insert(k);
        }
        let mut idx = Vec::new();
        put_u32(&mut idx, self.index.len() as u32);
        for h in &self.index {
            put_u32(&mut idx, h.first_key.len() as u32);
            idx.extend_from_slice(&h.first_key);
            put_u64(&mut idx, h.offset);
            put_u32(&mut idx, h.len);
            put_u32(&mut idx, h.crc);
        }
        let mut bl = Vec::new();
        bloom.encode(&mut bl);
        let index_off = self.offset;
        let bloom_off = index_off + idx.len() as u64;
        let mut footer = Vec::with_capacity(FOOTER_LEN);
        for v in [
            index_off,
            idx.len() as u64,
            bloom_off,
            bl.len() as u64,
            self.keys.len() as u64,
            MAGIC,
        ] {
            put_u64(&mut footer, v);
        }
        self.w.write_all(&idx)?;
        self.w.write_all(&bl)?;
        self.w.write_all(&footer)?;
        self.w.flush()?;
        self.w.get_ref().sync_all()?;
        drop(self.w);
        SsTable::open(&self.path, id)
    }
}

impl SsTable {
    pub fn open(path: &Path, id: u64) -> io::Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        if size < FOOTER_LEN as u64 {
            return Err(corrupt("sstable too small"));
        }
        let mut footer = [0u8; FOOTER_LEN];
        file.read_exact_at(&mut footer, size - FOOTER_LEN as u64)?;
        let f: Vec<u64> = (0..6).map(|i| get_u64(&footer, i * 8)).collect();
        let (index_off, index_len, bloom_off, bloom_len, entries, magic) =
            (f[0], f[1], f[2], f[3], f[4], f[5]);
        if magic != MAGIC || bloom_off + bloom_len + FOOTER_LEN as u64 != size {
            return Err(corrupt("bad sstable footer"));
        }
        let mut idx = vec![0u8; index_len as usize];
        file.read_exact_at(&mut idx, index_off)?;
        let mut bl = vec![0u8; bloom_len as usize];
        file.read_exact_at(&mut bl, bloom_off)?;
        let bloom = Bloom::decode(&bl).ok_or_else(|| corrupt("bad bloom filter"))?;

        let n = get_u32(&idx, 0) as usize;
        let mut off = 4;
        let mut index = Vec::with_capacity(n);
        for _ in 0..n {
            let kl = get_u32(&idx, off) as usize;
            off += 4;
            let first_key = idx[off..off + kl].to_vec();
            off += kl;
            let offset = get_u64(&idx, off);
            let len = get_u32(&idx, off + 8);
            let crc = get_u32(&idx, off + 12);
            off += 16;
            index.push(BlockHandle {
                first_key,
                offset,
                len,
                crc,
            });
        }
        let mut t = SsTable {
            id,
            path: path.to_path_buf(),
            file,
            index,
            bloom,
            entries,
            min_key: Vec::new(),
            max_key: Vec::new(),
            file_size: size,
        };
        if let Some(first) = t.index.first() {
            t.min_key = first.first_key.clone();
            let last_block = t.read_block(t.index.len() - 1)?;
            let mut o = 0;
            while let Some((k, _, next)) = decode_record(&last_block, o) {
                t.max_key = k.to_vec();
                o = next;
            }
        }
        Ok(t)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read_block(&self, i: usize) -> io::Result<Vec<u8>> {
        let h = &self.index[i];
        let mut buf = vec![0u8; h.len as usize];
        self.file.read_exact_at(&mut buf, h.offset)?;
        if crc32(&buf) != h.crc {
            return Err(corrupt(&format!(
                "checksum mismatch in {} block {i}",
                self.path.display()
            )));
        }
        Ok(buf)
    }

    /// Returns `Some(Some(v))` for a value, `Some(None)` for a tombstone and
    /// `None` when the key is not in this table.
    pub fn get(&self, key: &[u8]) -> io::Result<Option<Option<Vec<u8>>>> {
        if self.index.is_empty() || key < self.min_key.as_slice() || key > self.max_key.as_slice() {
            return Ok(None);
        }
        if !self.bloom.may_contain(key) {
            return Ok(None);
        }
        // last block whose first key <= key
        let i = self
            .index
            .partition_point(|h| h.first_key.as_slice() <= key);
        if i == 0 {
            return Ok(None);
        }
        let block = self.read_block(i - 1)?;
        let mut off = 0;
        while let Some((k, v, next)) = decode_record(&block, off) {
            match k.cmp(key) {
                std::cmp::Ordering::Equal => return Ok(Some(v.map(|v| v.to_vec()))),
                std::cmp::Ordering::Greater => break,
                _ => off = next,
            }
        }
        Ok(None)
    }

    pub fn overlaps(&self, lo: &[u8], hi: &[u8]) -> bool {
        !(self.max_key.as_slice() < lo || self.min_key.as_slice() > hi)
    }

    /// Iterates entries with key >= `start`.
    pub fn iter_from(&self, start: &[u8]) -> SsTableIter<'_> {
        let i = self
            .index
            .partition_point(|h| h.first_key.as_slice() <= start);
        SsTableIter {
            table: self,
            block_idx: i.saturating_sub(1),
            block: None,
            off: 0,
            start: start.to_vec(),
        }
    }
}

pub struct SsTableIter<'a> {
    table: &'a SsTable,
    block_idx: usize,
    block: Option<Vec<u8>>,
    off: usize,
    start: Vec<u8>,
}

impl Iterator for SsTableIter<'_> {
    type Item = io::Result<(Vec<u8>, Option<Vec<u8>>)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.block.is_none() {
                if self.block_idx >= self.table.index.len() {
                    return None;
                }
                match self.table.read_block(self.block_idx) {
                    Ok(b) => self.block = Some(b),
                    Err(e) => {
                        self.block_idx = usize::MAX;
                        return Some(Err(e));
                    }
                }
                self.off = 0;
            }
            let block = self.block.as_ref().unwrap();
            match decode_record(block, self.off) {
                Some((k, v, next)) => {
                    self.off = next;
                    if k < self.start.as_slice() {
                        continue;
                    }
                    return Some(Ok((k.to_vec(), v.map(|v| v.to_vec()))));
                }
                None => {
                    self.block = None;
                    self.block_idx += 1;
                }
            }
        }
    }
}
