//! The WAL of change records.
//!
//! A database created with the `WAL_RECORDS` feature writes a whole page to
//! its WAL only the first time a page changes after a checkpoint, and after
//! that the bytes that changed. These tests pin what that form must keep:
//! small commits are small, a WAL cut anywhere opens as the state before or
//! after a commit, damage is refused and never served, and the rows and the
//! data file are the same as with whole-page frames.
//!
//! It is the form of every database created now. The two tests that need a
//! database with whole-page frames pin that form for their own thread.

use sekejap_core::internal::WalFrames;
use sekejap_core::pagewal::{recover_to, PageWalStore};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const PAGE: usize = 4096;
const CACHE: usize = 4 << 20;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn key(i: u64) -> [u8; 8] {
    i.to_be_bytes()
}
fn value(i: u64, fill: u8, len: usize) -> Vec<u8> {
    let mut v = vec![fill; len.max(8)];
    v[..8].copy_from_slice(&i.to_le_bytes());
    v
}
type Rows = BTreeMap<Vec<u8>, Vec<u8>>;
fn rows(s: &PageWalStore) -> Rows {
    let mut all = Rows::new();
    s.scan(|k, v| {
        all.insert(k.to_vec(), v.to_vec());
        true
    })
    .unwrap();
    all
}

/// A new store. It is in the record form.
fn create(dir: &Path) -> PageWalStore {
    PageWalStore::open(dir, true, CACHE).unwrap()
}

/// 2,000 rows of 200 bytes, committed and checkpointed: the WAL is empty.
fn seeded(dir: &Path) -> PageWalStore {
    let mut s = create(dir);
    for i in 0..2000u64 {
        s.put(&key(i), &value(i, 1, 200)).unwrap();
    }
    s.commit().unwrap();
    s.checkpoint().unwrap();
    s
}

fn copy_dir(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

struct Rec {
    at: usize,
    len: usize,
    kind: u8,
    page: u32,
}
/// The records of a WAL file, by the layout in `records.rs`.
fn records(dir: &Path) -> Vec<Rec> {
    let wal = std::fs::read(dir.join("wal")).unwrap();
    let mut out = Vec::new();
    let mut at = 0;
    while at + 32 <= wal.len() {
        assert_eq!(&wal[at..at + 4], b"E4R1", "record magic at {at}");
        let len = u32::from_le_bytes(wal[at + 4..at + 8].try_into().unwrap()) as usize;
        let page = u32::from_le_bytes(wal[at + 12..at + 16].try_into().unwrap());
        out.push(Rec { at, len, kind: wal[at + 8], page });
        at += len;
    }
    assert_eq!(at, wal.len(), "the WAL ends on a record");
    out
}

/// One row saved into a table that already has 2,000 rows. The first save
/// after a checkpoint writes each page it touches whole. The saves after it
/// write under 1 KB each, except the save that writes a page whole again
/// after its sixteenth change, and that one is under one page and 1 KB. With
/// whole-page frames each of them is at least three pages, 12 KB.
#[test]
fn a_one_row_commit_writes_under_1_kb_after_the_first_touch() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    let mut costs = Vec::new();
    for i in 0..20u64 {
        let before = s.wal_bytes();
        s.put(&key(5000 + i), &value(5000 + i, 2, 100)).unwrap();
        s.commit().unwrap();
        costs.push(s.wal_bytes() - before);
    }
    eprintln!("WAL bytes of 20 one-row commits: {costs:?}");
    let large: Vec<_> = costs.iter().enumerate().skip(1).filter(|(_, c)| **c >= 1024).collect();
    assert!(large.len() <= 1, "commits of 1 KB or more: {large:?}");
    assert!(costs.iter().all(|c| *c < 4096 + 1024), "{costs:?}");
    let later: u64 = costs[1..].iter().sum();
    assert!(later / 19 < 1024, "{} bytes per commit on average", later / 19);
    assert_eq!(rows(&s).len(), 2020);
}

/// A page has at most 16 change records after its whole page, so building
/// one page never reads more than 17 records.
#[test]
fn a_page_has_at_most_sixteen_change_records_after_its_whole_page() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for i in 0..200u64 {
        s.put(&key(5000 + i), &value(5000 + i, 2, 40)).unwrap();
        s.commit().unwrap();
    }
    let mut since_whole: BTreeMap<u32, u32> = BTreeMap::new();
    let mut wholes: BTreeMap<u32, u32> = BTreeMap::new();
    let mut longest = 0;
    for r in records(&dir) {
        match r.kind {
            1 => {
                since_whole.insert(r.page, 0);
                *wholes.entry(r.page).or_insert(0) += 1;
            }
            2 => {
                let n = since_whole.get_mut(&r.page).expect("a change record follows a whole page");
                *n += 1;
                longest = longest.max(*n);
            }
            3 => {}
            other => panic!("record kind {other} at {}", r.at),
        }
    }
    assert!(longest <= 16, "a page has {longest} change records after its whole page");
    assert_eq!(longest, 16, "200 commits did not fill one chain");
    assert!(wholes.values().any(|n| *n > 1), "no page was written whole a second time");
    drop(s);
    let s = PageWalStore::open(&dir, false, CACHE).unwrap();
    assert_eq!(rows(&s).len(), 2200);
}

/// The WAL is cut at every byte of a commit. In a second pass the file keeps
/// its length and every sector from one sector boundary on is zeros, which
/// is what a power loss leaves of sectors that were not written. The store
/// then opens as the state before that commit; with the commit whole, as the
/// state after it. A store opened from a cut WAL takes a new commit and
/// reads it back after reopen.
#[test]
fn a_wal_cut_at_any_byte_of_a_commit_opens_as_the_state_before_or_after() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for i in 0..30u64 {
        s.put(&key(5000 + i), &value(i, 2, 300)).unwrap();
    }
    s.commit().unwrap();
    let before = rows(&s);
    let first = s.wal_bytes() as usize;
    for i in 0..6u64 {
        s.delete(&key(i * 7)).unwrap();
        s.put(&key(6000 + i), &value(i, 3, 150)).unwrap();
    }
    s.commit().unwrap();
    let after = rows(&s);
    let second = s.wal_bytes() as usize;
    drop(s);
    assert_ne!(before, after);
    let wal = std::fs::read(dir.join("wal")).unwrap();
    assert_eq!(wal.len(), second);
    eprintln!("the second commit is bytes {first}..{second} of the WAL");

    let work = t.path().join("work");
    let mut opened = 0;
    for zeros in [false, true] {
        for cut in first..=second {
            if zeros && (cut == second || cut % 512 != 0) {
                continue;
            }
            copy_dir(&dir, &work);
            let mut bytes = wal.clone();
            if zeros {
                bytes[cut..].fill(0);
            } else {
                bytes.truncate(cut);
            }
            std::fs::write(work.join("wal"), &bytes).unwrap();
            let mut s = PageWalStore::open(&work, false, CACHE)
                .unwrap_or_else(|e| panic!("cut at {cut} (zeros: {zeros}): {e}"));
            let want = if cut == second { &after } else { &before };
            assert_eq!(&rows(&s), want, "cut at {cut} (zeros: {zeros})");
            opened += 1;
            if cut % 97 == 0 {
                s.put(b"afterwards", b"written after the recovery").unwrap();
                s.commit().unwrap();
                drop(s);
                let s = PageWalStore::open(&work, false, CACHE).unwrap();
                let mut with = want.clone();
                with.insert(b"afterwards".to_vec(), b"written after the recovery".to_vec());
                assert_eq!(rows(&s), with, "a commit after the recovery, cut at {cut}");
            }
        }
    }
    eprintln!("{opened} cut WALs opened");
}

/// One bit is flipped in the WAL of three committed saves, at every seventh
/// byte. The open refuses every time and changes no byte of either file.
/// That includes the last commit record: a committed save is never dropped
/// as if it were an unfinished tail.
#[test]
fn a_flipped_bit_in_a_committed_record_is_refused_and_nothing_is_changed() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for round in 0..3u64 {
        for i in 0..5u64 {
            s.put(&key(5000 + round * 10 + i), &value(i, 2, 120)).unwrap();
        }
        s.commit().unwrap();
    }
    drop(s);
    let wal = std::fs::read(dir.join("wal")).unwrap();
    let data = std::fs::read(dir.join("data")).unwrap();
    let last = records(&dir).pop().unwrap();
    assert_eq!(last.kind, 3, "the WAL ends in a commit record");
    let work = t.path().join("work");
    let mut at: Vec<usize> = (0..wal.len()).step_by(7).collect();
    at.extend(last.at..last.at + last.len);
    for i in at {
        copy_dir(&dir, &work);
        let mut bytes = wal.clone();
        bytes[i] ^= 0x10;
        std::fs::write(work.join("wal"), &bytes).unwrap();
        match PageWalStore::open(&work, false, CACHE) {
            Ok(_) => panic!("a WAL with a flipped bit at byte {i} opened"),
            Err(e) => assert!(e.to_string().contains("WAL"), "byte {i}: {e}"),
        }
        assert_eq!(std::fs::read(work.join("wal")).unwrap(), bytes, "byte {i}: the WAL changed");
        assert_eq!(std::fs::read(work.join("data")).unwrap(), data, "byte {i}: the data file changed");
    }
}

/// A sector inside a committed save reads as zeros, as after a later fault
/// of the disk, and the commit after it is whole. The open refuses: bytes
/// that verify after the damage show the log went on.
#[test]
fn a_lost_sector_inside_a_committed_save_is_refused() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for i in 0..40u64 {
        s.put(&key(5000 + i), &value(i, 2, 300)).unwrap();
    }
    s.commit().unwrap();
    drop(s);
    let mut wal = std::fs::read(dir.join("wal")).unwrap();
    assert!(wal.len() > 4 * 512);
    let at = (wal.len() / 2) / 512 * 512;
    wal[at..at + 512].fill(0);
    std::fs::write(dir.join("wal"), &wal).unwrap();
    assert!(PageWalStore::open(&dir, false, CACHE).is_err());
    assert_eq!(std::fs::read(dir.join("wal")).unwrap(), wal);
}

/// A checkpoint that stops half way leaves pages of the data file half
/// written. Every page the WAL names is damaged in the data file here. The
/// WAL holds a whole copy of each of them, so the store opens with every
/// row, and a checkpoint then repairs the data file.
#[test]
fn pages_torn_in_the_data_file_are_rebuilt_from_the_wal() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for round in 0..25u64 {
        for i in 0..4u64 {
            s.put(&key(round * 60 + i), &value(i, 4, 180 + round as usize)).unwrap();
        }
        s.put(&key(5000 + round), &value(round, 2, 90)).unwrap();
        s.commit().unwrap();
    }
    let want = rows(&s);
    drop(s);
    let mut data = std::fs::read(dir.join("data")).unwrap();
    let mut torn = 0;
    let pages: std::collections::BTreeSet<u32> =
        records(&dir).iter().filter(|r| r.kind != 3 && r.page >= 2).map(|r| r.page).collect();
    for p in pages {
        let from = p as usize * PAGE + PAGE / 2;
        if from + PAGE / 2 <= data.len() {
            data[from..from + PAGE / 2].fill(0xEE);
            torn += 1;
        }
    }
    assert!(torn > 3, "{torn} pages torn");
    std::fs::write(dir.join("data"), &data).unwrap();
    let mut s = PageWalStore::open(&dir, false, CACHE).unwrap();
    assert_eq!(rows(&s), want);
    assert!(s.checkpoint().unwrap());
    drop(s);
    assert_eq!(std::fs::metadata(dir.join("wal")).unwrap().len(), 0);
    let s = PageWalStore::open(&dir, false, CACHE).unwrap();
    assert_eq!(rows(&s), want);
}

/// A reader opened at one commit keeps reading the rows of that commit while
/// the writer saves 60 more times into the same pages.
#[test]
fn a_reader_keeps_the_rows_of_its_commit_while_the_writer_goes_on() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for i in 0..10u64 {
        s.put(&key(i), &value(i, 5, 210)).unwrap();
    }
    s.commit().unwrap();
    let want = rows(&s);
    let reader = s.snapshot().unwrap();
    for round in 0..60u64 {
        for i in 0..10u64 {
            s.put(&key(i), &value(i, round as u8, 150 + round as usize)).unwrap();
        }
        s.put(&key(7000 + round), &value(round, 6, 60)).unwrap();
        s.commit().unwrap();
        if round % 20 == 0 {
            assert_eq!(rows(&reader), want, "after writer commit {round}");
        }
    }
    assert_eq!(rows(&reader), want);
    assert_ne!(rows(&s), want);
}

/// The repair tool reads a database whose WAL holds change records and
/// writes out every committed row.
#[test]
fn the_repair_tool_reads_a_wal_of_change_records() {
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("db");
    let mut s = seeded(&dir);
    for round in 0..20u64 {
        s.delete(&key(round * 3)).unwrap();
        s.put(&key(5000 + round), &value(round, 2, 400)).unwrap();
        s.commit().unwrap();
    }
    let want = rows(&s);
    drop(s);
    let before = [std::fs::read(dir.join("data")).unwrap(), std::fs::read(dir.join("wal")).unwrap()];
    let dest = t.path().join("repair");
    let report = recover_to(&dir, &dest, 1 << 20).unwrap();
    assert_eq!(before, [std::fs::read(dir.join("data")).unwrap(), std::fs::read(dir.join("wal")).unwrap()]);
    let out = PageWalStore::open(&dest.join("current"), false, CACHE).unwrap();
    assert_eq!(rows(&out), want);
    assert_eq!(report["current_rows"], want.len());
}

/// The WAL of one database beside the data file of another is refused.
#[test]
fn the_wal_of_another_database_is_refused() {
    let t = tempfile::tempdir().unwrap();
    let dirs: Vec<PathBuf> = ["a", "b"].iter().map(|n| t.path().join(n)).collect();
    for d in &dirs {
        let mut s = seeded(d);
        s.put(&key(9000), &value(1, 2, 100)).unwrap();
        s.commit().unwrap();
    }
    std::fs::copy(dirs[0].join("wal"), dirs[1].join("wal")).unwrap();
    assert!(PageWalStore::open(&dirs[1], false, CACHE).is_err());
}

/// What one random history of saves leaves behind does not depend on the
/// WAL form: the rows are equal after every commit, rollback and reopen, and
/// after the last checkpoint every page of the data file past the two header
/// pages is byte for byte the same.
#[test]
fn the_same_history_gives_the_same_rows_and_data_file_in_both_forms() {
    let t = tempfile::tempdir().unwrap();
    let dirs = [t.path().join("frames"), t.path().join("records")];
    let frames = {
        let _frames = WalFrames::pin();
        PageWalStore::open(&dirs[0], true, 256 << 10).unwrap()
    };
    let records_store = PageWalStore::open(&dirs[1], true, 256 << 10).unwrap();
    let mut stores = vec![frames, records_store];
    let mut r = Lcg(42);
    let mut commits = 0;
    for step in 0..6000u64 {
        let op = r.next() % 100;
        let k = r.next() % 700;
        let len = match r.next() % 20 {
            0 => 9000,
            1..=3 => 1500,
            _ => 40 + (r.next() % 300) as usize,
        };
        let fill = r.next() as u8;
        for s in stores.iter_mut() {
            match op {
                0..=59 => s.put(&key(k), &value(k, fill, len)).unwrap(),
                60..=84 => {
                    s.delete(&key(k)).unwrap();
                }
                85..=95 => s.commit().unwrap(),
                96 => s.rollback().unwrap(),
                97 => {
                    s.commit().unwrap();
                    s.checkpoint().unwrap();
                }
                _ => {}
            }
        }
        if op >= 98 {
            // Close and open again. What was not committed is gone in both.
            stores.clear();
            for d in &dirs {
                stores.push(PageWalStore::open(d, false, 256 << 10).unwrap());
            }
        }
        if op >= 85 {
            commits += 1;
            assert_eq!(rows(&stores[0]), rows(&stores[1]), "step {step}, operation {op}");
        }
    }
    for s in stores.iter_mut() {
        s.commit().unwrap();
        s.checkpoint().unwrap();
    }
    assert_eq!(rows(&stores[0]), rows(&stores[1]));
    assert!(commits > 300 && rows(&stores[0]).len() > 100);
    drop(stores);
    let a = std::fs::read(dirs[0].join("data")).unwrap();
    let b = std::fs::read(dirs[1].join("data")).unwrap();
    assert_eq!(a.len(), b.len(), "data file length");
    for (no, (pa, pb)) in a.chunks(PAGE).zip(b.chunks(PAGE)).enumerate().skip(2) {
        assert!(pa == pb, "page {no} differs between the two forms");
    }
    // The WAL written by each form is the form it was created with.
    assert_eq!(std::fs::metadata(dirs[0].join("wal")).unwrap().len(), 0);
}

/// A database created with whole-page frames keeps them when it is opened
/// and written by a release whose new databases have change records: its
/// WAL is still frames and its header still declares the same features. A
/// database created now has records.
#[test]
fn an_existing_database_keeps_the_wal_form_it_was_created_with() {
    let t = tempfile::tempdir().unwrap();
    let old = t.path().join("old");
    let pin = WalFrames::pin();
    let mut s = PageWalStore::open(&old, true, CACHE).unwrap();
    drop(pin);
    s.put(&key(1), &value(1, 1, 100)).unwrap();
    s.commit().unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let header = std::fs::read(old.join("data")).unwrap()[..PAGE].to_vec();
    let features = |page: &[u8]| {
        let at = page.windows(8).position(|w| w == b"E4PWAL02").expect("header magic");
        u64::from_le_bytes(page[at + 48..at + 56].try_into().unwrap())
    };
    let was = features(&header);

    let mut s = PageWalStore::open(&old, false, CACHE).unwrap();
    s.put(&key(2), &value(2, 2, 100)).unwrap();
    s.commit().unwrap();
    drop(s);
    let wal = std::fs::read(old.join("wal")).unwrap();
    assert_eq!(&wal[..8], b"E4PWAL02", "the old database's WAL is still frames");
    assert_eq!(wal.len() % (PAGE + 48), 0);
    let mut s = PageWalStore::open(&old, false, CACHE).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    assert_eq!(features(&std::fs::read(old.join("data")).unwrap()[..PAGE]), was);

    let new = t.path().join("new");
    let mut s = PageWalStore::open(&new, true, CACHE).unwrap();
    s.put(&key(1), &value(1, 1, 100)).unwrap();
    s.commit().unwrap();
    drop(s);
    assert_eq!(&std::fs::read(new.join("wal")).unwrap()[..4], b"E4R1");
    assert_eq!(features(&std::fs::read(new.join("data")).unwrap()[..PAGE]), was | 2);
}
