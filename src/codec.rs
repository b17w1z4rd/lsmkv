//! Small binary encoding helpers and a table-driven CRC-32 (IEEE 802.3).

use std::io::{self, Read};

const fn make_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC_TABLE: [u32; 256] = make_crc_table();

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = CRC_TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

pub fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

pub fn put_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

pub fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

pub fn read_u64<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

pub fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

pub fn get_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

/// Encodes a key/value record. A `None` value is a tombstone, written with
/// the length sentinel `u32::MAX`.
pub fn encode_record(buf: &mut Vec<u8>, key: &[u8], value: Option<&[u8]>) {
    put_u32(buf, key.len() as u32);
    match value {
        Some(v) => put_u32(buf, v.len() as u32),
        None => put_u32(buf, u32::MAX),
    }
    buf.extend_from_slice(key);
    if let Some(v) = value {
        buf.extend_from_slice(v);
    }
}

/// Decodes a record at `off`, returning (key, value, next_offset).
/// (key, value-or-tombstone, offset of the next record)
pub type Decoded<'a> = (&'a [u8], Option<&'a [u8]>, usize);

pub fn decode_record(buf: &[u8], off: usize) -> Option<Decoded<'_>> {
    if off + 8 > buf.len() {
        return None;
    }
    let klen = get_u32(buf, off) as usize;
    let vlen_raw = get_u32(buf, off + 4);
    let kstart = off + 8;
    let kend = kstart.checked_add(klen)?;
    if kend > buf.len() {
        return None;
    }
    if vlen_raw == u32::MAX {
        return Some((&buf[kstart..kend], None, kend));
    }
    let vend = kend.checked_add(vlen_raw as usize)?;
    if vend > buf.len() {
        return None;
    }
    Some((&buf[kstart..kend], Some(&buf[kend..vend]), vend))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn record_roundtrip() {
        let mut b = Vec::new();
        encode_record(&mut b, b"k", Some(b"value"));
        encode_record(&mut b, b"dead", None);
        let (k, v, n) = decode_record(&b, 0).unwrap();
        assert_eq!((k, v), (&b"k"[..], Some(&b"value"[..])));
        let (k, v, _) = decode_record(&b, n).unwrap();
        assert_eq!((k, v), (&b"dead"[..], None));
    }
}
