//! Freed pages and the WAL.
//!
//! The store keeps a list of free pages. A page joins it when a delete
//! empties it, and leaves it when an insert needs a page. The WAL holds a
//! whole 4 KiB copy of every page a commit changes. These tests pin what
//! one commit writes when it frees pages and uses them again: each page once,
//! and nothing lost across reopen or rollback.

use sekejap_core::pagewal::PageWalStore;
use std::collections::BTreeMap;
use std::path::Path;

const FRAME: usize = 4096 + 48;
const CACHE: usize = 16 << 20;

/// An 8 KiB value, so every row has its own overflow pages and deleting the
/// row frees them.
fn value(i: u64, fill: u8) -> Vec<u8> {
    let mut v = vec![fill; 8192];
    v[..8].copy_from_slice(&i.to_le_bytes());
    v
}

/// Page number of every page frame in the WAL file, with how many times it
/// appears.
fn page_frames(dir: &Path) -> BTreeMap<u32, u32> {
    let wal = std::fs::read(dir.join("wal")).unwrap();
    let mut seen = BTreeMap::new();
    for f in wal.chunks_exact(FRAME) {
        let kind = u32::from_le_bytes(f[8..12].try_into().unwrap());
        if kind == 1 {
            let page = u32::from_le_bytes(f[12..16].try_into().unwrap());
            *seen.entry(page).or_insert(0) += 1;
        }
    }
    seen
}

fn seeded(dir: &Path) -> PageWalStore {
    let mut s = PageWalStore::open(dir, true, CACHE).unwrap();
    for i in 0..200u64 {
        s.put(&i.to_be_bytes(), &value(i, 1)).unwrap();
    }
    s.commit().unwrap();
    s.checkpoint().unwrap();
    s
}

fn rows(s: &PageWalStore) -> BTreeMap<u64, Vec<u8>> {
    let mut all = BTreeMap::new();
    s.scan(|k, v| {
        all.insert(u64::from_be_bytes(k.try_into().unwrap()), v.to_vec());
        true
    })
    .unwrap();
    all
}

/// One commit deletes 100 rows and inserts 100 others. The deletes free
/// about 200 pages and the inserts use them again. The cache holds the whole
/// commit, so nothing is written early. The WAL then has every page once.
#[test]
fn a_page_freed_and_used_again_in_one_commit_is_in_the_wal_once() {
    // This test reads the WAL as whole-page frames.
    let _frames = sekejap_core::internal::WalFrames::pin();
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    let before = s.page_count();
    for i in 0..100u64 {
        s.delete(&i.to_be_bytes()).unwrap();
    }
    for i in 1000..1100u64 {
        s.put(&i.to_be_bytes(), &value(i, 2)).unwrap();
    }
    s.commit().unwrap();
    let frames = page_frames(&dir);
    let twice: Vec<_> = frames.iter().filter(|(_, n)| **n > 1).collect();
    eprintln!(
        "{} page frames for {} pages; {} pages written more than once",
        frames.values().sum::<u32>(),
        frames.len(),
        twice.len()
    );
    assert!(
        twice.is_empty(),
        "{} pages are in the WAL more than once for one commit, the first: {:?}",
        twice.len(),
        twice.first()
    );
    // The freed pages were used: the file did not grow by the new rows.
    assert!(s.page_count() <= before + 8, "{} pages before, {} after", before, s.page_count());
}

/// Pages freed by one commit are used by a later one, also after the store
/// was closed and opened in between, and every row reads back.
#[test]
fn pages_freed_by_one_commit_are_used_by_a_later_one_after_reopen() {
    // This test reads the WAL as whole-page frames.
    let _frames = sekejap_core::internal::WalFrames::pin();
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    let full = s.page_count();
    for i in 0..100u64 {
        s.delete(&i.to_be_bytes()).unwrap();
    }
    s.commit().unwrap();
    drop(s);
    let mut s = PageWalStore::open(&dir, false, CACHE).unwrap();
    for i in 1000..1100u64 {
        s.put(&i.to_be_bytes(), &value(i, 2)).unwrap();
    }
    s.commit().unwrap();
    assert!(s.page_count() <= full + 8, "{} pages when full, {} after reuse", full, s.page_count());
    s.checkpoint().unwrap();
    drop(s);
    let s = PageWalStore::open(&dir, false, CACHE).unwrap();
    let all = rows(&s);
    assert_eq!(all.len(), 200);
    for i in 100..200u64 {
        assert_eq!(all[&i], value(i, 1));
    }
    for i in 1000..1100u64 {
        assert_eq!(all[&i], value(i, 2));
    }
}

/// A transaction that freed pages and used them again is rolled back. The
/// rows are those from before it, and the free list still works: the same
/// deletes and inserts then commit, and every row reads back after reopen.
#[test]
fn a_rollback_after_freeing_and_reusing_pages_leaves_the_rows_and_the_free_list() {
    // This test reads the WAL as whole-page frames.
    let _frames = sekejap_core::internal::WalFrames::pin();
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    let before = rows(&s);
    for i in 0..100u64 {
        s.delete(&i.to_be_bytes()).unwrap();
    }
    for i in 1000..1100u64 {
        s.put(&i.to_be_bytes(), &value(i, 2)).unwrap();
    }
    s.rollback().unwrap();
    assert_eq!(rows(&s), before);
    // Twice, so pages freed in the first round are taken from the stored
    // free list in the second.
    for round in 0..2u64 {
        for i in 0..100u64 {
            s.delete(&(i + round * 1000).to_be_bytes()).unwrap();
        }
        for i in 1000..1100u64 {
            s.put(&(i + round * 1000).to_be_bytes(), &value(i, 3)).unwrap();
        }
        s.commit().unwrap();
    }
    drop(s);
    let s = PageWalStore::open(&dir, false, CACHE).unwrap();
    let all = rows(&s);
    assert_eq!(all.len(), 200);
    for i in 100..200u64 {
        assert_eq!(all[&i], value(i, 1));
    }
    for i in 2000..2100u64 {
        assert_eq!(all[&i], value(i - 1000, 3));
    }
}

/// A process that stops after its last commit, without a checkpoint, leaves
/// a WAL that the next open reads: the rows are the committed ones and the
/// free pages are still usable.
#[test]
fn a_wal_with_freed_and_reused_pages_is_read_by_the_next_open() {
    // This test reads the WAL as whole-page frames.
    let _frames = sekejap_core::internal::WalFrames::pin();
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for i in 0..100u64 {
        s.delete(&i.to_be_bytes()).unwrap();
    }
    for i in 1000..1050u64 {
        s.put(&i.to_be_bytes(), &value(i, 2)).unwrap();
    }
    s.commit().unwrap();
    // An uncommitted change after it is discarded by the next open.
    for i in 100..150u64 {
        s.delete(&i.to_be_bytes()).unwrap();
    }
    drop(s);
    let mut s = PageWalStore::open(&dir, false, CACHE).unwrap();
    let all = rows(&s);
    assert_eq!(all.len(), 150);
    let pages = s.page_count();
    for i in 1050..1100u64 {
        s.put(&i.to_be_bytes(), &value(i, 2)).unwrap();
    }
    s.commit().unwrap();
    assert!(s.page_count() <= pages + 8, "{} pages before, {} after", pages, s.page_count());
    assert_eq!(rows(&s).len(), 200);
}

/// A damaged free list that leads back to a page already handed out is
/// refused. The list here is made a cycle in the data file: head -> second
/// -> head. An insert takes the head, then the second, and must then stop,
/// not take the head a second time while its new content is still in the
/// cache. The committed rows are untouched.
#[test]
fn a_free_list_that_leads_back_to_a_handed_out_page_is_refused() {
    // This test reads the WAL as whole-page frames.
    let _frames = sekejap_core::internal::WalFrames::pin();
    use kernel::page::{seal, PageKind, PageMut, PageRef};
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for i in 0..100u64 {
        s.delete(&i.to_be_bytes()).unwrap();
    }
    s.commit().unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let data = dir.join("data");
    let mut bytes = std::fs::read(&data).unwrap();
    let page = |bytes: &[u8], no: u32| bytes[no as usize * 4096..(no as usize + 1) * 4096].to_vec();
    let head = {
        let meta = page(&bytes, 0);
        let p = PageRef::open(&meta, 0).unwrap();
        u32::from_le_bytes(p.slot(0)[12..16].try_into().unwrap())
    };
    assert!(head >= 2, "the deletes left no free page");
    let second = {
        let b = page(&bytes, head);
        let p = PageRef::open(&b, head).unwrap();
        assert_eq!(p.kind(), PageKind::Free);
        u32::from_le_bytes(p.slot(0)[..4].try_into().unwrap())
    };
    assert!(second >= 2, "the free list has one page only");
    let mut b = [0u8; 4096];
    {
        let mut p = PageMut::init(&mut b, PageKind::Free, 0, second);
        p.insert_slot(0, &head.to_le_bytes()).unwrap();
        p.finalise(0);
    }
    seal(&mut b, 1);
    bytes[second as usize * 4096..(second as usize + 1) * 4096].copy_from_slice(&b);
    std::fs::write(&data, &bytes).unwrap();

    let mut s = PageWalStore::open(&dir, false, CACHE).unwrap();
    let mut refused = None;
    for i in 1000..1010u64 {
        if let Err(e) = s.put(&i.to_be_bytes(), &value(i, 2)) {
            refused = Some(e.to_string());
            break;
        }
    }
    let why = refused.expect("ten inserts took pages from a free list that is a cycle of two");
    assert!(why.contains("free"), "{why}");
    s.rollback().unwrap();
    let all = rows(&s);
    assert_eq!(all.len(), 100);
    for i in 100..200u64 {
        assert_eq!(all[&i], value(i, 1));
    }
}
