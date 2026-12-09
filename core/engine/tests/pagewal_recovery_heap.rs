//! Opening a database after a crash: the memory the WAL replay holds.
//!
//! In the WAL of change records a page can have up to sixteen change
//! records after its whole page, and the open walk keeps a reference to each
//! record of a page until the page is written whole again. So the memory of
//! an open may grow with the number of pages in the WAL, but not with the
//! number of commits that touched the same pages. This test measures the
//! largest live heap during an open after 50 and after 800 commits to the
//! same rows, with a counting allocator, and requires it to stay flat.

use sekejap_core::pagewal::PageWalStore;
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ON: AtomicBool = AtomicBool::new(false);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if ON.load(Ordering::Relaxed) && !p.is_null() {
            let now = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        if ON.load(Ordering::Relaxed) {
            // A block freed while counting may have been allocated before;
            // the live count saturates at zero rather than wrapping.
            let _ = LIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |live| {
                Some(live.saturating_sub(layout.size()))
            });
        }
        unsafe { System.dealloc(p, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const CACHE: usize = 4 << 20;
const ROWS: u64 = 2000;

fn value(i: u64, version: u64) -> Vec<u8> {
    let mut v = vec![(version % 251) as u8; 200];
    v[..8].copy_from_slice(&i.to_le_bytes());
    v[8..16].copy_from_slice(&version.to_le_bytes());
    v
}

fn copy_dir(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

/// The largest live heap during one open of a copy of `dir` taken while its
/// writer is still open, which is the state a crash leaves.
fn open_peak(dir: &Path, copy: &Path) -> (usize, u64) {
    copy_dir(dir, copy);
    let wal = std::fs::metadata(copy.join("wal")).unwrap().len();
    LIVE.store(0, Ordering::Relaxed);
    PEAK.store(0, Ordering::Relaxed);
    ON.store(true, Ordering::Relaxed);
    // A small page cache, so that the cache does not hide what the replay
    // itself holds.
    let store = PageWalStore::open(copy, false, 64 << 10).unwrap();
    ON.store(false, Ordering::Relaxed);
    let peak = PEAK.load(Ordering::Relaxed);
    // The open replayed every commit: the last version is there.
    assert!(store.get(&5u64.to_be_bytes()).unwrap().is_some());
    drop(store);
    (peak, wal)
}

/// 50 and 800 commits, each changing the same 40 rows. The open after 800
/// replays sixteen times as many records over the same pages; its largest
/// live heap may not be more than 1.25 times the open after 50. Whole-page
/// frames write 40 pages per commit, so for them it is 5 and 40 commits,
/// which keeps their WAL under its 16 MiB allowance. A held reader keeps
/// the writer from checkpointing in between.
#[test]
fn the_heap_of_an_open_does_not_grow_with_the_commits_in_the_wal() {
    for records in [true, false] {
        let _frames = (!records).then(sekejap_core::internal::WalFrames::pin);
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("db");
        let mut s = PageWalStore::open(&dir, true, CACHE).unwrap();
        assert_eq!(sekejap_core::pagewal::has_wal_records(&dir).unwrap(), records);
        for i in 0..ROWS {
            s.put(&i.to_be_bytes(), &value(i, 0)).unwrap();
        }
        s.commit().unwrap();
        s.checkpoint().unwrap();
        let reader = s.snapshot().unwrap();
        let mut peaks = Vec::new();
        let mut version = 0;
        let counts: [u64; 2] = if records { [50, 800] } else { [5, 40] };
        for commits in counts {
            while version < commits {
                version += 1;
                for n in 0..40u64 {
                    let i = n * 50;
                    s.put(&i.to_be_bytes(), &value(i, version)).unwrap();
                }
                s.commit().unwrap();
            }
            let (peak, wal) = open_peak(&dir, &temp.path().join(format!("copy-{commits}")));
            eprintln!("records {records}: {commits} commits, WAL {wal} bytes, open peak heap {peak} bytes");
            peaks.push((peak, wal));
        }
        drop(reader);
        let ((small, small_wal), (large, large_wal)) = (peaks[0], peaks[1]);
        assert!(large_wal > small_wal * 4, "the second WAL must hold many more commits");
        assert!(
            large * 4 <= small * 5,
            "records {records}: open peak heap {large} bytes after {} commits against {small} after {}",
            counts[1],
            counts[0]
        );
    }
}
