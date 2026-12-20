//! Randomised model-based tests: every operation is mirrored into a
//! BTreeMap and the engine must agree with it after flushes, compactions,
//! clean reopens and simulated crashes.

use lsmkv::{Db, Options};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn tmpdir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("lsmkv-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    p
}

fn small_opts() -> Options {
    Options {
        memtable_bytes: 8 * 1024,
        l0_compaction_trigger: 3,
        block_size: 512,
        target_file_size: 16 * 1024,
        ..Default::default()
    }
}

fn check(db: &mut Db, model: &BTreeMap<Vec<u8>, Vec<u8>>, keyspace: u64) {
    for i in 0..keyspace {
        let k = format!("key{i:05}").into_bytes();
        assert_eq!(
            db.get(&k).unwrap(),
            model.get(&k).cloned(),
            "mismatch on {}",
            String::from_utf8_lossy(&k)
        );
    }
    let all = db.scan(b"", b"\xff").unwrap();
    let expected: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(all, expected);
}

#[test]
fn random_ops_match_model_across_reopens() {
    let dir = tmpdir("model");
    let mut model = BTreeMap::new();
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let keyspace = 2000;
    let mut db = Db::open(&dir, small_opts()).unwrap();
    for round in 0..6 {
        for _ in 0..3000 {
            let k = format!("key{:05}", rng.below(keyspace)).into_bytes();
            if rng.below(4) == 0 {
                db.delete(&k).unwrap();
                model.remove(&k);
            } else {
                let v = format!("v{}-{}", round, rng.next())
                    .repeat(1 + rng.below(4) as usize)
                    .into_bytes();
                db.put(&k, &v).unwrap();
                model.insert(k, v);
            }
        }
        check(&mut db, &model, keyspace);
        if round % 2 == 0 {
            db.close().unwrap(); // clean shutdown
        } else {
            drop(db); // "crash": memtable lost, must be recovered from the WAL
        }
        db = Db::open(&dir, small_opts()).unwrap();
        check(&mut db, &model, keyspace);
    }
    let (_, l1) = db.table_counts();
    assert!(l1 > 1, "expected compaction to produce several L1 tables");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn range_scan_bounds() {
    let dir = tmpdir("scan");
    let mut db = Db::open(&dir, small_opts()).unwrap();
    for i in 0..500 {
        db.put(format!("k{i:04}").as_bytes(), b"x").unwrap();
    }
    db.flush().unwrap();
    for i in 0..500 {
        if i % 2 == 0 {
            db.delete(format!("k{i:04}").as_bytes()).unwrap();
        }
    }
    let got = db.scan(b"k0100", b"k0110").unwrap();
    let keys: Vec<String> = got
        .iter()
        .map(|(k, _)| String::from_utf8(k.clone()).unwrap())
        .collect();
    assert_eq!(keys, vec!["k0101", "k0103", "k0105", "k0107", "k0109"]);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn torn_wal_tail_is_ignored() {
    let dir = tmpdir("torn");
    {
        let mut db = Db::open(&dir, Options::default()).unwrap();
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
    }
    // Simulate a crash in the middle of writing a third record.
    let wal = dir.join("wal.log");
    let mut bytes = fs::read(&wal).unwrap();
    bytes.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x40, 0, 0, 0, 1, 2]);
    fs::write(&wal, bytes).unwrap();
    let mut db = Db::open(&dir, Options::default()).unwrap();
    assert_eq!(db.get(b"a").unwrap(), Some(b"1".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), Some(b"2".to_vec()));
    db.put(b"c", b"3").unwrap();
    drop(db);
    let mut db = Db::open(&dir, Options::default()).unwrap();
    assert_eq!(db.get(b"c").unwrap(), Some(b"3".to_vec()));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupted_block_is_detected() {
    let dir = tmpdir("corrupt");
    let mut db = Db::open(&dir, small_opts()).unwrap();
    for i in 0..200 {
        db.put(format!("k{i:04}").as_bytes(), b"payload").unwrap();
    }
    db.flush().unwrap();
    drop(db);
    let sst = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "sst"))
        .unwrap();
    let mut bytes = fs::read(&sst).unwrap();
    bytes[20] ^= 0xFF;
    fs::write(&sst, bytes).unwrap();
    let mut db = Db::open(&dir, small_opts()).unwrap();
    let err = db.get(b"k0000").unwrap_err();
    assert!(err.to_string().contains("checksum"));
    fs::remove_dir_all(&dir).unwrap();
}
