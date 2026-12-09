//! Reading a word from a full-text index in the runs form reads the runs that
//! hold the word, not every run.
//!
//! An index that saw its rows saved one batch at a time has many runs until
//! they merge. A word that appears in a few rows is held by one or two of
//! them. Opening its postings used to seek into every run and scan the block
//! found there, which made a top-10 search for a rare word 1.3 to 2 times
//! slower than the head-tier form of 0.20.1 on 10,000 saved rows (Pi 5,
//! 2026-12-09). Invented words only.

use kernel::{
    io::IoMode,
    store::{Config, SyncMode},
};
use sekejap_core::{
    collections::{
        CandidateDriver, CollectionOptions, Database, Projection, QueryBudget, QueryFilter,
        QueryOrder, QueryRequest, TextMatch,
    },
    Kind,
};
use serde_json::json;

const SYLLABLES: [&str; 16] = [
    "ka", "lo", "mi", "ne", "ru", "sa", "te", "vo", "ba", "di", "ge", "hu", "ja", "ko", "la", "mo",
];
fn word(n: u64) -> String {
    let n = (n % 900) * 4 + 1;
    (0..3).map(|i| SYLLABLES[((n >> (4 * i)) % 16) as usize]).collect()
}

/// The word that only a few late rows hold.
const RARE: &str = "zuzuzu";

/// The same rows, the same top-10 query of a rare word, in both forms. The
/// runs form may cost at most 10% more pager accesses than the head-tier
/// form, whatever its number of runs. Before the reader kept which runs hold
/// a word it cost 74 accesses over 8 runs against 36.
#[test]
fn a_rare_word_reads_only_the_runs_that_hold_it() {
    // Small pending entries flush often, so 3,000 rows make many runs.
    // Read once per process, before the first use.
    std::env::set_var("SEKEJAP_TEXT_PENDING_LIMIT", "8192");
    let (runs, in_runs) = rare_word_accesses(true);
    let (_, in_head_tier) = rare_word_accesses(false);
    eprintln!("{runs} runs: {in_runs} pager accesses; head-tier form {in_head_tier}");
    assert!(
        in_runs * 10 <= in_head_tier * 11,
        "{in_runs} pager accesses over {runs} runs against {in_head_tier} in the head-tier form"
    );
}

/// Rows saved into a table that already has its index; then one measured
/// top-10 query of the rare word. Returns the runs and the pager accesses.
fn rare_word_accesses(runs_form: bool) -> (usize, u64) {
    if runs_form {
        std::env::remove_var("SEKEJAP_TEXT_RUNS");
    } else {
        std::env::set_var("SEKEJAP_TEXT_RUNS", "0");
    }
    let temp = tempfile::tempdir().unwrap();
    let mut db = Database::create(
        temp.path().join("db"),
        Config { budget_bytes: 4 << 20, io: IoMode::Buffered, sync: SyncMode::Off },
    )
    .unwrap();
    let notes = db
        .create_collection("notes", vec![("body".into(), Kind::Text)], CollectionOptions::default())
        .unwrap();
    db.commit().unwrap();
    let index = db.create_text_index(notes, "body_text", "body").unwrap();
    db.commit().unwrap();
    db.build_index_to_ready(index, 256).unwrap();
    db.commit().unwrap();
    for n in 0..3000u64 {
        let mut body: Vec<String> = (0..14).map(|i| word(n * 31 + i * 7)).collect();
        if n % 997 == 5 {
            body.push(RARE.into());
        }
        db.put(notes, &format!("n{n:05}"), &json!({ "body": body.join(" ") })).unwrap();
        if n % 20 == 19 {
            db.commit().unwrap();
        }
    }
    db.commit().unwrap();
    std::env::remove_var("SEKEJAP_TEXT_RUNS");
    assert_eq!(db.text_index_has_runs(index).unwrap(), runs_form);
    let runs = db.text_index_runs(index).unwrap().len();
    assert!(!runs_form || runs >= 8, "the fixture must have many runs, it has {runs}");

    let top10 = |db: &Database| -> usize {
        let filters = [QueryFilter::Text { index, query: RARE, matching: TextMatch::Any }];
        let mut prepared = db
            .prepare_query(QueryRequest {
                collection: notes,
                filters: &filters,
                order: QueryOrder::Bm25 { index, query: RARE, matching: TextMatch::Any },
                projection: Projection::Ids,
                total_limit: Some(10),
                driver: CandidateDriver::Auto,
            })
            .unwrap();
        let mut found = 0;
        loop {
            let page = prepared.next_page(64, QueryBudget::unlimited(), || false).unwrap();
            found += page.rows.len();
            if page.done || page.rows.is_empty() {
                break;
            }
        }
        found
    };
    // The first query learns the word's frequency; the one measured reuses
    // it, as every later query of the same word does.
    assert_eq!(top10(&db), 4, "the rare word is in four rows");
    let before = db.pool_accesses().unwrap();
    assert_eq!(top10(&db), 4);
    (runs, db.pool_accesses().unwrap() - before)
}
