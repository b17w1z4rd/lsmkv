//! # lsmkv
//!
//! A log-structured merge-tree key-value storage engine.
//!
//! * **Write path:** append to the WAL, insert into the in-memory memtable;
//!   when the memtable exceeds `memtable_bytes` it is flushed to a new L0
//!   SSTable and the WAL is reset.
//! * **Read path:** memtable → L0 tables (newest first) → L1 (binary search
//!   by key range). Bloom filters skip tables that cannot contain the key.
//! * **Compaction:** once L0 holds `l0_compaction_trigger` tables, all of L0
//!   and the overlapping L1 tables are k-way merged into new non-overlapping
//!   L1 tables. L1 is the bottom level, so tombstones are dropped there.
//! * **Durability:** the MANIFEST (list of live tables) is rewritten
//!   atomically via write-temp + fsync + rename; obsolete files are removed
//!   only after the new manifest is durable.

pub mod bloom;
pub mod codec;
pub mod merge;
pub mod sstable;
pub mod wal;

use merge::{MergeIter, Source};
use sstable::{SsTable, SsTableBuilder};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wal::Wal;

#[derive(Debug, Clone)]
pub struct Options {
    pub memtable_bytes: usize,
    pub l0_compaction_trigger: usize,
    pub block_size: usize,
    pub target_file_size: u64,
    pub bloom_fp: f64,
    pub sync_writes: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            memtable_bytes: 4 << 20,
            l0_compaction_trigger: 4,
            block_size: 4096,
            target_file_size: 8 << 20,
            bloom_fp: 0.01,
            sync_writes: false,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub flushes: u64,
    pub compactions: u64,
    pub table_probes: u64,
}

pub struct Db {
    dir: PathBuf,
    opts: Options,
    mem: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    mem_bytes: usize,
    wal: Wal,
    l0: Vec<Arc<SsTable>>, // newest first
    l1: Vec<Arc<SsTable>>, // sorted by min_key, non-overlapping
    next_id: u64,
    pub stats: Stats,
}

fn table_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:08}.sst"))
}

impl Db {
    pub fn open<P: AsRef<Path>>(dir: P, opts: Options) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let mut l0 = Vec::new();
        let mut l1 = Vec::new();
        let mut next_id = 1;
        let manifest = dir.join("MANIFEST");
        if manifest.exists() {
            for line in fs::read_to_string(&manifest)?.lines() {
                let mut parts = line.split_whitespace();
                match (
                    parts.next(),
                    parts.next().and_then(|s| s.parse::<u64>().ok()),
                ) {
                    (Some("next"), Some(n)) => next_id = n,
                    (Some("L0"), Some(id)) => {
                        l0.push(Arc::new(SsTable::open(&table_path(&dir, id), id)?))
                    }
                    (Some("L1"), Some(id)) => {
                        l1.push(Arc::new(SsTable::open(&table_path(&dir, id), id)?))
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("bad manifest line: {line}"),
                        ))
                    }
                }
            }
        }
        // Remove orphaned tables left behind by a crash mid-flush/compaction.
        let live: std::collections::HashSet<u64> =
            l0.iter().chain(l1.iter()).map(|t| t.id).collect();
        for entry in fs::read_dir(&dir)? {
            let p = entry?.path();
            if p.extension().is_some_and(|e| e == "sst") {
                if let Some(id) = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    if !live.contains(&id) {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }
        let (wal, records) = Wal::open(&dir.join("wal.log"), opts.sync_writes)?;
        let mut db = Db {
            dir,
            opts,
            mem: BTreeMap::new(),
            mem_bytes: 0,
            wal,
            l0,
            l1,
            next_id,
            stats: Stats::default(),
        };
        for (k, v) in records {
            db.mem_insert(k, v);
        }
        Ok(db)
    }

    fn mem_insert(&mut self, k: Vec<u8>, v: Option<Vec<u8>>) {
        self.mem_bytes += k.len() + v.as_ref().map_or(0, |v| v.len()) + 32;
        self.mem.insert(k, v);
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        self.write(key, Some(value))
    }

    pub fn delete(&mut self, key: &[u8]) -> io::Result<()> {
        self.write(key, None)
    }

    fn write(&mut self, key: &[u8], value: Option<&[u8]>) -> io::Result<()> {
        assert!(key.len() < u32::MAX as usize && value.is_none_or(|v| v.len() < u32::MAX as usize));
        self.wal.append(key, value)?;
        self.mem_insert(key.to_vec(), value.map(|v| v.to_vec()));
        if self.mem_bytes >= self.opts.memtable_bytes {
            self.flush()?;
        }
        Ok(())
    }

    pub fn get(&mut self, key: &[u8]) -> io::Result<Option<Vec<u8>>> {
        if let Some(v) = self.mem.get(key) {
            return Ok(v.clone());
        }
        for t in &self.l0 {
            self.stats.table_probes += 1;
            if let Some(v) = t.get(key)? {
                return Ok(v);
            }
        }
        let i = self.l1.partition_point(|t| t.max_key.as_slice() < key);
        if let Some(t) = self.l1.get(i) {
            if t.min_key.as_slice() <= key {
                self.stats.table_probes += 1;
                if let Some(v) = t.get(key)? {
                    return Ok(v);
                }
            }
        }
        Ok(None)
    }

    /// Returns live key/value pairs with `start <= key < end` in order.
    pub fn scan(&self, start: &[u8], end: &[u8]) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut sources: Vec<Source> = Vec::new();
        let mem: Vec<io::Result<merge::Item>> = self
            .mem
            .range::<[u8], _>((Bound::Included(start), Bound::Excluded(end)))
            .map(|(k, v)| Ok((k.clone(), v.clone())))
            .collect();
        sources.push(Box::new(mem.into_iter()));
        for t in &self.l0 {
            sources.push(Box::new(t.iter_from(start)));
        }
        let l1: Vec<&Arc<SsTable>> = self
            .l1
            .iter()
            .filter(|t| t.max_key.as_slice() >= start)
            .collect();
        sources.push(Box::new(
            l1.into_iter().flat_map(move |t| t.iter_from(start)),
        ));
        let mut out = Vec::new();
        for item in MergeIter::new(sources) {
            let (k, v) = item?;
            if k.as_slice() >= end {
                break;
            }
            if let Some(v) = v {
                out.push((k, v));
            }
        }
        Ok(out)
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn write_manifest(&self) -> io::Result<()> {
        let tmp = self.dir.join("MANIFEST.tmp");
        let mut f = fs::File::create(&tmp)?;
        writeln!(f, "next {}", self.next_id)?;
        for t in &self.l0 {
            writeln!(f, "L0 {}", t.id)?;
        }
        for t in &self.l1 {
            writeln!(f, "L1 {}", t.id)?;
        }
        f.sync_all()?;
        fs::rename(&tmp, self.dir.join("MANIFEST"))?;
        fs::File::open(&self.dir)?.sync_all()
    }

    /// Writes the memtable to a new L0 table.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.mem.is_empty() {
            return Ok(());
        }
        let id = self.alloc_id();
        let mut b = SsTableBuilder::create(
            &table_path(&self.dir, id),
            self.opts.block_size,
            self.opts.bloom_fp,
        )?;
        for (k, v) in &self.mem {
            b.add(k, v.as_deref())?;
        }
        let table = b.finish(id)?;
        self.l0.insert(0, Arc::new(table));
        self.write_manifest()?;
        self.wal.reset()?;
        self.mem.clear();
        self.mem_bytes = 0;
        self.stats.flushes += 1;
        if self.l0.len() >= self.opts.l0_compaction_trigger {
            self.compact()?;
        }
        Ok(())
    }

    /// Merges all L0 tables and overlapping L1 tables into new L1 tables.
    pub fn compact(&mut self) -> io::Result<()> {
        if self.l0.is_empty() {
            return Ok(());
        }
        let lo = self.l0.iter().map(|t| t.min_key.clone()).min().unwrap();
        let hi = self.l0.iter().map(|t| t.max_key.clone()).max().unwrap();
        let (overlap, keep): (Vec<_>, Vec<_>) =
            self.l1.iter().cloned().partition(|t| t.overlaps(&lo, &hi));

        let l0_in: Vec<Arc<SsTable>> = self.l0.clone();
        let inputs: Vec<Arc<SsTable>> = l0_in
            .iter()
            .cloned()
            .chain(overlap.iter().cloned())
            .collect();
        let mut sources: Vec<Source> = Vec::new();
        for t in &l0_in {
            sources.push(Box::new(t.iter_from(b"")));
        }
        // overlapping L1 tables are disjoint and sorted, so chaining them is a sorted stream
        sources.push(Box::new(overlap.iter().flat_map(|t| t.iter_from(b""))));

        let mut outputs: Vec<Arc<SsTable>> = Vec::new();
        let mut builder: Option<(u64, SsTableBuilder)> = None;
        for item in MergeIter::new(sources) {
            let (k, v) = item?;
            let Some(v) = v else { continue }; // bottom level: drop tombstones
            if builder.is_none() {
                let id = self.alloc_id();
                builder = Some((
                    id,
                    SsTableBuilder::create(
                        &table_path(&self.dir, id),
                        self.opts.block_size,
                        self.opts.bloom_fp,
                    )?,
                ));
            }
            let (_, b) = builder.as_mut().unwrap();
            b.add(&k, Some(&v))?;
            if b.estimated_size() >= self.opts.target_file_size {
                let (id, b) = builder.take().unwrap();
                outputs.push(Arc::new(b.finish(id)?));
            }
        }
        if let Some((id, b)) = builder.take() {
            if b.is_empty() {
                let _ = fs::remove_file(table_path(&self.dir, id));
            } else {
                outputs.push(Arc::new(b.finish(id)?));
            }
        }

        let mut l1 = keep;
        l1.extend(outputs);
        l1.sort_by(|a, b| a.min_key.cmp(&b.min_key));
        self.l1 = l1;
        self.l0.clear();
        self.write_manifest()?;
        for t in inputs {
            let _ = fs::remove_file(t.path());
        }
        self.stats.compactions += 1;
        Ok(())
    }

    pub fn table_counts(&self) -> (usize, usize) {
        (self.l0.len(), self.l1.len())
    }

    /// Flushes the memtable so the WAL is empty on next open.
    pub fn close(mut self) -> io::Result<()> {
        self.flush()
    }
}
