//! How much log a commit writes into a full-text index, in service mode.
//!
//! A full-text column keeps, for every word, the rows that hold it. When a
//! commit adds rows, every distinct word in them is touched. These tests
//! write invented words only: syllables put together by a fixed generator,
//! so every run writes the same text.

use sekejap::Db;
use serde_json::json;

const SYLLABLES: [&str; 24] = [
    "ka", "lo", "mi", "ne", "ru", "sa", "te", "vo", "ba", "di", "ge", "hu", "ja", "ko", "la", "mo",
    "na", "pi", "re", "so", "tu", "wa", "ye", "zo",
];

/// A word from a number: three or four syllables, so 24^3 + 24^4 words exist.
fn word(n: u64) -> String {
    let mut n = n;
    let mut w = String::new();
    let len = 3 + (n % 2) as usize;
    n /= 2;
    for _ in 0..len {
        w.push_str(SYLLABLES[(n % 24) as usize]);
        n /= 24;
    }
    w
}

/// A fixed pseudo-random sequence (64-bit LCG), so the text is the same each run.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// One note body: `words` words drawn from a vocabulary of `vocab` words.
fn body(rng: &mut Lcg, words: usize, vocab: u64) -> String {
    (0..words).map(|_| word(rng.next() % vocab)).collect::<Vec<_>>().join(" ")
}

fn log_written(db: &Db) -> u64 {
    let mut tx = db.transaction().unwrap();
    let n = tx.database().io_counters().unwrap().wal_bytes_written;
    drop(tx);
    n
}

fn insert(db: &Db, first: usize, bodies: &[String]) -> sekejap::Result<()> {
    let mut tx = db.transaction()?;
    for (i, b) in bodies.iter().enumerate() {
        tx.execute(
            "INSERT INTO notes (_key, body) VALUES ($1, $2)",
            &[json!(format!("n{:06}", first + i)), json!(b)],
        )?;
    }
    tx.commit()
}

/// An application adds notes to a table that already holds ten thousand
/// of them, in one commit of 200 notes with 120 words each: about 20,000
/// distinct words. A database must take that commit. In 0.20.1 each
/// distinct word cost about two 4 KiB pages of log, the log allows 16 MiB
/// per commit, and the commit was refused with "page-WAL managed-byte
/// allowance".
#[test]
fn a_commit_of_many_text_rows_into_a_large_text_index_is_taken() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Db::open_service(tmp.path().join("store")).unwrap();
    db.execute("CREATE TABLE notes (_key TEXT PRIMARY KEY, body TEXT) WITH (fulltext: [body])", &[])
        .unwrap();
    let vocab = 40_000;
    let mut rng = Lcg(7);

    // The existing table: 10,000 notes, written ten at a time so that no
    // single commit is large.
    let mut next = 0;
    for _ in 0..1_000 {
        let bodies: Vec<String> = (0..10).map(|_| body(&mut rng, 120, vocab)).collect();
        insert(&db, next, &bodies).expect("a commit of 10 notes");
        next += 10;
    }

    let bodies: Vec<String> = (0..200).map(|_| body(&mut rng, 120, vocab)).collect();
    let distinct: std::collections::BTreeSet<&str> =
        bodies.iter().flat_map(|b| b.split(' ')).collect();
    let before = log_written(&db);
    let result = insert(&db, next, &bodies);
    let written = log_written(&db) - before;
    eprintln!(
        "200 notes, {} distinct words, into 10,000 notes: {} bytes of log; {:?}",
        distinct.len(),
        written,
        result
    );
    result.expect("a commit of 200 notes into a large text index");

    let rows = db.query("SELECT _key FROM notes", &[]).unwrap();
    assert_eq!(rows.len(), 10_200);
    db.close().unwrap();
}

fn notes_table(dir: &std::path::Path) -> Db {
    let db = Db::open_service(dir).unwrap();
    db.execute("CREATE TABLE notes (_key TEXT PRIMARY KEY, body TEXT) WITH (fulltext: [body])", &[])
        .unwrap();
    db
}

/// Load `count` notes of 120 words, ten per commit, then return the log
/// bytes of a commit that adds ONE more note.
fn one_note_after(count: usize) -> u64 {
    let tmp = tempfile::tempdir().unwrap();
    let db = notes_table(&tmp.path().join("store"));
    let mut rng = Lcg(7);
    let mut next = 0;
    while next < count {
        let bodies: Vec<String> = (0..10).map(|_| body(&mut rng, 120, 40_000)).collect();
        insert(&db, next, &bodies).unwrap();
        next += 10;
    }
    // Five single-note commits, and the largest of them: one commit may be
    // the one that folds pending entries, the others show the ordinary cost.
    let mut costs = Vec::new();
    for _ in 0..5 {
        let before = log_written(&db);
        insert(&db, next, &[body(&mut rng, 120, 40_000)]).unwrap();
        costs.push(log_written(&db) - before);
        next += 1;
    }
    db.close().unwrap();
    costs.sort_unstable();
    costs[2]
}

/// Law 2: what one note costs to save does not grow with the table. In
/// 0.20.1 the log of one note grew with the number of notes already there,
/// because each of its words was written into a different page.
#[test]
fn one_note_costs_the_same_log_in_a_small_and_a_large_table() {
    let small = one_note_after(500);
    let large = one_note_after(8_000);
    eprintln!("log bytes of one note: {small} after 500 notes, {large} after 8,000 notes");
    assert!(
        large * 2 <= small * 3,
        "one note cost {small} bytes of log after 500 notes and {large} after 8,000"
    );
    // One 120-word note is under 1 KB of text. Sixteen 4 KiB pages is a wide
    // bound on a whole-page log.
    assert!(large <= 16 * 4144, "one note cost {large} bytes of log");
}

/// A note is found by a search in the next statement after its commit.
#[test]
fn a_note_is_found_right_after_its_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let db = notes_table(&tmp.path().join("store"));
    insert(&db, 0, &["kalomi neru sate".to_string()]).unwrap();
    insert(&db, 1, &["vobadi neru gehu".to_string()]).unwrap();
    let found = |w: &str| -> Vec<String> {
        let sql = format!(
            "SELECT _key FROM notes WHERE to_tsvector('simple', body) @@ to_tsquery('simple', '{w}')"
        );
        let mut keys: Vec<String> = db
            .query(&sql, &[])
            .unwrap()
            .iter()
            .map(|r| r.json("_key").unwrap().as_str().unwrap().to_string())
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(found("kalomi"), ["n000000"]);
    assert_eq!(found("neru"), ["n000000", "n000001"]);
    db.execute("DELETE FROM notes WHERE _key = 'n000000'", &[]).unwrap();
    assert_eq!(found("neru"), ["n000001"]);
    assert_eq!(found("kalomi"), Vec::<String>::new());
    db.execute("UPDATE notes SET body = 'kalomi zoye' WHERE _key = 'n000001'", &[]).unwrap();
    assert_eq!(found("kalomi"), ["n000001"]);
    assert_eq!(found("neru"), Vec::<String>::new());
    db.close().unwrap();
}

/// Typo-tolerant search finds a word saved in the last commit, before the
/// index has packed it into a run, and still finds it after many more
/// commits have packed it. A word whose notes were all deleted is not found.
#[test]
fn a_misspelled_word_is_found_right_after_its_commit_and_after_later_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let db = notes_table(&tmp.path().join("store"));
    insert(&db, 0, &["kalominevo ruba".to_string()]).unwrap();
    insert(&db, 1, &["satevobadi ruba".to_string()]).unwrap();
    let found = |typed: &str| -> Vec<String> {
        let sql = format!("SELECT _key FROM notes WHERE search(body, '{typed}') LIMIT 100");
        let mut keys: Vec<String> = db
            .query(&sql, &[])
            .unwrap()
            .iter()
            .map(|r| r.json("_key").unwrap().as_str().unwrap().to_string())
            .collect();
        keys.sort();
        keys
    };
    // One letter wrong in a ten-letter word.
    assert_eq!(found("kalominavo"), ["n000000"]);
    assert_eq!(found("satevobado"), ["n000001"]);
    let mut rng = Lcg(3);
    let mut next = 2;
    for _ in 0..300 {
        let bodies: Vec<String> = (0..10).map(|_| body(&mut rng, 120, 40_000)).collect();
        insert(&db, next, &bodies).unwrap();
        next += 10;
    }
    assert_eq!(found("kalominavo"), ["n000000"]);
    db.execute("DELETE FROM notes WHERE _key = 'n000001'", &[]).unwrap();
    assert_eq!(found("satevobado"), Vec::<String>::new());
    assert_eq!(found("kalominavo"), ["n000000"]);
    db.close().unwrap();
}
