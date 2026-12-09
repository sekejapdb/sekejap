//! Building a full-text index in the runs form over rows that already exist.
//!
//! The build reads the rows in batches, sorts each batch by word and writes
//! it as one run. These tests pin what that must give: the same answers as
//! an index that saw every row as it was saved, a clean index, one run for a
//! table that fits one batch, and a build that was stopped part way and
//! finished later. Invented words only.

use kernel::{
    io::IoMode,
    store::{Config, SyncMode},
};
use sekejap_core::{
    collections::{
        verification::{verify_indexed_source, VerificationLimits},
        CollectionId, CollectionOptions, Database, IndexId, TextCandidates, TextMatch,
    },
    internal::logical_features,
    Kind,
};
use serde_json::json;
use std::path::Path;

const SYLLABLES: [&str; 16] = [
    "ka", "lo", "mi", "ne", "ru", "sa", "te", "vo", "ba", "di", "ge", "hu", "ja", "ko", "la", "mo",
];
/// One of 900 invented words of three syllables.
fn word(n: u64) -> String {
    let n = (n % 900) * 4 + 1;
    (0..3).map(|i| SYLLABLES[((n >> (4 * i)) % 16) as usize]).collect()
}
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

const ROWS: u64 = 2600;

fn config() -> Config {
    // One batch of the build is 500 rows here, so the table below is built
    // in six batches. Read once per process, before the first use.
    std::env::set_var("SEKEJAP_TEXT_BUILD_ROWS", "500");
    Config { budget_bytes: 4 << 20, io: IoMode::Buffered, sync: SyncMode::Off }
}

fn body(rng: &mut Lcg) -> String {
    (0..14).map(|_| word(rng.next())).collect::<Vec<_>>().join(" ")
}

/// A table of `rows` rows with no index.
fn table(path: &Path, rows: u64) -> CollectionId {
    let mut db = Database::create(path, config()).unwrap();
    let notes = db
        .create_collection("notes", vec![("body".into(), Kind::Text)], CollectionOptions::default())
        .unwrap();
    let mut rng = Lcg(31);
    for n in 0..rows {
        db.put(notes, &format!("n{n:05}"), &json!({ "body": body(&mut rng) })).unwrap();
        if n % 50 == 49 {
            db.commit().unwrap();
        }
    }
    db.commit().unwrap();
    notes
}

/// The same rows saved into a table whose index was there from the start.
fn saved_with_the_index(path: &Path, rows: u64) -> (CollectionId, IndexId) {
    let mut db = Database::create(path, config()).unwrap();
    let notes = db
        .create_collection("notes", vec![("body".into(), Kind::Text)], CollectionOptions::default())
        .unwrap();
    db.commit().unwrap();
    let index = db.create_text_index(notes, "body_text", "body").unwrap();
    db.commit().unwrap();
    db.build_index_to_ready(index, 256).unwrap();
    db.commit().unwrap();
    let mut rng = Lcg(31);
    for n in 0..rows {
        db.put(notes, &format!("n{n:05}"), &json!({ "body": body(&mut rng) })).unwrap();
        if n % 50 == 49 {
            db.commit().unwrap();
        }
    }
    db.commit().unwrap();
    (notes, index)
}

/// Rows and scores of 30 exact words, and rows of 8 words typed with one
/// letter wrong.
fn answers(db: &Database, index: IndexId) -> Vec<Vec<(u64, u64)>> {
    let mut out = Vec::new();
    let mut ask = |query: &str, matching: TextMatch| {
        let hits = db.query_text(index, query, matching, 5000, TextCandidates::All, 1 << 22, || false).unwrap();
        let mut rows: Vec<(u64, u64)> = hits.iter().map(|h| (h.id.sequence, h.score.to_bits())).collect();
        rows.sort_unstable();
        out.push(rows);
    };
    for n in 0..30 {
        ask(&word(n * 29), TextMatch::Any);
    }
    for n in 0..8 {
        let mut typed = word(n * 53).into_bytes();
        typed[5] = if typed[5] == b'u' { b'e' } else { b'u' };
        ask(std::str::from_utf8(&typed).unwrap(), TextMatch::Search);
    }
    out
}

fn clean(path: &Path) {
    let mut issues = Vec::new();
    let report = verify_indexed_source(path, VerificationLimits::default(), |i| issues.push(i.message.clone())).unwrap();
    assert!(report.complete && report.clean, "{:?}", issues.iter().take(3).collect::<Vec<_>>());
}

/// A table that fits one batch is built as one run. The index answers as
/// one that saw each row saved, score for score, and verifies clean.
#[test]
fn a_table_that_fits_one_batch_is_built_as_one_run() {
    let temp = tempfile::tempdir().unwrap();
    let (built, saved) = (temp.path().join("built"), temp.path().join("saved"));
    let notes = table(&built, 400);
    let index = {
        let mut db = Database::open(&built, config()).unwrap();
        let index = db.create_text_index(notes, "body_text", "body").unwrap();
        db.commit().unwrap();
        db.build_index_to_ready(index, 256).unwrap();
        db.commit().unwrap();
        assert!(db.text_index_has_runs(index).unwrap());
        assert_eq!(db.text_index_runs(index).unwrap().len(), 1);
        index
    };
    let (_, other) = saved_with_the_index(&saved, 400);
    let (a, b) = (Database::open(&built, config()).unwrap(), Database::open(&saved, config()).unwrap());
    let got = answers(&a, index);
    assert!(got.iter().filter(|rows| !rows.is_empty()).count() > 20, "the queries find rows");
    assert!(got == answers(&b, other), "built and saved indexes answer differently");
    drop((a, b));
    clean(&built);
}

/// A larger table is built in several batches, one run each, and answers
/// the same. Rows saved after the build are found too.
#[test]
fn a_table_of_several_batches_is_built_batch_by_batch() {
    let temp = tempfile::tempdir().unwrap();
    let (built, saved) = (temp.path().join("built"), temp.path().join("saved"));
    let notes = table(&built, ROWS);
    let index = {
        let mut db = Database::open(&built, config()).unwrap();
        let index = db.create_text_index(notes, "body_text", "body").unwrap();
        db.commit().unwrap();
        db.build_index_to_ready(index, 256).unwrap();
        db.commit().unwrap();
        let runs = db.text_index_runs(index).unwrap().len();
        assert!((2..=6).contains(&runs), "{ROWS} rows in batches of 500 left {runs} runs");
        index
    };
    let (_, other) = saved_with_the_index(&saved, ROWS);
    {
        let (a, b) = (Database::open(&built, config()).unwrap(), Database::open(&saved, config()).unwrap());
        assert!(answers(&a, index) == answers(&b, other), "built and saved indexes answer differently");
    }
    clean(&built);
    // The same later saves into both.
    for (path, _) in [(&built, index), (&saved, other)] {
        let mut db = Database::open(path, config()).unwrap();
        let mut rng = Lcg(77);
        for n in 0..300u64 {
            db.put(notes, &format!("n{:05}", n * 7), &json!({ "body": body(&mut rng) })).unwrap();
            if n % 20 == 19 {
                db.commit().unwrap();
            }
        }
        db.commit().unwrap();
    }
    {
        let (a, b) = (Database::open(&built, config()).unwrap(), Database::open(&saved, config()).unwrap());
        assert!(answers(&a, index) == answers(&b, other), "after later saves the two indexes answer differently");
    }
    clean(&built);
}

/// The build is stopped after one, two, three and four of its commits, the
/// database is closed, rows are saved while the index is half built, and
/// the build is finished afterwards. Every time the index verifies clean and
/// answers as the index that saw every row saved.
#[test]
fn a_build_stopped_part_way_is_finished_later() {
    let temp = tempfile::tempdir().unwrap();
    let saved = temp.path().join("saved");
    let (notes, other) = saved_with_the_index(&saved, ROWS);
    {
        let mut db = Database::open(&saved, config()).unwrap();
        db.put(notes, "late", &json!({ "body": format!("{} {}", word(3), word(600)) })).unwrap();
        db.commit().unwrap();
    }
    let want = answers(&Database::open(&saved, config()).unwrap(), other);
    for stop in 1..=4usize {
        let path = temp.path().join(format!("stopped-{stop}"));
        let notes = table(&path, ROWS);
        let index = {
            let mut db = Database::open(&path, config()).unwrap();
            let index = db.create_text_index(notes, "body_text", "body").unwrap();
            db.commit().unwrap();
            db.build_index_to_ready_capped(index, 256, Some(stop)).unwrap();
            index
        };
        {
            // A save while the index is still being built.
            let mut db = Database::open(&path, config()).unwrap();
            db.put(notes, "late", &json!({ "body": format!("{} {}", word(3), word(600)) })).unwrap();
            db.commit().unwrap();
            db.build_index_to_ready(index, 256).unwrap();
            db.commit().unwrap();
        }
        clean(&path);
        let db = Database::open(&path, config()).unwrap();
        assert!(answers(&db, index) == want, "stopped after {stop} commits: the finished index answers differently");
    }
}

/// A build packs each row's length into blocks of 256 rows instead of one
/// entry per row, and it does so without the segment feature bit, which
/// would change how the file's other text indexes are written. Later
/// updates and deletes of built rows override the packed lengths: the index
/// answers as the one that saw every change as it was saved, verifies clean,
/// and the file opens again.
#[test]
fn a_build_packs_lengths_and_later_changes_override_them() {
    const SEGMENT_FEATURE: u64 = 0x40;
    let temp = tempfile::tempdir().unwrap();
    let (built, saved) = (temp.path().join("built"), temp.path().join("saved"));
    let notes = table(&built, ROWS);
    let index = {
        let mut db = Database::open(&built, config()).unwrap();
        let index = db.create_text_index(notes, "body_text", "body").unwrap();
        db.commit().unwrap();
        db.build_index_to_ready(index, 256).unwrap();
        db.commit().unwrap();
        assert!(db.text_index_has_runs(index).unwrap());
        assert_eq!(logical_features(&db) & SEGMENT_FEATURE, 0, "the build set the segment bit");
        index
    };
    let (_, other) = saved_with_the_index(&saved, ROWS);
    for path in [&built, &saved] {
        let mut db = Database::open(path, config()).unwrap();
        let mut rng = Lcg(91);
        for n in 0..200u64 {
            db.put(notes, &format!("n{:05}", n * 11), &json!({ "body": body(&mut rng) })).unwrap();
            if n % 25 == 24 {
                db.commit().unwrap();
            }
        }
        for n in 0..150u64 {
            assert!(db.delete(notes, &format!("n{:05}", n * 13 + 5)).unwrap());
            if n % 25 == 24 {
                db.commit().unwrap();
            }
        }
        db.commit().unwrap();
    }
    {
        let (a, b) = (Database::open(&built, config()).unwrap(), Database::open(&saved, config()).unwrap());
        let got = answers(&a, index);
        assert!(got.iter().filter(|rows| !rows.is_empty()).count() > 20, "the queries find rows");
        assert!(got == answers(&b, other), "after updates and deletes the two indexes answer differently");
    }
    clean(&built);
}
