use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use emberkv::{append_garbage, Options, Store};

/// Minimal temp-dir helper (no external crates).
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let p = std::env::temp_dir().join(format!(
            "emberkv-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn small_segments() -> Options {
    Options {
        max_segment_bytes: 256,
        sync_writes: false,
    }
}

#[test]
fn set_get_overwrite_remove() {
    let dir = TempDir::new();
    let mut s = Store::open(&dir.0).unwrap();
    assert_eq!(s.get("a").unwrap(), None);
    s.set("a", "1").unwrap();
    s.set("a", "2").unwrap();
    assert_eq!(s.get("a").unwrap().as_deref(), Some(&b"2"[..]));
    assert!(s.remove("a").unwrap());
    assert!(!s.remove("a").unwrap());
    assert_eq!(s.get("a").unwrap(), None);
    assert!(s.is_empty());
}

#[test]
fn binary_keys_and_empty_values() {
    let dir = TempDir::new();
    let mut s = Store::open(&dir.0).unwrap();
    s.set([0u8, 255, 10], []).unwrap();
    assert_eq!(s.get([0u8, 255, 10]).unwrap(), Some(vec![]));
}

#[test]
fn survives_reopen_including_deletes() {
    let dir = TempDir::new();
    {
        let mut s = Store::open(&dir.0).unwrap();
        for i in 0..100 {
            s.set(format!("k{i}"), format!("v{i}")).unwrap();
        }
        for i in (0..100).step_by(3) {
            s.remove(format!("k{i}")).unwrap();
        }
        s.set("k1", "updated").unwrap();
    }
    let s = Store::open(&dir.0).unwrap();
    assert_eq!(s.len(), 100 - 34);
    assert_eq!(s.get("k1").unwrap().as_deref(), Some(&b"updated"[..]));
    assert_eq!(s.get("k3").unwrap(), None);
    assert_eq!(s.get("k98").unwrap().as_deref(), Some(&b"v98"[..]));
}

#[test]
fn rolls_segments_and_reads_across_them() {
    let dir = TempDir::new();
    let mut s = Store::open_with(&dir.0, small_segments()).unwrap();
    for i in 0..200 {
        s.set(format!("key-{i:03}"), format!("value-{i}")).unwrap();
    }
    assert!(s.stats().segments > 5);
    for i in 0..200 {
        assert_eq!(
            s.get(format!("key-{i:03}")).unwrap().unwrap(),
            format!("value-{i}").into_bytes()
        );
    }
}

#[test]
fn compaction_reclaims_space_and_keeps_data() {
    let dir = TempDir::new();
    let mut s = Store::open_with(&dir.0, small_segments()).unwrap();
    for round in 0..10 {
        for i in 0..20 {
            s.set(format!("k{i}"), format!("round-{round}")).unwrap();
        }
    }
    s.remove("k0").unwrap();
    let before = s.stats();
    assert!(before.dead_bytes > before.total_bytes / 2);

    let reclaimed = s.compact().unwrap();
    let after = s.stats();
    assert!(reclaimed > 0);
    assert!(
        after.total_bytes < before.total_bytes / 4,
        "{after:?} vs {before:?}"
    );
    assert_eq!(after.dead_bytes, 0);
    assert_eq!(s.len(), 19);
    assert_eq!(s.get("k5").unwrap().as_deref(), Some(&b"round-9"[..]));
    drop(s);

    // Compacted data must survive a reopen too.
    let s = Store::open(&dir.0).unwrap();
    assert_eq!(s.len(), 19);
    assert_eq!(s.get("k0").unwrap(), None);
    assert_eq!(s.get("k19").unwrap().as_deref(), Some(&b"round-9"[..]));
}

#[test]
fn recovers_from_torn_write() {
    let dir = TempDir::new();
    {
        let mut s = Store::open(&dir.0).unwrap();
        s.set("safe", "yes").unwrap();
        s.flush().unwrap();
    }
    // Simulate a crash halfway through writing a record.
    append_garbage(&dir.0, &[0xAB, 0xCD, 0xEF, 0x01, 0x02, 0x03, 0x04]).unwrap();
    let mut s = Store::open(&dir.0).unwrap();
    assert_eq!(s.get("safe").unwrap().as_deref(), Some(&b"yes"[..]));
    // And the store keeps working after truncating the torn tail.
    s.set("after", "crash").unwrap();
    drop(s);
    let s = Store::open(&dir.0).unwrap();
    assert_eq!(s.get("after").unwrap().as_deref(), Some(&b"crash"[..]));
}

#[test]
fn scan_prefix_is_sorted() {
    let dir = TempDir::new();
    let mut s = Store::open(&dir.0).unwrap();
    for k in ["user:3", "user:1", "order:1", "user:2"] {
        s.set(k, k.to_uppercase()).unwrap();
    }
    let keys: Vec<String> = s
        .scan_prefix("user:")
        .unwrap()
        .into_iter()
        .map(|(k, _)| String::from_utf8(k).unwrap())
        .collect();
    assert_eq!(keys, ["user:1", "user:2", "user:3"]);
}

#[test]
fn dead_bytes_accounting_survives_reopen() {
    let dir = TempDir::new();
    let dead_before = {
        let mut s = Store::open(&dir.0).unwrap();
        s.set("a", "1").unwrap();
        s.set("a", "2").unwrap();
        s.set("b", "1").unwrap();
        s.remove("b").unwrap();
        s.stats().dead_bytes
    };
    assert!(dead_before > 0);
    assert_eq!(Store::open(&dir.0).unwrap().stats().dead_bytes, dead_before);
}
