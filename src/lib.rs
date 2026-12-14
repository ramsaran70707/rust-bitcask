//! EmberKV: a Bitcask-style log-structured key-value store.
//!
//! * Every write is **appended** to the active segment file, so writes are sequential I/O.
//! * An in-memory **keydir** maps each live key to `(segment, offset, len)`, so a read
//!   is a single `pread` of one record.
//! * When the active segment exceeds `max_segment_bytes` a new one is started.
//! * **Compaction** rewrites only live records into fresh segments and deletes the old ones.
//! * On open, segments are replayed to rebuild the keydir; a torn record at the tail
//!   of the last segment (a crash mid-write) is detected by CRC and truncated away.

mod crc32;
mod record;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

pub use record::Record;
use record::{read_record, ReadOutcome};

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Corrupt { segment: u64, offset: u64 },
    KeyTooLarge,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Corrupt { segment, offset } => {
                write!(f, "corrupt record in segment {segment} at offset {offset}")
            }
            Error::KeyTooLarge => write!(f, "key or value exceeds 64 MiB"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy)]
struct Location {
    segment: u64,
    offset: u64,
    len: u64,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Roll over to a new segment once the active one reaches this size.
    pub max_segment_bytes: u64,
    /// fsync after every write (durable but slower).
    pub sync_writes: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_segment_bytes: 4 * 1024 * 1024,
            sync_writes: false,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
    pub keys: usize,
    pub segments: usize,
    pub total_bytes: u64,
    /// Bytes occupied by overwritten or deleted records, reclaimable by compaction.
    pub dead_bytes: u64,
}

pub struct Store {
    dir: PathBuf,
    opts: Options,
    keydir: HashMap<Vec<u8>, Location>,
    readers: BTreeMap<u64, File>,
    active_id: u64,
    active: BufWriter<File>,
    active_len: u64,
    next_seq: u64,
    dead_bytes: u64,
}

fn segment_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:010}.seg"))
}

fn list_segments(dir: &Path) -> io::Result<Vec<u64>> {
    let mut ids: Vec<u64> = fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            name.strip_suffix(".seg")?.parse().ok()
        })
        .collect();
    ids.sort_unstable();
    Ok(ids)
}

impl Store {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(dir, Options::default())
    }

    pub fn open_with(dir: impl AsRef<Path>, opts: Options) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let ids = list_segments(&dir)?;

        let mut keydir: HashMap<Vec<u8>, Location> = HashMap::new();
        let mut readers = BTreeMap::new();
        let mut next_seq = 0;
        let mut dead_bytes = 0;
        let last = ids.last().copied();

        for &id in &ids {
            let path = segment_path(&dir, id);
            let mut reader = BufReader::new(File::open(&path)?);
            let mut offset = 0u64;
            loop {
                match read_record(&mut reader)? {
                    ReadOutcome::Eof => break,
                    ReadOutcome::Record(rec, len) => {
                        next_seq = next_seq.max(rec.seq + 1);
                        let loc = Location {
                            segment: id,
                            offset,
                            len,
                        };
                        match rec.value {
                            Some(_) => {
                                if let Some(old) = keydir.insert(rec.key, loc) {
                                    dead_bytes += old.len;
                                }
                            }
                            None => {
                                if let Some(old) = keydir.remove(&rec.key) {
                                    dead_bytes += old.len;
                                }
                                dead_bytes += len; // the tombstone itself is dead weight
                            }
                        }
                        offset += len;
                    }
                    ReadOutcome::Corrupt => {
                        if Some(id) == last {
                            // Torn write from a crash: drop the partial tail.
                            OpenOptions::new()
                                .write(true)
                                .open(&path)?
                                .set_len(offset)?;
                            break;
                        }
                        return Err(Error::Corrupt {
                            segment: id,
                            offset,
                        });
                    }
                }
            }
            readers.insert(id, File::open(&path)?);
        }

        let active_id = last.unwrap_or(0);
        let path = segment_path(&dir, active_id);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let active_len = file.metadata()?.len();
        readers.insert(active_id, File::open(&path)?);

        Ok(Store {
            dir,
            opts,
            keydir,
            readers,
            active_id,
            active: BufWriter::new(file),
            active_len,
            next_seq,
            dead_bytes,
        })
    }

    fn append(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<Location> {
        const MAX: usize = 64 * 1024 * 1024;
        if key.len() > MAX || value.is_some_and(|v| v.len() > MAX) {
            return Err(Error::KeyTooLarge);
        }
        if self.active_len >= self.opts.max_segment_bytes {
            self.roll()?;
        }
        let rec = Record {
            seq: self.next_seq,
            key: key.to_vec(),
            value: value.map(<[u8]>::to_vec),
        };
        self.next_seq += 1;
        let len = rec.write_to(&mut self.active)?;
        self.active.flush()?;
        if self.opts.sync_writes {
            self.active.get_ref().sync_data()?;
        }
        let loc = Location {
            segment: self.active_id,
            offset: self.active_len,
            len,
        };
        self.active_len += len;
        Ok(loc)
    }

    fn roll(&mut self) -> Result<()> {
        self.active.flush()?;
        self.active.get_ref().sync_all()?;
        self.active_id += 1;
        let path = segment_path(&self.dir, self.active_id);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.readers.insert(self.active_id, File::open(&path)?);
        self.active = BufWriter::new(file);
        self.active_len = 0;
        Ok(())
    }

    pub fn set(&mut self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        let key = key.as_ref();
        let loc = self.append(key, Some(value.as_ref()))?;
        if let Some(old) = self.keydir.insert(key.to_vec(), loc) {
            self.dead_bytes += old.len;
        }
        Ok(())
    }

    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        let Some(loc) = self.keydir.get(key.as_ref()) else {
            return Ok(None);
        };
        let file = &self.readers[&loc.segment];
        let mut buf = vec![0u8; loc.len as usize];
        file.read_exact_at(&mut buf, loc.offset)?;
        match read_record(&mut buf.as_slice())? {
            ReadOutcome::Record(rec, _) => Ok(rec.value),
            _ => Err(Error::Corrupt {
                segment: loc.segment,
                offset: loc.offset,
            }),
        }
    }

    /// Returns true if the key existed.
    pub fn remove(&mut self, key: impl AsRef<[u8]>) -> Result<bool> {
        let key = key.as_ref();
        if !self.keydir.contains_key(key) {
            return Ok(false);
        }
        let tomb = self.append(key, None)?;
        let old = self.keydir.remove(key).expect("checked above");
        self.dead_bytes += old.len + tomb.len;
        Ok(true)
    }

    pub fn contains(&self, key: impl AsRef<[u8]>) -> bool {
        self.keydir.contains_key(key.as_ref())
    }

    pub fn len(&self) -> usize {
        self.keydir.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keydir.is_empty()
    }

    /// All live keys in sorted order.
    pub fn keys(&self) -> Vec<Vec<u8>> {
        let mut keys: Vec<_> = self.keydir.keys().cloned().collect();
        keys.sort_unstable();
        keys
    }

    /// Live keys starting with `prefix`, with values, in sorted order.
    pub fn scan_prefix(&self, prefix: impl AsRef<[u8]>) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let prefix = prefix.as_ref();
        let mut out = Vec::new();
        for k in self.keys().into_iter().filter(|k| k.starts_with(prefix)) {
            if let Some(v) = self.get(&k)? {
                out.push((k, v));
            }
        }
        Ok(out)
    }

    pub fn stats(&self) -> Stats {
        let total_bytes = self
            .readers
            .keys()
            .map(|&id| fs::metadata(segment_path(&self.dir, id)).map_or(0, |m| m.len()))
            .sum();
        Stats {
            keys: self.keydir.len(),
            segments: self.readers.len(),
            total_bytes,
            dead_bytes: self.dead_bytes,
        }
    }

    /// Rewrite all live records into new segments and delete the old ones.
    ///
    /// New segments get ids above every existing one, so if we crash midway
    /// the replay order (old then new) still yields the correct latest values;
    /// at worst some old segments are left behind for the next compaction.
    pub fn compact(&mut self) -> Result<u64> {
        let before = self.stats().total_bytes;
        let old_ids: Vec<u64> = self.readers.keys().copied().collect();

        self.roll()?; // everything from here on goes to fresh segments
        let mut entries: Vec<(Vec<u8>, Location)> =
            self.keydir.iter().map(|(k, l)| (k.clone(), *l)).collect();
        entries.sort_by_key(|(_, l)| (l.segment, l.offset));
        for (key, _) in entries {
            if let Some(value) = self.get(&key)? {
                let loc = self.append(&key, Some(&value))?;
                self.keydir.insert(key, loc);
            }
        }
        self.active.flush()?;
        self.active.get_ref().sync_all()?;

        for id in old_ids {
            self.readers.remove(&id);
            fs::remove_file(segment_path(&self.dir, id))?;
        }
        self.dead_bytes = 0;
        let after = self.stats().total_bytes;
        Ok(before.saturating_sub(after))
    }

    pub fn flush(&mut self) -> Result<()> {
        self.active.flush()?;
        self.active.get_ref().sync_all()?;
        Ok(())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.active.flush();
    }
}

/// Helper used by tests to simulate a crash: append raw bytes to the active segment.
#[doc(hidden)]
pub fn append_garbage(dir: impl AsRef<Path>, bytes: &[u8]) -> io::Result<()> {
    let ids = list_segments(dir.as_ref())?;
    let id = ids.last().copied().unwrap_or(0);
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(segment_path(dir.as_ref(), id))?;
    f.seek(SeekFrom::End(0))?;
    f.write_all(bytes)
}
