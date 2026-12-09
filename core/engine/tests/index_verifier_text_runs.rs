//! The index verifier on a full-text index in the runs form.
//!
//! The index keeps its postings in several runs and in pending entries; a
//! reader's answer for a word and a row is the newest of them. The verifier
//! reads the file with a reader of its own and must find the index clean at
//! every point of an ordinary history, and must report each kind of damage
//! below. Invented words only.

use kernel::{
    io::IoMode,
    store::{Config, SyncMode},
};
use sekejap_core::{
    collections::{
        verification::{verify_indexed_source, IssueClass, VerificationLimits},
        CollectionId, CollectionOptions, Database, IndexId,
    },
    pagewal::PageWalStore,
    Kind,
};
use serde_json::json;
use std::path::Path;

const SYLLABLES: [&str; 16] = [
    "ka", "lo", "mi", "ne", "ru", "sa", "te", "vo", "ba", "di", "ge", "hu", "ja", "ko", "la", "mo",
];
/// One of 200 invented words of three syllables.
fn word(n: u64) -> String {
    let n = (n % 200) * 19 + 3;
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
    // Small limits, so a few hundred short rows pass through every step of
    // the form: flushes, merges of runs, and words joining the word list.
    // Read once per process, before the first use.
    std::env::set_var("SEKEJAP_TEXT_PENDING_LIMIT", "1024");
    std::env::set_var("SEKEJAP_TEXT_RECENT_WORDS", "40");
    Config { budget_bytes: 4 << 20, io: IoMode::Buffered, sync: SyncMode::Off }
}

fn create(path: &Path) -> (CollectionId, IndexId) {
    let mut db = Database::create(path, config()).unwrap();
    let notes = db
        .create_collection("notes", vec![("body".into(), Kind::Text)], CollectionOptions::default())
        .unwrap();
    let index = db.create_text_index(notes, "body_text", "body").unwrap();
    while !db.build_index_step(index, 64).unwrap() {
        db.commit().unwrap();
    }
    db.commit().unwrap();
    assert!(db.text_index_has_runs(index).unwrap(), "this file is about the runs form");
    (notes, index)
}

/// `commits` commits of inserts, updates and deletes, from where `rng` and
/// `next` stand.
fn history(path: &Path, notes: CollectionId, rng: &mut Lcg, next: &mut u64, commits: usize) {
    let mut db = Database::open(path, config()).unwrap();
    for _ in 0..commits {
        for _ in 0..4 {
            let body: Vec<String> = (0..8).map(|_| word(rng.next())).collect();
            let key = match rng.next() % 10 {
                // An update or a delete of an earlier row.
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
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

/// The index stays clean through 300 commits: checked after every twenty,
/// which finds it with merges half done and retired runs half deleted.
#[test]
fn an_index_in_the_runs_form_is_clean_at_every_point_of_a_history() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("db");
    let (notes, index) = create(&path);
    let (mut rng, mut next) = (Lcg(5), 0u64);
    let mut most_runs = 0;
    for round in 0..15 {
        history(&path, notes, &mut rng, &mut next, 20);
        let mut issues = Vec::new();
        let report = verify_indexed_source(&path, VerificationLimits::default(), |i| issues.push(i.clone())).unwrap();
        assert!(report.complete, "round {round}");
        assert!(report.clean, "round {round}: {:?}", issues.iter().take(3).collect::<Vec<_>>());
        let db = Database::open(&path, config()).unwrap();
        most_runs = most_runs.max(db.text_index_runs(index).unwrap().len());
    }
    assert!(most_runs >= 4, "the history never held more than {most_runs} runs");
}

/// The run number and what follows it, of a key under `[0x81][index]`.
fn run_of(key: &[u8]) -> Option<(u64, &[u8])> {
    if key.first() != Some(&0x81) {
        return None;
    }
    let mut at = 1;
    let mut number = 0u64;
    for field in 0..2 {
        let len = (key.get(at)?.checked_sub(0x80)?) as usize;
        let bytes = key.get(at + 1..at + 1 + len)?;
        if field == 1 {
            number = bytes.iter().fold(0, |n, b| n << 8 | u64::from(*b));
        }
        at += 1 + len;
    }
    Some((number, &key[at..]))
}

/// Each kind of damage to the index is reported, with a message that names
/// it, and the source is not changed by the verifier.
#[test]
fn each_kind_of_damage_to_the_runs_form_is_reported() {
    let temp = tempfile::tempdir().unwrap();
    let clean = temp.path().join("clean");
    let (notes, index) = create(&clean);
    let (mut rng, mut next) = (Lcg(9), 0u64);
    history(&clean, notes, &mut rng, &mut next, 150);
    let runs = {
        let db = Database::open(&clean, config()).unwrap();
        db.text_index_runs(index).unwrap()
    };
    assert!(runs.len() >= 2, "{runs:?}");
    let report = verify_indexed_source(&clean, VerificationLimits::default(), |_| {}).unwrap();
    assert!(report.complete && report.clean, "the fixture is clean before any damage");

    // Every key of the index, to choose from.
    let keys: Vec<(Vec<u8>, Vec<u8>)> = {
        let raw = PageWalStore::open(&clean, false, 1 << 20).unwrap();
        let mut keys = Vec::new();
        raw.scan(|k, v| {
            if matches!(k.first(), Some(0x80 | 0x81)) {
                keys.push((k.to_vec(), v.to_vec()));
            }
            true
        })
        .unwrap();
        keys
    };
    let oldest = runs[0];
    let part = |sub: u8| -> Vec<&(Vec<u8>, Vec<u8>)> {
        keys.iter()
            .filter(|(k, _)| run_of(k).is_some_and(|(run, rest)| run == oldest && rest.first() == Some(&sub)))
            .collect()
    };
    let (blocks, dictionary) = (part(1), part(2));
    let words: Vec<_> = keys
        .iter()
        .filter(|(k, _)| run_of(k).is_some_and(|(run, rest)| run == 0 && rest.first() == Some(&3)))
        .collect();
    let pending: Vec<_> = keys.iter().filter(|(k, _)| k[0] == 0x80).collect();
    let manifest = pending.iter().map(|(k, _)| k).min_by_key(|k| k.len()).unwrap().clone();
    assert!(blocks.len() >= 2 && !dictionary.is_empty() && !words.is_empty() && pending.len() >= 2);
    // A block's key under a run number the manifest does not have.
    let stray = {
        let (key, _) = blocks[0];
        let (_, rest) = run_of(key).unwrap();
        let head = key.len() - rest.len();
        // The run number is the field before `rest`: one length byte and
        // the number's bytes without leading zeros.
        let run_len = 1 + oldest.to_be_bytes().iter().skip_while(|b| **b == 0).count().max(1);
        let mut stray = key[..head - run_len].to_vec();
        stray.extend([0x82, 0x27, 0x0F]);
        stray.extend_from_slice(rest);
        stray
    };

    type Damage<'a> = Box<dyn Fn(&mut PageWalStore) + 'a>;
    let cases: Vec<(&str, &str, Damage)> = vec![
        ("a posting block is gone", "text run dictionary entry against the run's postings",
            Box::new(|raw| assert!(raw.delete(&blocks[blocks.len() / 2].0).unwrap()))),
        ("a dictionary block is gone", "text run dictionary entry against the run's postings",
            Box::new(|raw| assert!(raw.delete(&dictionary[0].0).unwrap()))),
        ("a block holds another block's postings", "text run block key or order is malformed",
            Box::new(|raw| raw.put(&blocks[0].0, &blocks[blocks.len() - 1].1).unwrap())),
        ("a block is cut short", "text run block is malformed",
            Box::new(|raw| raw.put(&blocks[0].0, &blocks[0].1[..blocks[0].1.len() / 2]).unwrap())),
        ("a word is gone from the word list", "text word list lacks a term of a run",
            Box::new(|raw| assert!(raw.delete(&words[words.len() / 2].0).unwrap()))),
        ("a pending entry is gone", "text pending byte count",
            Box::new(|raw| {
                let entry = pending.iter().find(|(k, _)| *k != manifest).unwrap();
                assert!(raw.delete(&entry.0).unwrap())
            })),
        ("the manifest is not a manifest", "text run manifest is malformed",
            Box::new(|raw| raw.put(&manifest, b"\xFFnot a manifest").unwrap())),
        ("a block lies under a run that does not exist", "text run entry belongs to no run of the manifest",
            Box::new(|raw| raw.put(&stray, &blocks[0].1).unwrap())),
    ];
    for (number, (what, message, damage)) in cases.iter().enumerate() {
        let path = temp.path().join(format!("damaged-{number}"));
        copy_dir(&clean, &path);
        let mut raw = PageWalStore::open(&path, false, 1 << 20).unwrap();
        damage(&mut raw);
        raw.commit().unwrap();
        raw.checkpoint().unwrap();
        drop(raw);
        let before = [std::fs::read(path.join("data")).unwrap(), std::fs::read(path.join("wal")).unwrap()];
        let mut issues = Vec::new();
        let report = verify_indexed_source(&path, VerificationLimits::default(), |i| issues.push(i.clone())).unwrap();
        assert!(report.complete && !report.clean, "{what}: reported clean");
        assert!(
            issues.iter().any(|i| i.class == IssueClass::Derived && i.index == Some(index) && i.message.contains(message)),
            "{what}: no issue says `{message}`; the issues: {:?}",
            issues.iter().map(|i| i.message.clone()).collect::<std::collections::BTreeSet<_>>()
        );
        assert_eq!(before, [std::fs::read(path.join("data")).unwrap(), std::fs::read(path.join("wal")).unwrap()], "{what}");
    }
}

/// A row whose text no longer holds a word the index has for it, and a row
/// the index has nothing for, are both reported.
#[test]
fn a_row_and_the_index_that_disagree_are_reported() {
    let temp = tempfile::tempdir().unwrap();
    let clean = temp.path().join("clean");
    let (notes, index) = create(&clean);
    let (mut rng, mut next) = (Lcg(21), 0u64);
    history(&clean, notes, &mut rng, &mut next, 60);

    // Every pending entry removed: the rows saved last have no postings.
    let path = temp.path().join("no-pending");
    copy_dir(&clean, &path);
    let mut raw = PageWalStore::open(&path, false, 1 << 20).unwrap();
    let mut pending = Vec::new();
    raw.scan(|k, _| {
        if k.first() == Some(&0x80) {
            pending.push(k.to_vec());
        }
        true
    })
    .unwrap();
    let manifest = pending.iter().min_by_key(|k| k.len()).unwrap().clone();
    assert!(pending.len() >= 2, "the fixture has pending entries");
    for key in pending.iter().filter(|k| **k != manifest) {
        assert!(raw.delete(key).unwrap());
    }
    raw.commit().unwrap();
    drop(raw);
    let mut issues = Vec::new();
    let report = verify_indexed_source(&path, VerificationLimits::default(), |i| issues.push(i.clone())).unwrap();
    assert!(!report.clean);
    assert!(
        issues.iter().any(|i| i.index == Some(index) && i.message.contains("text postings in the index against the terms the rows hold")),
        "{:?}",
        issues.iter().map(|i| i.message.clone()).collect::<std::collections::BTreeSet<_>>()
    );
}
