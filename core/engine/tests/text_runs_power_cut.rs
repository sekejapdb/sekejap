//! A power cut during a save that changes a full-text index in the runs form.
//!
//! Such a save may, inside its own transaction, pack the pending entries into
//! a new run, merge runs, delete retired runs and add words to the word
//! list. The WAL is cut at six points inside each of 80 saves. The database
//! then opens with the answers it gave before that save, or after it when
//! the save is whole, and the verifier finds the index clean. Never a mix.
//! Invented words only.

use kernel::{
    io::IoMode,
    store::{Config, SyncMode},
};
use sekejap_core::{
    collections::{
        verification::{verify_indexed_source, VerificationLimits},
        CollectionId, CollectionOptions, Database, IndexId, TextCandidates, TextMatch,
    },
    Kind,
};
use serde_json::json;
use std::path::Path;

const SYLLABLES: [&str; 16] = [
    "ka", "lo", "mi", "ne", "ru", "sa", "te", "vo", "ba", "di", "ge", "hu", "ja", "ko", "la", "mo",
];
/// One of 150 invented words of three syllables.
fn word(n: u64) -> String {
    let n = (n % 150) * 23 + 5;
    (0..3).map(|i| SYLLABLES[((n >> (4 * i)) % 16) as usize]).collect()
}
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn config() -> Config {
    // Small limits, so most saves of this test pack, merge or add words.
    // Read once per process, before the first use.
    std::env::set_var("SEKEJAP_TEXT_PENDING_LIMIT", "768");
    std::env::set_var("SEKEJAP_TEXT_RECENT_WORDS", "30");
    Config { budget_bytes: 4 << 20, io: IoMode::Buffered, sync: SyncMode::Off }
}

fn copy_dir(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(to);
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

/// What the index answers: the rows and scores of 20 exact words, and of 6
/// words typed with one letter wrong.
fn answers(db: &Database, index: IndexId) -> Vec<Vec<(u64, u64)>> {
    let mut out = Vec::new();
    let mut ask = |query: &str, matching: TextMatch| {
        let hits = db.query_text(index, query, matching, 2000, TextCandidates::All, 1 << 22, || false).unwrap();
        let mut rows: Vec<(u64, u64)> = hits.iter().map(|h| (h.id.sequence, h.score.to_bits())).collect();
        rows.sort_unstable();
        out.push(rows);
    };
    for n in 0..20 {
        ask(&word(n * 7), TextMatch::Any);
    }
    for n in 0..6 {
        let mut typed = word(n * 11).into_bytes();
        typed[5] = if typed[5] == b'u' { b'e' } else { b'u' };
        ask(std::str::from_utf8(&typed).unwrap(), TextMatch::Search);
    }
    out
}

fn save(db: &mut Database, notes: CollectionId, rng: &mut Lcg, next: &mut u64) {
    for _ in 0..3 {
        let body: Vec<String> = (0..8).map(|_| word(rng.next())).collect();
        let key = match rng.next() % 10 {
            0..=2 if *next > 0 => format!("n{:05}", rng.next() % *next),
            _ => {
                *next += 1;
                format!("n{:05}", *next - 1)
            }
        };
        if rng.next() % 8 == 0 {
            let _ = db.delete(notes, &key).unwrap();
        } else {
            db.put(notes, &key, &json!({ "body": body.join(" ") })).unwrap();
        }
    }
    db.commit().unwrap();
}

#[test]
fn a_wal_cut_inside_a_save_that_packs_or_merges_opens_as_before_or_after_it() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let before = temp.path().join("before");
    let work = temp.path().join("work");
    let mut db = Database::create(&path, config()).unwrap();
    let notes = db
        .create_collection("notes", vec![("body".into(), Kind::Text)], CollectionOptions::default())
        .unwrap();
    let index = db.create_text_index(notes, "body_text", "body").unwrap();
    while !db.build_index_step(index, 64).unwrap() {
        db.commit().unwrap();
    }
    db.commit().unwrap();
    assert!(db.text_index_has_runs(index).unwrap(), "this test is about the runs form");
    let (mut rng, mut next) = (Lcg(17), 0u64);
    // Some rows first, so the saves under test change an index that has runs.
    for _ in 0..40 {
        save(&mut db, notes, &mut rng, &mut next);
    }
    let wal = |dir: &Path| std::fs::metadata(dir.join("wal")).unwrap().len();
    let (mut cuts, mut packing, mut merging) = (0, 0, 0);
    for round in 0..80 {
        // The files as they are before the save. Nothing is buffered outside
        // them: every commit so far reached the WAL file.
        let was = answers(&db, index);
        let runs_before = db.text_index_runs(index).unwrap();
        copy_dir(&path, &before);
        let start = wal(&path);
        save(&mut db, notes, &mut rng, &mut next);
        let end = wal(&path);
        assert!(end > start, "round {round}: a checkpoint ran; the test must stay under its size");
        let now = answers(&db, index);
        let runs_after = db.text_index_runs(index).unwrap();
        if runs_after != runs_before {
            packing += 1;
            if runs_after.len() < runs_before.len() {
                merging += 1;
            }
        }
        let bytes = std::fs::read(path.join("wal")).unwrap();
        let span = end - start;
        let mut points: Vec<u64> = (1..=2).map(|i| start + span * i / 3).collect();
        points.extend([start, start + 1, end - 1, end]);
        points.sort_unstable();
        points.dedup();
        for cut in points {
            copy_dir(&before, &work);
            std::fs::write(work.join("wal"), &bytes[..cut as usize]).unwrap();
            {
                let opened = Database::open(&work, config())
                    .unwrap_or_else(|e| panic!("round {round}, cut at {cut} of {start}..{end}: {e}"));
                let got = answers(&opened, index);
                let want = if cut == end { &now } else { &was };
                assert!(got == *want, "round {round}, cut at {cut} of {start}..{end}: the answers are neither before nor after");
            }
            let mut issues = Vec::new();
            let report = verify_indexed_source(&work, VerificationLimits::default(), |i| issues.push(i.message.clone())).unwrap();
            assert!(report.complete && report.clean, "round {round}, cut at {cut}: {:?}", issues.iter().take(3).collect::<Vec<_>>());
            cuts += 1;
        }
    }
    eprintln!("{cuts} cut WALs opened; {packing} of 80 saves changed the runs, {merging} of them finished a merge");
    assert!(packing >= 10 && merging >= 1, "{packing} saves changed the runs and {merging} finished a merge");
}
