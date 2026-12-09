//! What a walk over the words of a full-text index reads.
//!
//! Typo-tolerant search walks the words of the index to find those close to
//! what was typed. The index keeps its postings in several runs, more of
//! them as the table grows. The walk reads one word list for the whole index,
//! so the pages it reads must not grow with the number of runs.
//!
//! The queries here are close to many words and within one edit of none, so
//! the walk accepts nothing and the count is the walk alone. A term the walk
//! accepts costs one lookup per run on top; that part is not measured here.

use kernel::{
    io::IoMode,
    store::{Config, SyncMode},
};
use sekejap_core::{
    collections::{CollectionOptions, Database},
    Kind,
};
use serde_json::json;

const SYLLABLES: [&str; 16] = [
    "ka", "lo", "mi", "ne", "ru", "sa", "te", "vo", "ba", "di", "ge", "hu", "ja", "ko", "la", "mo",
];
/// One of 600 invented words of three syllables.
fn word(n: u64) -> String {
    let n = (n % 600) * 6 + 1;
    (0..3).map(|i| SYLLABLES[((n >> (4 * i)) % 16) as usize]).collect()
}
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[test]
fn a_word_walk_reads_the_same_pages_however_many_runs_the_index_has() {
    // A small flush limit, so a few thousand short rows make many runs and
    // several levels of them. Read once per process, before the first use.
    std::env::set_var("SEKEJAP_TEXT_PENDING_LIMIT", "2048");
    // New words join the word list after 100 of them, so the 600 words of
    // this table are in the list and the walk reads them from its pages.
    std::env::set_var("SEKEJAP_TEXT_RECENT_WORDS", "100");
    let temp = tempfile::tempdir().unwrap();
    let cfg = Config { budget_bytes: 4 << 20, io: IoMode::Buffered, sync: SyncMode::Off };
    let mut db = Database::create(temp.path().join("db"), cfg).unwrap();
    let collection = db
        .create_collection("notes", vec![("body".into(), Kind::Text)], CollectionOptions::default())
        .unwrap();
    let index = db.create_text_index(collection, "body_text", "body").unwrap();
    while !db.build_index_step(index, 256).unwrap() {
        db.commit().unwrap();
    }
    db.commit().unwrap();
    assert!(db.text_index_has_runs(index).unwrap(), "this test is about the runs form");

    let mut rng = Lcg(11);
    let mut next = 0u64;
    let mut add = |db: &mut Database, rows: u64| {
        for _ in 0..rows {
            let body: Vec<String> = (0..12).map(|_| word(rng.next())).collect();
            db.put(collection, &format!("n{next:06}"), &json!({ "body": body.join(" ") })).unwrap();
            next += 1;
            if next % 5 == 0 {
                db.commit().unwrap();
            }
        }
        db.commit().unwrap();
    };
    // Forty tokens: a word of the table with its last syllable replaced by
    // two letters no word has. Four letters match many words; no word and no
    // beginning of a word is within one edit.
    let queries: Vec<String> = (0..40u64)
        .map(|i| {
            let w = word(i * 13);
            format!("{}zz", &w[..4])
        })
        .collect();
    let measure = |db: &Database| -> (u64, usize) {
        let (mut pages, mut visited) = (0, 0);
        for q in &queries {
            let before = db.pool_accesses().unwrap();
            let found = db.search_expansion(index, q).unwrap();
            pages += db.pool_accesses().unwrap() - before;
            assert_eq!(found.terms, 0, "`{q}` is within one edit of a word: {found:?}");
            assert!(!found.truncated);
            visited += found.visited;
        }
        (pages, visited)
    };

    // Enough rows that every one of the 600 words is in the index.
    add(&mut db, 600);
    let (small_pages, small_visited) = measure(&db);
    // Ten times the rows: many more runs, and the same 600 words.
    add(&mut db, 6000);
    let (large_pages, large_visited) = measure(&db);
    eprintln!(
        "pages read by 40 word walks: {small_pages} at 600 rows, {large_pages} at 6,600 rows; words visited {small_visited} and {large_visited}"
    );
    assert!(small_visited > 40, "the walks visited {small_visited} words in all");
    assert_eq!(small_visited, large_visited, "the same words are walked at both sizes");
    assert!(
        large_pages * 2 <= small_pages * 3,
        "40 word walks read {small_pages} pages at 600 rows and {large_pages} at 6,600 rows"
    );
}
