//! A full-text search answers from the rows that exist now, whatever the
//! order and the grouping of the saves that produced them.
//!
//! Two databases end with the same notes. The first reaches them through
//! many small commits, with updates and deletes on the way. The second
//! inserts the final notes once. Every word must match the same notes with
//! the same BM25 score in both, and the matches must be exactly the notes
//! whose text holds the word. Invented words only.
//!
//! The flush limit of the text index is set small for this process, so the
//! first database flushes and merges many times.

use sekejap::Db;
use serde_json::json;
use std::collections::BTreeMap;

const SYLLABLES: [&str; 12] = [
    "ka", "lo", "mi", "ne", "ru", "sa", "te", "vo", "ba", "di", "ge", "hu",
];

/// A word of `len` syllables, so 12^len words exist.
fn word(n: u64, len: usize) -> String {
    let mut n = n;
    let mut w = String::new();
    for _ in 0..len {
        w.push_str(SYLLABLES[(n % 12) as usize]);
        n /= 12;
    }
    w
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

fn body(rng: &mut Lcg, vocab: u64, len: usize) -> String {
    let words = 5 + rng.next() % 40;
    (0..words).map(|_| word(rng.next() % vocab, len)).collect::<Vec<_>>().join(" ")
}

fn open(dir: &std::path::Path) -> Db {
    let db = Db::open(dir).unwrap();
    db.execute(
        "CREATE TABLE notes (_key TEXT PRIMARY KEY, body TEXT) WITH (index: none, fulltext: [body])",
        &[],
    )
    .unwrap();
    db
}

/// `_key -> score` of every note matching `w`.
fn search(db: &Db, w: &str) -> BTreeMap<String, u64> {
    let sql = format!(
        "SELECT _key, bm25(body, '{w}') AS score FROM notes \
         WHERE to_tsvector('simple', body) @@ to_tsquery('simple', '{w}') \
         ORDER BY bm25(body, '{w}') DESC"
    );
    db.query(&sql, &[])
        .unwrap()
        .iter()
        .map(|r| {
            let key = r.json("_key").unwrap().as_str().unwrap().to_string();
            let score = r.json("score").unwrap().as_f64().unwrap();
            (key, score.to_bits())
        })
        .collect()
}

/// Two databases with the same notes: `history` reached them through 600
/// commits of inserts, updates and deletes, `once` inserted them in one.
fn pair(
    dir: &std::path::Path,
    vocab: u64,
    len: usize,
) -> (Db, Db, BTreeMap<String, String>) {
    std::env::set_var("SEKEJAP_TEXT_PENDING_LIMIT", "4096");
    // New words join the word list in batches of this many, so the 600
    // commits pass through that step many times.
    std::env::set_var("SEKEJAP_TEXT_RECENT_WORDS", "300");
    let history = open(&dir.join("history"));
    let mut rng = Lcg(11);
    let mut now: BTreeMap<String, String> = BTreeMap::new();
    let mut next = 0u64;
    for _ in 0..600 {
        let mut tx = history.transaction().unwrap();
        for _ in 0..1 + rng.next() % 8 {
            let pick = rng.next() % 10;
            if pick < 6 || now.is_empty() {
                let key = format!("n{next:06}");
                next += 1;
                let text = body(&mut rng, vocab, len);
                tx.execute("INSERT INTO notes (_key, body) VALUES ($1, $2)", &[json!(key), json!(text)])
                    .unwrap();
                now.insert(key, text);
            } else {
                let at = (rng.next() as usize) % now.len();
                let key = now.keys().nth(at).unwrap().clone();
                if pick < 8 {
                    let text = body(&mut rng, vocab, len);
                    tx.execute("UPDATE notes SET body = $2 WHERE _key = $1", &[json!(key), json!(text)])
                        .unwrap();
                    now.insert(key, text);
                } else {
                    tx.execute("DELETE FROM notes WHERE _key = $1", &[json!(key)]).unwrap();
                    now.remove(&key);
                }
            }
        }
        tx.commit().unwrap();
    }
    let once = open(&dir.join("once"));
    {
        let mut tx = once.transaction().unwrap();
        for (key, text) in &now {
            tx.execute("INSERT INTO notes (_key, body) VALUES ($1, $2)", &[json!(key), json!(text)])
                .unwrap();
        }
        tx.commit().unwrap();
    }
    (history, once, now)
}

/// `_key`s the typo-tolerant, prefix-completing `search()` finds.
fn tolerant(db: &Db, w: &str) -> Vec<String> {
    let sql = format!("SELECT _key FROM notes WHERE search(body, '{w}') LIMIT 10000");
    let mut keys: Vec<String> = db
        .query(&sql, &[])
        .unwrap()
        .iter()
        .map(|r| r.json("_key").unwrap().as_str().unwrap().to_string())
        .collect();
    keys.sort();
    keys
}

#[test]
fn search_answers_depend_on_the_rows_not_on_how_they_were_saved() {
    let vocab = 400;
    let tmp = tempfile::tempdir().unwrap();
    let (history, once, now) = pair(tmp.path(), vocab, 3);

    let mut checked = 0;
    for n in 0..vocab {
        let w = word(n, 3);
        let expected: Vec<&String> = now
            .iter()
            .filter(|(_, text)| text.split(' ').any(|t| t == w))
            .map(|(key, _)| key)
            .collect();
        let a = search(&history, &w);
        let b = search(&once, &w);
        assert_eq!(a.keys().collect::<Vec<_>>(), expected, "notes matching {w}, saved in many commits");
        assert_eq!(b.keys().collect::<Vec<_>>(), expected, "notes matching {w}, saved once");
        assert_eq!(a, b, "BM25 scores for {w}");
        checked += expected.len();
    }
    assert!(checked > 1000, "the comparison covered {checked} matches");

    history.close().unwrap();
    once.close().unwrap();
}

/// The same property for the searches that WALK the word list: typo-tolerant
/// search and prefix completion. The vocabulary here is 20,736 words, so the
/// word list of a merged run spans hundreds of blocks and a walk both steps
/// through blocks and jumps far ahead.
#[test]
fn word_list_walks_find_the_same_notes_however_the_rows_were_saved() {
    let vocab = 20_736;
    let tmp = tempfile::tempdir().unwrap();
    let (history, once, _) = pair(tmp.path(), vocab, 4);

    // One typo: the word with its last letter changed.
    let mut found = 0;
    for n in (0..vocab).step_by(101) {
        let mut w = word(n, 4);
        w.pop();
        w.push('x');
        let a = tolerant(&history, &w);
        assert_eq!(a, tolerant(&once, &w), "typo-tolerant search for {w}");
        found += a.len();
    }
    assert!(found > 100, "the typo-tolerant comparison covered {found} matches");

    // A short query completes as a prefix: the walk steps through every
    // word that begins with it.
    let mut found = 0;
    for first in SYLLABLES {
        for second in SYLLABLES {
            let w = format!("{first}{second}");
            let a = tolerant(&history, &w);
            assert_eq!(a, tolerant(&once, &w), "prefix search for {w}");
            found += a.len();
        }
    }
    assert!(found > 1000, "the prefix comparison covered {found} matches");
    history.close().unwrap();
    once.close().unwrap();
}
