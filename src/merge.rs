//! K-way merge of sorted sources. Sources are ordered newest-first; when the
//! same key appears in several sources the newest version wins and the rest
//! are skipped. Used by range scans and by compaction.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;
use std::io;

pub type Item = (Vec<u8>, Option<Vec<u8>>);
pub type Source<'a> = Box<dyn Iterator<Item = io::Result<Item>> + 'a>;

struct HeapEntry {
    key: Vec<u8>,
    value: Option<Vec<u8>>,
    src: usize,
}

impl PartialEq for HeapEntry {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key && self.src == o.src
    }
}
impl Eq for HeapEntry {}
impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for HeapEntry {
    fn cmp(&self, o: &Self) -> Ordering {
        self.key.cmp(&o.key).then(self.src.cmp(&o.src))
    }
}

pub struct MergeIter<'a> {
    sources: Vec<Source<'a>>,
    heap: BinaryHeap<Reverse<HeapEntry>>,
    error: Option<io::Error>,
}

impl<'a> MergeIter<'a> {
    pub fn new(mut sources: Vec<Source<'a>>) -> Self {
        let mut heap = BinaryHeap::new();
        let mut error = None;
        for (i, s) in sources.iter_mut().enumerate() {
            match s.next() {
                Some(Ok((key, value))) => heap.push(Reverse(HeapEntry { key, value, src: i })),
                Some(Err(e)) => error = Some(e),
                None => {}
            }
        }
        MergeIter {
            sources,
            heap,
            error,
        }
    }

    fn refill(&mut self, src: usize) {
        match self.sources[src].next() {
            Some(Ok((key, value))) => self.heap.push(Reverse(HeapEntry { key, value, src })),
            Some(Err(e)) => self.error = Some(e),
            None => {}
        }
    }
}

impl Iterator for MergeIter<'_> {
    type Item = io::Result<Item>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(e) = self.error.take() {
            return Some(Err(e));
        }
        let Reverse(top) = self.heap.pop()?;
        self.refill(top.src);
        while let Some(Reverse(peek)) = self.heap.peek() {
            if peek.key != top.key {
                break;
            }
            let Reverse(dup) = self.heap.pop().unwrap();
            self.refill(dup.src); // older version: discard
        }
        Some(Ok((top.key, top.value)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(items: Vec<(&str, Option<&str>)>) -> Source<'static> {
        let v: Vec<io::Result<Item>> = items
            .into_iter()
            .map(|(k, v)| Ok((k.as_bytes().to_vec(), v.map(|v| v.as_bytes().to_vec()))))
            .collect();
        Box::new(v.into_iter())
    }

    #[test]
    fn newest_wins_and_order_is_sorted() {
        let newer = src(vec![("b", Some("B2")), ("d", None)]);
        let older = src(vec![("a", Some("A")), ("b", Some("B1")), ("d", Some("D"))]);
        let out: Vec<_> = MergeIter::new(vec![newer, older])
            .map(|r| r.unwrap())
            .collect();
        let keys: Vec<_> = out
            .iter()
            .map(|(k, v)| (String::from_utf8_lossy(k).to_string(), v.clone()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("a".into(), Some(b"A".to_vec())),
                ("b".into(), Some(b"B2".to_vec())),
                ("d".into(), None)
            ]
        );
    }
}
