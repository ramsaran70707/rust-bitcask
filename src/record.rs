//! On-disk record format.
//!
//! ```text
//! +---------+---------+---------+---------+-----------+-------------+
//! | crc u32 | seq u64 | klen u32| vlen u32| key bytes | value bytes |
//! +---------+---------+---------+---------+-----------+-------------+
//! ```
//! All integers are little-endian. `vlen == u32::MAX` marks a tombstone
//! (a deletion) with no value bytes. The CRC covers everything after itself.

use std::io::{self, Read, Write};

use crate::crc32::Crc32;

pub const HEADER_LEN: u64 = 4 + 8 + 4 + 4;
pub const TOMBSTONE: u32 = u32::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub seq: u64,
    pub key: Vec<u8>,
    /// `None` for a tombstone.
    pub value: Option<Vec<u8>>,
}

impl Record {
    pub fn encoded_len(&self) -> u64 {
        HEADER_LEN + self.key.len() as u64 + self.value.as_ref().map_or(0, |v| v.len() as u64)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(self.encoded_len() as usize);
        body.extend_from_slice(&self.seq.to_le_bytes());
        body.extend_from_slice(&(self.key.len() as u32).to_le_bytes());
        let vlen = self.value.as_ref().map_or(TOMBSTONE, |v| v.len() as u32);
        body.extend_from_slice(&vlen.to_le_bytes());
        body.extend_from_slice(&self.key);
        if let Some(v) = &self.value {
            body.extend_from_slice(v);
        }
        let mut crc = Crc32::new();
        crc.update(&body);
        let mut out = Vec::with_capacity(body.len() + 4);
        out.extend_from_slice(&crc.finish().to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> io::Result<u64> {
        let buf = self.encode();
        w.write_all(&buf)?;
        Ok(buf.len() as u64)
    }
}

/// Result of trying to read one record.
pub enum ReadOutcome {
    Record(Record, u64),
    /// Clean end of file.
    Eof,
    /// A partial or corrupt record: the tail of a crashed write.
    Corrupt,
}

pub fn read_record<R: Read>(r: &mut R) -> io::Result<ReadOutcome> {
    let mut header = [0u8; HEADER_LEN as usize];
    match read_full(r, &mut header)? {
        0 => return Ok(ReadOutcome::Eof),
        n if n < header.len() => return Ok(ReadOutcome::Corrupt),
        _ => {}
    }
    let crc = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let seq = u64::from_le_bytes(header[4..12].try_into().unwrap());
    let klen = u32::from_le_bytes(header[12..16].try_into().unwrap());
    let vlen = u32::from_le_bytes(header[16..20].try_into().unwrap());

    // Guard against absurd lengths from garbage bytes before allocating.
    const MAX: u32 = 64 * 1024 * 1024;
    if klen > MAX || (vlen != TOMBSTONE && vlen > MAX) {
        return Ok(ReadOutcome::Corrupt);
    }
    let mut key = vec![0u8; klen as usize];
    if read_full(r, &mut key)? < key.len() {
        return Ok(ReadOutcome::Corrupt);
    }
    let value = if vlen == TOMBSTONE {
        None
    } else {
        let mut v = vec![0u8; vlen as usize];
        if read_full(r, &mut v)? < v.len() {
            return Ok(ReadOutcome::Corrupt);
        }
        Some(v)
    };

    let mut h = Crc32::new();
    h.update(&header[4..]);
    h.update(&key);
    if let Some(v) = &value {
        h.update(v);
    }
    if h.finish() != crc {
        return Ok(ReadOutcome::Corrupt);
    }
    let rec = Record { seq, key, value };
    let len = rec.encoded_len();
    Ok(ReadOutcome::Record(rec, len))
}

/// Like `read_exact`, but returns how many bytes were read instead of failing at EOF.
fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match r.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn roundtrip() {
        for rec in [
            Record {
                seq: 1,
                key: b"k".to_vec(),
                value: Some(b"v".to_vec()),
            },
            Record {
                seq: 2,
                key: b"gone".to_vec(),
                value: None,
            },
            Record {
                seq: 3,
                key: vec![],
                value: Some(vec![]),
            },
        ] {
            let bytes = rec.encode();
            assert_eq!(bytes.len() as u64, rec.encoded_len());
            match read_record(&mut Cursor::new(bytes)).unwrap() {
                ReadOutcome::Record(got, _) => assert_eq!(got, rec),
                _ => panic!("expected a record"),
            }
        }
    }

    #[test]
    fn detects_bit_flip_and_truncation() {
        let bytes = Record {
            seq: 9,
            key: b"key".to_vec(),
            value: Some(b"value".to_vec()),
        }
        .encode();
        for i in 0..bytes.len() {
            let mut bad = bytes.clone();
            bad[i] ^= 0x01;
            assert!(
                matches!(
                    read_record(&mut Cursor::new(bad)).unwrap(),
                    ReadOutcome::Corrupt
                ),
                "flip at {i}"
            );
        }
        for cut in 1..bytes.len() {
            let short = bytes[..cut].to_vec();
            assert!(matches!(
                read_record(&mut Cursor::new(short)).unwrap(),
                ReadOutcome::Corrupt
            ));
        }
    }
}
