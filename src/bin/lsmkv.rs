//! Command-line front end.
//!
//! ```text
//! lsmkv <dir> put <key> <value>
//! lsmkv <dir> get <key>
//! lsmkv <dir> del <key>
//! lsmkv <dir> scan <start> <end>
//! lsmkv <dir> bench [n]
//! ```

use lsmkv::{Db, Options};
use std::time::Instant;

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: lsmkv <dir> put|get|del|scan|bench ...");
        std::process::exit(2);
    }
    let mut db = Db::open(&args[1], Options::default())?;
    match (args[2].as_str(), &args[3..]) {
        ("put", [k, v]) => db.put(k.as_bytes(), v.as_bytes())?,
        ("get", [k]) => match db.get(k.as_bytes())? {
            Some(v) => println!("{}", String::from_utf8_lossy(&v)),
            None => {
                eprintln!("(not found)");
                std::process::exit(1);
            }
        },
        ("del", [k]) => db.delete(k.as_bytes())?,
        ("scan", [s, e]) => {
            for (k, v) in db.scan(s.as_bytes(), e.as_bytes())? {
                println!(
                    "{}\t{}",
                    String::from_utf8_lossy(&k),
                    String::from_utf8_lossy(&v)
                );
            }
        }
        ("bench", rest) => {
            let n: u64 = rest.first().and_then(|s| s.parse().ok()).unwrap_or(200_000);
            let val = vec![b'v'; 100];
            let t = Instant::now();
            for i in 0..n {
                // 7919 is prime, so i*7919 mod n is a permutation (random-ish insert order)
                let k = format!("bench{:016}", (i * 7919) % n);
                db.put(k.as_bytes(), &val)?;
            }
            let w = t.elapsed();
            let t = Instant::now();
            let mut hits = 0;
            for i in 0..n {
                if db.get(format!("bench{:016}", i).as_bytes())?.is_some() {
                    hits += 1;
                }
            }
            let r = t.elapsed();
            let (l0, l1) = db.table_counts();
            println!(
                "writes: {n} in {w:?} ({:.0} ops/s)",
                n as f64 / w.as_secs_f64()
            );
            println!(
                "reads : {n} in {r:?} ({:.0} ops/s), {hits} hits",
                n as f64 / r.as_secs_f64()
            );
            println!("tables: L0={l0} L1={l1}  stats={:?}", db.stats);
        }
        _ => {
            eprintln!("bad command");
            std::process::exit(2);
        }
    }
    db.close()
}
